//! Starting, sharing and stopping the proxy a wrap session runs behind.
//!
//! The awkward part is not starting one. It is that two `kompressor wrap`
//! sessions in two terminals should share a proxy, and neither of them knows
//! about the other. The rule that makes that work is reference counting through
//! the filesystem: each session drops a marker file naming itself, the last
//! session to remove its marker stops the proxy, and a marker whose owner has
//! died does not count. See [`super::paths::ProcessId`] for why "has died" is
//! answered with a start time rather than a bare pid.
//!
//! A proxy this process did **not** start is never stopped by it. Someone ran
//! `kompressor serve` deliberately; a wrap session exiting is not a reason to
//! take it away.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use kompressor_core::config::{Config, EnvEffect, Upstream};

use super::paths::Paths;
use crate::error::CliError;

/// How long to wait for a freshly started proxy to answer `/healthz`.
///
/// Generous because the first start compiles nothing but does open a SQLite
/// database and, with `code-aware`, registers nine tree-sitter grammars. A
/// timeout that fires on a loaded machine would send the user hunting for a
/// configuration problem that is not there.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const READY_POLL: Duration = Duration::from_millis(200);

/// How long a proxy asked to stop gets before it is killed.
///
/// By the time a session stops its proxy the agent has exited, so there are no
/// connections left to drain and a healthy proxy is gone in well under a
/// second. This only bounds a proxy that is wedged.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// [`STOP_TIMEOUT`] once this process has been asked to stop: well inside the
/// five seconds Windows allows after a closed window or a logoff. A wrap ended
/// there before its kill would leave the proxy running in its own hidden
/// console, which nothing closes.
const HURRIED_STOP_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_POLL: Duration = Duration::from_millis(100);

/// How the proxy behind this session came to exist, which decides who may stop
/// it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Ownership {
    /// This session started it, so this session may stop it.
    Started,
    /// It was already listening. Left alone on exit.
    Adopted,
}

pub(crate) struct Proxy {
    pub port: u16,
    pub ownership: Ownership,
    pub log_path: PathBuf,
    /// The proxy process, for one this session started. Its standard input is
    /// how [`stop`] asks it to go; dropping it unstopped closes that pipe,
    /// which the proxy takes as "keep running".
    pub child: Option<std::process::Child>,
}

/// Whether something is already serving `/healthz` on `port`.
pub(crate) async fn is_serving(client: &reqwest::Client, port: u16) -> bool {
    client
        .get(format!("http://127.0.0.1:{port}/healthz"))
        .timeout(Duration::from_millis(1500))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Whether a TCP port can be bound right now.
fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The first free port at or above `start`.
///
/// Only consulted when the preferred port is occupied by something that is not
/// a kompressor proxy — a wrap session must not fail because an unrelated
/// service happens to own 8817.
pub(crate) fn find_free_port(start: u16) -> Result<u16, CliError> {
    (start..start.saturating_add(64))
        .find(|port| port_is_free(*port))
        .ok_or_else(|| {
            CliError::Runtime(format!(
                "no free port in {start}..{}; pass --port to choose one",
                start.saturating_add(64)
            ))
        })
}

/// Write the configuration the supervised proxy will run under.
///
/// Built by layering the agent's upstreams onto the user's own configuration
/// rather than replacing it, so a wrap session honours the mode, the store
/// paths and the retention the user already configured. An upstream whose name
/// the user has already defined is left alone: an explicit mount is a decision,
/// and silently overriding it would route their traffic somewhere they did not
/// choose.
pub(crate) fn write_config(
    paths: &Paths,
    base: &Config,
    upstreams: Vec<Upstream>,
    port: u16,
) -> Result<PathBuf, CliError> {
    let mut config = base.clone();
    for upstream in upstreams {
        if config
            .proxy
            .upstreams
            .iter()
            .any(|existing| existing.name == upstream.name)
        {
            continue;
        }
        config.proxy.upstreams.push(upstream);
    }
    // `upstreams` is ordered longest-prefix-first by `agents::upstreams_for`,
    // but a user's own mounts come first and may be broader. Sorting by prefix
    // length keeps "first match wins" from depending on who wrote which entry.
    config
        .proxy
        .upstreams
        .sort_by_key(|u| std::cmp::Reverse(u.path_prefix.len()));

    // One listener, on the port given with `--listen`. The configuration may
    // name others for the service that runs from it, and beside that service
    // every one of them is taken: the proxy exited before serving anything.
    // The statistics pages are on the API listener as well.
    config.server.api_listen.clear();
    config.server.mcp_listen.clear();
    config.server.proxy_listen.clear();
    config.server.stats_listen.clear();
    config.proxy.intercept.listen = None;

    let dir = paths.run_dir();
    super::paths::ensure_dir(&dir)
        .map_err(|e| CliError::runtime(&format!("could not create {}", dir.display()), e))?;
    let path = paths.proxy_config(port);
    let text = toml::to_string_pretty(&config)
        .map_err(|e| CliError::runtime("could not serialise the proxy configuration", e))?;
    // Owner-only: this is the user's configuration, `auth` section included.
    super::paths::write_private(&path, &text)
        .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))?;
    Ok(path)
}

