//! `kompressor setup`.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kompressor_core::Config;
use kompressor_core::config::overlay_dir;

use super::agents::{ClaudeMode, Endpoints, Plan, Post, Record};
use super::manifest::{KompressorRecord, Manifest};
use super::overlay::{
    Base, base_table, endpoints, health_address, ignores_overlays, layered_table, resolve_base,
    state_dir, write_overlay,
};
use super::profile::Decisions;
use super::service::{Kind, Service};
use super::status::active;
use super::{SetupArgs, agents, profile, service, short, state_word};
use crate::error::{CliError, CliResult};

/// The agents a run covers: those named, or every installed one.
pub(super) fn selected(named: Option<&[String]>) -> Result<Vec<&'static str>, CliError> {
    match named {
        Some(names) => names
            .iter()
            .map(|name| {
                agents::AGENTS
                    .iter()
                    .copied()
                    .find(|agent| agent == name)
                    .ok_or_else(|| {
                        CliError::Usage(format!(
                            "unknown agent {name:?}; setup knows {}",
                            agents::AGENTS.join(", ")
                        ))
                    })
            })
            .collect(),
        None => Ok(agents::AGENTS
            .iter()
            .copied()
            .filter(|agent| agents::installed(agent))
            .collect()),
    }
}

/// Ask before changing anything, unless told not to.
pub(super) fn confirm(yes: bool, question: &str) -> Result<bool, CliError> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        return Err(CliError::Usage(
            "standard input is not a terminal, so there is no one to confirm the plan; pass \
             --yes to apply it, or --dry-run to only print it"
                .into(),
        ));
    }
    eprint!("{question} [y/N] ");
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| CliError::runtime("could not read the answer", e))?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

/// A line diff, changed lines only, with one line of context.
pub(super) fn diff(before: &str, after: &str) -> String {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    if a.len() * b.len() > 4_000_000 {
        return "  (too large to diff)\n".into();
    }
    // Longest common subsequence, then walk it.
    let mut lcs = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut ops: Vec<(char, &str)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            ops.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if j < b.len() && (i == a.len() || lcs[i][j + 1] >= lcs[i + 1][j]) {
            ops.push(('+', b[j]));
            j += 1;
        } else {
            ops.push(('-', a[i]));
            i += 1;
        }
    }
    let near = |k: usize| {
        ops[k.saturating_sub(1)..(k + 2).min(ops.len())]
            .iter()
            .any(|(op, _)| *op != ' ')
    };
    let mut out = String::new();
    let mut skipped = false;
    for (k, (op, line)) in ops.iter().enumerate() {
        if *op == ' ' && !near(k) {
            skipped = true;
            continue;
        }
        if skipped {
            out.push_str("    …\n");
            skipped = false;
        }
        out.push_str(&format!("    {op} {line}\n"));
    }
    out
}

/// Restart the service so it reads the overlay, and wait for it.
pub(super) fn restart(service: &Service, overlay_dir: &Path, listen: &str) -> Result<(), CliError> {
    let Some(command) = service.restart_command() else {
        say!(
            "  restart your kompressor yourself so it reads {}",
            overlay_dir.display()
        );
        return Ok(());
    };
    let privileged = service.kind == Kind::System && !service::writable(Path::new("/etc"));
    let parts: Vec<&str> = command.iter().map(String::as_str).collect();
    service::run_visible(&service::elevated(privileged, &parts))?;
    if service::wait_healthy(&health_address(listen), Duration::from_secs(20)) {
        Ok(())
    } else {
        let journal = if service.kind == Kind::User {
            "journalctl --user -u kompressor -n 30"
        } else {
            "journalctl -u kompressor -n 30"
        };
        Err(CliError::Runtime(format!(
            "the service did not answer /healthz on {listen} within 20s after the restart. \
             No agent was changed. Look at `{journal}`; `kompressor check-config --config …` \
             shows whether the configuration loads; `kompressor setup remove` takes the \
             overlay out again."
        )))
    }
}

/// The statistics dashboard the configured service serves, if it serves one:
/// statistics on and `server.stats_listen` naming an address. The profile
/// names one wherever the base does not, so this is `None` only when the
/// configuration turned statistics off, or an overlay that sorts after the
/// profile's empties `server.stats_listen`.
fn dashboard_url(config: &Config) -> Option<String> {
    let listen = config.server.stats_listen.trim();
    (config.stats.enabled && !listen.is_empty()).then(|| format!("http://{listen}/"))
}

