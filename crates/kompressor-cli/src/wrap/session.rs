//! Running the agent.

use kompressor_core::config::Config;

use super::agents::Agent;
use super::inject::AttachedSettings;
use super::paths::Paths;
use super::signals::{Interrupts, exit_of};
use super::{agents, mcp, proxy, settings};
use crate::error::{CliError, CliResult};

/// Quote a value for `export NAME=…` in a POSIX shell.
///
/// The base URLs never needed it; opencode's overlay is JSON, whose quotes and
/// braces the shell would otherwise eat.
pub(super) fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./:=@%+,".contains(&b))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Say what the session did, and say loudly when it did nothing at all.
///
/// A wrap that routed no traffic is the failure this whole command is prone to
/// and the one it could never report: the proxy starts, answers `/healthz`,
/// the agent runs normally and talks straight to the provider. Measured on two
/// of the three agents in the catalogue. Every symptom of it looks like
/// success, so the only place to catch it is here, by counting what arrived.
///
/// Silent when statistics are off or unreadable: a missing database is not
/// evidence that nothing was compressed, and a false alarm would train the
/// reader to ignore a true one.
pub(super) fn report_session(config: &Config, started_ms: i64, manual: bool) {
    if !config.stats.enabled {
        return;
    }
    // A manually wired tool is configured *after* this command prints the URL,
    // and is used for as long as the user leaves it open. A session that ends
    // with no traffic therefore means the user had not pasted the URL yet —
    // not that an agent ignored a variable, which is what the message below
    // says and which would be a lie here: nothing was launched and no variable
    // was set.
    if manual {
        return;
    }
    let Ok(reader) = kompressor_stats::StatsReader::open(&config.stats.path) else {
        return;
    };
    let Ok(outcome) = reader.session_since(started_ms) else {
        return;
    };

    if outcome.proxy_requests == 0 {
        // An unmatched path 404s before the request is ever recorded, so it
        // lands here too. Both causes are named because the fix differs and
        // guessing wrong sends the reader to the wrong file.
        say!(
            "kompressor: no requests reached the proxy — this session compressed \
             nothing.\n           Either the agent used a different base URL than \
             the one set above (most\n           likely: it ignores that variable), \
             or its requests matched no\n           configured upstream and were \
             refused. See docs/CODEX.md for a worked\n           example of the \
             first."
        );
        return;
    }
    if outcome.messages_compressed == 0 {
        say!(
            "kompressor: {} request(s), no message compressed — every message was \
             withheld.\n           Either there was nothing worth rewriting, or \
             proxy.frozen_prefix is \"marker\"\n           and the client pins its \
             whole prompt with cache_control (Claude Code does);\n           set it \
             to \"first_seen\" — see docs/CLAUDE-CODE.md.",
            outcome.proxy_requests
        );
        return;
    }
    let net = outcome.saved_net();
    say!(
        "kompressor: {} request(s), {} message(s) compressed, ~{} tokens saved ({} net \
         of retrieval)",
        outcome.proxy_requests,
        outcome.messages_compressed,
        outcome.saved_gross,
        net
    );
}

