//! Where the numbers come from: a running service, or the database file.

use std::path::{Path, PathBuf};

use crate::error::CliError;
use kompressor_core::Config;
use kompressor_stats::{Bucket, BucketRow, RetrievalSummary, StatsReader, Summary, TypeCoverage};

/// Open the statistics database this machine has, or say precisely why not.
///
/// The two failures read very differently to someone holding a config that
/// clearly names the file, and used to read the same.
pub(super) fn open_local(path: &std::path::Path) -> Result<StatsReader, CliError> {
    if !path.exists() {
        return Err(CliError::Runtime(format!(
            "{}: no statistics database. Nothing has recorded yet, or --stats points elsewhere.",
            path.display()
        )));
    }
    let reader = StatsReader::open(path).map_err(|e| unreadable(path, &e.to_string()))?;
    // Opening is not proof of reading. SQLite defers the `-shm` mapping a WAL
    // database needs until the first query, so a reader without write access to
    // the directory opens happily and fails later with "attempt to write a
    // readonly database" — too late to choose another source, and attached to
    // whichever report the caller happened to ask for. One cheap query up front
    // moves that failure to where it can still be answered.
    reader
        .store("")
        .map_err(|e| unreadable(path, &e.to_string()))?;
    Ok(reader)
}

/// The file is there and cannot be read.
fn unreadable(path: &std::path::Path, because: &str) -> CliError {
    CliError::Runtime(format!(
        "{}: {because}. The file exists; on a packaged install it belongs to the \
         service user and is in WAL mode, where even a read-only connection writes \
         `-shm`, so another user is refused. Ask the running service instead, or \
         re-run as the owner.",
        path.display()
    ))
}

/// The configuration `stats` took its database from.
pub(super) struct Chosen {
    pub(super) config: Config,
    /// The file it was read from; `None` is the built-in defaults.
    pub(super) from: Option<PathBuf>,
    /// Set when this is not the configuration the search path found first.
    pub(super) note: Option<String>,
}

/// Pick the configuration whose stats path to read.
///
/// `--config` is taken literally. Otherwise the search path wins, and
/// `/etc/kompressor/config.toml` is read only when it found nothing — except
/// when what it found names a database that does not exist while the system
/// file names one that does. That is a per-user config left over from running
/// the service by hand, after it moved to the package: it shadowed the live
/// database with a missing one, and the failure surfaced as a permission
/// problem on a file nobody had asked about.
pub(super) fn choose_config(
    explicit: Option<PathBuf>,
    discovered: Option<PathBuf>,
    system: Option<PathBuf>,
) -> Result<Chosen, CliError> {
    let load = |path: Option<&Path>| Config::load(path).map_err(|e| CliError::Usage(e.to_string()));
    let chosen = |config, from| Chosen {
        config,
        from,
        note: None,
    };
    if let Some(path) = explicit {
        return Ok(chosen(load(Some(&path))?, Some(path)));
    }
    let Some(found) = discovered else {
        return Ok(chosen(load(system.as_deref())?, system));
    };
    let config = load(Some(&found))?;
    if config.stats.path.exists() {
        return Ok(chosen(config, Some(found)));
    }
    // A system file that does not parse is not this command's problem to
    // report: the search path's answer stands, and so does its error.
    if let Some(system) = system.filter(|system| *system != found)
        && let Ok(fallback) = load(Some(&system))
        && fallback.stats.path.exists()
    {
        let note = format!(
            "{} names {}, which does not exist; reading {} from {} instead. \
             Remove the stale file, or pass --config to choose.",
            found.display(),
            config.stats.path.display(),
            fallback.stats.path.display(),
            system.display(),
        );
        return Ok(Chosen {
            config: fallback,
            from: Some(system),
            note: Some(note),
        });
    }
    Ok(chosen(config, Some(found)))
}

/// Say which configuration named the path, so a stale one can be found.
pub(super) fn named_by(error: CliError, config: Option<&Path>) -> CliError {
    match (error, config) {
        (CliError::Runtime(message), Some(config)) => {
            CliError::Runtime(format!("{message} (stats.path from {})", config.display()))
        }
        (error, _) => error,
    }
}

/// Where the running service answers, if this configuration starts one.
///
/// The API is nested under `/v1`, which is worth knowing: a request to
/// `/stats/summary` on a listener that also serves the proxy reaches the proxy
/// catch-all and comes back as "no upstream is configured for this path".
pub(super) fn api_base(config: &Config) -> Option<String> {
    let listen = if !config.server.api_listen.is_empty() {
        config.server.api_listen.clone()
    } else {
        config.server.listen.clone()
    };
    (!listen.is_empty()).then(|| format!("http://{listen}/v1"))
}

/// `{"bucket": "hour", "rows": [...]}`, as the histogram endpoint sends it.
#[derive(serde::Deserialize)]
pub(super) struct Envelope<T> {
    pub(super) rows: Vec<T>,
}

/// `{"types": [...]}`, as the coverage endpoint sends it.
#[derive(serde::Deserialize)]
pub(super) struct Types {
    types: Vec<TypeCoverage>,
}

