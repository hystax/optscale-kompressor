//! Telling a live provider cache from a lapsed one.
//!
//! The engine already knows what to do with the answer: a frozen prefix is
//! protected while the provider is serving it at cache rates, and
//! `RequestOptions::effective_frozen` drops the freeze to zero once that
//! cache is gone. What it has never had is a caller able to tell the
//! difference, so `PrefixCache::Warm` was the only value ever constructed and
//! the cold path was dead code.
//!
//! # The asymmetry that decides everything here
//!
//! The two mistakes do not cost the same, and this module is shaped entirely
//! around that.
//!
//! * **Wrongly `Cold`** — the prefix *is* cached, the engine rewrites inside
//!   it, and the provider re-reads everything from the first changed byte at
//!   full price. On the workloads measured here the billed prompt is 90–100%
//!   cache reads, so this turns the cheapest part of a request into the most
//!   expensive one.
//! * **Wrongly `Warm`** — a saving goes unclaimed. Nothing breaks and nothing
//!   costs more than it did before this module existed.
//!
//! So this never *infers* cold. It reports cold only on evidence the proxy has
//! already seen with its own eyes: the provider told us, for this exact prefix,
//! that it read nothing from cache.
//!
//! # What identifies a conversation
//!
//! The learned opening of the conversation, fingerprinted inside its resolved
//! tenant, upstream, API-family and model namespace. Not a session header:
//! those are client-specific (`x-claude-code-session-id`, `prompt_cache_key`,
//! and whatever the next client invents), and a proxy that only works for
//! clients it has heard of is the failure the agent catalogue is written
//! against. The opening identifies the conversation while the namespace keeps
//! independent callers and provider/model routes from sharing its optimization
//! state.

mod floor;
mod identity;
mod pricing;
mod record;
mod retrieved;
mod ttl;

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kompressor_engine::messages::PrefixCache;
use kompressor_engine::refs::RefId;

use self::identity::Identities;
use self::retrieved::Fetched;

pub use identity::{fingerprint, identity_chain, identity_chain_in_scope, lineage_key};
pub use pricing::CachePrices;

/// How many distinct prefixes to remember.
///
/// Bounded because a busy proxy sees unboundedly many conversations and this
/// is an optimisation, not a ledger: forgetting one costs a `Warm` answer,
/// which is the safe one. Evicting the oldest keeps the working set of an
/// active session while letting yesterday's fall out.
const REMEMBER: usize = 4096;

/// What the last request on one prefix turned out to cost.
#[derive(Clone, Copy, Debug)]
struct Seen {
    at: Instant,
    /// Cache-read tokens the provider reported. `None` when the response
    /// carried no usage at all, which is not evidence of anything.
    cache_read: Option<u32>,
    /// Whether this prefix has ever been served from cache.
    ///
    /// Without it, zero reads cannot be told apart from a prefix that was never
    /// cached in the first place — and the first turn of every conversation
    /// reads zero by construction. Sticky once true: a prefix that was warm
    /// stays capable of having lapsed.
    was_warm: bool,
    /// How far the provider's cache reached when this proxy first saw the
    /// conversation — see [`PrefixTracker::floor`]. `None` until asked.
    floor: Option<usize>,
    /// Retrieval rounds the turn that filed this entry spent.
    ///
    /// Kept only to suppress a false alarm. A retrieve turn sums usage across
    /// its two upstream calls, so its `cache_read` is inflated and the *next*
    /// turn appears to lose cache. That is accounting, not churn — it has been
    /// misread as churn twice — so a drop following a retrieve turn is not
    /// reported.
    rounds: u32,
    /// Whether this conversation has ever sat idle past the provider's
    /// five-minute cache TTL. Sticky: an agent that waited on a ten-minute
    /// test run once is the kind that does it again. What `CacheTtl::Adaptive`
    /// reads.
    idled_past_ttl: bool,
    /// The most messages a request under this identity has carried — what
    /// [`PrefixTracker::long_ttl`] reads to tell a conversation coming back
    /// from a pause from a new one that opens with the same bytes.
    most_messages: usize,
    /// Whether the response behind `cache_read` also wrote to the cache.
    ///
    /// A zero read that came with a write is a miss the provider has already
    /// repaired: it re-created the entry from the bytes this proxy just sent,
    /// so the next turn is served from cache again — and lifting the freeze
    /// would rewrite exactly the bytes it is about to read. Only a zero read
    /// with no write leaves nothing cached to protect. Anthropic reports
    /// writes; OpenAI does not, so this stays false there and its zero reads
    /// keep meaning what they did.
    rewritten: bool,
    /// How much of the conversation's first request the provider held in its
    /// cache once it had answered: what it read plus what it wrote. See
    /// [`PrefixTracker::opened_with`]. `None` until that answer arrives.
    opened_with: Option<u32>,
}

