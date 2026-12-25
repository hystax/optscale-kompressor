//! Which fragments a request keeps inline.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use kompressor_core::auth::Identity;
use kompressor_engine::estimate_tokens;
use kompressor_engine::messages::{Message, MessageContent};
use kompressor_engine::refs::{HANDLE_WIDTH, REF_PREFIX, RefId, refs_in};

use crate::ProxyState;

// Only multiple blocks need a joined allocation.
fn message_text(message: &Message) -> Cow<'_, str> {
    match &message.content {
        MessageContent::Text(text) => Cow::Borrowed(text),
        MessageContent::Blocks(slots) if slots.len() == 1 => Cow::Borrowed(&slots[0].text),
        other => Cow::Owned(other.joined_text()),
    }
}

/// How many markers one request may promote by relevance.
///
/// A bound, not a tuning knob. The scan reads a fragment per candidate, and a
/// request that has elided a hundred things should not turn into a hundred
/// store reads and a hundred expansions because one word matched.
const WANTED_PER_REQUEST: usize = 4;

/// Trim the inline set to what a request can afford to carry.
///
/// The engine's own guard asks whether one message is worth keeping whole. It
/// prices a single turn and commits to every remaining one, which is a question
/// it cannot answer locally: measured across four runs of one terminal-bench
/// task, keeping two messages inline looked like a 2.4x forfeit-to-protected
/// ratio when it was decided and cost 80.7x over the 34 turns it then applied
/// to -- and the per-message guard still had roughly 13x headroom, so nothing
/// in that path would ever have stopped it. This bounds the *set* instead: the
/// forfeit for a turn cannot exceed `keep_inline_max_percent` of what the
/// engine looked at, however many individually-reasonable decisions produced
/// it.
///
/// **Admission is in promotion order and never revoked**, which is the whole
/// reason this trims the tail rather than, say, dropping the largest. The set
/// grows and the context it is measured against grows, so a fragment admitted
/// once stays admitted; evicting one would put a handle back where inline text
/// used to be, rewrite the prefix, and cost the provider cache everything after
/// it -- paying the §12.10 price to save a fraction of it.
pub(super) fn affordable_inline(
    messages: &[Message],
    candidates: Vec<RefId>,
    compressible: u32,
    max_percent: u32,
    // The fragment's own size, passed in rather than looked up here, so the
    // decision can be tested without a store behind it.
    protected_for: impl Fn(&RefId) -> u32,
) -> Vec<RefId> {
    if candidates.is_empty() {
        return candidates;
    }
    // `max_percent == 0` turns the *ceiling* off, not the break check below it.
    // Those answer different questions and an operator disabling one must not
    // silently disable the other -- which an early return here did, and a test
    // written to isolate the break check found it.
    let ceiling = if max_percent == 0 {
        u32::MAX
    } else {
        (compressible as u64 * max_percent as u64 / 100) as u32
    };
    // Priced by the message that would be shipped whole, not by the fragment
    // inside it. The fragment is what is *protected*; the message is what is
    // *given up*, and they are not close -- in the run this was built for, two
    // messages of 3,958 tokens were kept to protect 834 tokens of fragment, so
    // pricing the fragment would have set a ceiling nearly five times looser
    // than it reads. Charging for the protection rather than the cost is the
    // same mistake the per-message guard makes about time, in a second
    // dimension.
    // Two filters, and they answer different questions. This one is per
    // candidate and one-off: is the prefix rewrite this promotion causes worth
    // the fragment it protects? The ceiling below is about the set as a whole
    // and recurs every turn.
    let costs = inline_costs(messages, &candidates);
    let mut unaffordable = 0usize;
    let priced: Vec<(RefId, u32)> = candidates
        .into_iter()
        .filter_map(|id| {
            let (forfeited, break_cost) = costs.get(&id).copied().unwrap_or_default();
            // A fragment already shipping inline has no marker to replace, so
            // there is no break to pay and nothing to refuse -- re-deciding it
            // every turn is what would churn the prefix.
            if break_cost == 0 {
                return Some((id, forfeited));
            }
            let protected = protected_for(&id);
            let payback = protected.saturating_mul(KEEP_INLINE_BREAK_PAYBACK_FETCHES);
            if break_cost > payback {
                tracing::warn!(
                    handle = %id,
                    break_cost,
                    protected,
                    payback,
                    "not promoting: the prefix rewrite costs more than the \
                     fragment can pay back, so the model may ask for it again"
                );
                unaffordable += 1;
                return None;
            }
            Some((id, forfeited))
        })
        .collect();
    let (kept, refused, spent) = inline_set_under_ceiling(&priced, ceiling);
    let refused = refused + unaffordable;
    if refused > 0 {
        tracing::warn!(
            refused,
            kept = kept.len(),
            spent,
            ceiling,
            compressible,
            "the inline set is at its ceiling; fragments beyond it will be \
             elided again and may cost a retrieve round"
        );
    }
    kept
}

