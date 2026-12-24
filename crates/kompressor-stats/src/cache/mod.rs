//! What the provider's prompt cache did, conversation by conversation.
//!
//! The proxy files one `proxy_requests` row per request it relays and one per
//! keep-warm ping it sends, each with the provider's own usage split into fresh
//! input, cache reads and cache writes (and, for Anthropic, the part written as
//! one-hour entries), and each tagged with the conversation the prefix tracker
//! filed it under. [`StatsReader::cache`] walks those rows in time order, one
//! conversation at a time, and asks of every row the question the bill turns
//! on: did the provider read back what the previous request left in its cache?
//!
//! # How a row is classified
//!
//! After each request the provider holds a cached prefix. For Anthropic that is
//! what the request read plus what it wrote; for OpenAI, which caches without
//! being asked, it is the whole prompt. The next row in the same conversation
//! is expected to read that much back, or as much of it as its own prompt
//! still carries: a client that compacted its context sent a shorter prompt
//! and dropped the rest itself. What it reads short of that is *lost*:
//!
//! - `first`: the first row of the conversation inside the window. There is
//!   nothing to compare it with.
//! - `hit`: lost less than [`min_loss_tokens`]: 1,024 on Anthropic, the
//!   smallest prefix it caches, and 2,048 on OpenAI, whose gpt-5.5 caches at
//!   2,048-token intervals.
//! - `partial`: some of the prefix read back, at least that much not.
//! - `miss`: nothing read back.
//! - `branch`: a client request carrying fewer messages than the one before it
//!   in the same conversation — a Claude Code subagent summary or side query
//!   that re-sends an earlier history. It is not compared with the main line,
//!   and the main line is not compared with it.
//! - `no_usage`: the provider reported no usage (a failed request, a relayed
//!   WebSocket turn). It neither counts nor moves the comparison.
//!
//! A loss is put down to `ttl_expiry` when the conversation had been idle —
//! since its last request *or* ping — for longer than the cache lifetime: five
//! minutes, or an hour once the conversation has written one-hour entries.
//! Otherwise it is a `prefix_change`: something in the bytes changed, which on
//! a proxied conversation means the proxy or the client rewrote history.
//!
//! # What it costs
//!
//! Every token figure is also priced in *input-equivalent tokens*: fresh input
//! at 1, a cache read at the model's read rate (a tenth, or less on the models
//! [`rates`] names), an Anthropic write at 1.25 for five-minute entries and 2
//! for one-hour ones. The baseline is the same prompt with no cache at all,
//! every token at 1. Neither depends on a price list, so the share saved is
//! right whatever the model costs.
//!
//! The first row of each conversation in the window is compared with nothing,
//! so a window that starts mid-conversation under-counts losses by at most one
//! row per conversation.

mod report;
mod walk;

pub mod compression;

pub mod keepwarm;

use serde::{Deserialize, Serialize};

use crate::StatsError;
use crate::reader::StatsReader;

use self::walk::Row;

pub use report::{
    CachePoint, CacheReport, CacheTokens, ConversationCache, GapBucket, KeepWarm, Losses,
    ModelCache,
};
pub(crate) use walk::{CacheRows, LossRow, normalize_usage};

/// Anthropic's default cache lifetime.
pub const SHORT_TTL_MS: i64 = 300_000;
/// The one-hour lifetime a request can ask for.
pub const LONG_TTL_MS: i64 = 3_600_000;
/// The smallest prefix a provider caches; a shortfall below it is not a loss.
pub const MIN_LOSS_TOKENS: i64 = 1_024;
/// The same for OpenAI, whose gpt-5.5 caches at 2,048-token intervals: a
/// prompt that grew can read back up to 2,047 tokens short of the last one
/// with nothing lost.
pub const OPENAI_MIN_LOSS_TOKENS: i64 = 2_048;

/// The smallest shortfall that counts as a loss on `api_family`.
pub fn min_loss_tokens(api_family: &str) -> i64 {
    if is_anthropic(api_family) {
        MIN_LOSS_TOKENS
    } else {
        OPENAI_MIN_LOSS_TOKENS
    }
}
/// The most rows one report reads. The newest are kept.
pub const MAX_ROWS: usize = 200_000;
/// The most turns listed for one conversation. The newest are kept.
pub const MAX_TURNS: usize = 2_000;

/// Idle-gap buckets, by upper bound. A gap is the time from the end of a
/// client request to the start of the next one in the same conversation.
pub const GAP_BUCKETS: &[(&str, i64)] = &[
    ("under 1m", 60_000),
    ("1-5m", SHORT_TTL_MS),
    ("5-10m", 600_000),
    ("10-30m", 1_800_000),
    ("30-60m", LONG_TTL_MS),
    ("over 1h", i64::MAX),
];

