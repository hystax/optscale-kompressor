//! `kompressor wrap` — run a coding agent with its API traffic compressed.
//!
//! The proxy already does the work; the friction is everything around it.
//! Someone who wants compression has to start a proxy, know which environment
//! variable their agent reads, know which URL shape that variable wants, mount
//! an upstream for their provider, remember to stop the proxy afterwards, and
//! do it again in every terminal. Each step is small and every one of them is a
//! way to end up talking to the provider directly while believing otherwise.
//!
//! So: `kompressor wrap claude` — and the agent runs exactly as it would have,
//! with its traffic compressed on the way out.
//!
//! ```text
//! wrap claude ── resolve port ──▶ serving? ──yes──▶ adopt (never stopped by us)
//!                                     │no
//!                                     ▼
//!                       write config (user's + upstreams)
//!                                     │
//!                       spawn `serve --proxy`, own process group
//!                                     │
//!                            poll /healthz until ready
//!                                     │
//!        ┌────────────────────────────┴───────────────────────────┐
//!        ▼                                                         ▼
//!   launch: env + run agent in foreground              attach: write settings file,
//!        │                                                     wait for Ctrl-C
//!        ▼                                                         ▼
//!   agent exits ──────────▶ unregister; stop proxy only if we started it
//!                            and no other live session still holds it
//! ```
//!
//! The two modes exist because environment variables only reach a process this
//! command launches. An agent hosted inside an editor is started by the editor,
//! so for those the base URL has to go into the settings file instead — see
//! [`settings`], which is where the genuinely awkward part lives.

/// `eprintln!` that cannot panic.
///
/// A write to a console that has been closed fails, and `eprintln!` turns the
/// failure into a panic. The cleanup after a closed window runs exactly then,
/// and a panic would abandon it halfway, with the agent's config still pointed
/// at a proxy about to go.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod inject;
mod session;
mod signals;

pub(crate) mod agents;

pub(crate) mod configfile;

pub(crate) mod mcp;

pub(crate) mod opencode;

pub(crate) mod paths;

pub(crate) mod proxy;

pub(crate) mod settings;

use std::path::PathBuf;

use agents::{Agent, Endpoint};
use kompressor_core::config::Config;
use paths::Paths;

use crate::error::{CliError, CliResult};

use self::inject::{claim_config, release_config};
use self::session::{attach, launch, manual, report_session, shell_quote, shutdown, wrap_note};
use self::signals::{Interrupts, Termination};

/// Arguments of `kompressor wrap`.
pub(crate) struct WrapArgs {
    pub agent: Option<String>,
    pub args: Vec<String>,
    pub port: Option<u16>,
    pub config: Option<PathBuf>,
    pub mode: Option<String>,
    pub no_proxy: bool,
    pub attach: bool,
    pub print: bool,
    pub env: Vec<String>,
    pub list: bool,
}

/// Arguments of `kompressor unwrap`.
pub(crate) struct UnwrapArgs {
    pub agent: String,
}

/// The port to run on, in the order a user would expect it to be decided.
fn resolve_port(args: &WrapArgs, config: &Config) -> Result<u16, CliError> {
    if let Some(port) = args.port {
        return Ok(port);
    }
    let configured = config
        .server
        .listen
        .rsplit(':')
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(8817);
    Ok(configured)
}