/// A report comes from the file when it can be read, and from the service that
/// owns it when it cannot.
pub(super) enum Source {
    Local(StatsReader),
    /// The service's API base, and why the file was not read. The reason is
    /// kept because a report the service does not serve has nothing else to
    /// say: guessing at it sent a missing file off to be chowned.
    Remote {
        base: String,
        local: CliError,
    },
}

impl Source {
    fn fetch<T: serde::de::DeserializeOwned>(
        base: &str,
        endpoint: &str,
        query: &[(&str, String)],
    ) -> Result<T, CliError> {
        // The query is appended by hand: `RequestBuilder::query` needs a reqwest
        // feature this workspace does not enable, and every value here is a
        // number or a handle, so the encoding is not the interesting part.
        let mut url = format!("{base}/stats/{endpoint}");
        for (i, (key, value)) in query.iter().enumerate() {
            url.push(if i == 0 { '?' } else { '&' });
            url.push_str(key);
            url.push('=');
            url.push_str(value);
        }
        let what = format!("asking {url}");
        let body = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CliError::runtime("starting a runtime", e))?
            .block_on(async {
                let client = reqwest::Client::new();
                let response = client.get(&url).send().await?;
                let status = response.status();
                let text = response.text().await?;
                Ok::<_, reqwest::Error>((status, text))
            })
            .map_err(|e| CliError::runtime(&what, e))?;
        let (status, text) = body;
        if !status.is_success() {
            return Err(CliError::Runtime(format!(
                "{what}: HTTP {status}. {}",
                text.trim()
            )));
        }
        serde_json::from_str(&text).map_err(|e| CliError::runtime(&what, e))
    }

    fn window(tenant: &str, from: i64, to: i64) -> Vec<(&'static str, String)> {
        let mut q = vec![("from", from.to_string()), ("to", to.to_string())];
        if !tenant.is_empty() {
            q.push(("tenant", tenant.to_string()));
        }
        q
    }

    pub(super) fn summary(&self, tenant: &str, from: i64, to: i64) -> Result<Summary, CliError> {
        match self {
            Source::Local(r) => r
                .summary(tenant, from, to)
                .map_err(|e| CliError::runtime("reading the summary", e)),
            Source::Remote { base, .. } => {
                Self::fetch(base, "summary", &Self::window(tenant, from, to))
            }
        }
    }

    pub(super) fn histogram(
        &self,
        tenant: &str,
        from: i64,
        to: i64,
        bucket: Bucket,
    ) -> Result<Vec<BucketRow>, CliError> {
        match self {
            Source::Local(r) => r
                .histogram(tenant, from, to, bucket)
                .map_err(|e| CliError::runtime("reading the histogram", e)),
            Source::Remote { base, .. } => {
                let mut q = Self::window(tenant, from, to);
                q.push((
                    "bucket",
                    match bucket {
                        Bucket::Hour => "hour",
                        Bucket::Day => "day",
                    }
                    .to_string(),
                ));
                // `{"bucket": …, "rows": [...]}` from the endpoint, bare rows
                // from the reader. Unwrap so both feed the same printing.
                Self::fetch::<Envelope<BucketRow>>(base, "histogram", &q).map(|e| e.rows)
            }
        }
    }

    pub(super) fn by_type(
        &self,
        tenant: &str,
        from: i64,
        to: i64,
    ) -> Result<Vec<TypeCoverage>, CliError> {
        match self {
            Source::Local(r) => r
                .by_type(tenant, from, to)
                .map_err(|e| CliError::runtime("reading type coverage", e)),
            // The endpoint wraps its rows in `{"types": [...]}`; the reader
            // returns the rows. Unwrap so both hand the printing the same thing.
            Source::Remote { base, .. } => {
                Self::fetch::<Types>(base, "by_type", &Self::window(tenant, from, to))
                    .map(|t| t.types)
            }
        }
    }

    pub(super) fn retrievals(
        &self,
        tenant: &str,
        from: i64,
        to: i64,
    ) -> Result<RetrievalSummary, CliError> {
        match self {
            Source::Local(r) => r
                .retrievals(tenant, from, to)
                .map_err(|e| CliError::runtime("reading retrievals", e)),
            Source::Remote { base, .. } => {
                Self::fetch(base, "retrievals", &Self::window(tenant, from, to))
            }
        }
    }

    /// Reports the service does not expose over HTTP.
    ///
    /// `by-provider` and the HTML page have no endpoint, and the local file is
    /// the only source for them. Saying which report is unavailable beats a
    /// generic permission error that does not mention that the others work.
    pub(super) fn only_local(&self, report: &str) -> Result<&StatsReader, CliError> {
        match self {
            Source::Local(r) => Ok(r),
            Source::Remote { base, local } => Err(CliError::Runtime(format!(
                "{report} is not served over HTTP, and the local database could not be \
                 read: {local}\nThe reports the service does expose are summary, \
                 histogram, by-type and retrievals ({base})."
            ))),
        }
    }
}