/// Which conversation, under which model, last sent one history.
#[derive(Clone, Debug)]
struct Lineage {
    fingerprint: u64,
    model: String,
    at: Instant,
}

/// Remembers, per frozen prefix, whether the provider last served it from cache.
#[derive(Debug)]
pub struct PrefixTracker {
    /// Billed prompt tokens and the part of them served from cache, summed
    /// over every request this process has seen usage for.
    ///
    /// The engine prices a prefix rewrite against what a retrieve round costs,
    /// and a round is the whole prompt at the *blended* rate — mostly cached,
    /// but paying the fresh rate on whatever is not. That blend is a property
    /// of the traffic, not of the code, and assuming it away is what made the
    /// first version of the rule ask for 35% more demands than the economics
    /// required. Measured rather than assumed, and process-wide rather than
    /// per-conversation: it is a rate, and the two conversations in a run are
    /// the same workload against the same provider.
    ///
    /// Cache reads, the whole billed prompt, and the part of it the provider
    /// billed as a cache *write* — which only Anthropic reports, and which
    /// prices a rewrite above a plain miss.
    billed: Mutex<(u64, u64, u64)>,
    seen: Mutex<HashMap<u64, Seen>>,
    /// Openings already seen, so a later turn is recognised as the same
    /// conversation rather than hashed into a new one.
    ids: Mutex<Identities>,
    /// The conversation and model that last sent each history, keyed by that
    /// history's identity chain WITHOUT the model in scope. What
    /// [`Self::floor_for`] reads to recognise one conversation carried on
    /// under another model. Bounded like `seen`.
    lineages: Mutex<HashMap<u64, Lineage>>,
    /// Handles the model has fetched back, per conversation.
    ///
    /// Bounded twice over: at most [`RETRIEVED_PER_CONVERSATION`] handles for
    /// one conversation and [`RETRIEVED_CONVERSATIONS`] conversations in all,
    /// because this is keyed by something a caller controls and an unbounded
    /// map keyed by caller input is a memory leak with extra steps.
    retrieved: Mutex<HashMap<u64, HashMap<RefId, Fetched>>>,
    /// Client requests seen per conversation, so a fetch can be placed in time.
    /// Bounded like `retrieved`, and for the same reason.
    turns: Mutex<HashMap<u64, u64>>,
    /// Extra idle time per conversation, set only by
    /// [`PrefixTracker::age_for_test`]. Empty outside tests.
    aged: Mutex<HashMap<u64, Duration>>,
    /// How far this tracker's clock runs ahead of the machine's, in
    /// milliseconds. Moved only by [`PrefixTracker::advance_clock_for_test`];
    /// zero outside tests.
    ahead_ms: std::sync::atomic::AtomicU64,
    /// Age past which a prefix is assumed lapsed. Zero disables the age rule
    /// and leaves only observed evidence, which is the shipped default: a TTL
    /// is a guess about someone else's eviction policy, and guessing `Cold` is
    /// the expensive mistake.
    ttl: Duration,
}

impl PrefixTracker {
    pub fn new(ttl: Duration) -> PrefixTracker {
        PrefixTracker {
            billed: Mutex::new((0, 0, 0)),
            seen: Mutex::new(HashMap::new()),
            ids: Mutex::new(Identities::default()),
            lineages: Mutex::new(HashMap::new()),
            retrieved: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            aged: Mutex::new(HashMap::new()),
            ahead_ms: std::sync::atomic::AtomicU64::new(0),
            ttl,
        }
    }

