//! What the provider charges for its cache, and how often it hits.

use kompressor_engine::messages::CachePricing;
use kompressor_wire::ApiFamily;

use super::PrefixTracker;

/// Did the provider serve less of this prefix than it did last turn?
///
/// Within one conversation the prefix only grows, so the reported cache read
/// should never fall. When it does, the provider served less of it than last
/// turn. That is an observation, not an attribution or a price: expiry,
/// eviction, a changed request structure (tools, system, breakpoints) and our
/// own rewrite all read the same here, and what the missing part costs depends
/// on whether it was re-written to cache, at which TTL. `cache-loss-diff.py`
/// and the cache report are what attribute it.
///
/// A retrieve turn is excluded on both sides. It sums usage across its two
/// upstream calls, so its own figure is inflated and the turn after it appears
/// to lose cache — accounting, not churn, and misread as churn twice before it
/// was understood.
pub(super) fn is_a_cache_loss(before: u32, now: u32, prior_rounds: u32, rounds: u32) -> bool {
    now < before && prior_rounds == 0 && rounds == 0
}
/// A provider's prices for one model, in millionths of its uncached input
/// price: a cache read, and whatever a token the cache does not hold is billed
/// as on the way in — a cache write where the provider charges for one,
/// uncached input where it does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePrices {
    pub read_ppm: u32,
    pub write_ppm: u32,
}

impl CachePrices {
    /// The published prices for `model` on `family`'s provider, with
    /// `long_ttl` when this request asks for one-hour cache entries.
    ///
    /// Read prices that differ from the usual tenth are named: Claude Opus 5.5
    /// and 5.6 read at $0.20 against $4.00 input, Claude Sonnet 5.5 and 5.6 at
    /// $0.10 against $2.00, Claude Fable and Mythos 5.1 at $0.25 against $10.00
    /// and 5.2 at $0.20 against $8.00 (the provider's prompt-caching guide,
    /// read 2026-12-24). Anthropic
    /// writes at 1.25x input for five-minute entries and 2x for one-hour ones.
    /// OpenAI caches without a write charge, so a miss there is uncached input.
    ///
    /// A model routed as `anthropic/<id>` is priced as `<id>`: the archive's
    /// stats carry both spellings of the same models.
    pub fn for_model(family: ApiFamily, model: Option<&str>, long_ttl: bool) -> CachePrices {
        if family != ApiFamily::AnthropicMessages {
            return CachePrices {
                read_ppm: 100_000,
                write_ppm: 1_000_000,
            };
        }
        let model = model.unwrap_or_default();
        let model = model.strip_prefix("anthropic/").unwrap_or(model);
        let starts = |ids: &[&str]| ids.iter().any(|id| model.starts_with(id));
        let read_ppm = if starts(&[
            "claude-opus-5-5",
            "claude-opus-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5-6",
        ]) {
            50_000
        } else if starts(&[
            "claude-fable-5-1",
            "claude-fable-5-2",
            "claude-mythos-5-1",
            "claude-mythos-5-2",
        ]) {
            25_000
        } else {
            100_000
        };
        CachePrices {
            read_ppm,
            write_ppm: if long_ttl { 2_000_000 } else { 1_250_000 },
        }
    }
}

impl PrefixTracker {
    /// What share of billed prompt tokens this provider has served from cache,
    /// in parts per thousand.
    ///
    /// 1000 — everything cached — until there is evidence, and that default is
    /// the conservative one: it makes a retrieve round look as cheap as it can
    /// be, so the engine demands the most before rewriting a prefix. Guessing
    /// the other way would promote on thin evidence, which is the mistake that
    /// cost 46,379 tokens of cache in one turn.
    ///
    /// The rate is what was measured, for reporting. Pricing a promotion needs
    /// more than it — the cost of a write, and what this model charges for a
    /// read — and [`PrefixTracker::promotion_pricing`] carries both.
    pub fn cache_hit_per_mille(&self) -> u32 {
        let Ok(billed) = self.billed.lock() else {
            return 1000;
        };
        let (read, prompt, _) = *billed;
        if prompt == 0 {
            return 1000;
        }
        (read.min(prompt) * 1000 / prompt) as u32
    }

    /// What a promotion trades at `prices`, on the traffic this process has
    /// billed so far: rewriting one token, and one prompt token of a retrieve
    /// round in the measured blend of reads, writes and uncached input.
    ///
    /// Before any usage the round is priced as all reads, the cheapest a round
    /// can be and so the most demanding bar — the same conservative reading
    /// the hit rate has always defaulted to.
    pub fn promotion_pricing(&self, prices: CachePrices) -> CachePricing {
        let (read, prompt, written) = self.billed.lock().map(|billed| *billed).unwrap_or_default();
        let round = if prompt == 0 {
            u64::from(prices.read_ppm)
        } else {
            let read = read.min(prompt);
            let written = written.min(prompt - read);
            let fresh = prompt - read - written;
            (read * u64::from(prices.read_ppm)
                + written * u64::from(prices.write_ppm)
                + fresh * 1_000_000)
                / prompt
        };
        CachePricing {
            rewrite_ppm: prices.write_ppm.saturating_sub(prices.read_ppm),
            round_ppm: u32::try_from(round).unwrap_or(u32::MAX).max(1),
        }
    }

    /// Record the part of a billed prompt the provider charged as a cache
    /// write. Called beside [`PrefixTracker::record`], for the same usage, and
    /// only when that call counted it.
    pub fn record_cache_writes(&self, written: u32) {
        if let Ok(mut billed) = self.billed.lock() {
            billed.2 = billed.2.saturating_add(u64::from(written));
        }
    }
}