/// Prices relative to the model's fresh-input price.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rates {
    pub read: f64,
    pub write_5m: f64,
    pub write_1h: f64,
}

/// The cache prices for one row, mirroring the proxy's `CachePrices`.
///
/// Anthropic writes at 1.25x input for five-minute entries and 2x for one-hour
/// ones, and reads at a tenth except where named: Claude Opus 5.5 and Sonnet
/// 5.5 at a twentieth, Fable 5.1 and Mythos 5.1 at a fortieth. OpenAI reads at
/// a tenth and charges nothing to write. A model routed as `anthropic/<id>` is
/// priced as `<id>`.
pub fn rates(api_family: &str, model: Option<&str>) -> Rates {
    if !is_anthropic(api_family) {
        return Rates {
            read: 0.1,
            write_5m: 1.0,
            write_1h: 1.0,
        };
    }
    let model = model.unwrap_or_default();
    let model = model.strip_prefix("anthropic/").unwrap_or(model);
    let read = if model.starts_with("claude-opus-5-5") || model.starts_with("claude-sonnet-5-5") {
        0.05
    } else if model.starts_with("claude-fable-5-1") || model.starts_with("claude-mythos-5-1") {
        0.025
    } else {
        0.1
    };
    Rates {
        read,
        write_5m: 1.25,
        write_1h: 2.0,
    }
}

fn is_anthropic(api_family: &str) -> bool {
    api_family == "anthropic_messages"
}

/// Why a loss happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    TtlExpiry,
    PrefixChange,
}

/// What one row did to the cache. See the module documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    First,
    Hit,
    Partial,
    Miss,
    Branch,
    NoUsage,
}

/// One row of one conversation, for the detail view.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Turn {
    pub time_ms: i64,
    pub request_id: String,
    pub keep_warm: bool,
    pub model: Option<String>,
    pub status: Option<i64>,
    pub messages: Option<i64>,
    /// Idle time since the conversation's previous request or ping ended.
    pub gap_ms: Option<i64>,
    pub uncached: Option<i64>,
    pub read: Option<i64>,
    pub write_5m: Option<i64>,
    pub write_1h: Option<i64>,
    pub output: Option<i64>,
    /// What the provider was expected to read back.
    pub expected: Option<i64>,
    pub kind: TurnKind,
    pub cause: Option<Cause>,
    pub lost_tokens: i64,
    pub error: Option<String>,
}

impl StatsReader {
    /// The cache report for `tenant` over `[from_ms, to_ms)`, listing at most
    /// `conversations` conversations, with the turns of `detail` when named.
    pub fn cache(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        conversations: usize,
        detail: Option<&str>,
    ) -> Result<CacheReport, StatsError> {
        let rows = self.cache_rows(tenant, from_ms, to_ms)?;
        Ok(rows.report(tenant, from_ms, to_ms, conversations, detail))
    }

    pub(crate) fn cache_rows(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<CacheRows, StatsError> {
        // Newest first under the limit, so a truncated report keeps what just
        // happened; turned back to time order below.
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.time_ms, p.request_id, p.api_family, p.model, p.status,
                    p.prompt_tokens, p.completion_tokens, p.cache_read_tokens,
                    p.cache_write_tokens, p.cache_write_1h_tokens, p.conversation,
                    p.keep_warm, COALESCE(p.total_ms, p.upstream_ms, 0.0), p.error,
                    (SELECT MAX(o.messages_total) FROM optimization_events o
                      WHERE o.tenant = p.tenant AND o.request_id = p.request_id)
             FROM proxy_requests p
             WHERE p.tenant = ?1 AND p.time_ms >= ?2 AND p.time_ms < ?3
             ORDER BY p.time_ms DESC, p.id DESC
             LIMIT ?4",
        )?;
        let limit = (MAX_ROWS + 1) as i64;
        let mut rows = stmt
            .query_map((tenant, from_ms, to_ms, limit), |row| {
                Ok(Row {
                    time_ms: row.get(0)?,
                    request_id: row.get(1)?,
                    api_family: row.get(2)?,
                    model: row.get(3)?,
                    status: row.get(4)?,
                    prompt: row.get(5)?,
                    completion: row.get(6)?,
                    read: row.get(7)?,
                    write: row.get(8)?,
                    write_1h: row.get(9)?,
                    conversation: row.get(10)?,
                    keep_warm: row.get::<_, i64>(11)? != 0,
                    duration_ms: row.get(12)?,
                    error: row.get(13)?,
                    messages: row.get(14)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let truncated = rows.len() > MAX_ROWS;
        rows.truncate(MAX_ROWS);
        rows.reverse();
        Ok(CacheRows { rows, truncated })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod db_tests;