    /// The time every idle measurement here is taken against: the machine's
    /// clock, plus whatever a replay has moved this tracker's ahead by.
    fn now(&self) -> Instant {
        Instant::now()
            + Duration::from_millis(self.ahead_ms.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// How long ago `at` — a time this tracker stamped — was, on its clock.
    fn since(&self, at: Instant) -> Duration {
        self.now().saturating_duration_since(at)
    }

    /// Move this tracker's clock forward by `by`, for every conversation.
    ///
    /// For a replay, which plays hours of captured traffic in seconds: the
    /// provider it simulates expires entries on the capture's clock, and a
    /// proxy left on the machine's would never see the pauses that expired
    /// them — so the adaptive TTL would never switch and no lapse would ever
    /// be predicted, whatever the settings under test. Nothing in the proxy
    /// calls it.
    #[doc(hidden)]
    pub fn advance_clock_for_test(&self, by: Duration) {
        self.ahead_ms.fetch_add(
            u64::try_from(by.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Is the prefix this request froze still being served from cache?
    ///
    /// `Warm` whenever there is no evidence — a prefix never seen before, a
    /// previous response that reported no usage, a poisoned lock.
    pub fn state(&self, fingerprint: u64) -> PrefixCache {
        let Ok(seen) = self.seen.lock() else {
            return PrefixCache::Warm;
        };
        let Some(entry) = seen.get(&fingerprint) else {
            // First time. The provider may well have this cached from a
            // request that did not come through us.
            return PrefixCache::Warm;
        };
        // Zero reads mean "lapsed" only for a prefix that was once served from
        // cache. On a conversation's FIRST turn the provider reads nothing
        // because nothing is cached yet — it is busy *creating* the entry — and
        // reading that as a lapse inverts the feature: the next turn lifts the
        // whole freeze and rewrites the prefix that was just written.
        //
        // Measured on a Claude Code subscription session. Turn one reported
        // `cache_read = 0` alongside `cache_creation = 22,363`, the tracker
        // said `Cold`, turn three ran with `frozen_messages = 0` and the
        // provider served only 14,176 of the 22,363 it held — 8,187 tokens
        // re-read at full price. Turn four went back to `frozen_messages = 2`
        // the moment a nonzero read was observed, which is what showed this to
        // be the per-turn cache state rather than the monotonic watermark.
        if !entry.was_warm {
            return PrefixCache::Warm;
        }
        // The provider's own answer, and the only signal that is evidence
        // rather than inference: it was asked to serve this prefix and read
        // nothing from cache — and did not cache it again either. A zero read
        // beside a write is a lapse already repaired; see `Seen::rewritten`.
        if entry.cache_read == Some(0) && !entry.rewritten {
            return PrefixCache::Cold;
        }
        if !self.ttl.is_zero() && self.since(entry.at) > self.ttl {
            return PrefixCache::Cold;
        }
        PrefixCache::Warm
    }
}

impl PrefixTracker {
    /// Have [`Self::predicted_cold`] read this conversation as idle for `by`
    /// longer than it has been. Zero undoes it.
    ///
    /// For tests, which cannot wait out a five-minute cache lifetime and
    /// cannot move an `Instant` backwards on a machine that booted a minute
    /// ago. Nothing in the proxy calls it.
    #[doc(hidden)]
    pub fn age_for_test(&self, fingerprint: u64, by: Duration) {
        if let Ok(mut aged) = self.aged.lock() {
            if by.is_zero() {
                aged.remove(&fingerprint);
            } else {
                aged.insert(fingerprint, by);
            }
        }
    }

    /// How many distinct conversations are remembered.
    ///
    /// The observable that says whether the key is stable: an agent loop is
    /// one conversation, so a run that files a new entry every turn has a
    /// fingerprint that moves with the prefix rather than identifying the
    /// conversation. Also the number to watch if the bound is ever reached.
    pub fn tracked(&self) -> usize {
        self.seen.lock().map(|seen| seen.len()).unwrap_or(0)
    }

    /// Of the conversations remembered, how many hold a frozen prefix and
    /// how many have been moved to one-hour entries: what a restart forgets,
    /// for the Maintenance page.
    pub fn held(&self) -> (usize, usize, usize) {
        self.seen
            .lock()
            .map(|seen| {
                (
                    seen.len(),
                    seen.values()
                        .filter(|entry| entry.floor.is_some_and(|floor| floor > 0))
                        .count(),
                    seen.values().filter(|entry| entry.idled_past_ttl).count(),
                )
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests;
