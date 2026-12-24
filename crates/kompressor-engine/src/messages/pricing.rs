//! What a rewrite costs against the provider's cache.

use super::Message;
use super::compress::count_tokens;

/// How much compression may be forfeited to keep one fetched fragment inline,
/// as a multiple of that fragment's own size.
///
/// Keeping a fetched fragment inline costs the *whole message's* compression on
/// every later turn, because the rollback is message-granular while the loop is
/// fragment-granular. That is usually a good trade — measured on a 48-request
/// run, three fragments of 700 tokens held two messages inline at ~3,960
/// tokens a turn against retrieve rounds costing ~20,000 a turn — but it stops
/// being one when the message is enormous and the fragment is tiny: inlining a
/// 50,000-token log to protect 233 tokens adds more to every prompt than the
/// round it avoids.
///
/// **This number is derived, and it used to be guessed.** It was 32, chosen to
/// sit between an observed healthy ratio of ~8.5 and a pathological ~215, with
/// a note saying the engine could not do better locally because "the real
/// denominator is what a retrieve round costs, which is the whole prompt, and
/// the engine never sees it". That reasoning was sound and the conclusion was
/// avoidable: the denominator is not the prompt, it is the *rate the prompt is
/// billed at*, and that is one number.
///
/// Keeping a fragment inline pays `size` every turn, of which the first is a
/// fresh read and the rest are cache reads. Re-fetching pays `fetched` every
/// turn at the fresh rate. So the two cross at
///
/// ```text
/// size x cached_rate  ==  fetched x fresh_rate
/// size / fetched      ==  fresh_rate / cached_rate   ==  the cache discount
/// ```
///
/// The crossover ratio *is* the cache discount, whatever it happens to be.
/// Solved by least squares against seven live terminal-bench runs — cost,
/// fresh, cached and output tokens, three unknowns, seven observations — the
/// provider's rates come out to $5.00, $0.50 and $30.00 per MTok with a fit
/// error of 0.0% on every run. A discount of exactly 10, so the crossover is
/// 10 and this constant is 10.
///
/// Every ratio measured in the field sits under it: 8.5 on the original
/// observed case, and 3.0, 2.4 and 3.4 on three later runs that kept one, two
/// and three messages inline. So the bound admits everything seen to work and
/// refuses only what does not pay — which is what it should have been doing at
/// 32, where it would have approved decisions losing money threefold.
///
/// **One assumption, and it favours keeping inline.** The crossover above
/// assumes the fragment would otherwise be re-fetched on *every* remaining
/// turn. A fragment wanted only twice more costs far less to re-fetch than to
/// hold, and this ratio would still wave it through. That frequency is
/// unobservable by construction — once a fragment is promoted, nothing ever
/// reveals whether it was wanted again — so 10 is a ceiling on the generous
/// reading, not a break-even on the true one.
pub(super) const KEEP_INLINE_MAX_FORFEIT: u32 = 10;

/// The provider's cache discount: what a fresh prompt token costs as a multiple
/// of a cached one.
///
/// Solved by least squares against seven live runs at $5.00 fresh and $0.50
/// cached per MTok, and confirmed on four Anthropic runs at the same two
/// numbers (§12.6). The figure [`KEEP_INLINE_MAX_FORFEIT`] is also set from.
pub(super) const CACHE_DISCOUNT: u32 = 10;

/// How many future fetches a promotion at this position has to save to pay.
///
/// A promotion rewrites the prompt at one message, so the provider re-reads
/// everything behind it at the fresh rate instead of the cached one. A retrieve
/// round re-sends the *whole* prompt at the blended rate — mostly cached, but
/// paying fresh for whatever is not. Both are "the prompt", so its size cancels
/// and only the rates remain:
///
/// ```text
/// break   = behind × (fresh − cached)
/// a round = whole  × (hit × cached + (1 − hit) × fresh)
/// promote once   fetches ≥ (behind / whole) × (fresh − cached) / blended
/// ```
///
/// **The blend is measured, not assumed.** Writing that denominator as `cached`
/// — treating a round as entirely cache reads — is tidy and wrong, and it is
/// what the first version of this shipped: it put the multiple at 9 where the
/// traffic made it 6.7, so the rule asked for 35% more demands than the
/// economics required and refused 72 promotions in one run while the fragment
/// it was protecting was fetched five times. The blend moves with the hit rate
/// — 5.0 at 91.3%, 6.7 at 96.1%, 7.3 at 97.5% — which is why this is computed
/// from what the provider has actually reported rather than being a constant
/// that is right for one run.
///
/// The rates come from [`CachePricing`]. Built from a hit rate alone they are
/// the shape above, `fresh − cached` against the blend; the proxy, which knows
/// the provider, the model and the TTL it asked for, sends the real ones —
/// on Anthropic a rewrite is a cache *write*, and on Claude Opus 5.5 a read is
/// a twentieth of fresh, not a tenth.
pub(super) fn fetches_to_repay_a_break(
    behind: u32,
    whole: u32,
    pricing: impl Into<CachePricing>,
) -> u64 {
    if whole == 0 {
        return 0;
    }
    let pricing = pricing.into();
    let round = u64::from(pricing.round_ppm.max(1));
    u64::from(pricing.rewrite_ppm) * u64::from(behind.min(whole)) / (round * u64::from(whole))
}

