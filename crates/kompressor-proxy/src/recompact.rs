//! What a conversation's cold turns decided, kept so every later turn sends
//! the same bytes.
//!
//! A request that arrives after the provider's cache entry has lapsed is
//! written to the cache again at the write price whatever it contains. That
//! makes it the one turn on which rewriting the whole conversation is free,
//! and `proxy.cold_recompact` uses it: the freeze is lifted for good
//! ([`crate::prefixcache::PrefixTracker::lower_floor`]) and the read lifecycle
//! is allowed to decide.
//!
//! The first half needs nothing remembered. Ordinary compression is a function
//! of a message alone, so a conversation with no freeze compresses to the same
//! bytes on every turn. The second half does. Replacing a read as stale needs
//! a *later* write, so left to itself the lifecycle would decide again on the
//! next, warm turn — and replace a read the provider has just cached whole.
//! So the decision is taken on the cold turn, recorded here by
//! [`kompressor_engine::messages::read_key`], and replayed: on a warm turn the
//! engine replaces exactly the reads this ledger names and looks no further.
//!
//! # What is not kept
//!
//! The ledger lives in this process, beside the freeze watermark it depends
//! on. A restart loses both, and the conversation's next turn then freezes and
//! sends messages the provider holds compressed: one lost prefix, the price a
//! restart already has under `frozen_prefix = "first_seen"`. Nothing is
//! unrecoverable — a replaced read's content is retained behind its handle
//! like any other fragment.
//!
//! # One recompaction at a time
//!
//! Deciding and sending are apart: the decision is taken as a request
//! arrives, the body is compressed across an `await`, and only a body certain
//! to go upstream commits. Two requests of one conversation arriving together
//! would both find it cold and both decide. So the decision *reserves* the
//! conversation (`Recompact::reserve`) under the same lock that reads its
//! state, and the reservation is held — released if the request ends up
//! sending something else, kept if it commits — until the provider answers a
//! request that was sent after the recompaction. Requests are told apart by a
//! ticket taken as each arrives (`Recompact::ticket`): an answer to one that
//! arrived before the recompacting request describes the prefix as it was,
//! settles nothing, and is not evidence about the prefix as it now is
//! (`Recompact::predates`).
//!
//! # A wrong prediction
//!
//! `cold_recompact = "predicted"` acts on an inference, and a wrong one
//! rewrites a prefix the provider was still holding. Each is counted when the
//! provider's answer shows it — a recompacted turn that read from cache after
//! all — and [`MAX_WRONG`] within [`WINDOW`] switch prediction off for the
//! life of the process.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kompressor_engine::read_lifecycle::ReadDecision;

/// Conversations remembered, the same bound the prefix tracker keeps.
const REMEMBER: usize = 4096;
/// Wrong predictions tolerated inside [`WINDOW`].
pub const MAX_WRONG: usize = 3;
/// The window they are counted over.
pub const WINDOW: Duration = Duration::from_secs(3600);

/// Why a turn was recompacted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cold {
    /// The provider's last answer read nothing and wrote nothing.
    Observed,
    /// The request arrived after the cache lifetime its predecessor asked for.
    Predicted,
}

impl Cold {
    pub fn as_str(self) -> &'static str {
        match self {
            Cold::Observed => "observed",
            Cold::Predicted => "predicted",
        }
    }
}

#[derive(Default)]
struct Ledger {
    at: Option<Instant>,
    /// What was decided about each read, by `read_key`.
    reads: BTreeMap<u64, ReadDecision>,
    /// How many cold turns have been recompacted.
    epoch: u32,
    /// A request is recompacting this conversation, or has, and the provider
    /// has not yet answered it or a later request with usage. Until it does,
    /// what it reported before says nothing about the prefix it now holds.
    hold: Option<Hold>,
    /// The ticket of the last recompaction that went upstream. A request
    /// with a lower one was prepared against the prefix before it.
    recompacted_at: u64,
}

/// One request's claim on a conversation's recompaction.
#[derive(Clone, Copy)]
struct Hold {
    /// The ticket of the request that reserved it.
    ticket: u64,
    /// Whether its recompaction went upstream. Until it has, the claim is a
    /// reservation, and is dropped if the request sends something else.
    committed: bool,
}

/// A conversation reserved for one request's recompaction.
///
/// Dropped without [`Self::commit`] — the request declined, failed to encode
/// its rewrite, or was abandoned by its client mid-compression — it lets go
/// of the conversation, so no path out of a request leaves one reserved for
/// a recompaction that never went upstream.
pub(crate) struct Reservation {
    state: std::sync::Arc<Recompact>,
    conversation: u64,
    ticket: u64,
    committed: bool,
}