/// Make the paths of the two databases absolute.
///
/// They are relative by default, and a proxy outlives the directory it was
/// started from: a session elsewhere that shares it has to open the same files.
pub(crate) fn anchor_stores(config: &mut Config) -> Result<(), CliError> {
    for path in [&mut config.refs.path, &mut config.stats.path] {
        *path = std::path::absolute(&*path)
            .map_err(|e| CliError::runtime("could not read the working directory", e))?;
    }
    Ok(())
}

/// Point `config` at the databases of the proxy already serving on `port`.
///
/// Only a relative path is in doubt: that proxy resolved it against a working
/// directory of its own. One a wrap session started wrote down where its files
/// are, and is known to be that proxy by another session still using it.
/// Returns whether the paths are certain.
pub(crate) fn adopt_stores(paths: &Paths, port: u16, config: &mut Config) -> bool {
    if config.refs.path.is_absolute() && config.stats.path.is_absolute() {
        return true;
    }
    if other_live_clients(paths, port) == 0 {
        return false;
    }
    let theirs = std::fs::read_to_string(paths.proxy_config(port))
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok());
    match theirs {
        Some(theirs) if theirs.refs.path.is_absolute() && theirs.stats.path.is_absolute() => {
            config.refs.path = theirs.refs.path;
            config.stats.path = theirs.stats.path;
            true
        }
        _ => false,
    }
}

/// The environment variables the generated configuration already accounts for.
///
/// The proxy reads its environment over its file, so left in place they undid
/// what this command decided: `KOMPRESSOR_MODE` won over `--mode`, and
/// `KOMPRESSOR__SERVER__STATS_LISTEN` put back a listener that is taken.
fn settled_variables(config: &Config) -> impl Iterator<Item = &str> {
    config
        .env
        .iter()
        .filter(|variable| variable.effect != EnvEffect::Elsewhere)
        .map(|variable| variable.name.as_str())
}

/// Start a proxy on `port` and wait until it answers.
///
/// Spawned into its own process group so that a Ctrl-C meant for the wrapped
/// agent cannot reach it. Without that, interrupting the agent would also kill a
/// proxy that other wrap sessions are still using.
pub(crate) async fn start(
    paths: &Paths,
    client: &reqwest::Client,
    port: u16,
    config: &Config,
    config_path: &std::path::Path,
) -> Result<Proxy, CliError> {
    let log_dir = paths.log_dir();
    super::paths::ensure_dir(&log_dir)
        .map_err(|e| CliError::runtime(&format!("could not create {}", log_dir.display()), e))?;
    let log_path = paths.proxy_log(port);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| CliError::runtime(&format!("could not open {}", log_path.display()), e))?;
    let log_err = log
        .try_clone()
        .map_err(|e| CliError::runtime("could not duplicate the log handle", e))?;

    let exe = std::env::current_exe()
        .map_err(|e| CliError::runtime("could not find this executable", e))?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("serve")
        // The proxy is what the agent talks to; the API comes along because
        // `/healthz` lives on it, and a supervised process with no readiness
        // endpoint can only be waited for by guessing. It also gives the user a
        // working `kompressor retrieve` against the same fragment store while
        // the session is up. Both surfaces share one listener, so this costs a
        // router merge and nothing else.
        .arg("--proxy")
        .arg("--api")
        .arg("--config")
        .arg(config_path)
        .arg("--listen")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--stop-on-stdin")
        // Once this session's end of the pipe closes, whether it exited while
        // others still used the proxy or was killed outright, the proxy watches
        // the client markers and stops itself when the last one is gone. No
        // later session owns it, so nothing else ever would.
        .arg("--stop-when-unused")
        .arg(paths.clients(port))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    for name in settled_variables(config) {
        command.env_remove(name);
    }
    // Out of reach of the terminal's interrupt keys: the proxy may serve other
    // sessions, and it is stopped through its stdin, not by whoever pressed
    // Ctrl-C here. A process group of its own does that on Unix. On Windows a
    // console delivers its keys and its closing to every process attached to
    // it, so the proxy gets a hidden console of its own instead.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut unready =
        Unready(Some(command.spawn().map_err(|e| {
            CliError::runtime("could not start the proxy", e)
        })?));
    let child = unready.0.as_mut().expect("just spawned");

    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    loop {
        if is_serving(client, port).await {
            return Ok(Proxy {
                port,
                ownership: Ownership::Started,
                log_path,
                child: unready.0.take(),
            });
        }
        // A proxy that exited has a reason in its log, and printing the tail
        // here is the difference between "it did not start" and knowing why.
        if let Ok(Some(status)) = child.try_wait() {
            let tail = log_tail(&log_path, 24);
            return Err(CliError::Runtime(format!(
                "the proxy exited with {status} before it began serving.\n\
                 Last lines of {}:\n{tail}",
                log_path.display()
            )));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            return Err(CliError::Runtime(format!(
                "the proxy did not answer /healthz on port {port} within {}s. \
                 Its log is {}",
                READY_TIMEOUT.as_secs(),
                log_path.display()
            )));
        }
        tokio::time::sleep(READY_POLL).await;
    }
}

