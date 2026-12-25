//! `kompressor setup remove`.

use std::path::Path;

use kompressor_core::Config;
use kompressor_core::config::overlay_dir;

use super::agents::{Record, Undo};
use super::apply::{confirm, diff, restart, selected};
use super::manifest::Manifest;
use super::overlay::{delete_overlay, runs};
use super::service::{Kind, Service};
use super::{agents, short};
use crate::error::{CliError, CliResult};

/// Arguments of `kompressor setup remove`.
pub(crate) struct RemoveArgs {
    pub agents: Option<Vec<String>>,
    pub dry_run: bool,
    pub yes: bool,
    pub keep_profile: bool,
}

/// Do not discard the undo record or stop its proxy if a file could not be removed.
pub(super) fn remove_agent_file(path: &Path) -> Result<(), CliError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CliError::runtime(
            &format!("could not remove {}", path.display()),
            e,
        )),
    }
}

fn not_finished(stuck: &[String]) -> CliError {
    CliError::Runtime(format!(
        "not finished for {}; run `kompressor setup remove` again to retry",
        stuck.join(", ")
    ))
}

/// Say what the removal is about to do, before it is asked about.
fn announce(undos: &[(String, Record, Undo, Vec<String>)], overlay: Option<&Path>) {
    say!("kompressor setup remove\n");
    for (agent, record, undo, changed) in undos {
        let what = match undo {
            Undo::Write(_) => "restore",
            Undo::Delete => "delete (setup created it)",
            Undo::Nothing => "nothing left to undo",
        };
        say!("  {agent:<9} {}  [{what}]", short(&record.file));
        for key in changed {
            say!("            {key}: changed since setup, left as it is");
        }
        if record.mcp {
            say!(
                "            unregister MCP server `{}`",
                crate::wrap::mcp::SERVER_NAME
            );
        }
    }
    if let Some(overlay) = overlay {
        say!(
            "  profile   {}  [delete, then restart the service]",
            short(overlay)
        );
    }
}

/// Undo one agent's setup, or say why it could not be finished.
///
/// Every failure here is that agent's alone: the caller keeps its manifest
/// entry, so the removal can be run again, and goes on to the next agent. A
/// file that could not be written or deleted used to end the whole command
/// from here, which left the agents after it pointed at the proxy.
fn undo_agent(agent: &str, record: &Record) -> Result<(), String> {
    // Worked out again: the agent may have saved to the file while the
    // question was on screen.
    let (undo, _) = agents::undo(record).map_err(|why| format!("not undone: {why}"))?;
    match undo {
        Undo::Write(text) => crate::wrap::paths::replace(&record.file, &text)
            .map_err(|e| format!("could not write {}: {e}", record.file.display()))?,
        Undo::Delete => {
            remove_agent_file(&record.file).map_err(|why| format!("not undone: {why}"))?;
        }
        Undo::Nothing => {}
    }
    if record.mcp {
        agents::unregister_claude_mcp()
            .map_err(|why| format!("the MCP server is still registered: {why}"))?;
    }
    if agent == "opencode"
        && let Err(why) = crate::wrap::opencode::reload()
    {
        say!("  opencode: {why}");
    }
    Ok(())
}

/// `kompressor setup remove`.
pub(crate) fn remove(args: RemoveArgs) -> CliResult {
    let mut manifest = Manifest::load()?;
    let chosen: Vec<String> = match &args.agents {
        Some(named) => {
            selected(Some(named))?;
            named.clone()
        }
        None => manifest.agents.keys().cloned().collect(),
    };
    let remove_profile = args.agents.is_none() && !args.keep_profile;

    // Agents whose undo could not be finished. Their manifest entries stay, so
    // the removal can be run again, and the command fails at the end.
    let mut stuck: Vec<String> = Vec::new();
    let mut undos: Vec<(String, Record, Undo, Vec<String>)> = Vec::new();
    for agent in &chosen {
        let Some(record) = manifest.agents.get(agent) else {
            say!("  {agent:<9} nothing recorded");
            continue;
        };
        // One agent's file that cannot be undone is that agent's problem.
        // Returned from here it was everyone's: a comment added to one JSON
        // file left every other agent pointed at the proxy and the profile in
        // place, with no way to remove the profile short of repairing the
        // file or editing the manifest by hand.
        match agents::undo(record) {
            Ok((undo, changed)) => undos.push((agent.clone(), record.clone(), undo, changed)),
            Err(why) => {
                say!("  {agent:<9} not undone: {why}");
                stuck.push(agent.clone());
            }
        }
    }
    let overlay = manifest
        .kompressor
        .as_ref()
        .filter(|_| remove_profile)
        .map(|k| k.overlay.clone());
    if undos.is_empty() && overlay.is_none() && !stuck.is_empty() {
        return Err(not_finished(&stuck));
    }
    if undos.is_empty() && overlay.is_none() {
        say!(
            "nothing to remove: no setup is recorded in {}",
            Manifest::path().display()
        );
        return Ok(());
    }

    announce(&undos, overlay.as_deref());
    say!("");
    if args.dry_run {
        for (_, record, undo, _) in &undos {
            if let Undo::Write(next) = undo {
                let current = std::fs::read_to_string(&record.file).unwrap_or_default();
                say!("--- {}", record.file.display());
                say!("{}", diff(&current, next));
            }
        }
        say!("dry run: nothing was changed");
        // What could not be worked out is as true of the real run, and a dry
        // run that exits clean says the real one would.
        if !stuck.is_empty() {
            return Err(not_finished(&stuck));
        }
        return Ok(());
    }
    if !confirm(args.yes, "Undo this?")? {
        say!("nothing was changed");
        return Ok(());
    }

    // Agents first: none is left pointing at a proxy whose settings are going.
    for (agent, record, _, _) in undos {
        if let Err(why) = undo_agent(&agent, &record) {
            say!("  {agent:<9} {why}");
            stuck.push(agent);
            continue;
        }
        manifest.agents.remove(&agent);
        manifest.save()?;
        say!("  {agent:<9} undone");
    }

    if let (Some(overlay), Some(record)) = (overlay, manifest.kompressor.clone()) {
        delete_overlay(&overlay)?;
        let service = runs(Service::detect(), Some(&record.config));
        if service.kind != Kind::None {
            let effective =
                Config::load(Some(&record.config)).map_err(|e| CliError::Usage(e.to_string()))?;
            restart(
                &service,
                &overlay_dir(&record.config),
                &effective.server.listen,
            )?;
        }
        if let Some(unit) = &record.installed_unit {
            say!(
                "\nthe user service setup installed is still running ({}). To remove it too:\n  \
                 systemctl --user disable --now kompressor && rm {}",
                unit.display(),
                unit.display()
            );
        }
        manifest.kompressor = None;
        manifest.save()?;
    }
    if !stuck.is_empty() {
        return Err(not_finished(&stuck));
    }
    say!("\ndone. Restart open agent sessions; Claude Desktop needs a full quit.");
    Ok(())
}