/// How many future fetches a promotion is allowed to bet on.
///
/// Promoting a fragment turns a marker the provider has already cached back
/// into full text, which rewrites the prompt at that message and costs a
/// re-read of everything after it -- once, at the fresh rate. The engine's own
/// guard cannot see this: it prices the compression forfeited on each later
/// turn and never the one-off break.
///
/// Measured on 2026-10-07 with both bodies captured. A fragment of **175
/// tokens** was promoted into a message sitting **17% into the prompt**, so 83%
/// of the prefix followed it: `cache_read` fell 18,816 -> 12,672 and **6,144
/// tokens** were re-read. Handles in the outgoing conversation went 11 -> 7 on
/// that turn, which is the promotion itself. Breaking even needed the model to
/// fetch that fragment **35 more times**.
///
/// This number is a **bet, not a measurement**, and it is the honest shape of
/// the problem: once a fragment is promoted nothing ever reveals whether it
/// would have been wanted again, so the saving side is unobservable by
/// construction. Eight says we will spend a break worth up to eight further
/// fetches and no more. It refuses the case above by a wide margin and leaves
/// alone the promotions that cost little -- a message near the end of the
/// prompt has almost nothing after it, so its break is small whatever the
/// fragment is worth.
const KEEP_INLINE_BREAK_PAYBACK_FETCHES: u32 = 8;

/// What keeping each handle inline costs: the message that would ship whole, and the
/// prompt that sits behind it.
///
/// Zero when no message in this request carries the handle, which is the right
/// answer rather than a missing one -- a fragment that is not here forfeits
/// nothing by being on the list, and dropping it would churn the set for no
/// saving.
///
/// The second figure is the cache break: every token after the carrying message
/// is re-read at full price on the turn the promotion lands, because the bytes
/// at that position changed. Only the *first* message carrying the handle
/// counts, since that is where the prefix stops matching.
fn inline_costs(messages: &[Message], candidates: &[RefId]) -> HashMap<RefId, (u32, u32)> {
    let mut remaining: HashSet<_> = candidates.iter().copied().collect();
    let mut costs = HashMap::new();
    let mut carriers = Vec::new();
    let mut suffix = Vec::new();
    for message in messages {
        let text = message_text(message);
        // A bare handle counts here too. Keep its earliest occurrence only.
        if !remaining.is_empty() {
            for (start, _) in text.match_indices(REF_PREFIX) {
                if let Some(id) = text
                    .get(start..start + REF_PREFIX.len() + HANDLE_WIDTH)
                    .and_then(RefId::parse)
                    && remaining.remove(&id)
                {
                    carriers.push((id, suffix.len()));
                }
            }
        }
        if !carriers.is_empty() {
            // Retrieval pricing uses the unauthored rate.
            suffix.push(estimate_tokens(&text, ""));
        }
    }
    let mut after = 0u32;
    for (i, cost) in suffix.into_iter().enumerate().rev() {
        while let Some(&(id, at)) = carriers.last()
            && at == i
        {
            carriers.pop();
            costs.insert(id, (cost, after));
        }
        after = after.saturating_add(cost);
    }
    costs
}

/// Take candidates in order while they fit, and say how many did not.
///
/// Split out from [`affordable_inline`] so the admission rule can be tested
/// without a store behind it. In order and never reordered: see that function
/// for why the tail is what gives way.
pub(super) fn inline_set_under_ceiling(
    priced: &[(RefId, u32)],
    ceiling: u32,
) -> (Vec<RefId>, usize, u32) {
    let mut spent = 0u32;
    let mut kept = Vec::with_capacity(priced.len());
    let mut refused = 0usize;
    for (id, cost) in priced {
        if spent.saturating_add(*cost) > ceiling {
            refused += 1;
            continue;
        }
        spent = spent.saturating_add(*cost);
        kept.push(*id);
    }
    (kept, refused, spent)
}

/// Shortest word that may count as a match.
///
/// Three letters and under are `the`, `and`, `src`, `log` — present in almost
/// any fragment, and matching on them expands everything. Measured against the
/// alternative in headroom, where an unscoped proactive expansion turned a
/// 127-character message into 27,722 characters of someone else's tool output.
const SHORTEST_WORD: usize = 4;

