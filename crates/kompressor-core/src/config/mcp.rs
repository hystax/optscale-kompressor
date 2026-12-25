//! `[mcp]` and the servers it wraps.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// An MCP server this one fronts.
///
/// Proxy mode exists for clients that cannot be pointed at the HTTP proxy at
/// all — Claude Desktop's Chat tab among them. Their inference requests carry
/// no bulk worth eliding, because the conversation lives on the server; the
/// bulk they carry is **tool results**, which are machine-facing in exactly the
/// way tool output in a coding agent is. Fronting the servers that produce
/// those results compresses them without touching anything a person reads.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerConfig {
    /// Prefixes this server's tool names, so two servers exporting `read_file`
    /// do not shadow each other.
    pub name: String,
    /// Spawned, speaking JSON-RPC on its pipe. Exclusive with [`Self::url`].
    pub command: Option<String>,
    pub args: Vec<String>,
    /// Extra environment for a spawned server. The parent's is inherited,
    /// except `KOMPRESSOR_API_KEY`, `KOMPRESSOR_SECRET` and
    /// `KOMPRESSOR_TENANT`: this process's own credential reaches a fronted
    /// server only when named here.
    pub env: std::collections::BTreeMap<String, String>,
    /// Connected to over streamable HTTP. Exclusive with [`Self::command`].
    pub url: Option<String>,
    /// Whether results from this server are compressed at all.
    ///
    /// False forwards them untouched, which is right for a server whose results
    /// are already small or structurally fragile: excluding one is better than
    /// tuning the engine around it.
    pub compress: bool,
    /// How long the server has to answer `initialize` before it is killed and
    /// skipped.
    ///
    /// Servers are connected before the client is served, so one that starts
    /// and never answers would otherwise hold the whole session, our own tools
    /// included. Generous by default because `npx -y` downloads the package on
    /// its first run.
    #[serde(with = "humantime_serde")]
    pub startup_timeout: Duration,
    /// How long the server has to answer `tools/list` before it contributes
    /// nothing to that listing.
    ///
    /// Every fronted server is asked at once, and the client's `tools/list`
    /// waits for the slowest. Without a deadline, one server that started and
    /// then stopped answering held every listing — our own tools included —
    /// for as long as it stayed silent.
    #[serde(with = "humantime_serde")]
    pub list_timeout: Duration,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        McpServerConfig {
            name: String::new(),
            command: None,
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            url: None,
            compress: true,
            startup_timeout: Duration::from_secs(60),
            list_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    pub enabled: bool,
    pub path: String,
    /// Servers this one fronts. Empty, the default, serves only our own tools.
    pub servers: Vec<McpServerConfig>,
    /// Empty means any host is accepted, which is right for an internal service.
    pub allowed_hosts: Vec<String>,
    pub max_retrievals_per_minute: u32,
}

impl Default for McpConfig {
    fn default() -> Self {
        McpConfig {
            enabled: true,
            path: "/mcp".to_string(),
            servers: Vec::new(),
            allowed_hosts: Vec::new(),
            max_retrievals_per_minute: 120,
        }
    }
}
