//! Conversation-level policy: what may be compressed at all, and the accounting
//! that comes back.
//!
//! The engine itself is role-blind — it sees text and decides what that text is.
//! Which *messages* are eligible is decided here, once, so every surface (a
//! direct API call, a tool call, a proxied completion) enforces the same rules
//! rather than each re-deriving them.

mod compress;
mod outcome;
mod pricing;
mod read;

use serde::{Deserialize, Serialize};

use crate::refs::RefId;
use crate::text::chars_len;

pub use compress::compress_messages;
pub use outcome::{CompressStats, Outcome};
pub use pricing::CachePricing;
pub use read::{ReadLedger, ReadOpportunity, read_key, read_opportunity};

/// One independently compressible run of text inside a message.
///
/// Block-structured requests (an Anthropic `tool_result`, an OpenAI content
/// part) put several texts in one message, and some of them must not be touched
/// at all — a block carrying a cache-control marker is a prompt-cache breakpoint
/// whose bytes are load-bearing. Modelling slots rather than one string per
/// message is what lets block content be compressed without flattening it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSlot {
    pub text: String,
    /// Set when the surrounding structure says these exact bytes must survive.
    #[serde(default)]
    pub protected: bool,
    /// *Why*, when it is protected.
    ///
    /// A bool could not answer the question that matters once a caller can
    /// tell a live provider cache from a lapsed one: a cache breakpoint is
    /// load-bearing because its bytes are in a cache key, and a cache key that
    /// no longer exists protects nothing. A signature or a citation anchor is
    /// load-bearing whatever any cache is doing.
    ///
    /// Added beside `protected` rather than replacing it, so the serialized
    /// shape stays compatible — this type crosses the MCP wire — and so an
    /// older payload deserializes to [`Protection::Always`], which is the
    /// answer that cannot be wrong.
    #[serde(default)]
    pub protection: Protection,
}

/// Why a slot's exact bytes must survive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    /// Load-bearing regardless: a signature a rewrite invalidates, a citation
    /// whose offsets point into this exact text. The safe default, and what an
    /// unlabelled slot means.
    #[default]
    Always,
    /// Load-bearing only while the provider is serving this prefix from cache.
    /// A `cache_control` breakpoint: its bytes are in the cache key, and once
    /// [`PrefixCache::Cold`] says that cache is gone there is nothing left to
    /// protect.
    WhileCached,
}

