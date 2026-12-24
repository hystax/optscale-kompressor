//! `kompressor setup` — point Kompressor and the agents on this machine at each
//! other, durably, in one command.
//!
//! `wrap` is per session and writes nothing that outlives it. `setup` is the
//! opposite trade, made on purpose: it leaves compression on for every session
//! of every agent — the CLI, the desktop apps, editors — with no terminal held
//! open. What makes that acceptable is that it is exactly reversible:
//!
//! ```text
//! setup ─ detect service ─▶ base config ─▶ render 50-setup.toml ─▶ plan agents
//!                                                                     │
//!          ┌───────── print plan (diffs with --dry-run), confirm ◀───┘
//!          ▼
//!   write overlay (sudo if /etc) ─▶ restart service ─▶ /healthz ok?
//!          │                                              │ no: stop, wire nothing
//!          ▼ yes
//!   write each agent's file ─▶ opencode reload / claude mcp add ─▶ manifest
//! ```
//!
//! * Kompressor's own settings go into one overlay file it owns
//!   (`<config>.d/50-setup.toml`, see [`kompressor_core::config::overlay_files`]),
//!   never into the configuration a user or a package manager owns.
//! * Each agent edit records what it replaced in a manifest
//!   (`~/.config/kompressor/setup.json`); `setup remove` puts it back.
//! * Agents are wired only once the service answers `/healthz` with the new
//!   settings, so a failed restart never leaves an agent pointed at nothing.

/// `eprintln!` that cannot panic on a closed console; the same as `wrap`'s.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod apply;
mod manifest;
mod overlay;
mod remove;
mod status;

pub(crate) mod agents;

pub(crate) mod profile;

pub(crate) mod service;
use std::path::{Path, PathBuf};

use agents::ClaudeMode;
pub(crate) use apply::run;
pub(crate) use remove::{RemoveArgs, remove};
pub(crate) use status::status;

/// Arguments of `kompressor setup`.
pub(crate) struct SetupArgs {
    /// Agents to wire; `None` is every installed one.
    pub agents: Option<Vec<String>>,
    pub config: Option<PathBuf>,
    pub claude_mode: ClaudeMode,
    pub with_mcp: bool,
    /// Leave the statistics dashboard off (`server.stats_listen = ""`).
    pub no_dashboard: bool,
    pub dry_run: bool,
    pub yes: bool,
    pub no_restart: bool,
    pub force: bool,
}

/// `~` for the home directory, so the plan fits on a line.
fn short(path: &Path) -> String {
    let home = service::home();
    match path.strip_prefix(&home) {
        Ok(rest) if home != Path::new(".") => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

fn state_word(before: Option<&str>, after: &str) -> &'static str {
    match before {
        None => "create",
        Some(before) if before == after => "unchanged",
        Some(_) => "update",
    }
}

#[cfg(test)]
mod tests;