/// What a promotion trades, priced in millionths of the provider's uncached
/// input price: rewriting one token of prompt, and one prompt token of a
/// retrieve round.
///
/// Before this the rule knew one price list — fresh ten times a cache read, no
/// write premium — and providers were folded into a "price-equivalent" hit
/// rate. That could not express a bar above nine demands at any hit rate, and
/// two real ones are above it: Claude Opus 5.5 reads at 0.05x, and a one-hour
/// cache entry writes at 2x. With both, a rewrite near the head of a 95%-read
/// prompt needs ~14 demands where the old reading allowed at most 9.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePricing {
    /// One token a rewrite makes the provider store again, less the cache read
    /// it would otherwise have been.
    pub rewrite_ppm: u32,
    /// One prompt token of a retrieve round, as this traffic bills it: reads,
    /// writes and uncached input in the proportions the provider reported.
    pub round_ppm: u32,
}

impl CachePricing {
    /// The reading this rule has always made from a hit rate: fresh ten times
    /// a cache read, a miss billed fresh, and a rewrite the difference.
    pub fn from_hit_rate(hit_per_mille: u32) -> Self {
        let hit = hit_per_mille.min(1000);
        let cached = 1_000_000 / CACHE_DISCOUNT;
        CachePricing {
            rewrite_ppm: 1_000_000 - cached,
            round_ppm: (hit * cached + (1000 - hit) * 1_000_000) / 1000,
        }
    }
}

impl From<u32> for CachePricing {
    fn from(hit_per_mille: u32) -> Self {
        CachePricing::from_hit_rate(hit_per_mille)
    }
}

/// How far back a breakpoint-cached provider looks for an earlier cache entry,
/// in content blocks. Anthropic's documented lookback.
const CACHE_LOOKBACK_BLOCKS: u32 = 20;

/// The prompt a rewrite at `index` makes the provider read again, and whether
/// that is because the rewrite falls outside the provider's cache lookback.
///
/// Where any cached prefix is reusable (OpenAI), that is everything after the
/// rewritten message. Anthropic reads a cache entry only at a breakpoint or up
/// to [`CACHE_LOOKBACK_BLOCKS`] blocks before one. A client that marks only
/// its system prompt and its last message — Claude Code — leaves a rewrite
/// deeper than that with nothing to read but the entry at the previous
/// breakpoint, so everything after *that* is written again, the messages ahead
/// of the rewrite included. Measured on aset-check02: a promotion 43 blocks
/// behind the last breakpoint was priced at 6,554 of 27,739 tokens and cost
/// 50,563 of a 64,171-token prompt, the read falling to exactly the system
/// prompt's 13,608. Across all eight promotions captured so far, the spans
/// that still hit run 14-20 blocks and the two that missed 29 and 32, counted
/// without earlier turns' thinking — which the walker leaves out.
///
/// Without block counts (any other provider) or without a breakpoint at or
/// after `index` the old reading stands.
pub(super) fn tokens_a_rewrite_rereads(messages: &[Message], index: usize) -> (u32, bool) {
    let tokens = |range: &[Message]| -> u32 { range.iter().map(billed_tokens).sum() };
    let incremental = (tokens(&messages[index + 1..]), false);
    if messages[index].meta.cache_blocks.is_none() {
        return incremental;
    }
    let Some(last) = messages.iter().rposition(|each| each.meta.cache_breakpoint) else {
        return incremental;
    };
    if last < index {
        return incremental;
    }
    let blocks: u32 = messages[index..=last]
        .iter()
        .map(|each| each.meta.cache_blocks.unwrap_or(1))
        .fold(0, u32::saturating_add);
    if blocks <= CACHE_LOOKBACK_BLOCKS {
        return incremental;
    }
    let from = messages[..index]
        .iter()
        .rposition(|each| each.meta.cache_breakpoint)
        .map_or(0, |breakpoint| breakpoint + 1);
    // The rewritten message itself is priced by `forfeited`, as before.
    let rewritten = tokens(&messages[from..index]).saturating_add(incremental.0);
    (rewritten, true)
}

/// What the provider bills for `message`: its text as it stands, plus what the
/// walker saw it carry outside any text slot.
pub(super) fn billed_tokens(message: &Message) -> u32 {
    count_tokens(&message.content, &message.role).saturating_add(message.meta.unseen_tokens)
}

/// Is shipping this message whole worth it, to stop re-eliding a fragment the
/// model has already fetched back?
///
/// Two costs, and they are different shapes. `forfeited` is the compression
/// given up on *every later turn*, weighed against `protected`, the fetched
/// fragment it saves — that is [`KEEP_INLINE_MAX_FORFEIT`]. `break_cost` is the
/// prompt behind this message, re-read *once* because promoting rewrites the
/// prefix there — and what repays that is how often the fragment would
/// otherwise be fetched again, which is `fetches`.
///
/// **Size is not frequency, and the rule used to confuse them.** Requiring
/// `break_cost ≤ protected × 8` compared a prompt against a fragment and let
/// the answer depend on how big the fragment happened to be: for the ~300-token
/// fragments these runs produce it permitted about one round's worth of break
/// while claiming eight, and for a 4,500-token one it permitted twelve.
/// Measured 2026-10-08, that rule refused seventeen promotions on one OpenAI
/// run whose handles were then fetched four, four, three and two more times —
/// nine avoidable rounds, $0.35, against $0.25 to promote.
pub(super) fn keeping_it_inline_is_worth_it(
    forfeited: u32,
    protected: u32,
    break_cost: u32,
    whole: u32,
    fetches: u32,
    pricing: impl Into<CachePricing>,
) -> bool {
    if protected == 0 {
        return false;
    }
    if forfeited > protected.saturating_mul(KEEP_INLINE_MAX_FORFEIT) {
        return false;
    }
    // Nothing behind this message, so no cached byte moves and there is nothing
    // to repay. The live tail is the common case and must stay free, or nothing
    // would ever be promotable.
    if break_cost == 0 || whole == 0 {
        return true;
    }
    // Worth it once the fragment has been asked for as many times as the
    // rewrite costs rounds.
    u64::from(fetches) >= fetches_to_repay_a_break(break_cost, whole, pricing)
}
