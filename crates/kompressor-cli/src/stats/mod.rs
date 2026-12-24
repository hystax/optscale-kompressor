//! `kompressor stats`: what the service has been doing, read from `stats.db`.
//!
//! Every report here prints net alongside gross. Gross is
//! `Σ(tokens_in - tokens_out)` and it is the number that makes compression look
//! good; net subtracts what retrieval put back, and it can be negative. A
//! caller shown only gross is being shown a number this workspace knows to be
//! wrong, so the table form never prints one without the other.

mod render;
mod reports;
mod source;
mod window;

use std::path::PathBuf;

use kompressor_core::Config;
use kompressor_stats::Bucket;

use crate::error::{CliError, CliResult};

use self::reports::Query;
use self::source::{Source, api_base, choose_config, named_by, open_local};
use self::window::parse_instant;

/// Which report to print.
pub(crate) enum Report {
    Summary,
    Histogram {
        bucket: Bucket,
    },
    ByType,
    ByProvider,
    Retrievals,
    Request {
        id: String,
    },
    Store,
    Cache,
    Skips,
    Conversations {
        limit: usize,
        order: kompressor_stats::breakdown::ConversationOrder,
    },
    /// One self-contained HTML page, to stdout.
    Html {
        bucket: Bucket,
    },
}

/// Arguments of `kompressor stats`.
pub(crate) struct StatsArgs {
    pub report: Report,
    pub stats_path: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub tenant: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub json: bool,
}

/// Run one statistics report.
pub(crate) fn stats(args: StatsArgs) -> CliResult {
    // The window is parsed before anything is opened, so a misspelled `--from`
    // reports itself as the usage error it is even when the database is also
    // missing — the first error a caller sees should be the one they can fix.
    //
    // The default window is all of time. A window that defaulted to "today"
    // would report zeros on a database written yesterday, which reads as "the
    // service is doing nothing".
    let from = parse_instant(args.from.as_deref(), 0)?;
    let to = parse_instant(args.to.as_deref(), i64::MAX)?;
    if to < from {
        return Err(CliError::Usage(format!("--from {from} is after --to {to}")));
    }

    // `--stats` wins; otherwise the configured path, read the same way every
    // other command reads it. Taking `Config::default()` here instead made the
    // command report "no statistics database" against `./data/stats.db` while
    // the running server wrote the path its config named — the one case where
    // this is asked, since a default-configured server is answered by either.
    //
    // The configuration is kept, not just its stats path: when the file cannot
    // be read, `server.listen` is what makes the running service reachable
    // instead.
    let mut origin = None;
    let (path, listen) = match args.stats_path {
        // An explicitly named file is taken literally. Falling back to a
        // service for a path the caller chose would answer a different question
        // than the one asked.
        Some(path) => (path, None),
        None => {
            // A packaged install puts its configuration in /etc, which is not on
            // the loader's search path. Without this, `stats` on such a machine
            // finds nothing, falls back to built-in defaults, and reports "no
            // statistics database" against a per-user path the service has
            // never written to — while the file it was told about fills up a
            // directory away.
            //
            // Only this command looks there, and only when nothing nearer was
            // found. Putting it in `Config::discover` instead made six hermetic
            // CLI tests change their output the moment that file existed.
            let chosen = choose_config(
                args.config.clone(),
                Config::discover(),
                Config::system_path(),
            )?;
            if let Some(note) = &chosen.note {
                eprintln!("kompressor: {note}");
            }
            let listen = api_base(&chosen.config);
            let path = chosen.config.stats.path;
            origin = chosen.from;
            (path, listen)
        }
    };

    let source = match open_local(&path).map_err(|e| named_by(e, origin.as_deref())) {
        Ok(reader) => Source::Local(reader),
        Err(local) => match listen {
            // A packaged install puts the database under the service's state
            // directory, owned by the service user. It is WAL, and a read-only
            // SQLite connection still has to touch `-shm`, so another user is
            // refused with "attempt to write a readonly database" even when the
            // file itself is world-readable. The process that owns it serves the
            // same reports over HTTP; ask that instead of explaining chmod.
            Some(base) => Source::Remote { base, local },
            None => return Err(local),
        },
    };
    let tenant = args.tenant.as_str();

    let query = Query {
        source: &source,
        tenant,
        from,
        to,
        json: args.json,
    };
    match args.report {
        Report::Summary => reports::summary(query),
        Report::Histogram { bucket } => reports::histogram(query, bucket),
        Report::ByType => reports::by_type(query),
        Report::ByProvider => reports::by_provider(query),
        Report::Retrievals => reports::retrievals(query),
        Report::Request { id } => reports::request(query, &id),
        Report::Html { bucket } => reports::html(query, bucket),
        Report::Cache => reports::cache(query),
        Report::Skips => reports::skips(query),
        Report::Conversations { limit, order } => reports::conversations(query, limit, order),
        Report::Store => reports::store(query),
    }
}

#[cfg(test)]
mod tests;