impl Reservation {
    /// The recompaction went upstream: what it decided joins the ledger, and
    /// the conversation stays held until the provider answers. Returns how
    /// many reads the ledger now holds.
    pub(crate) fn commit(mut self, decided: &[(u64, ReadDecision)]) -> usize {
        self.committed = true;
        self.state.commit(self.conversation, self.ticket, decided)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.committed {
            self.state.release(self.conversation, self.ticket);
        }
    }
}

/// Every conversation's ledger, and the record of predictions gone wrong.
#[derive(Default)]
pub struct Recompact {
    ledgers: Mutex<HashMap<u64, Ledger>>,
    wrong: Mutex<VecDeque<Instant>>,
    disabled: AtomicBool,
    wrong_total: AtomicU64,
    /// The last ticket handed out.
    tickets: AtomicU64,
}

impl Recompact {
    /// What this conversation has decided about its reads. Empty, not absent,
    /// for one that has decided nothing: the engine is in ledger mode either
    /// way.
    pub(crate) fn reads(&self, conversation: u64) -> BTreeMap<u64, ReadDecision> {
        let Ok(mut ledgers) = self.ledgers.lock() else {
            return BTreeMap::new();
        };
        match ledgers.get_mut(&conversation) {
            Some(ledger) => {
                // Refreshed on every use. The freeze this ledger goes with is
                // lowered for as long as the conversation is remembered; a
                // ledger evicted while the conversation is still under way
                // would leave every read it rewrote to go out whole again,
                // inside a live prefix.
                ledger.at = Some(Instant::now());
                ledger.reads.clone()
            }
            None => BTreeMap::new(),
        }
    }

    /// How many reads the ledger would hold after `decided` joined it.
    pub(crate) fn would_hold(&self, conversation: u64, decided: &[(u64, ReadDecision)]) -> usize {
        let Ok(ledgers) = self.ledgers.lock() else {
            return decided.len();
        };
        let held = ledgers.get(&conversation);
        held.map_or(0, |ledger| ledger.reads.len())
            + decided
                .iter()
                .filter(|(key, _)| held.is_none_or(|ledger| !ledger.reads.contains_key(key)))
                .count()
    }