/// The base-URL variables to set: the agent's, plus any `--env` override.
///
/// An override wins over a catalogue entry of the same name, so a tool whose
/// variable has been renamed upstream can be corrected without waiting for the
/// catalogue to catch up.
///
/// `already_set` is passed through to [`fixed_env_to_set`], for the same
/// reason it takes one: reading the real environment here made the result
/// depend on the shell the tests ran in — under Claude Code, which sets
/// `ENABLE_TOOL_SEARCH` itself, the catalogue test failed.
fn resolve_env(
    agent: Option<&Agent>,
    overrides: &[String],
    port: u16,
    already_set: impl Fn(&str) -> bool,
) -> Result<Vec<(String, String)>, CliError> {
    let mut resolved: Vec<(String, Endpoint)> = agent
        .map(|a| {
            a.env
                .iter()
                .map(|(k, s)| ((*k).to_string(), *s))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for spec in overrides {
        let (name, shape) = agents::parse_env_override(spec).map_err(CliError::Usage)?;
        resolved.retain(|(existing, _)| existing != &name);
        resolved.push((name, shape));
    }
    // An agent wired through its config file routes nothing by variable, and
    // that is correct rather than a mistake to report.
    let by_file = agent.is_some_and(|a| a.config.is_some());
    if resolved.is_empty() && !by_file {
        return Err(CliError::Usage(
            "nothing would be routed through the proxy: name an agent, or pass \
             --env NAME=root|v1 to say which variable your tool reads"
                .into(),
        ));
    }
    let mut env: Vec<(String, String)> = resolved
        .into_iter()
        .map(|(name, shape)| (name, shape.url(port)))
        .collect();

    env.extend(fixed_env_to_set(agent, already_set));
    Ok(env)
}

/// The fixed variables this wrap should set, given what is already set.
///
/// `already_set` rather than a direct read of the environment so the rule is
/// testable without mutating a process-global the rest of the suite shares —
/// tests run in threads, and one setting `ENABLE_TOOL_SEARCH` would decide
/// another's result.
fn fixed_env_to_set(
    agent: Option<&Agent>,
    already_set: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    agent
        .map(|a| a.fixed_env)
        .unwrap_or(&[])
        .iter()
        // A value the user chose is a decision. Overriding it would change
        // behaviour nobody asked this command to change.
        .filter(|(name, _)| !already_set(name))
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

/// Run `kompressor wrap`.
pub(crate) fn wrap(args: WrapArgs) -> CliResult {
    if args.list {
        println!("Agents kompressor wrap knows:\n{}", Agent::listing());
        println!(
            "\nAnything else: kompressor wrap --env NAME=root|v1 -- <command> [args]\n\
             `root` for a base URL the client appends /v1/… to, `v1` for one that already ends in /v1."
        );
        return Ok(());
    }

    let agent = match args.agent.as_deref() {
        Some(name) => Some(Agent::find(name).ok_or_else(|| {
            CliError::Usage(format!(
                "unknown agent {name:?}. Known agents:\n{}\n\nFor anything else, \
                 pass --env NAME=root|v1 and the command after `--`.",
                Agent::listing()
            ))
        })?),
        None => None,
    };

    // Before anything is started or written. Everything below has side effects —
    // a config file edited, a proxy spawned — and doing them for a session that
    // cannot possibly compress is worse than doing nothing at all.
    if let Some(agents::Wiring::Unsupported { why }) = agent.map(|a| a.wiring) {
        let name = agent.map(|a| a.name).unwrap_or_default();
        let mut message = format!("{name} cannot be wrapped.\n");
        for line in wrap_note(why, 74) {
            message.push_str("  ");
            message.push_str(&line);
            message.push('\n');
        }
        return Err(CliError::Usage(message));
    }

    let mut config =
        Config::load(args.config.as_deref()).map_err(|e| CliError::Usage(e.to_string()))?;
    if let Some(mode) = &args.mode {
        config.engine.mode = mode
            .parse()
            .map_err(|_| CliError::Usage(format!("unknown mode {mode:?}")))?;
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| CliError::runtime("could not start the runtime", e))?;
    runtime.block_on(run(args, agent, config))
}

/// Put the opencode overlay in the environment, and return the arguments
/// opencode has to be started with for it to be read.
fn opencode_overlay(
    args: &WrapArgs,
    port: u16,
    env: &mut Vec<(String, String)>,
) -> Result<Vec<String>, CliError> {
    let (content, routing) = opencode::launch_env(port)?;
    if routing.routed.is_empty() {
        return Err(CliError::Usage(
            "every opencode provider kompressor knows already has a baseURL of your own, \
             so nothing would reach the proxy; see `kompressor wrap --list`"
                .into(),
        ));
    }
    if !args.print {
        routing.report(port);
    }
    env.push((opencode::CONTENT_VAR.to_string(), content));
    opencode::launch_args(&args.args)
}

/// `--print`: the environment as `export` lines, for `eval $(...)`.
fn print_env(agent: Option<&'static Agent>, env: &[(String, String)], lead: &[String]) {
    for (name, value) in env {
        println!("export {name}={}", shell_quote(value));
    }
    if !lead.is_empty() {
        say!(
            "kompressor: run {} with {} or the overlay does not reach the model",
            agent.map(|a| a.binary).unwrap_or("the agent"),
            lead.join(" ")
        );
    }
}

/// What [`obtain_proxy`] decides by.
struct Start<'a> {
    paths: &'a Paths,
    client: &'a reqwest::Client,
    port: u16,
    config: &'a Config,
    agent: Option<&'static Agent>,
    /// Whether something is already serving on the port.
    already: bool,
    no_proxy: bool,
}

/// The proxy this session runs behind: the one already serving, or one started
/// here. Gives up this session's claim on the port when there is neither.
async fn obtain_proxy(
    start: Start<'_>,
    stopping: &mut Termination,
    interrupts: &mut Interrupts,
) -> Result<proxy::Proxy, CliError> {
    let Start {
        paths,
        client,
        port,
        config,
        agent,
        already,
        no_proxy,
    } = start;
    if already {
        say!("kompressor: using the proxy already listening on 127.0.0.1:{port}");
        Ok(proxy::Proxy {
            port,
            ownership: proxy::Ownership::Adopted,
            log_path: paths.proxy_log(port),
            child: None,
        })
    } else if no_proxy {
        proxy::unregister_client(paths, port);
        Err(CliError::Runtime(format!(
            "--no-proxy was given but nothing is serving on 127.0.0.1:{port}"
        )))
    } else {
        let upstreams = agent
            .map(|a| agents::upstreams_for(a.providers))
            .unwrap_or_default();
        let config_path = proxy::write_config(paths, config, upstreams, port)?;
        // Giving up on the start stops the proxy it spawned; see `proxy::start`.
        let proxy = tokio::select! {
            proxy = proxy::start(paths, client, port, config, &config_path) => proxy,
            _ = stopping.recv() => Err(CliError::Runtime(
                "stopped while the proxy was starting".into(),
            )),
            _ = interrupts.recv() => Err(CliError::Runtime(
                "interrupted while the proxy was starting".into(),
            )),
        };
        match proxy {
            Ok(proxy) => {
                say!(
                    "kompressor: proxy on 127.0.0.1:{port} (mode {}), log {}",
                    config.engine.mode,
                    proxy.log_path.display()
                );
                Ok(proxy)
            }
            Err(e) => {
                proxy::unregister_client(paths, port);
                Err(e)
            }
        }
    }
}

async fn run(args: WrapArgs, agent: Option<&'static Agent>, mut config: Config) -> CliResult {
    let client = reqwest::Client::new();
    let paths = Paths::from_env();
    let preferred = resolve_port(&args, &config)?;

    // Adopt a proxy that is already serving. Starting a second one on another
    // port would work and would also quietly split the fragment store, so a
    // handle minted in one terminal would not resolve in the other.
    let already = proxy::is_serving(&client, preferred).await;
    let port = if already || args.no_proxy {
        preferred
    } else {
        proxy::find_free_port(preferred)?
    };

    let mut env = resolve_env(agent, &args.env, port, |name| {
        std::env::var_os(name).is_some()
    })?;

    // opencode is configured, not pointed: a launched session carries the
    // overlay in its environment and runs a private server that can see it.
    // `--attach` writes the overlay into the global file instead, further down.
    let mut lead = Vec::new();
    if agent.and_then(|a| a.config) == Some(agents::ConfigFile::OpenCode) && !args.attach {
        lead = opencode_overlay(&args, port, &mut env)?;
    }

    if args.print {
        print_env(agent, &env, &lead);
        return Ok(());
    }

    // Listened for from here on, before anything is started. A key or a closed
    // window that found no listener would end this process on the spot, and a
    // proxy it had started would run on in a console or process group of its
    // own, where nothing stops it.
    let mut stopping = Termination::new();
    let mut interrupts = Interrupts::new();

    proxy::register_client(&paths, port)
        .map_err(|e| CliError::runtime("could not record this session", e))?;

    // Which databases, settled before the proxy or the tool server is told.
    let certain = !already || proxy::adopt_stores(&paths, port, &mut config);
    if let Err(e) = proxy::anchor_stores(&mut config) {
        proxy::unregister_client(&paths, port);
        return Err(e);
    }
    if !certain {
        say!(
            "kompressor: the proxy on 127.0.0.1:{port} may keep its data elsewhere — refs.path or \
             stats.path is relative, and this session reads {} and {}. If handles do not \
             resolve, make both absolute in the configuration.",
            config.refs.path.display(),
            config.stats.path.display()
        );
    }

    let start = Start {
        paths: &paths,
        client: &client,
        port,
        config: &config,
        agent,
        already,
        no_proxy: args.no_proxy,
    };
    let started = Some(obtain_proxy(start, &mut stopping, &mut interrupts).await?);

    // Edited before the agent starts and put back after it exits, so a wrapped
    // session never outlives its own changes to a file the user owns.
    let (injected, flags) = match agent.and_then(|a| a.config) {
        Some(kind) => match claim_config(kind, port, args.attach) {
            Ok(wiring) => wiring,
            Err(e) => {
                shutdown(&paths, started, port, stopping.hurried()).await;
                return Err(e);
            }
        },
        None => (None, Vec::new()),
    };

    let started_ms = now_ms();
    let manual_wiring = matches!(agent.map(|a| a.wiring), Some(agents::Wiring::Manual { .. }));

    // Only the launch path can carry the offer: `--attach` and `Manual` never
    // build a command line, because the agent is started by an editor or by the
    // user. Registering durably so those two could see it as well is exactly
    // the trade `mcp` exists to refuse, so they simply go without.
    let offered = if manual_wiring || args.attach {
        None
    } else {
        match mcp::register(agent.and_then(|a| a.mcp), &paths, &config) {
            Ok(offered) => offered,
            Err(e) => {
                if let Some(target) = &injected {
                    release_config(target);
                }
                shutdown(&paths, started, port, stopping.hurried()).await;
                return Err(e);
            }
        }
    };

    let session = async {
        match agent.map(|a| a.wiring) {
            Some(agents::Wiring::Manual { where_ }) => {
                manual(agent, where_, &env, &mut interrupts).await
            }
            _ if args.attach => attach(agent, &env, port, &mut interrupts).await,
            _ => {
                let offered = offered.as_ref();
                let (extra, flags) = (&args.args, &flags);
                launch(agent, &lead, extra, flags, &env, offered, &mut interrupts).await
            }
        }
    };
    // A wrap that edits a file outside this repository has to put it back even
    // when it is not allowed to finish. Ctrl-C already belongs to the agent
    // (see `launch`); this is the other way a session ends early — a `timeout`,
    // a terminal closing, a supervisor stopping the job — and without it the
    // user is left with a config file pointing at a proxy that is gone.
    // SIGKILL still cannot be caught, which is what `kompressor unwrap` is for.
    let result = tokio::select! {
        result = session => result,
        _ = stopping.recv() => Err(CliError::Runtime(
            "stopped before the agent finished; everything this session changed has \
             been put back"
                .into(),
        )),
    };

    if let Some(target) = &injected {
        release_config(target);
    }
    if let Some(offered) = &offered {
        mcp::release(offered);
    }

    // Stop first: `proxy::stop` asks the proxy to go and waits, and `serve` drains its
    // statistics queue on the way out — so reading after it has finished is the
    // only way to see the last request's rows.
    shutdown(&paths, started, port, stopping.hurried()).await;
    report_session(&config, started_ms, manual_wiring);
    // Held to here, past the cleanup; see `Termination`.
    drop(stopping);
    result
}

/// Milliseconds since the epoch, for scoping this session's statistics.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Run `kompressor unwrap`: put a settings file back regardless of who holds it.
pub(crate) fn unwrap_agent(args: UnwrapArgs) -> CliResult {
    let agent = Agent::find(&args.agent).ok_or_else(|| {
        CliError::Usage(format!(
            "unknown agent {:?}. Known agents:\n{}",
            args.agent,
            Agent::listing()
        ))
    })?;
    let mut restored = 0;

    // A config-file agent keeps its wiring outside the project, so `unwrap` has
    // to look there whatever directory it is run from. The port is irrelevant
    // to a removal; the block is identified by its markers.
    if agent.config == Some(agents::ConfigFile::OpenCode) {
        let target = opencode::Target::global();
        if opencode::release(&target, true)? == settings::Released::Restored {
            println!("restored {}", target.path.display());
            if let Err(why) = opencode::reload() {
                println!("{why}; run `opencode reload` so the service stops using the proxy");
            }
        } else {
            println!(
                "nothing to undo in {}: no kompressor claim was recorded there",
                target.path.display()
            );
        }
        return Ok(());
    }
    if let Some(kind) = agent.config {
        let target = match kind {
            agents::ConfigFile::Codex => configfile::Target::codex(0),
            agents::ConfigFile::OpenCode => unreachable!("handled above"),
        };
        if configfile::release(&target, true)? == settings::Released::Restored {
            println!("restored {}", target.path.display());
            restored += 1;
        } else {
            println!(
                "nothing to undo in {}: no kompressor block is there",
                target.path.display()
            );
        }
    }

    let root = std::env::current_dir()
        .map_err(|e| CliError::runtime("could not read the working directory", e))?;
    let target = settings::Target::claude_code(&root);
    for (name, _) in agent.env {
        if settings::release(&target, name, true)? == settings::Released::Restored {
            println!("restored {name} in {}", target.settings.display());
            restored += 1;
        }
    }
    if restored == 0 && agent.config.is_none() {
        println!(
            "nothing to undo in {}: no kompressor claim was recorded there",
            target.settings.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