impl TextSlot {
    pub fn new(text: impl Into<String>) -> Self {
        TextSlot {
            text: text.into(),
            protected: false,
            protection: Protection::Always,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    /// A plain string body.
    Text(String),
    /// Several text runs, compressed independently and written back in place.
    Blocks(Vec<TextSlot>),
    /// Nothing this engine can read: an image, audio, a structured tool result.
    Opaque,
}

impl MessageContent {
    /// Total characters across everything readable.
    pub fn text_len(&self) -> usize {
        match self {
            MessageContent::Text(t) => chars_len(t),
            MessageContent::Blocks(slots) => slots.iter().map(|s| chars_len(&s.text)).sum(),
            MessageContent::Opaque => 0,
        }
    }

    /// Every text this message carries, joined — what a later message can
    /// point back at. Blocks are joined with a newline so a run cannot match
    /// across a boundary that the model sees as a break.
    pub fn joined_text(&self) -> String {
        match self {
            MessageContent::Text(t) => t.clone(),
            MessageContent::Blocks(slots) => slots
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            MessageContent::Opaque => String::new(),
        }
    }

    pub fn is_opaque(&self) -> bool {
        matches!(self, MessageContent::Opaque)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageMeta {
    /// The caller marked this message as a prompt-cache breakpoint.
    #[serde(default)]
    pub cache_control: bool,
    /// The caller marked this message as not to be touched.
    #[serde(default)]
    pub protected: bool,
    /// The tool that produced this message, when it is a tool result.
    #[serde(default)]
    pub tool_name: Option<String>,
    /// The file the tool acted on, when it names one.
    #[serde(default)]
    pub file_path: Option<String>,
    /// How many content blocks this message counts as, on a provider that
    /// caches only at explicit breakpoints and finds an earlier entry by
    /// looking a bounded number of blocks back — Anthropic. `None` everywhere
    /// else, where any cached prefix is reusable and a rewrite costs only what
    /// follows it. See `tokens_a_rewrite_rereads`.
    #[serde(default)]
    pub cache_blocks: Option<u32>,
    /// The message carries a cache breakpoint of its own, in any block.
    ///
    /// Separate from `cache_control`, which reports a message wholly inside
    /// the cached prefix and so decides what is frozen. This one only says
    /// where the provider can find a cache entry.
    #[serde(default)]
    pub cache_breakpoint: bool,
    /// Tokens the provider bills for this message that no text slot carries:
    /// tool-call inputs, structured tool results, images. Zero where the walker
    /// cannot tell.
    ///
    /// Promotion pricing counts them, compression never does. The engine's
    /// own view of a prompt is its text, and on agent traffic that is a
    /// fraction of it: one Claude Code request read as 9,347 tokens was ~23,000
    /// billed, and a rewrite priced at 6,554 tokens cost 50,563.
    #[serde(default)]
    pub unseen_tokens: u32,
    /// The content is exactly one `text` block, which the provider reads as
    /// the same message as a plain string.
    ///
    /// Claude Code sends some messages both ways: a background-task
    /// notification arrives as one text block carrying the cache breakpoint,
    /// and is a string on every later turn. A decision taken on the content
    /// must not change with that, or a message the provider cached in one form
    /// goes out rewritten in the other. See the cross-turn fold in
    /// `compress_messages`.
    #[serde(default)]
    pub one_text_block: bool,
    /// The tool reported that it failed: Anthropic's `is_error`, or the same
    /// flag on the message API. A failed write changed nothing, so it must not
    /// mark the read before it stale.
    #[serde(default)]
    pub tool_error: bool,
    /// The lines of [`Self::file_path`] a read asked for, as the half-open
    /// range `[first, past)` with lines counted from 1. `None` where the call
    /// did not say in a way the walker understands, which is then a read that
    /// covers no other and that no other is known to cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_range: Option<(u64, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: MessageContent,
    #[serde(default)]
    pub meta: MessageMeta,
}

impl Message {
    pub fn text(role: impl Into<String>, text: impl Into<String>) -> Self {
        Message {
            role: role.into(),
            content: MessageContent::Text(text.into()),
            meta: MessageMeta::default(),
        }
    }
}

/// Whether the provider's prompt-cache prefix is still alive.
///
/// The frozen prefix exists for one reason: rewriting a byte inside it costs
/// the cache read for everything after that byte. When the cache has already
/// lapsed there is nothing left to protect — the provider will re-read the
/// whole prompt at full price either way — and the bytes the prefix was holding
/// back become the cheapest tokens in the request to remove.
///
/// This is the one place the engine acts on cache *state* rather than assuming
/// the worst. It assumes the worst by default, because a caller that guesses
/// `Cold` for a warm cache pays for its mistake on every message after the
/// first rewritten byte, while a caller that guesses `Warm` for a cold cache
/// merely leaves a saving on the table.
///
/// Deciding it is the caller's job, because only the caller knows: the prefix
/// is cold when the gap since the last turn on this conversation exceeds the
/// provider's cache TTL (five minutes on Anthropic's default, an hour on the
/// extended one), or when the reported cache-read token count on the previous
/// response was zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrefixCache {
    /// Assume the prefix is cached and must not move. The safe answer, and the
    /// only one a caller that cannot tell should use.
    #[default]
    Warm,
    /// The prefix has lapsed, so nothing is gained by preserving it.
    Cold,
}

/// Per-request knobs that are not engine options.
#[derive(Clone, Debug)]
pub struct RequestOptions<'a> {
    /// Messages `[0, frozen_message_count)` are the provider-cached prefix and
    /// must come back byte-identical — unless [`Self::prefix_cache`] says that
    /// cache is already gone.
    pub frozen_message_count: usize,
    /// The latest user text, carried for compressors that want conversation
    /// context. Nothing reads it in a way that changes output bytes.
    pub context: &'a str,
    /// Whether the provider-cached prefix is still live.
    pub prefix_cache: PrefixCache,
    /// Handles whose content the model has already fetched back in this
    /// conversation, and which must therefore stop being elided.
    ///
    /// Eliding a fragment is a bet that nobody will ask for it. A retrieval
    /// settles that bet, and settles it badly: the round that answers it
    /// re-sends the entire prompt upstream, so one retrieval of a 237-token
    /// fragment cost ~90,000 prompt tokens on a measured run, and the same
    /// three handles were fetched on three consecutive turns because the
    /// fetched bytes live only in that one hidden round and never reach the
    /// client's history. Keeping the content inline from then on ends the loop.
    ///
    /// **This deliberately breaks prefix-monotonicity, once per fragment.** A
    /// message elided on turn five comes back whole on turn six, so the
    /// provider re-reads from that message on. That is a real cost and it is
    /// taken knowingly: it is paid once, against a round that was being paid
    /// every turn the content was wanted.
    pub keep_inline: &'a [RefId],
    /// How many distinct requests have fetched each handle in `keep_inline`.
    ///
    /// Empty means "not known", and every candidate is then priced at one
    /// demand — the conservative reading, since one fetch rarely justifies
    /// rewriting a prefix.
    pub fetches: &'a [(RefId, u32)],
    /// What share of billed prompt tokens the provider has been serving from
    /// cache, in parts per thousand.
    ///
    /// Sets what a retrieve round costs relative to a rewritten prefix, so it
    /// sets how many demands a promotion needs. 1000 — the default, and what a
    /// caller with no measurement should send — makes a round look as cheap as
    /// it can be and so demands the most before rewriting anything.
    pub cache_hit_per_mille: u32,
    /// Tokens the provider bills outside `messages`: system prompt and tool
    /// schemas. Every retrieve round re-sends them, so they are part of what a
    /// round costs; nothing behind a message's rewrite is among them, so they
    /// are never part of what a rewrite costs. Zero means unknown, and reads
    /// as a prompt that is all messages — the old, more demanding pricing.
    pub outside_tokens: u32,
    /// The provider's real prices for a promotion, when the caller knows them.
    /// `None` prices it from `cache_hit_per_mille` as the rule always has.
    pub cache_pricing: Option<CachePricing>,
    /// What this conversation has already decided about its file reads, and
    /// whether this run may decide more. `Some` switches the read lifecycle
    /// from deciding on every run to **replaying decisions**; see
    /// [`ReadLedger`]. `None` is the lifecycle as it always was.
    pub read_ledger: Option<ReadLedger<'a>>,
}

impl Default for RequestOptions<'_> {
    /// Hand-written for one field. `#[derive(Default)]` would make
    /// `cache_hit_per_mille` zero, which does not mean "unknown" — it means
    /// "nothing is ever cached", and that is the reading under which a retrieve
    /// round is most expensive and a prefix rewrite cheapest. The derive would
    /// therefore promote on a single demand, which is the opposite of what an
    /// absent measurement should do and the exact mistake that cost 46,379
    /// tokens of cache in one turn.
    fn default() -> Self {
        RequestOptions {
            frozen_message_count: 0,
            context: "",
            prefix_cache: PrefixCache::default(),
            keep_inline: &[],
            fetches: &[],
            cache_hit_per_mille: 1000,
            outside_tokens: 0,
            cache_pricing: None,
            read_ledger: None,
        }
    }
}

impl RequestOptions<'_> {
    /// What a promotion is priced against: the caller's prices, or the
    /// hit-rate reading.
    fn pricing(&self) -> CachePricing {
        self.cache_pricing
            .unwrap_or_else(|| CachePricing::from_hit_rate(self.cache_hit_per_mille))
    }

    /// How many messages must come back byte-identical.
    ///
    /// Zero on a cold prefix however many the caller froze: the bytes it was
    /// protecting are not in any cache to be busted.
    pub fn effective_frozen(&self) -> usize {
        match self.prefix_cache {
            PrefixCache::Warm => self.frozen_message_count,
            PrefixCache::Cold => 0,
        }
    }
}

#[cfg(test)]
mod tests;

/// Naming the zero: which of the several reasons a run removed nothing.
#[cfg(test)]
mod outcome_tests;

#[cfg(test)]
mod skip_reason_tests;