/// Launch the agent with the proxy in its environment and wait for it.
pub(super) async fn launch(
    agent: Option<&'static Agent>,
    lead: &[String],
    extra: &[String],
    flags: &[String],
    env: &[(String, String)],
    offered: Option<&mcp::Registration>,
    interrupts: &mut Interrupts,
) -> CliResult {
    let mut parts = extra.iter();
    let binary = match agent {
        Some(agent) => agent.binary.to_string(),
        None => parts
            .next()
            .ok_or_else(|| {
                CliError::Usage(
                    "no command to run: put it after `--`, e.g. \
                     kompressor wrap --env OPENAI_BASE_URL=v1 -- my-agent --flag"
                        .into(),
                )
            })?
            .clone(),
    };
    let rest: Vec<&String> = parts.collect();

    for (name, value) in env {
        say!("kompressor: {name}={value}");
    }
    // Worth a line of its own: this is the one part of a wrap that adds a tool
    // to the agent's session rather than redirecting its traffic, so a user
    // seeing `mcp__optscale_kompressor__…` in a tool list can tell where it came from
    // and that it goes away when the session does.
    if let Some(offered) = offered {
        say!(
            "kompressor: retrieval tools offered to {binary} as `{}` ({}); \
             this session only, nothing durable is registered",
            mcp::SERVER_NAME,
            offered.path().display()
        );
    }
    // Setting the variable is the whole of the wrap, so when it is known not to
    // be enough the caveat belongs here, next to the claim it qualifies —
    // not in a document the person running this is not reading.
    if let Some(note) = agent.and_then(|agent| agent.note) {
        for line in note.lines() {
            say!("kompressor: note: {line}");
        }
    }

    let spawn = |program: &std::path::Path| {
        let mut command = tokio::process::Command::new(program);
        // Before the user's own arguments, not after: the last of theirs may be a
        // positional the agent reads as a prompt, and a flag pair appended past it
        // would be swallowed into that string rather than parsed.
        command.args(lead);
        command.args(flags);
        if let Some(offered) = offered {
            command.args(offered.args());
        }
        command.args(&rest);
        // If this wrapper is stopped, the agent goes with it. Leaving it running
        // against a proxy that is about to be torn down, with its config file
        // about to be restored, would be worse than ending it.
        command.kill_on_drop(true);
        for (name, value) in env {
            command.env(name, value);
        }
        command.spawn()
    };
    let spawned = spawn(std::path::Path::new(&binary));
    #[cfg(windows)]
    let spawned = match spawned {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match batch_on_path(&binary, std::env::var_os("PATH")) {
                Some(path) => spawn(&path),
                None => Err(error),
            }
        }
        result => result,
    };
    let mut child = spawned.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CliError::Usage(format!("{binary} is not on PATH"))
        } else {
            CliError::runtime(&format!("could not run {binary}"), e)
        }
    })?;

    // Ctrl-C belongs to the agent, not to this wrapper. Installing a handler
    // replaces the default action, so the wrapper stays alive to clean up after
    // the agent has decided what to do about the interrupt.
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            _ = interrupts.recv() => continue,
        }
    }
    .map_err(|e| CliError::runtime("could not wait for the agent", e))?;

    exit_of(status)
}

/// npm installs Windows launchers with `.cmd` names. Resolve them only after
/// the executable lookup fails, preserving the platform's executable search.
///
/// A bare name is looked up on `PATH` only, never in the working directory
/// first as cmd.exe would: `kompressor wrap codex` run inside a checkout that
/// ships its own `codex.cmd` would otherwise run that file instead of the
/// installed agent. Rust's own executable search dropped the working directory
/// for the same reason. A name with a directory in it is the user's explicit
/// choice and is resolved where it points.
#[cfg(any(windows, test))]
pub(super) fn batch_on_path(
    binary: &str,
    path: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    let binary = std::path::Path::new(binary);
    if binary.extension().is_some() {
        return None;
    }
    let directories: Vec<std::path::PathBuf> = if binary.components().count() == 1 {
        path.iter().flat_map(std::env::split_paths).collect()
    } else {
        vec![std::path::PathBuf::new()]
    };
    directories.into_iter().find_map(|directory| {
        ["cmd", "bat"]
            .into_iter()
            .map(|extension| directory.join(binary).with_extension(extension))
            .find(|candidate| candidate.is_file())
    })
}

