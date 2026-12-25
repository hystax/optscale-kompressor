//! Putting the proxy into an agent's own configuration, and taking it out.

use super::{agents, configfile, opencode, settings};
use crate::error::CliError;

/// A config file this session changed and has to put back.
pub(super) enum Injected {
    Codex(configfile::Target),
    OpenCode(opencode::Target),
}

/// Point an agent's config file at the proxy, reporting what was done.
///
/// Returns the file edited, if one was, and the flags to start the agent with
/// instead, if that is how this agent is pointed. No file for a launched
/// opencode, which carries its overlay in the environment instead.
pub(super) fn claim_config(
    kind: agents::ConfigFile,
    port: u16,
    attach: bool,
) -> Result<(Option<Injected>, Vec<String>), CliError> {
    let target = match kind {
        agents::ConfigFile::Codex => {
            if let Some(flags) = configfile::Target::codex_flags(port) {
                let stale = configfile::Target::codex(port);
                match configfile::clear_stale(&stale) {
                    Ok(settings::Released::Restored) => say!(
                        "kompressor: removed the block a stopped session left in {}",
                        stale.path.display()
                    ),
                    Ok(_) => {}
                    Err(e) => say!(
                        "kompressor: could not check {} for a block left behind: {e}",
                        stale.path.display()
                    ),
                }
                say!(
                    "kompressor: codex (ChatGPT login) points at 127.0.0.1:{port} through \
                     `-c openai_base_url`; its config file is not edited"
                );
                return Ok((None, flags));
            }
            configfile::Target::codex(port)
        }
        agents::ConfigFile::OpenCode if !attach => return Ok((None, Vec::new())),
        agents::ConfigFile::OpenCode => return Ok((Some(claim_opencode(port)?), Vec::new())),
    };
    match configfile::claim(&target)? {
        configfile::Claimed::Injected => {
            say!(
                "kompressor: {} now points at 127.0.0.1:{port}",
                target.path.display()
            );
        }
        configfile::Claimed::AlreadyCurrent => {
            say!(
                "kompressor: {} already points at 127.0.0.1:{port}",
                target.path.display()
            );
        }
    }
    Ok((Some(Injected::Codex(target)), Vec::new()))
}

/// Point the global opencode config at the proxy and make the service see it.
///
/// Without the reload the running service keeps the URLs it started with, and
/// the session routes nothing while the file says it does. Its failure is a
/// warning, not an error: with no service running there is nothing to reload,
/// and the next one to start reads the file.
fn claim_opencode(port: u16) -> Result<Injected, CliError> {
    let target = opencode::Target::global();
    let routing = opencode::claim(&target, port)?;
    if routing.routed.is_empty() {
        let _ = opencode::release(&target, false);
        return Err(CliError::Usage(format!(
            "every opencode provider kompressor knows already has a baseURL of your own in \
             {}, so nothing would reach the proxy",
            target.path.display()
        )));
    }
    say!(
        "kompressor: {} now points at 127.0.0.1:{port}",
        target.path.display()
    );
    routing.report(port);
    match opencode::reload() {
        Ok(opencode::Reloaded::Running) => {
            say!("kompressor: opencode's background service reloaded its config")
        }
        Ok(opencode::Reloaded::NotRunning) => say!(
            "kompressor: no opencode background service is running; the next one to start \
             (Desktop, or a TUI) reads the file as it is now"
        ),
        Err(why) => say!(
            "kompressor: {why}. A service already running keeps its old URLs until \
             `opencode reload` or a restart"
        ),
    }
    Ok(Injected::OpenCode(target))
}

/// Put the config file back, saying so only when something changed.
///
/// A failure here is reported and not returned: the agent has already run, and
/// turning a cleanup problem into the session's exit status would report the
/// user's work as failed. The path is named because the repair is manual.
pub(super) fn release_config(injected: &Injected) {
    let target = match injected {
        Injected::Codex(target) => target,
        Injected::OpenCode(target) => return release_opencode(target),
    };
    match configfile::release(target, false) {
        Ok(settings::Released::Restored) => {
            say!("kompressor: restored {}", target.path.display());
        }
        Ok(settings::Released::StillInUse) => {
            say!(
                "kompressor: {} left in place, another session still holds it",
                target.path.display()
            );
        }
        Ok(settings::Released::NotOurs) => {}
        Err(e) => {
            say!(
                "kompressor: could not restore {}: {e}\n           \
                 Run `kompressor unwrap codex` to remove the block by hand.",
                target.path.display()
            );
        }
    }
}

/// The opencode half of [`release_config`]: restore, then reload so the
/// service stops sending to a proxy that is about to go.
fn release_opencode(target: &opencode::Target) {
    match opencode::release(target, false) {
        Ok(settings::Released::Restored) => {
            say!("kompressor: restored {}", target.path.display());
            if let Err(why) = opencode::reload() {
                say!(
                    "kompressor: {why}. Run `opencode reload`, or the service keeps \
                     sending to 127.0.0.1 until it restarts"
                );
            }
        }
        Ok(settings::Released::StillInUse) => {
            say!(
                "kompressor: {} left in place, another session still holds it",
                target.path.display()
            );
        }
        Ok(settings::Released::NotOurs) => {}
        Err(e) => {
            say!(
                "kompressor: could not restore {}: {e}\n           \
                 Run `kompressor unwrap opencode` to put it back.",
                target.path.display()
            );
        }
    }
}

/// Restore claimed settings when an attachment exits or its future is cancelled.
pub(super) struct AttachedSettings {
    pub(super) target: settings::Target,
    pub(super) keys: Vec<String>,
}

impl AttachedSettings {
    pub(super) fn claim(&mut self, name: &str, value: &str) -> Result<(), CliError> {
        settings::claim(&self.target, name, value)?;
        self.keys.push(name.to_owned());
        Ok(())
    }
}

impl Drop for AttachedSettings {
    fn drop(&mut self) {
        for name in &self.keys {
            match settings::release(&self.target, name, false) {
                Ok(settings::Released::Restored) => say!("kompressor: restored {name}"),
                Ok(settings::Released::StillInUse) => {
                    say!("kompressor: {name} left in place, another session still holds it");
                }
                Ok(settings::Released::NotOurs) => {}
                Err(error) => say!("kompressor: could not restore {name}: {error}"),
            }
        }
    }
}