/// A proxy not yet handed to its session, killed if the wait for it is given up
/// — an interrupted wrap — since nothing else would ever stop it.
struct Unready(Option<std::process::Child>);

impl Drop for Unready {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn log_tail(path: &std::path::Path, lines: usize) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return "  (the log could not be read)".to_string();
    };
    let kept: Vec<&str> = text.lines().rev().take(lines).collect();
    if kept.is_empty() {
        return "  (the log is empty)".to_string();
    }
    kept.into_iter()
        .rev()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Register this process as a client of the proxy on `port`.
pub(crate) fn register_client(paths: &Paths, port: u16) -> std::io::Result<()> {
    let dir = paths.clients(port);
    super::paths::ensure_dir(&dir)?;
    let me = super::paths::ProcessId::current();
    // The lock on `<pid>.held` is the record. Where it cannot be taken, a
    // `<pid>` file naming the process stands in, judged by the pid, as markers
    // from versions before the lock still are. It needs a name of its own: an
    // unlocked `.held` file is a dead session's, and a peer would remove it.
    if super::paths::hold(&held_marker(&dir, me.pid)).is_ok() {
        return Ok(());
    }
    let body = match me.start_time {
        Some(start) => format!("{} {}\n", me.pid, start),
        None => format!("{}\n", me.pid),
    };
    std::fs::write(dir.join(me.pid.to_string()), body)
}

/// The marker a client keeps locked while it runs.
fn held_marker(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.held"))
}

/// Drop this process's client marker, whichever kind it is.
pub(crate) fn unregister_client(paths: &Paths, port: u16) {
    let dir = paths.clients(port);
    let pid = std::process::id();
    super::paths::let_go(&held_marker(&dir, pid));
    let _ = std::fs::remove_file(dir.join(pid.to_string()));
}

/// How many *other* live sessions are using the proxy on `port`.
///
/// Sweeps dead markers as it goes. That is not tidiness: a marker left by a
/// crashed session would otherwise keep the proxy alive forever, and the sweep
/// is the only thing that ever removes it.
pub(crate) fn other_live_clients(paths: &Paths, port: u16) -> usize {
    live_clients_in(&paths.clients(port), std::process::id())
}

/// How many live sessions hold a marker in `dir`, not counting the process
/// `me`. Sweeps dead markers as it goes, like [`other_live_clients`].
///
/// Also called by a proxy whose supervisor has gone (`serve
/// --stop-when-unused`), which is how a proxy outlives a crashed or departed
/// owner only for as long as some session still uses it.
pub(crate) fn live_clients_in(dir: &Path, me: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut live = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let (pid, held) = match name.strip_suffix(".held") {
            Some(pid) => (pid, true),
            None => (name, false),
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if pid == me {
            continue;
        }
        let by_pid = || {
            let recorded = std::fs::read_to_string(&path).unwrap_or_default();
            let start_time = recorded
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok());
            let holder = super::paths::ProcessId { pid, start_time };
            holder.is_alive() && !(start_time.is_none() && super::paths::marker_is_stale(&path))
        };
        let alive = if held {
            super::paths::reap_if_dead(&path).unwrap_or_else(by_pid)
        } else {
            by_pid()
        };
        if alive {
            live += 1;
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    live
}

/// Ask the proxy this session started to shut down, and wait for it to exit.
///
/// The request is a [`STOP_LINE`](crate::serve::STOP_LINE) on the proxy's
/// standard input, which this process has held since [`start`]. It used to be
/// `kill -TERM` to a pid looked up with `ss`, and neither exists on Windows or
/// `ss` on macOS: the lookup failed in silence and every session there left
/// its proxy running. The child handle also pins the pid, so the process asked
/// to stop is the one that was started rather than whatever owns the port now.
///
/// `serve` drains its statistics queue on the way out, which a kill would
/// discard, so killing is only the answer to a proxy that ignored the request.
/// `hurry` resolving, before or during the wait, cuts the wait short.
pub(crate) async fn stop(
    child: &mut std::process::Child,
    port: u16,
    hurry: impl std::future::Future<Output = ()>,
) {
    use std::io::Write as _;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", crate::serve::STOP_LINE);
    }
    let asked = std::time::Instant::now();
    let mut deadline = asked + STOP_TIMEOUT;
    let mut hurry = std::pin::pin!(hurry);
    let mut hurried = false;
    while std::time::Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(STOP_POLL) => {}
            _ = &mut hurry, if !hurried => {
                hurried = true;
                deadline = deadline.min(asked + HURRIED_STOP_TIMEOUT);
            }
        }
    }
    say!(
        "kompressor: the proxy on {port} did not stop within {}s; killing it",
        asked.elapsed().as_secs()
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod tests;