/// What setting up `agent` would write, or `None` for a name setup does not know.
fn plan_agent(
    agent: &str,
    args: &SetupArgs,
    endpoints: &Endpoints,
    previous: Option<&Record>,
) -> Option<Result<Plan, CliError>> {
    match agent {
        "claude" => Some(agents::plan_claude(
            args.claude_mode,
            args.with_mcp,
            args.force,
            endpoints,
            previous,
        )),
        "codex" => Some(agents::plan_codex(endpoints, previous)),
        "opencode" => Some(agents::plan_opencode(endpoints, previous)),
        _ => None,
    }
}

/// What a run would do to the service's configuration.
struct Proposal {
    base: Base,
    overlay_path: PathBuf,
    overlay_text: String,
    decisions: Decisions,
    /// The configuration as the service will read it with the overlay in place.
    effective: Config,
    endpoints: Endpoints,
    overlay_before: Option<String>,
    overlay_changes: bool,
    /// Why the service would not read the overlay at all.
    blocked: Option<String>,
}

/// What a run would do to the agents.
struct Wiring {
    chosen: Vec<&'static str>,
    plans: Vec<Plan>,
    /// Agents that could not be wired, and why.
    skipped: Vec<(&'static str, String)>,
}

/// Refuse to set up a second configuration on top of the first.
fn refuse_another(manifest: &Manifest, base: &Base, overlay_path: &Path) -> CliResult {
    // The manifest records one overlay. Setting up a different configuration
    // on top of it would overwrite that record and strand the old overlay
    // where no `remove` would ever find it again.
    if let Some(previous) = &manifest.kompressor
        && previous.overlay != *overlay_path
        && previous.overlay.exists()
        // A manifest from before paths were made absolute may name the same
        // file relatively.
        && !matches!(
            (std::fs::canonicalize(&previous.overlay), std::fs::canonicalize(overlay_path)),
            (Ok(a), Ok(b)) if a == b
        )
    {
        return Err(CliError::Usage(format!(
            "setup is already applied to {} (profile {}). Run `kompressor setup remove` first, \
             then set up {}.",
            previous.config.display(),
            previous.overlay.display(),
            base.path.display()
        )));
    }
    Ok(())
}

/// Render the profile over the service's configuration and check the result.
fn propose(args: &SetupArgs, manifest: &Manifest) -> Result<Proposal, CliError> {
    let base = resolve_base(args.config.as_deref(), manifest)?;
    let overlay_path = overlay_dir(&base.path).join(profile::OVERLAY_NAME);
    refuse_another(manifest, &base, &overlay_path)?;
    let table = base_table(&base, &overlay_path)?;
    let (overlay_text, decisions) =
        profile::render(&table, &state_dir(&base, &table), !args.no_dashboard);

    let merged = layered_table(&base, &overlay_path, Some(&overlay_text))?;
    let effective = Config::from_table(merged).map_err(|e| {
        CliError::Usage(format!(
            "the configuration with the profile does not load: {e}"
        ))
    })?;
    effective
        .validate()
        .map_err(|e| CliError::Usage(e.to_string()))?;
    let endpoints = endpoints(&effective)?;
    let overlay_before = std::fs::read_to_string(&overlay_path).ok();
    let overlay_changes = overlay_before.as_deref() != Some(overlay_text.as_str());
    let blocked = ignores_overlays(&base.service);
    Ok(Proposal {
        base,
        overlay_path,
        overlay_text,
        decisions,
        effective,
        endpoints,
        overlay_before,
        overlay_changes,
        blocked,
    })
}

/// Plan the wiring of every agent this run covers.
fn plan_agents(
    args: &SetupArgs,
    endpoints: &Endpoints,
    manifest: &Manifest,
) -> Result<Wiring, CliError> {
    // Plan every agent; one that cannot be wired is reported, not fatal.
    let chosen = selected(args.agents.as_deref())?;
    let mut plans: Vec<Plan> = Vec::new();
    let mut skipped: Vec<(&'static str, String)> = Vec::new();
    for agent in &chosen {
        let previous = manifest.agents.get(*agent);
        let Some(planned) = plan_agent(agent, args, endpoints, previous) else {
            continue;
        };
        match planned {
            // The record holds the originals of one file. An agent whose
            // config moved since (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
            // `XDG_CONFIG_HOME` changed) would get the old file's originals
            // attached to the new one, and the old file's wiring forgotten.
            Ok(plan) if previous.is_some_and(|record| record.file != plan.file) => {
                let old = previous.map(|record| record.file.display().to_string());
                skipped.push((
                    agent,
                    format!(
                        "it was set up in {} and its configuration is now {}; run \
                         `kompressor setup remove --agents {agent}` with the old environment \
                         first",
                        old.unwrap_or_default(),
                        plan.file.display()
                    ),
                ));
            }
            Ok(plan) => plans.push(plan),
            Err(CliError::Usage(why) | CliError::Runtime(why)) => skipped.push((agent, why)),
            Err(other) => return Err(other),
        }
    }
    Ok(Wiring {
        chosen,
        plans,
        skipped,
    })
}

/// Print the plan.
fn print_plan(args: &SetupArgs, proposal: &Proposal, wiring: &Wiring) {
    let Proposal {
        base,
        overlay_path,
        overlay_text,
        decisions,
        effective,
        endpoints,
        overlay_before,
        blocked,
        ..
    } = proposal;
    say!("kompressor setup\n");
    let service_line = match (&base.install, base.service.kind) {
        (Some(install), _) => format!(
            "install a systemd user service ({}), config {}",
            short(&install.unit),
            short(&install.config)
        ),
        (None, Kind::System) => {
            format!("system unit {} ({})", service::UNIT, active(&base.service))
        }
        (None, Kind::User) => format!("user unit {} ({})", service::UNIT, active(&base.service)),
        (None, Kind::None) => "no unit found; restart it yourself after setup".into(),
    };
    say!("  service   {service_line}");
    say!("            config {}", short(&base.path));
    say!(
        "  profile   {}  [{}]{}",
        short(overlay_path),
        state_word(overlay_before.as_deref(), overlay_text),
        if service::writable(overlay_path.parent().unwrap_or(Path::new("/"))) {
            ""
        } else {
            "  (via sudo)"
        }
    );
    say!(
        "            proxy on :{}, Claude profile, keep-warm, websocket relay",
        endpoints.port
    );
    match dashboard_url(effective) {
        Some(url) => say!("            dashboard {url}"),
        None if !effective.stats.enabled => {
            say!("            dashboard off: stats.enabled = false in your config")
        }
        None if args.no_dashboard => say!("            dashboard off (--no-dashboard)"),
        None => say!("            dashboard off: server.stats_listen is empty in your config"),
    }
    for kept in &decisions.kept {
        say!("            kept from your config: {kept}");
    }
    if !decisions.mounts_added.is_empty() {
        say!(
            "            mounts added: {}",
            decisions.mounts_added.join(", ")
        );
    }
    for plan in &wiring.plans {
        say!(
            "  {:<9} {}  [{}]",
            plan.agent,
            short(&plan.file),
            state_word(plan.before.as_deref(), &plan.after)
        );
        for note in &plan.notes {
            say!("            {note}");
        }
    }
    for (agent, why) in &wiring.skipped {
        say!("  {agent:<9} SKIPPED: {why}");
    }
    if wiring.chosen.is_empty() {
        say!("  agents    none found on PATH; name them with --agents claude,codex,opencode");
    }
    if let Some(why) = blocked {
        say!("\n  BLOCKED: {why}");
    }
    say!("");
}

/// `--dry-run`: the diff of every file the plan would change.
fn print_diffs(proposal: &Proposal, plans: &[Plan]) {
    let Proposal {
        overlay_path,
        overlay_text,
        overlay_before,
        overlay_changes,
        ..
    } = proposal;
    if *overlay_changes {
        say!("--- {}", overlay_path.display());
        say!(
            "{}",
            diff(overlay_before.as_deref().unwrap_or(""), overlay_text)
        );
    }
    for plan in plans.iter().filter(|plan| plan.changes()) {
        say!("--- {}", plan.file.display());
        say!(
            "{}",
            diff(plan.before.as_deref().unwrap_or(""), &plan.after)
        );
    }
}

/// Whether the plan changes no file and leaves the service as it is.
fn nothing_to_do(proposal: &Proposal, plans: &[Plan]) -> bool {
    let Proposal {
        base,
        overlay_changes,
        ..
    } = proposal;
    !overlay_changes
        && base.install.is_none()
        && (base.service.kind == Kind::None || base.service.active)
        && plans
            .iter()
            .all(|plan| !plan.changes() && plan.post == Post::None)
}

/// Say that everything is in place, unless an agent was skipped.
fn report_unchanged(effective: &Config, skipped: &[(&'static str, String)]) -> CliResult {
    if !skipped.is_empty() {
        // Nothing else changes, but an agent that was asked for and could
        // not be wired is still a failure a script has to see.
        return Err(CliError::Runtime(format!(
            "{} agent(s) were skipped; see above",
            skipped.len()
        )));
    }
    say!("everything is already set up; `kompressor setup status` checks it end to end");
    if let Some(url) = dashboard_url(effective) {
        say!("dashboard: {url}");
    }
    Ok(())
}

/// Install the service if there is none, write the overlay, and record both.
fn write_profile(proposal: &Proposal, manifest: &mut Manifest) -> CliResult {
    let Proposal {
        base,
        overlay_path,
        overlay_text,
        overlay_changes,
        ..
    } = proposal;
    if let Some(install) = &base.install {
        say!("installing the user service");
        install.write()?;
    }
    if *overlay_changes {
        say!("writing {}", overlay_path.display());
        write_overlay(overlay_path, overlay_text)?;
    }
    manifest.kompressor = Some(KompressorRecord {
        config: base.path.clone(),
        overlay: overlay_path.clone(),
        service: base.service.kind,
        installed_unit: base
            .install
            .as_ref()
            .map(|install| install.unit.clone())
            .or_else(|| {
                manifest
                    .kompressor
                    .as_ref()
                    .and_then(|k| k.installed_unit.clone())
            }),
    });
    manifest.save()
}

/// Restart the service if its settings changed, and see that it answers.
fn restart_service(args: &SetupArgs, proposal: &Proposal) -> CliResult {
    let Proposal {
        base,
        effective,
        overlay_changes,
        ..
    } = proposal;
    let listen = effective.server.listen.clone();
    // A unit that is down is started even when no file changed: a retry after
    // a failed start has to recover it. Without a unit there is nothing to
    // start, and saying "restart it yourself" on every run would be noise.
    let unit_down = base.service.kind != Kind::None && !base.service.active;
    if (*overlay_changes || base.install.is_some() || unit_down) && !args.no_restart {
        say!("restarting the service");
        restart(&base.service, &overlay_dir(&base.path), &listen)?;
    }
    if !service::healthy(&health_address(&listen)) {
        if !args.force {
            return Err(CliError::Runtime(format!(
                "nothing answers /healthz on {listen}, so no agent was pointed at it — an \
                 agent wired to a dead proxy fails every turn. Start the service and run setup \
                 again (or pass --force to wire the agents anyway)."
            )));
        }
        say!("warning: nothing answers on {listen}; wiring the agents anyway (--force)");
    }
    Ok(())
}

/// Leave Claude Code out when the intercept it would be pointed at is not
/// there to answer it.
fn check_intercept(args: &SetupArgs, endpoints: &Endpoints, wiring: &mut Wiring) {
    let Wiring { plans, skipped, .. } = wiring;
    // `/healthz` answering says nothing about the intercept: with
    // `--no-restart`, or a service setup cannot restart, the running process is
    // still on its old settings and the listener the profile just added does
    // not exist. `HTTPS_PROXY` at a closed port, or a CA Node cannot read,
    // breaks every request Claude Code makes, so that wiring waits.
    if let Some((listen, ca)) = &endpoints.intercept
        && plans
            .iter()
            .any(|plan| plan.record.mode == Some(ClaudeMode::Intercept))
    {
        let problem = if !service::listening(&health_address(listen)) {
            Some(format!(
                "nothing listens on the intercept address {listen} yet (restart the service so \
                 it reads the profile)"
            ))
        } else if std::fs::File::open(ca).is_err() {
            Some(format!(
                "{} is not readable by this user, and Claude Code needs it for the intercept",
                ca.display()
            ))
        } else {
            None
        };
        if let Some(problem) = problem {
            if args.force {
                say!("warning: {problem}; wiring Claude Code anyway (--force)");
            } else {
                say!(
                    "  claude    SKIPPED: {problem}; run setup again once it is, or use --claude-mode base-url"
                );
                plans.retain(|plan| plan.agent != "claude");
                skipped.push(("claude", problem));
            }
        }
    }
}

/// Wire every planned agent, recording each edit before it is made.
fn wire_agents(
    args: &SetupArgs,
    proposal: &Proposal,
    manifest: &mut Manifest,
    wiring: Wiring,
) -> Result<Vec<(&'static str, String)>, CliError> {
    let Proposal {
        base, endpoints, ..
    } = proposal;
    let Wiring {
        plans, mut skipped, ..
    } = wiring;
    for mut plan in plans {
        // An agent saves to its own configuration, an "always allow" for one,
        // and the prompt, `sudo` and the restart above can take minutes. The
        // plan holds the whole file, so it is made again from what is there.
        if !agents::is_current(&plan)? {
            let previous = manifest.agents.get(plan.agent);
            match plan_agent(plan.agent, args, endpoints, previous) {
                Some(Ok(fresh)) => plan = fresh,
                Some(Err(CliError::Usage(why) | CliError::Runtime(why))) => {
                    say!("  {:<9} SKIPPED: {why}", plan.agent);
                    skipped.push((plan.agent, why));
                    continue;
                }
                Some(Err(other)) => return Err(other),
                None => {}
            }
        }
        let had_mcp = manifest
            .agents
            .get(plan.agent)
            .is_some_and(|record| record.mcp);
        // The undo record goes to disk before the file it describes: a crash
        // between the two then leaves a record of an edit that did not
        // happen, which `remove` treats as already undone, rather than an
        // edit with no record, which nothing could undo.
        let mut record = plan.record.clone();
        record.mcp = had_mcp;
        manifest
            .agents
            .insert(plan.agent.to_string(), record.clone());
        manifest.save()?;
        if plan.changes() {
            agents::write(&plan)?;
        }
        run_post(&plan, base, &mut record, &mut skipped);
        manifest.agents.insert(plan.agent.to_string(), record);
        manifest.save()?;
        say!("  {:<9} done", plan.agent);
    }
    Ok(skipped)
}

/// What has to happen once an agent's file is written.
fn run_post(
    plan: &Plan,
    base: &Base,
    record: &mut Record,
    skipped: &mut Vec<(&'static str, String)>,
) {
    match plan.post {
        Post::None => {}
        Post::OpenCodeReload => match crate::wrap::opencode::reload() {
            Ok(_) => {}
            Err(why) => say!("  opencode: {why}; the next opencode to start reads the file"),
        },
        Post::ClaudeMcp => match agents::register_claude_mcp(&base.path) {
            Ok(()) => record.mcp = true,
            // Registration removes any earlier one first, so after a
            // failure there is none: recording `mcp` would make `remove`
            // report an unregistration of something that is not there.
            Err(why) => {
                record.mcp = false;
                say!("  claude: MCP registration failed: {why}");
            }
        },
        Post::RemoveClaudeMcp => match agents::unregister_claude_mcp() {
            Ok(()) => record.mcp = false,
            // Still recorded, so the next run or `remove` tries again.
            Err(why) => {
                say!("  claude: the MCP server is still registered: {why}");
                skipped.push(("claude", why));
            }
        },
    }
}

/// Say what to do next, and fail when an agent was skipped.
fn report(effective: &Config, skipped: &[(&'static str, String)]) -> CliResult {
    say!(
        "\ndone. Restart open agent sessions to pick it up; Claude Desktop needs a full quit.\n\
         Check it end to end:  kompressor setup status\n\
         Undo all of it:       kompressor setup remove"
    );
    if let Some(url) = dashboard_url(effective) {
        say!("Dashboard:            {url}");
    }
    if !skipped.is_empty() {
        return Err(CliError::Runtime(format!(
            "{} agent(s) were skipped; see above",
            skipped.len()
        )));
    }
    Ok(())
}

/// `kompressor setup`.
pub(crate) fn run(args: SetupArgs) -> CliResult {
    let mut manifest = Manifest::load()?;
    let proposal = propose(&args, &manifest)?;
    let mut wiring = plan_agents(&args, &proposal.endpoints, &manifest)?;

    // The plan.
    print_plan(&args, &proposal, &wiring);
    if args.dry_run {
        print_diffs(&proposal, &wiring.plans);
        say!("dry run: nothing was changed");
        return Ok(());
    }
    if let Some(why) = &proposal.blocked {
        return Err(CliError::Usage(format!("{why}. Nothing was changed.")));
    }

    if nothing_to_do(&proposal, &wiring.plans) {
        return report_unchanged(&proposal.effective, &wiring.skipped);
    }
    if !confirm(args.yes, "Apply this plan?")? {
        say!("nothing was changed");
        return Ok(());
    }

    // 1. The service and its overlay.
    write_profile(&proposal, &mut manifest)?;
    restart_service(&args, &proposal)?;
    check_intercept(&args, &proposal.endpoints, &mut wiring);

    // 2. The agents.
    let skipped = wire_agents(&args, &proposal, &mut manifest, wiring)?;
    report(&proposal.effective, &skipped)
}
