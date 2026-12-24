//! `kompressor setup status`.

use std::path::Path;
use std::time::Duration;

use kompressor_core::Config;
use kompressor_core::config::overlay_dir;

use super::manifest::Manifest;
use super::overlay::{
    base_table, endpoints, health_address, ignores_overlays, resolve_base, state_dir,
};
use super::service::{Kind, Service};
use super::{agents, profile, service};
use crate::error::{CliError, CliResult};

pub(super) fn active(service: &Service) -> &'static str {
    if service.active {
        "active"
    } else {
        "not running"
    }
}

/// `kompressor setup status`.
pub(crate) fn status(config: Option<&Path>) -> CliResult {
    let manifest = Manifest::load()?;
    let base = resolve_base(config, &manifest)?;
    if base.install.is_some() {
        say!("no kompressor service is installed; `kompressor setup` installs one");
        return Ok(());
    }
    let effective = Config::load(Some(&base.path)).map_err(|e| CliError::Usage(e.to_string()))?;
    let endpoints = endpoints(&effective)?;
    let listen = effective.server.listen.clone();
    let ours = overlay_dir(&base.path).join(profile::OVERLAY_NAME);

    println!(
        "service   {}",
        match base.service.kind {
            Kind::System => format!("system unit, {}", active(&base.service)),
            Kind::User => format!("user unit, {}", active(&base.service)),
            Kind::None => "no unit found".into(),
        }
    );
    println!("config    {}", base.path.display());
    for overlay in &effective.overlays {
        println!("overlay   {}", overlay.display());
    }
    let profile_state = match std::fs::read_to_string(&ours) {
        Err(_) => "not written (run `kompressor setup`)".to_string(),
        Ok(text) => {
            let table = base_table(&base, &ours)?;
            let state = state_dir(&base, &table);
            // Either answer to `--no-dashboard` is a current profile.
            let current = [true, false]
                .into_iter()
                .any(|dashboard| text == profile::render(&table, &state, dashboard).0);
            if current {
                "current".into()
            } else {
                "out of date (run `kompressor setup` again)".into()
            }
        }
    };
    let profile_state = match ignores_overlays(&base.service) {
        Some(_) if ours.exists() => format!(
            "{profile_state}, but IGNORED: the service binary does not read overlays (upgrade it)"
        ),
        _ => profile_state,
    };
    println!("profile   {profile_state}");
    let health = |ok: bool| if ok { "ok" } else { "NOT ANSWERING" };
    println!(
        "proxy     {listen}  /healthz {}",
        health(service::healthy(&health_address(&listen)))
    );
    if let Some((intercept, ca)) = &endpoints.intercept {
        let listening = std::net::ToSocketAddrs::to_socket_addrs(intercept.as_str())
            .ok()
            .and_then(|mut addrs| addrs.next())
            .is_some_and(|addr| {
                std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok()
            });
        println!(
            "intercept {intercept}  {}  CA {}",
            if listening {
                "listening"
            } else {
                "NOT LISTENING"
            },
            if ca.is_file() {
                ca.display().to_string()
            } else {
                format!("{} MISSING", ca.display())
            }
        );
    }

    let traffic = recent_traffic(&effective);
    println!();
    println!(
        "{:<9} {:<10} {:<46} last 24h",
        "agent", "installed", "wired"
    );
    for agent in agents::AGENTS {
        let installed = if agents::installed(agent) {
            "yes"
        } else {
            "no"
        };
        let wired = agents::wired(agent, &endpoints).unwrap_or_else(|| "no".into());
        let seen = match &traffic {
            Ok(rows) => {
                let (requests, saved, tokens) = rows
                    .iter()
                    .filter(|row| agents::mounts(agent).contains(&row.provider.as_str()))
                    .fold((0, 0, 0), |(r, s, t), row| {
                        (r + row.requests, s + row.saved, t + row.tokens_in)
                    });
                if requests == 0 {
                    "no requests".to_string()
                } else {
                    format!(
                        "{requests} requests, {:.1}% removed",
                        100.0 * saved as f64 / tokens.max(1) as f64
                    )
                }
            }
            Err(_) => "-".into(),
        };
        let wired = if wired.chars().count() > 46 {
            format!("{}…", wired.chars().take(45).collect::<String>())
        } else {
            wired
        };
        println!("{agent:<9} {installed:<10} {wired:<46} {seen}");
    }
    if let Err(why) = traffic {
        println!("\n(traffic unavailable: {why})");
    }
    if let Some(record) = manifest.agents.get("claude")
        && record.mcp
    {
        println!(
            "\nclaude: retrieval MCP server registered as `{}`",
            crate::wrap::mcp::SERVER_NAME
        );
    }
    Ok(())
}

/// Requests per upstream mount over the last day, from the service's own
/// statistics database.
fn recent_traffic(
    config: &Config,
) -> Result<Vec<kompressor_stats::reader::ProviderCoverage>, String> {
    let reader = kompressor_stats::StatsReader::open(&config.stats.path)
        .map_err(|e| format!("{}: {e}", config.stats.path.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    reader
        .by_provider("", now - 24 * 3600 * 1000, now)
        .map_err(|e| e.to_string())
}
