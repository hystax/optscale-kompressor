//! The kompressor command line.
//!
//! Every subcommand here runs offline: it needs no server, no network and no
//! credential. That is the point of having them — the engine's behaviour on a
//! payload should be answerable without deploying anything, and the two
//! questions an operator actually asks (*what did it do to this, and why?*)
//! are one command each.
//!
//! Exit codes are part of the interface: 0 success, 1 a runtime failure, 2 a
//! usage or configuration error, 3 a benchmark comparison that regressed.

#![forbid(unsafe_code)]

mod args;
mod backup;
mod bench;
mod compress;
mod db;
mod error;
mod explain;
mod fdlimit;
mod highlight;
mod input;
mod report;
mod restore;
mod retrieve;
mod serve;
mod setup;
mod stats;
mod wrap;

use clap::Parser;
use kompressor_core::Config;

use crate::args::{
    BenchAction, ClaudeModeArg, Cli, Command, DbCmd, McpCmd, SetupAction, SetupCmd, StatsReport,
};
use crate::error::{CliError, CliResult};

fn main() {
    let cli = Cli::parse();
    if let Err(error) = run(cli) {
        // The agent's own failure is not ours to announce.
        if !matches!(error, CliError::AgentExit(_)) {
            eprintln!("kompressor: {error}");
        }
        std::process::exit(error.code());
    }
}