/// Configure an agent this command does not launch until the user finishes.
pub(super) async fn attach(
    agent: Option<&'static Agent>,
    env: &[(String, String)],
    port: u16,
    interrupts: &mut Interrupts,
) -> CliResult {
    let agent = agent.ok_or_else(|| {
        CliError::Usage("--attach needs a named agent whose settings file is known".into())
    })?;
    // The file was claimed before the session started and is put back after it
    // ends, like codex's — all that is left here is to hold the proxy up for
    // the service and Desktop, which this command never launches.
    if agent.config == Some(agents::ConfigFile::OpenCode) {
        say!(
            "kompressor: attached. opencode's background service and OpenCode Desktop now \
             send through 127.0.0.1:{port}; Ctrl-C restores the config and releases the proxy."
        );
        interrupts.recv().await;
        say!();
        return Ok(());
    }
    if agent.name != "claude" {
        return Err(CliError::Usage(format!(
            "--attach is only implemented for `claude` (Claude Code reads \
             .claude/settings.local.json) and `opencode` (its global opencode.json); \
             {} is launched with `kompressor wrap {}`",
            agent.name, agent.name
        )));
    }
    let root = std::env::current_dir()
        .map_err(|e| CliError::runtime("could not read the working directory", e))?;
    let mut attached = AttachedSettings {
        target: settings::Target::claude_code(&root),
        keys: Vec::new(),
    };
    for (name, value) in env {
        attached.claim(name, value)?;
        say!(
            "kompressor: {} {name}={value}",
            attached.target.settings.display()
        );
    }
    say!("kompressor: attached. Ctrl-C restores the settings and releases the proxy.");

    interrupts.recv().await;
    say!();
    drop(attached);
    Ok(())
}

/// Hold the proxy up for a tool this command cannot configure or launch.
///
/// A GUI editor is not a child process and never sees this command's
/// environment, so there is no variable to export and no file of ours to edit.
/// What is left is to print the URL, say where it goes, and keep the proxy
/// alive while the user pastes it — which is a smaller promise than `wrap`
/// makes elsewhere, and is why it is a separate path rather than a quiet
/// special case inside `launch`.
pub(super) async fn manual(
    agent: Option<&'static Agent>,
    where_: &'static str,
    env: &[(String, String)],
    interrupts: &mut Interrupts,
) -> CliResult {
    let agent = agent.ok_or_else(|| CliError::Usage("manual wiring needs a named agent".into()))?;
    let mut title = agent.name.chars();
    let title: String = match title.next() {
        Some(c) => c.to_uppercase().collect::<String>() + title.as_str(),
        None => agent.name.to_string(),
    };
    say!();
    say!(
        "  {} is configured by hand — there is nothing to launch.",
        agent.about
    );
    // The precondition comes before the URL, not after it. Printed the other
    // way round, a reader who cannot satisfy it pastes the URL first and finds
    // out later that nothing was ever going to arrive — which is what happened
    // the first time this was tested against a real Cursor.
    if let Some(note) = agent.note {
        say!();
        for line in wrap_note(note, 74) {
            say!("  {line}");
        }
    }
    say!();
    say!("  If that holds, in {title}:");
    say!("      {where_}");
    for (name, value) in env {
        say!("      Base URL:  {value}");
        let _ = name;
    }
    say!();
    say!("kompressor: holding the proxy. Ctrl-C releases it.");

    interrupts.recv().await;
    say!();
    say!(
        "kompressor: released. Remember to clear the base URL in {}.",
        agent.name
    );
    Ok(())
}

/// Break a note into lines no wider than `width`, on word boundaries.
pub(super) fn wrap_note(note: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in note.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// Give up this session's claim, and stop the proxy if nothing else needs it.
///
/// `hurry` resolves when the process is asked to stop, which leaves the proxy
/// less time to go before it is killed.
pub(super) async fn shutdown(
    paths: &Paths,
    started: Option<proxy::Proxy>,
    port: u16,
    hurry: impl std::future::Future<Output = ()>,
) {
    proxy::unregister_client(paths, port);
    let Some(mut started) = started else { return };
    if started.ownership == proxy::Ownership::Adopted {
        // Not ours to stop, but the sweep is: a session killed outright leaves
        // its marker behind, and only a sweep ever removes it.
        let _ = proxy::other_live_clients(paths, started.port);
        return;
    }
    let port = started.port;
    let others = proxy::other_live_clients(paths, port);
    if others > 0 {
        // Dropping `started` closes the proxy's stdin; from then on it stops
        // itself once the last of those sessions has gone.
        say!(
            "kompressor: leaving the proxy on {port} up for {others} other session(s); \
             it stops when the last of them exits"
        );
        return;
    }
    if let Some(child) = started.child.as_mut() {
        proxy::stop(child, port, hurry).await;
    }
}