/// How many distinct words must appear in both the query and the fragment.
const WORDS_IN_COMMON: usize = 2;

/// Distinct search words shared by all fragment checks in one request.
///
/// Deliberately crude: distinct lowercase words of at least [`SHORTEST_WORD`]
/// characters, present in both. The cost of a false positive is one message
/// shipped whole; the cost of a false negative is the model not getting content
/// it asked about, which on a websocket it cannot then fetch. Erring towards
/// expansion is the right asymmetry here, but only just — hence two words
/// rather than one.
pub(crate) struct QueryWords(HashSet<String>);

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= SHORTEST_WORD)
        .map(str::to_lowercase)
}

impl QueryWords {
    pub(crate) fn new(query: &str) -> Option<Self> {
        let asked: HashSet<_> = words(query).collect();
        (asked.len() >= WORDS_IN_COMMON).then_some(Self(asked))
    }

    pub(crate) fn matches(&self, fragment: &str) -> bool {
        let mut common = HashSet::new();
        words(fragment).any(|word| {
            self.0.contains(&word) && common.insert(word) && common.len() >= WORDS_IN_COMMON
        })
    }
}

#[cfg(test)]
pub(crate) fn query_is_about(query: &str, fragment: &str) -> bool {
    QueryWords::new(query).is_some_and(|words| words.matches(fragment))
}

/// Handles this request carries that the newest user message seems to be about.
///
/// # Why this exists
///
/// Over HTTP a model that meets a marker it needs calls `optscale_kompressor_retrieve`
/// and the proxy answers it inside the round trip. Over a relayed websocket
/// there is no such path: the turn is a live event stream, the tool is
/// deliberately not injected, and a marker the model cannot resolve is simply
/// content it has lost. This is the recovery path for transports that have no
/// other one — decide on the way *in* that a fragment is wanted, and ship it
/// whole instead of eliding it again.
///
/// # What bounds it
///
/// Only markers **present in this request** are considered. That is the lesson
/// from headroom's equivalent feature, where a tracker of every compression the
/// process had made expanded one agent's tool output into a teammate's prompt:
/// a 127-character message reached the model as 27,722 characters. A fragment
/// this conversation never received was never context it lost.
///
/// Promotion is sticky, by design. A query-driven expansion that came and went
/// with the wording of each turn would rewrite the prefix back and forth; once
/// a fragment is wanted it stays inline, exactly as a twice-fetched one does.
/// The engine's own cost guard still applies, so a tiny fragment cannot drag a
/// huge message inline.
pub(super) fn wanted_fragments(
    state: &ProxyState,
    identity: &Identity,
    conversation: Option<u64>,
    messages: &[Message],
) -> Vec<(RefId, u32)> {
    let Some(conversation) = conversation else {
        return Vec::new();
    };
    // The newest user text is the query: it is what the model is answering now.
    let Some(query) = messages
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .map(message_text)
    else {
        return Vec::new();
    };
    if query.is_empty() {
        return Vec::new();
    }

    let already = state.prefixes.retrieved(Some(conversation));
    let wanted = matching_fragments(messages, &query, &already, |id| {
        state.core.peek(identity, id)
    });
    if !wanted.is_empty() {
        tracing::debug!(
            count = wanted.len(),
            "keeping fragments inline because this turn appears to ask about them"
        );
        let ids: Vec<_> = wanted.iter().map(|&(id, _)| id).collect();
        state.prefixes.record_wanted(conversation, &ids);
    }
    wanted
}

// A marker can recur across turns. Read it once even when absent or unrelated,
// and keep the price of every match for the subsequent admission check.
fn matching_fragments(
    messages: &[Message],
    query: &str,
    already: &[RefId],
    mut peek: impl FnMut(&RefId) -> Option<String>,
) -> Vec<(RefId, u32)> {
    let mut seen: HashSet<_> = already.iter().copied().collect();
    let mut candidates = messages
        .iter()
        .flat_map(|message| refs_in(&message_text(message)))
        .filter(|id| seen.insert(*id))
        .peekable();
    // A large user turn with no markers needs no vocabulary at all.
    if candidates.peek().is_none() {
        return Vec::new();
    }
    let Some(query) = QueryWords::new(query) else {
        return Vec::new();
    };
    candidates
        .filter_map(|id| {
            let fragment = peek(&id)?;
            query
                .matches(&fragment)
                .then(|| (id, estimate_tokens(&fragment, "")))
        })
        .take(WANTED_PER_REQUEST)
        .collect()
}

#[cfg(test)]
#[path = "inline_tests.rs"]
mod tests;