fn run(cli: Cli) -> CliResult {
    match cli.command {
        Command::Compress(args) => compress::compress(compress::CompressArgs {
            file: args.file,
            config: args.config,
            mode: args.mode,
            role: args.role,
            forced: args.forced_type,
            json: args.json,
            explain: args.explain,
            show_output: args.show_output,
            color: args.color,
        }),
        Command::Detect(args) => compress::detect(compress::DetectArgs {
            file: args.file,
            config: args.config,
            role: args.role,
            json: args.json,
        }),
        Command::Retrieve(args) => retrieve::retrieve(retrieve::RetrieveArgs {
            reference: args.reference,
            refs_path: args.refs_path,
            config: args.config,
            tenant: args.tenant,
            lines: args.lines,
            pointer: args.pointer,
            grep: args.grep,
            json: args.json,
        }),
        Command::Stats(args) => {
            let json = args.format == "json";
            stats::stats(stats::StatsArgs {
                report: match args.report {
                    StatsReport::Summary => stats::Report::Summary,
                    StatsReport::Histogram { bucket } => stats::Report::Histogram { bucket },
                    StatsReport::ByType => stats::Report::ByType,
                    StatsReport::ByProvider => stats::Report::ByProvider,
                    StatsReport::Retrievals => stats::Report::Retrievals,
                    StatsReport::Request { id } => stats::Report::Request { id },
                    StatsReport::Store => stats::Report::Store,
                    StatsReport::Cache => stats::Report::Cache,
                    StatsReport::Skips => stats::Report::Skips,
                    StatsReport::Conversations { limit, sort } => stats::Report::Conversations {
                        limit,
                        order: match sort.as_str() {
                            "turns" => kompressor_stats::breakdown::ConversationOrder::Turns,
                            "saved" => kompressor_stats::breakdown::ConversationOrder::Saved,
                            "recent" => kompressor_stats::breakdown::ConversationOrder::Recent,
                            _ => kompressor_stats::breakdown::ConversationOrder::Cost,
                        },
                    },
                    StatsReport::Report { bucket } => stats::Report::Html { bucket },
                },
                stats_path: args.stats_path,
                config: args.config,
                tenant: args.tenant,
                from: args.from,
                to: args.to,
                json,
            })
        }
        Command::Bench(args) => match args.action {
            BenchAction::Replay {
                corpus,
                mode,
                save,
                compare,
                check_determinism,
                json,
                config,
            } => bench::replay_corpus(bench::ReplayArgs {
                corpus,
                mode,
                config,
                save,
                compare,
                check_determinism,
                json,
            }),
            BenchAction::Extract {
                from,
                out,
                min_bytes,
                exclude,
                task,
                max_control_ratio,
                json,
            } => bench::extract_corpus(bench::ExtractArgs {
                from,
                out,
                min_bytes,
                exclude,
                task,
                max_control_ratio,
                json,
            }),
        },
        Command::Wrap(args) => wrap::wrap(wrap::WrapArgs {
            agent: args.agent,
            args: args.args,
            port: args.port,
            config: args.config,
            mode: args.mode,
            no_proxy: args.no_proxy,
            attach: args.attach,
            print: args.print,
            env: args.env,
            list: args.list,
        }),
        Command::Unwrap(args) => wrap::unwrap_agent(wrap::UnwrapArgs { agent: args.agent }),
        Command::Setup(SetupCmd { action, apply }) => match action {
            Some(SetupAction::Status { config }) => setup::status(config.as_deref()),
            Some(SetupAction::Remove {
                agents,
                keep_profile,
                dry_run,
                yes,
            }) => setup::remove(setup::RemoveArgs {
                agents,
                dry_run,
                yes,
                keep_profile,
            }),
            None => setup::run(setup::SetupArgs {
                agents: apply.agents,
                config: apply.config,
                claude_mode: match apply.claude_mode {
                    ClaudeModeArg::Intercept => setup::agents::ClaudeMode::Intercept,
                    ClaudeModeArg::BaseUrl => setup::agents::ClaudeMode::BaseUrl,
                },
                with_mcp: apply.with_mcp,
                no_dashboard: apply.no_dashboard,
                dry_run: apply.dry_run,
                yes: apply.yes,
                no_restart: apply.no_restart,
                force: apply.force,
            }),
        },
        Command::CheckConfig(args) => check_config(args.config.as_deref()),
        Command::Backup(args) => backup::run(
            args.config.as_deref(),
            args.out.as_deref(),
            args.json,
            args.keep,
        ),
        Command::Restore(args) => restore::run(
            &args.archive,
            args.config.as_deref(),
            args.only.as_deref(),
            args.yes,
            args.json,
        ),
        Command::Db(DbCmd::Status(args)) => {
            db::status(args.config.as_deref(), args.name.as_deref(), args.json)
        }
        Command::Db(DbCmd::Check(args)) => {
            db::check(args.config.as_deref(), args.name.as_deref(), args.json)
        }
        Command::Db(DbCmd::Checkpoint(args)) => {
            db::checkpoint(args.config.as_deref(), args.name.as_deref(), args.json)
        }
        Command::Serve(args) => {
            let config =
                Config::load(args.config.as_deref()).map_err(|e| CliError::Usage(e.to_string()))?;
            let surfaces = serve::Surfaces::resolve(args.api, args.mcp, args.proxy);
            // The offline subcommands are synchronous by design, so the runtime
            // is built here rather than wrapping `main`: nothing else pays for it.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| CliError::runtime("could not start the runtime", e))?;
            runtime.block_on(serve::run(
                config,
                surfaces,
                args.listen,
                serve::Supervision {
                    stop_on_stdin: args.stop_on_stdin,
                    stop_when_unused: args.stop_when_unused,
                },
            ))
        }
        Command::Mcp(McpCmd::Serve(args)) => {
            let config =
                Config::load(args.config.as_deref()).map_err(|e| CliError::Usage(e.to_string()))?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| CliError::runtime("could not start the runtime", e))?;
            runtime.block_on(serve::run_stdio(config))
        }
        Command::Version => {
            println!("kompressor {}", env!("CARGO_PKG_VERSION"));
            println!(
                "code-aware (tree-sitter grammars): {}",
                cfg!(feature = "code-aware")
            );
            Ok(())
        }
    }
}

/// Load a configuration and print it back with secrets removed.
///
/// An invalid file exits 2 rather than 1: the run never started, and the fix is
/// in the file rather than in the environment it was going to run against.
fn check_config(path: Option<&std::path::Path>) -> CliResult {
    // A subscriber first, because the loader's warnings are the point of this
    // command and `tracing` compiles to nothing without one. `check-config`
    // installed none, so an override it *refused* — an unknown key, or a value
    // that is not the boolean it needs — printed a configuration that looked
    // correct and said nothing about the setting it had dropped. That is the
    // "accepted and silently ignored" failure this project has already paid
    // four Harbor runs for, met in the one command whose job is to catch it.
    //
    // To stderr, so the TOML on stdout stays pipeable, and at `warn` unless
    // `RUST_LOG` asks for more.
    {
        use tracing_subscriber::filter::EnvFilter;
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .without_time()
            .with_target(false)
            .try_init();
    }
    let config = Config::load(path).map_err(|e| CliError::Usage(e.to_string()))?;
    if let Some(source) = &config.source {
        eprintln!("# from {}", source.display());
    }
    for overlay in &config.overlays {
        eprintln!("# overlay {}", overlay.display());
    }
    print!("{}", config.redacted_toml());
    Ok(())
}
