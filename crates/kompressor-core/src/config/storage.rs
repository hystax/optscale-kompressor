//! `[refs]`, `[stats]` and `[retrieve]`.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RefsBackend {
    #[default]
    Sqlite,
    Memory,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RefsConfig {
    pub backend: RefsBackend,
    pub path: PathBuf,
    pub recent_cache_entries: usize,
    /// Fragment bytes the recent-write cache may hold, beside its entry cap.
    ///
    /// The entry cap alone bounds nothing in bytes: 4,096 entries at the
    /// default 1 MiB `max_ref_bytes` is 4 GiB. Whichever bound binds first
    /// evicts; a fragment larger than this is written through uncached.
    pub recent_cache_bytes: usize,
    #[serde(with = "humantime_serde")]
    pub purge_interval: Duration,
    pub max_bytes: u64,
    /// Serve the ref browser: `/v1/refs`, which lists, shows and deletes
    /// stored fragments for the caller's tenant.
    ///
    /// Off by default. Fragments are tool output — a `.env` read, a cloud
    /// API response — and until this is on, reading one back needs its
    /// unguessable handle. With it on, any credential for a tenant can list
    /// that tenant's fragments, and with `auth.mode = "none"` anyone who can
    /// reach the listener can.
    pub browse: bool,
}

impl Default for RefsConfig {
    fn default() -> Self {
        RefsConfig {
            backend: RefsBackend::Sqlite,
            path: PathBuf::from("./data/refs.db"),
            recent_cache_entries: 4096,
            recent_cache_bytes: 64 * 1024 * 1024,
            purge_interval: Duration::from_secs(60),
            max_bytes: 1024 * 1024 * 1024,
            browse: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatsFileConfig {
    /// Optional experiment and run labels for historical analysis.
    pub experiment_id: Option<String>,
    pub run_id: Option<String>,
    pub enabled: bool,
    pub path: PathBuf,
    pub queue_size: usize,
    #[serde(with = "humantime_serde")]
    pub flush_interval: Duration,
    pub retention_days: u32,
    /// Days a request keeps its copy of the effective settings
    /// (`request_context.context`, most of a busy `stats.db`) before it is
    /// emptied, the request kept. The analysis history is archived first, so
    /// no breakdown loses a request. Zero, the default, keeps it as long as
    /// the request; a value no shorter than `retention_days` changes nothing.
    pub context_retention_days: u32,
}

impl Default for StatsFileConfig {
    fn default() -> Self {
        StatsFileConfig {
            experiment_id: None,
            run_id: None,
            enabled: true,
            path: PathBuf::from("./data/stats.db"),
            queue_size: 16_384,
            flush_interval: Duration::from_millis(100),
            retention_days: 90,
            context_retention_days: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetrieveConfig {
    /// Cap on what one retrieval may return.
    ///
    /// A retrieval re-injects its fragment into the next call, which the model
    /// pays for again. Without a cap a retrieval loop can cost more than the
    /// compression saved, so an oversized fragment is truncated and the response
    /// says so, pointing the caller at a range instead.
    pub max_retrieve_chars: usize,
}

impl Default for RetrieveConfig {
    fn default() -> Self {
        RetrieveConfig {
            max_retrieve_chars: 32_768,
        }
    }
}
