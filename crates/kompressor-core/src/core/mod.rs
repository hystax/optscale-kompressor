//! The operations themselves, shared by every surface.
//!
//! An HTTP call, a tool call and a proxied completion differ in how they are
//! framed and in nothing else: each resolves a tenant, compresses a
//! conversation or fetches a fragment back, retains what it elided, and records
//! what it did. Putting that here means the three cannot drift — a rule added
//! for one applies to all of them — and it keeps the surfaces down to
//! translation.

mod compress;
mod record;
mod retrieve;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kompressor_engine::messages::{CompressStats, Message};
use kompressor_engine::options::EngineOptionsPatch;
use kompressor_engine::{EngineOptions, Mode, RefCollector};
use kompressor_stats::writer::StatsSink;
use kompressor_store::types::RefStore;

use crate::auth::{Authenticator, Identity};
use crate::config::Config;

/// Everything a surface needs, built once at startup.
pub struct AppCore {
    config: Config,
    /// `config` as each provider named in `proxy.providers` sees it, merged
    /// once here rather than on every request.
    providers: std::collections::BTreeMap<String, Config>,
    auth: Authenticator,
    refs: Arc<dyn RefStore>,
    stats: StatsSink,
    /// Permits for engine work, shared by every surface in the process.
    ///
    /// Sized [`crate::config::ServerConfig::inflight_limit`]. It lives here
    /// rather than on one surface's state because the HTTP API was the only
    /// surface that ever acquired one: the proxy and MCP spawned blocking work
    /// directly, so a burst of large histories on either could queue and run
    /// without limit — and a proxy timeout does not cancel the task it gave up
    /// on, so abandoned work kept running and kept its copy of the messages.
    engine_slots: Arc<tokio::sync::Semaphore>,
    /// What the last sweep of expired fragments did. In memory, as the
    /// integrity checks are: it is about this process.
    refs_sweep: std::sync::Mutex<Option<RefsSweep>>,
    /// The listeners this process is bound to and the requests it carries.
    runtime: Arc<crate::runtime::Runtime>,
}

/// What one compression run produced, beyond the mutated messages.
pub struct CompressOutcome {
    pub stats: CompressStats,
    /// The mode actually used, after any per-tenant or per-request override.
    pub mode: Mode,
}

/// A finished compression that has not been published.
///
/// Holds the elided fragments and the originals to fall back to, so that
/// [`AppCore::publish`] can retain, revert and file in one step — or so that a
/// caller that no longer wants the result can drop it and leave no trace. See
/// [`AppCore::compress_only`].
pub struct Computed {
    pub stats: CompressStats,
    refs: RefCollector,
    original: Option<Vec<Message>>,
    time_ms: i64,
    engine_ms: f64,
}

/// A computed result whose fragments have been through the store.
///
/// The middle of three stages — compute, retain, file — and the only one that
/// does storage I/O. [`AppCore::retain`] produces it on a blocking thread;
/// [`AppCore::file`] consumes it on whatever thread decided to accept the
/// result, and does nothing there that can block.
///
/// Dropping one without filing leaves fragments in the store that no forwarded
/// request names. They are content-addressed, so a later request that elides
/// the same text re-uses the row rather than duplicating it, and otherwise
/// they expire on the ordinary idle window. No saving is recorded and no
/// promotion moves, which is what made abandoning a result safe before the
/// split and still does.
pub struct Retained {
    computed: Computed,
    /// Every fragment was retained and verified. When false, filing reverts
    /// the messages to the originals and records no saving.
    retained: bool,
}

/// Where a compression came from, for attribution.
#[derive(Clone, Debug, Default)]
pub struct RequestInfo<'a> {
    pub request_id: &'a str,
    pub api_family: Option<&'a str>,
    pub model: Option<&'a str>,
    pub provider: Option<&'a str>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One sweep of expired fragments out of the ref store
/// (`refs.purge_interval`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RefsSweep {
    /// When it ran, and for how long.
    pub at_ms: i64,
    pub took_ms: u64,
    /// Fragments it removed. Absent when it failed.
    pub removed: Option<u64>,
    /// Bytes of free pages it then handed back to the disk
    /// (`RefStore::reclaim`). Absent when it failed.
    pub reclaimed_bytes: Option<u64>,
    /// Why it failed, when it did.
    pub error: Option<String>,
}

