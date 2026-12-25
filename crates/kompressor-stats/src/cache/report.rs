//! The report, and the counters it is made of.

use serde::{Deserialize, Serialize};

use super::walk::Row;
use super::{Cause, Rates, Turn};
use crate::reader::ratio;

/// Input tokens by how the provider billed them, and what that came to.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CacheTokens {
    /// Rows counted, pings included.
    pub requests: u64,
    /// Rows the provider reported usage for; the sums cover only these.
    pub with_usage: u64,
    /// Input billed at the full price.
    pub uncached: i64,
    pub read: i64,
    pub write_5m: i64,
    pub write_1h: i64,
    pub output: i64,
    /// Every input token, however billed.
    pub input: i64,
    /// `read / input`.
    pub read_share: f64,
    /// Input priced in input-equivalent tokens.
    pub cost: f64,
    /// The same input with no cache: `input`, every token at full price.
    pub baseline: f64,
    /// `1 - cost / baseline`. Negative when writes cost more than reads saved.
    pub saved_share: f64,
}

impl CacheTokens {
    pub(super) fn add(&mut self, row: &Row) {
        self.requests += 1;
        let Some(usage) = row.usage() else {
            return;
        };
        self.with_usage += 1;
        self.uncached += usage.uncached;
        self.read += usage.read;
        self.write_5m += usage.write_5m;
        self.write_1h += usage.write_1h;
        self.output += row.completion.unwrap_or(0);
        self.input += usage.input();
        self.cost += usage.cost(row.rates());
    }

    pub(super) fn finish(&mut self) {
        self.read_share = ratio(self.read, self.input);
        self.baseline = self.input as f64;
        self.saved_share = if self.baseline > 0.0 {
            1.0 - self.cost / self.baseline
        } else {
            0.0
        };
    }
}

/// Prefix tokens the provider failed to read back, by cause.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Losses {
    /// Rows that lost at least [`min_loss_tokens`].
    ///
    /// [`min_loss_tokens`]: super::min_loss_tokens
    pub events: u64,
    pub tokens: i64,
    pub ttl_expiry_events: u64,
    pub ttl_expiry_tokens: i64,
    pub prefix_change_events: u64,
    pub prefix_change_tokens: i64,
    /// What the losses cost over reading the same tokens back, in
    /// input-equivalent tokens: each lost token was billed as a write (or as
    /// fresh input) instead of as a read.
    pub cost: f64,
}

impl Losses {
    pub(super) fn add(&mut self, cause: Cause, tokens: i64, extra_cost: f64) {
        self.events += 1;
        self.tokens += tokens;
        self.cost += extra_cost;
        match cause {
            Cause::TtlExpiry => {
                self.ttl_expiry_events += 1;
                self.ttl_expiry_tokens += tokens;
            }
            Cause::PrefixChange => {
                self.prefix_change_events += 1;
                self.prefix_change_tokens += tokens;
            }
        }
    }
}

/// What the keep-warm pings did.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KeepWarm {
    pub pings: u64,
    /// Pings that read the prefix back: the cache was alive and is now
    /// refreshed.
    pub warm: u64,
    /// Pings that read nothing: the prefix had already lapsed, and the ping
    /// paid to write it again.
    pub cold: u64,
    /// Pings refused or unanswered.
    pub failed: u64,
    /// Conversations at least one ping went to.
    pub conversations: u64,
    /// Prefix tokens the warm pings refreshed.
    pub read: i64,
    pub output: i64,
    /// What the pings cost, in input-equivalent tokens, output excluded.
    pub cost: f64,
    /// Client turns that came back after an idle gap longer than the five-minute
    /// lifetime, with pings in between, and read their prefix back without any
    /// of those pings finding it gone.
    pub bridged: u64,
    /// The same, but the prefix was lost anyway: by the turn, or by a ping in
    /// the gap that found it lapsed and wrote it again.
    pub not_bridged: u64,
}

/// Client turns by how long the conversation had been idle before them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GapBucket {
    pub label: String,
    /// Upper bound in milliseconds; `None` for the last, open bucket.
    pub upto_ms: Option<i64>,
    pub turns: u64,
    pub hits: u64,
    pub losses: u64,
    pub lost_tokens: i64,
    /// Turns with at least one keep-warm ping inside the gap.
    pub with_pings: u64,
}

/// One timeline point.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CachePoint {
    pub bucket_ms: i64,
    pub uncached: i64,
    pub read: i64,
    pub write: i64,
    pub pings: u64,
    pub lost_tokens: i64,
}

/// Cache use by the model a request named.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModelCache {
    pub model: String,
    pub api_family: String,
    #[serde(flatten)]
    pub tokens: CacheTokens,
    pub rates: Option<Rates>,
}

/// One conversation's account.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ConversationCache {
    pub conversation: String,
    pub model: Option<String>,
    pub api_family: String,
    pub first_ms: i64,
    pub last_ms: i64,
    /// Client requests, pings excluded.
    pub turns: u64,
    pub pings: u64,
    pub branches: u64,
    pub tokens: CacheTokens,
    pub losses: Losses,
    pub longest_gap_ms: i64,
    /// Whether the conversation has written one-hour entries.
    pub long_ttl: bool,
}

/// Everything the cache view shows, for one tenant and one window.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket_ms: i64,
    pub rows: u64,
    /// More than [`MAX_ROWS`] rows matched; only the newest were read.
    ///
    /// [`MAX_ROWS`]: super::MAX_ROWS
    pub truncated: bool,
    /// Every row, pings included.
    pub totals: CacheTokens,
    /// Client requests only.
    pub clients: CacheTokens,
    /// Keep-warm pings only, as tokens.
    pub pings: CacheTokens,
    pub losses: Losses,
    pub keep_warm: KeepWarm,
    pub gaps: Vec<GapBucket>,
    pub timeline: Vec<CachePoint>,
    pub by_model: Vec<ModelCache>,
    /// Conversations in the window, the costliest losses first.
    pub conversations: Vec<ConversationCache>,
    pub conversations_total: u64,
    /// Rows filed under no conversation: nothing was frozen for them, so they
    /// cannot be compared with anything. In `totals`, not in `losses`.
    pub unattributed: CacheTokens,
    /// The rows of the conversation asked for, oldest first.
    pub turns: Option<Vec<Turn>>,
}
