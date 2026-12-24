//! `[server]`, `[auth]` and `[log]`.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::default_listen;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: String,
    /// Per-surface listeners; empty means "share `listen`".
    pub api_listen: String,
    pub mcp_listen: String,
    pub proxy_listen: String,
    /// A listener of its own for the live statistics and cache analysis pages
    /// and their JSON, e.g.
    /// `127.0.0.1:8818`. Empty serves them only on the API listener, at
    /// `/v1/stats/live`; set, they are served here too, whatever surfaces the
    /// process runs, so a proxy-only deployment still has a dashboard.
    pub stats_listen: String,
    pub max_body_bytes: usize,
    /// 0 means twice the detected parallelism.
    ///
    /// Bounds engine work across **every surface in the process** — the HTTP
    /// API, the proxy and the MCP tool server share one semaphore on
    /// `AppCore::engine_slots`. Until the 2026-11-11 review it bounded the API
    /// alone: the proxy and MCP spawned blocking work directly, and a proxy
    /// timeout does not cancel the task it gave up on, so a burst of large
    /// histories could queue and run without limit after every caller had
    /// fallen open.
    ///
    /// Each surface keeps the permit inside its blocking task, so it stays
    /// taken until the work actually ends. A full engine is a fail-open on the
    /// proxy (counted as `kompressor_proxy_failopen_total{stage="admission"}`;
    /// the wait counts against `proxy.compress_timeout`), a 503 on the API and
    /// a tool error on MCP, the last two after `queue_timeout`.
    pub max_inflight_compressions: usize,
    #[serde(with = "humantime_serde")]
    pub queue_timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub shutdown_grace: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            listen: default_listen(),
            api_listen: String::new(),
            mcp_listen: String::new(),
            proxy_listen: String::new(),
            stats_listen: String::new(),
            max_body_bytes: 64 * 1024 * 1024,
            max_inflight_compressions: 0,
            queue_timeout: Duration::from_secs(2),
            shutdown_grace: Duration::from_secs(20),
        }
    }
}

impl ServerConfig {
    /// Effective parallelism limit for engine work.
    pub fn inflight_limit(&self) -> usize {
        if self.max_inflight_compressions > 0 {
            return self.max_inflight_compressions;
        }
        std::thread::available_parallelism()
            .map(|n| n.get() * 2)
            .unwrap_or(4)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// One anonymous tenant. The right default for a local process.
    #[default]
    None,
    ApiKeys,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    pub mode: AuthMode,
    pub keys: Vec<ApiKey>,
    /// A shared secret that lets a trusted internal caller name its own tenant.
    pub secret: String,
}

impl Default for AuthConfig {
    fn default() -> Self {
        AuthConfig {
            mode: AuthMode::None,
            keys: Vec::new(),
            secret: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiKey {
    pub key: String,
    pub tenant: String,
    pub enabled: bool,
    /// Optional per-tenant override of the compression mode.
    pub mode: Option<kompressor_engine::Mode>,
}

impl Default for ApiKey {
    fn default() -> Self {
        ApiKey {
            key: String::new(),
            tenant: String::new(),
            enabled: true,
            mode: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    pub level: String,
    pub format: String,
    /// Log full payloads and retrieved fragments at debug level.
    ///
    /// Off by default because a fragment is tool output and can hold anything
    /// the command printed, including credentials.
    pub payloads: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            level: "info".to_string(),
            format: "json".to_string(),
            payloads: false,
        }
    }
}