impl AppCore {
    pub fn new(config: Config, refs: Arc<dyn RefStore>, stats: StatsSink) -> AppCore {
        let stats = stats.with_context(crate::analysis_context::context(&config));
        let auth = Authenticator::new(config.auth.clone());
        let providers = config
            .proxy
            .providers
            .keys()
            .filter_map(|name| Some((name.clone(), config.for_provider(name)?)))
            .collect();
        AppCore {
            providers,
            auth,
            engine_slots: Arc::new(tokio::sync::Semaphore::new(config.server.inflight_limit())),
            refs,
            stats,
            config,
            refs_sweep: std::sync::Mutex::new(None),
            runtime: Arc::default(),
        }
    }

    /// The process's record of its listeners and of the requests under way.
    pub fn runtime(&self) -> &Arc<crate::runtime::Runtime> {
        &self.runtime
    }

    /// Put on record what a sweep of expired fragments did, for the
    /// Maintenance page. Whoever runs the sweep calls this: `serve` does.
    pub fn note_refs_sweep(&self, sweep: RefsSweep) {
        *self
            .refs_sweep
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sweep);
    }

    /// The last sweep of expired fragments in this process, if there was one.
    pub fn refs_sweep(&self) -> Option<RefsSweep> {
        self.refs_sweep
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The permits every surface acquires before running the engine.
    ///
    /// Hold the permit inside the blocking closure, not around the `await`
    /// on it: a caller that stops waiting does not stop the work, and the
    /// permit has to stay taken until the work actually ends.
    pub fn engine_slots(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.engine_slots
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The configuration one provider's traffic runs under: `proxy.providers`
    /// applied when it names `provider`, the deployment's otherwise.
    pub fn config_for(&self, provider: Option<&str>) -> &Config {
        provider
            .and_then(|name| self.providers.get(name))
            .unwrap_or(&self.config)
    }

    pub fn auth(&self) -> &Authenticator {
        &self.auth
    }

    pub fn refs(&self) -> &Arc<dyn RefStore> {
        &self.refs
    }

    pub fn stats(&self) -> &StatsSink {
        &self.stats
    }

    /// The engine options for this identity and request.
    ///
    /// Precedence runs outward from the request: an explicit per-request mode
    /// beats a tenant's configured one, which beats the deployment default.
    pub fn options_for(
        &self,
        identity: &Identity,
        patch: Option<&EngineOptionsPatch>,
    ) -> EngineOptions {
        self.options_for_provider(identity, None, patch)
    }

    /// As [`options_for`](Self::options_for), starting from the engine options
    /// of `provider` (see [`config_for`](Self::config_for)). The tenant's mode
    /// and the request's patch still apply on top.
    pub fn options_for_provider(
        &self,
        identity: &Identity,
        provider: Option<&str>,
        patch: Option<&EngineOptionsPatch>,
    ) -> EngineOptions {
        let mut options = self.config_for(provider).engine.clone();
        if let Some(mode) = identity.mode {
            options.mode = mode;
        }
        if let Some(patch) = patch {
            options = options.merged(patch);
        }
        options
    }
}

/// Build the ref store a config asks for.
pub fn build_ref_store(config: &Config) -> Result<Arc<dyn RefStore>, crate::error::CoreError> {
    use crate::config::RefsBackend;
    use kompressor_store::cache::CachedRefStore;
    use kompressor_store::memory::MemoryRefStore;
    use kompressor_store::sqlite::{SqliteOptions, SqliteRefStore};

    match config.refs.backend {
        RefsBackend::Memory => Ok(Arc::new(
            MemoryRefStore::new().with_max_bytes(config.refs.max_bytes),
        )),
        RefsBackend::Sqlite => {
            if let Some(parent) = config.refs.path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let store = SqliteRefStore::open_with(
                &config.refs.path,
                SqliteOptions {
                    max_bytes: Some(config.refs.max_bytes),
                    ..Default::default()
                },
            )?;
            // A retrieval can arrive milliseconds after the compression that
            // minted the handle, so the most recent fragments are served from
            // memory rather than racing the write behind them.
            Ok(Arc::new(
                CachedRefStore::new(store)
                    .with_capacity(config.refs.recent_cache_entries)
                    .with_max_bytes(config.refs.recent_cache_bytes),
            ))
        }
    }
}

#[cfg(test)]
mod tests;
