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

    let mut undos: Vec<(String, Record, Undo, Vec<String>)> = Vec::new();
    for agent in &chosen {
        let Some(record) = manifest.agents.get(agent) else {
            say!("  {agent:<9} nothing recorded");
            continue;
        };
        let (undo, changed) = agents::undo(record)?;
        undos.push((agent.clone(), record.clone(), undo, changed));
    }
    let overlay = manifest
        .kompressor
        .as_ref()
        .filter(|_| remove_profile)
        .map(|k| k.overlay.clone());
    if undos.is_empty() && overlay.is_none() {
        say!(
            "nothing to remove: no setup is recorded in {}",
            Manifest::path().display()
        );
        return Ok(());
    }

    say!("kompressor setup remove\n");
    for (agent, record, undo, changed) in &undos {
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
    if let Some(overlay) = &overlay {
        say!(
            "  profile   {}  [delete, then restart the service]",
            short(overlay)
        );
    }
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
        return Ok(());
    }
    if !confirm(args.yes, "Undo this?")? {
        say!("nothing was changed");
        return Ok(());
    }

    // Agents first: none is left pointing at a proxy whose settings are going.
    let mut stuck: Vec<String> = Vec::new();
    for (agent, record, _, _) in undos {
        // Worked out again: the agent may have saved to the file while the
        // question was on screen.
        let (undo, _) = agents::undo(&record)?;
        match undo {
            Undo::Write(text) => crate::wrap::paths::replace(&record.file, &text).map_err(|e| {
                CliError::runtime(&format!("could not write {}", record.file.display()), e)
            })?,
            Undo::Delete => {
                remove_agent_file(&record.file)?;
            }
            Undo::Nothing => {}
        }
        if record.mcp
            && let Err(why) = agents::unregister_claude_mcp()
        {
            // Keep the manifest entry so removal can be retried, and go on:
            // the other agents must not stay on the proxy because of it.
            say!("  {agent:<9} the MCP server is still registered: {why}");
            stuck.push(agent);
            continue;
        }
        if agent == "opencode"
            && let Err(why) = crate::wrap::opencode::reload()
        {
            say!("  opencode: {why}");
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
        return Err(CliError::Runtime(format!(
            "not finished for {}; run `kompressor setup remove` again to retry",
            stuck.join(", ")
        )));
    }
    say!("\ndone. Restart open agent sessions; Claude Desktop needs a full quit.");
    Ok(())
}