    /// A ticket for one arriving request, higher than every one before it.
    /// Taken before the request decides anything, so that tickets order
    /// requests by what they could have known.
    pub(crate) fn ticket(&self) -> u64 {
        self.tickets.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Whether a recompaction of the conversation is being prepared or is
    /// still unanswered.
    ///
    /// While one is, the conversation is not cold again whatever the tracker's
    /// older evidence says: the turn after a recompaction whose response
    /// carried no usage — a client that hung up, an upstream error — would
    /// otherwise be recompacted a second time, deciding afresh over messages
    /// the provider may just have cached. A second request in flight beside
    /// the first is held off the same way, from the moment the first decides.
    pub(crate) fn unsettled(&self, conversation: u64) -> bool {
        self.ledgers
            .lock()
            .ok()
            .is_some_and(|ledgers| ledgers.get(&conversation).is_some_and(|l| l.hold.is_some()))
    }

    /// Claim the conversation for the request holding `ticket`, which has
    /// found it cold and is about to recompact it. `None` when another
    /// request already has: checked and taken under one lock, so of two
    /// requests arriving together exactly one recompacts.
    pub(crate) fn reserve(
        self: &std::sync::Arc<Self>,
        conversation: u64,
        ticket: u64,
    ) -> Option<Reservation> {
        let mut ledgers = self.ledgers.lock().ok()?;
        Self::make_room(&mut ledgers, conversation);
        let ledger = ledgers.entry(conversation).or_default();
        if ledger.hold.is_some() {
            return None;
        }
        ledger.at = Some(Instant::now());
        ledger.hold = Some(Hold {
            ticket,
            committed: false,
        });
        Some(Reservation {
            state: self.clone(),
            conversation,
            ticket,
            committed: false,
        })
    }

    /// Let go of a reservation whose recompaction did not go upstream.
    fn release(&self, conversation: u64, ticket: u64) {
        let Ok(mut ledgers) = self.ledgers.lock() else {
            return;
        };
        let Some(ledger) = ledgers.get_mut(&conversation) else {
            return;
        };
        if ledger
            .hold
            .is_some_and(|hold| hold.ticket == ticket && !hold.committed)
        {
            ledger.hold = None;
            // A conversation that has never been recompacted keeps no ledger.
            if ledger.epoch == 0 {
                ledgers.remove(&conversation);
            }
        }
    }

    /// The provider has answered the request holding `ticket` with usage.
    /// If that request was sent no earlier than the conversation's
    /// recompaction, what the tracker now holds describes the recompacted
    /// prefix and the hold ends. An answer to an older request — one still in
    /// flight when the recompaction went out — ends nothing.
    pub(crate) fn settled(&self, conversation: u64, ticket: u64) {
        if let Ok(mut ledgers) = self.ledgers.lock()
            && let Some(ledger) = ledgers.get_mut(&conversation)
            && ledger
                .hold
                .is_some_and(|hold| hold.committed && ticket >= hold.ticket)
        {
            ledger.hold = None;
        }
    }

    /// Whether the request holding `ticket` arrived before the conversation's
    /// last recompaction went upstream. What the provider reports for such a
    /// request is about the prefix that recompaction replaced.
    pub(crate) fn predates(&self, conversation: u64, ticket: u64) -> bool {
        self.ledgers.lock().ok().is_some_and(|ledgers| {
            ledgers
                .get(&conversation)
                .is_some_and(|ledger| ticket < ledger.recompacted_at)
        })
    }

    /// Evict the ledger idle longest when the table is full and
    /// `conversation` is not in it.
    fn make_room(ledgers: &mut HashMap<u64, Ledger>, conversation: u64) {
        if ledgers.len() >= REMEMBER
            && !ledgers.contains_key(&conversation)
            && let Some(oldest) = ledgers
                .iter()
                .min_by_key(|(_, ledger)| ledger.at)
                .map(|(key, _)| *key)
        {
            ledgers.remove(&oldest);
        }
    }

    /// Record a recompaction that went upstream: what it decided joins the
    /// ledger. Returns how many reads the ledger now holds.
    ///
    /// A decision is never taken back and only ever strengthened, so this
    /// adds, or replaces an entry with a stronger one. `decided` is the
    /// engine's whole answer for the turn, replays included.
    fn commit(&self, conversation: u64, ticket: u64, decided: &[(u64, ReadDecision)]) -> usize {
        let Ok(mut ledgers) = self.ledgers.lock() else {
            return 0;
        };
        Self::make_room(&mut ledgers, conversation);
        let ledger = ledgers.entry(conversation).or_default();
        ledger.at = Some(Instant::now());
        for (key, decision) in decided {
            ledger
                .reads
                .entry(*key)
                .and_modify(|held| *held = (*held).max(*decision))
                .or_insert(*decision);
        }
        ledger.epoch += 1;
        ledger.hold = Some(Hold {
            ticket,
            committed: true,
        });
        ledger.recompacted_at = ledger.recompacted_at.max(ticket);
        ledger.reads.len()
    }

    /// How many cold turns of this conversation have been recompacted.
    pub fn epoch(&self, conversation: u64) -> u32 {
        self.ledgers
            .lock()
            .ok()
            .and_then(|ledgers| ledgers.get(&conversation).map(|ledger| ledger.epoch))
            .unwrap_or(0)
    }

    /// Whether a lapse may still be predicted.
    pub fn predicting(&self) -> bool {
        !self.disabled.load(Ordering::Relaxed)
    }

    /// Predictions the provider's answer has contradicted, in all.
    pub fn wrong_predictions(&self) -> u64 {
        self.wrong_total.load(Ordering::Relaxed)
    }

    /// A predicted lapse turned out to be a live cache. Returns whether
    /// prediction is still on.
    pub(crate) fn wrong_prediction(&self) -> bool {
        self.wrong_at(Instant::now())
    }

    fn wrong_at(&self, now: Instant) -> bool {
        self.wrong_total.fetch_add(1, Ordering::Relaxed);
        let Ok(mut wrong) = self.wrong.lock() else {
            return self.predicting();
        };
        wrong.push_back(now);
        while wrong
            .front()
            .is_some_and(|at| now.duration_since(*at) > WINDOW)
        {
            wrong.pop_front();
        }
        if wrong.len() >= MAX_WRONG && !self.disabled.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                wrong = wrong.len(),
                window_s = WINDOW.as_secs(),
                "predicted cache lapses keep reading from cache; cold_recompact \
                 will act on the provider's own answer only, until restart"
            );
        }
        self.predicting()
    }

    /// Conversations holding a ledger. For tests and the Maintenance page.
    pub fn tracked(&self) -> usize {
        self.ledgers.lock().map_or(0, |ledgers| ledgers.len())
    }
}

#[cfg(test)]
#[path = "recompact_tests.rs"]
mod tests;
