//! Which conversation a request belongs to.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use super::{PrefixTracker, REMEMBER};

/// How many opening messages the identity chain covers.
///
/// Bounds two things at once: the hashing done per request, and how much
/// boilerplate two conversations may share before they are told apart. A
/// conversation is recognised by what it OPENED with, so this never needs to
/// reach the end of a long history.
const IDENTITY_DEPTH: usize = 64;

/// What a conversation's opening prefix maps to.
#[derive(Clone, Copy, Debug)]
struct Identity {
    id: u64,
    at: Instant,
}

/// Conversation identities, learned rather than derived.
///
/// Keyed by `(length, chain hash at that length)`: the resolved namespace and
/// exact content of the first `length` messages. `lengths` refcounts which
/// lengths are registered, so a lookup probes only those rather than every
/// depth.
#[derive(Debug, Default)]
pub(super) struct Identities {
    by_prefix: HashMap<(usize, u64), Identity>,
    lengths: BTreeMap<usize, usize>,
    /// The longest history each conversation has sent, as its identity
    /// chain. What [`PrefixTracker::identify`] checks a match against: a
    /// request that departs from it is another conversation that opened the
    /// same way.
    pub(super) history: HashMap<u64, (Vec<u64>, Instant)>,
    /// How many conversations have been told apart by [`Self::reopening`];
    /// mixed into the identity each one gets, since its opening hash is
    /// already the identity of the conversation it opened like.
    reopened: u64,
}

/// How far from the end of a conversation's history a request may differ and
/// still be that conversation.
///
/// A later turn appends, so a departure is almost always another conversation.
/// Measured on the 89-task gate run, comparing message text the way the chain
/// does: one request in 958 rewrote its own history, two messages from the
/// end. Three attempts of one Harbor task, by contrast, open identically and
/// part after their second message, which merged them into one conversation
/// that shared a cache-lifetime flag, a freeze watermark and a fetch history.
const TAIL_REWRITE: usize = 2;

impl Identities {
    /// Note `chain` as `id`'s history when it extends, or rewrites the tail
    /// of, the longest one seen; a shorter replay of it changes nothing.
    fn extend(&mut self, id: u64, chain: &[u64]) {
        if self.history.len() >= REMEMBER
            && !self.history.contains_key(&id)
            && let Some(&oldest) = self
                .history
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(id, _)| id)
        {
            self.history.remove(&oldest);
        }
        let entry = self
            .history
            .entry(id)
            .or_insert_with(|| (Vec::new(), Instant::now()));
        if chain.len() >= entry.0.len() {
            entry.0 = chain.to_vec();
        }
        entry.1 = Instant::now();
    }

    /// Where `chain` parts from `id`'s history, when it parts too early to be
    /// a rewrite of its tail. `None` for an extension, a replay of an earlier
    /// turn, a tail rewrite, or a conversation with no history on record.
    fn departure(&self, id: u64, chain: &[u64]) -> Option<usize> {
        let (history, _) = self.history.get(&id)?;
        let common = history
            .iter()
            .zip(chain)
            .take_while(|(a, b)| a == b)
            .count();
        (common < chain.len() && common + TAIL_REWRITE < history.len()).then_some(common)
    }

    /// Where to re-anchor `id` when `chain` replays its history from the
    /// start but stops well short of it: another conversation that opened
    /// the same way and has not parted yet.
    ///
    /// A later turn appends, and a retry or tail rewrite reaches at most
    /// [`TAIL_REWRITE`] messages back, so a request that is only the opening
    /// of a long history is not that conversation's next turn. Measured on a
    /// 164-minute, 18-trial Harbor run: every one of the 16 requests that
    /// replayed a strict prefix of a known history was the first or second
    /// request of a fresh attempt at the same task, none a replay inside a
    /// running session. Filed under the earlier attempt, each one read as a
    /// cache loss of everything that attempt had cached (seven false
    /// warnings, 129k tokens), switched `cache_ttl = "adaptive"` to one-hour
    /// writes on the strength of the earlier attempt's idle gap, and moved
    /// its keep-warm target.
    ///
    /// The depth returned keeps [`TAIL_REWRITE`] in hand, so the earlier
    /// conversation is still recognised after rewriting its tail.
    fn reopening(&self, id: u64, chain: &[u64]) -> Option<(usize, u64)> {
        let (history, _) = self.history.get(&id)?;
        let replays = chain.len() <= history.len() && history[..chain.len()] == *chain;
        let depth = history.len() - TAIL_REWRITE.min(history.len());
        (replays && chain.len() < depth).then(|| (depth, history[depth - 1]))
    }

    /// How many prefixes are registered.
    #[cfg(test)]
    pub(super) fn registered(&self) -> usize {
        self.by_prefix.len()
    }

    pub(super) fn insert(&mut self, len: usize, hash: u64, id: u64) {
        if self.by_prefix.len() >= REMEMBER
            && let Some((&key, _)) = self.by_prefix.iter().min_by_key(|(_, entry)| entry.at)
        {
            self.by_prefix.remove(&key);
            if let Some(count) = self.lengths.get_mut(&key.0) {
                *count -= 1;
                if *count == 0 {
                    self.lengths.remove(&key.0);
                }
            }
        }
        if self
            .by_prefix
            .insert(
                (len, hash),
                Identity {
                    id,
                    at: Instant::now(),
                },
            )
            .is_none()
        {
            *self.lengths.entry(len).or_insert(0) += 1;
        }
    }
}

impl PrefixTracker {
    /// How far the provider's cache reached when this proxy first saw the
    /// conversation — the highest message index it must not touch.
    ///
    /// # Why the client's own marker is the wrong answer
    ///
    /// Claude Code puts a `cache_control` breakpoint on its **final** message,
    /// so the frozen floor derived from it is `max(i) + 1` — the whole
    /// conversation, including the messages that arrived on this very turn.
    /// Those are not cached. They are about to be. Measured across a 20-turn
    /// Harbor run, `frozen + opaque == messages_total` on every single turn:
    /// the floor described where the cache *would be after the request*, not
    /// where it was, and the engine was handed nothing it was allowed to move.
    ///
    /// The bytes between the previous turn's boundary and the new marker are
    /// in no cache entry at all, so compressing them cannot invalidate
    /// anything, and the prefix in front of them is untouched so every existing
    /// hit still lands.
    ///
    /// # Why it is a watermark and not "wherever the cache reached last turn"
    ///
    /// Because what the provider cached is *this proxy's output*, not the
    /// client's input. Compress message seven on turn five and the cache holds
    /// the compressed form; freeze it on turn six and the client's original
    /// bytes go out instead, missing the cache from that byte on and re-reading
    /// the rest at full price. So once the engine is allowed to touch an index
    /// it must keep being allowed to, and the floor may only ever fall.
    ///
    /// Held at the first `observed` value, which is what was genuinely cached
    /// before this proxy had written anything. A session the proxy sees from
    /// its first turn yields a floor of zero; one it joins mid-conversation
    /// keeps whatever the client had already established.
    ///
    /// Byte-stability across turns is what makes this safe, and it is a real
    /// property of the engine rather than an assumption:
    /// `a_message_compresses_the_same_however_much_follows_it` in
    /// `kompressor_engine::messages`, and handles are content-addressed, so the
    /// same message compresses to the same bytes on every turn.
    ///
    /// Which conversation is this, given the chain over its opening messages?
    ///
    /// A conversation cannot be identified by hashing a FIXED SELECTION of
    /// early messages, because agent harnesses open every conversation the
    /// same way. Hashing the first message put four unrelated Harbor tasks
    /// under one key; adding the first `user` message helped and was still not
    /// enough — measured on a 20-task run, 637 requests collapsed into five
    /// keys, and those same five keys reappeared in a later run with different
    /// tasks. A key that repeats across runs is naming the CLIENT.
    ///
    /// So the opening is LEARNED instead of derived. The first time a request
    /// is seen whose opening matches nothing known, its whole message list
    /// becomes that conversation's registered prefix. Every later turn extends
    /// that prefix — appending a turn never rewrites an earlier one — so it
    /// still matches, and two conversations are told apart at the first
    /// message where they actually differ rather than at a depth guessed in
    /// advance.
    ///
    /// Deepest match wins, so a conversation that opened inside another's
    /// preamble is still recognised as itself.
    ///
    /// Two conversations that open identically match one entry, and are told
    /// apart at the first request that departs from the history the entry's
    /// conversation has sent: that request is filed as a new conversation,
    /// registered at the message where the two part. Before that, a request
    /// that replays only the start of a much longer history is the later one
    /// opening (see `Identities::reopening`): it gets an identity of its own
    /// and the opening's key, and the earlier conversation is re-registered
    /// deeper in its own history. Only when the earlier history is itself no
    /// more than `TAIL_REWRITE` messages past the opening are the two still
    /// filed together until they part.
    ///
    /// `None` only for an empty chain. A poisoned lock degrades to the
    /// first-sight hash, which is stable for as long as the lock stays broken.
    pub fn identify(&self, chain: &[u64]) -> Option<u64> {
        let newest = *chain.last()?;
        let Ok(mut ids) = self.ids.lock() else {
            return Some(newest);
        };
        let found = ids
            .lengths
            .keys()
            .rev()
            .copied()
            .filter(|&len| len <= chain.len())
            .find_map(|len| {
                ids.by_prefix
                    .get(&(len, chain[len - 1]))
                    .map(|e| (len, e.id))
            });
        if let Some((len, id)) = found {
            // Used, so not the one to evict. `at` was only ever set when a
            // key was registered, and a conversation is registered once, on
            // its first request: the table dropped whichever conversation had
            // *started* longest ago, however active it still was. On a shared
            // deployment that is a long session losing its identity after
            // 4,096 later registrations -- its next turn filed as a new
            // conversation, with the freeze floor, the replayed exchanges and
            // the keep-warm timer of the old one all orphaned mid-flight.
            if let Some(entry) = ids.by_prefix.get_mut(&(len, chain[len - 1])) {
                entry.at = Instant::now();
            }
            if let Some((depth, anchor)) = ids.reopening(id, chain) {
                // Another conversation on the same opening. The earlier one
                // is registered deeper, at a message only its own later
                // turns reach, and gives up the shallower key to this one.
                ids.insert(depth, anchor, id);
                ids.reopened += 1;
                let fresh = newest ^ ids.reopened.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                ids.insert(chain.len(), newest, fresh);
                ids.extend(fresh, chain);
                return Some(fresh);
            }
            let Some(at) = ids.departure(id, chain) else {
                ids.extend(id, chain);
                return Some(id);
            };
            // The same opening, then elsewhere: a conversation of its own,
            // registered at the first message where the two differ so that
            // its later turns match it rather than the one it opened like.
            let fork = chain[at];
            ids.insert(at + 1, fork, fork);
            ids.extend(fork, chain);
            return Some(fork);
        }
        ids.insert(chain.len(), newest, newest);
        ids.extend(newest, chain);
        Some(newest)
    }
}

/// A stable identifier for the *conversation* whose prefix is frozen.
///
/// The head, not the whole prefix. That distinction is the whole function.
///
/// The first version hashed every frozen message, which sounds like the honest
/// key — it is what the provider caches on — and is useless in practice,
/// because on agent traffic the frozen prefix grows every single turn. Measured
/// on a Claude Code run: `frozen_messages` went 0, 3, 4, 5, 7 … 26 across 24
/// requests, **23 distinct values**, so every turn asked about a key no turn
/// had ever filed evidence under. The tracker was correct and permanently
/// empty.
///
/// The provider's cache does not work that way either: a longer prefix still
/// hits the cache for its common head, so "is this conversation's prefix warm"
/// is the question worth asking, and the head is what identifies a
/// conversation while the prefix moves.
///
/// Exactly the first message, never the first *n*: a count that varied with
/// how much happened to be frozen would reintroduce the same instability in
/// smaller form — turn one hashing one message and turn five hashing two are
/// different keys for one conversation.
///
/// Two conversations whose whole head is identical share a key. That is
/// tolerable in a way the reverse is not: they almost certainly share the
/// cached prefix as well, both answers concern "is a conversation starting
/// this way being served from cache", and anything unknown still resolves to
/// [`PrefixCache::Warm`].
///
/// Every part of `head` is hashed. An earlier version took this same slice
/// and hashed only `head.first()`, which made the parameter a trap: the
/// caller could pass as much as it liked and change nothing. The test that
/// was supposed to guard stability passed 1, 3 and 6 parts and asserted they
/// agreed — true no matter what the tail held, so it proved only that the
/// tail was ignored. Choosing a head that does not move between turns is the
/// CALLER's job (see `handler::conversation_head`); this function's job is to
/// distinguish the heads it is given.
///
/// FNV-1a rather than `DefaultHasher`, whose per-process seed would make two
/// proxies — or one restarted mid-session — disagree about which conversation
/// a request belongs to, with the answer depending on which process replied.
///
/// `None` only when there are no messages at all. An earlier version was fed
/// the *frozen* head and so answered `None` for every OpenAI request, whose
/// floor is always 0 — which silently made the conversation identity, and the
/// unique-bytes accounting that rests on it, Anthropic-only.
/// The rolling chain over a conversation's opening messages.
///
/// `chain[i]` identifies messages `0..=i` exactly, so a longer conversation
/// that opens the same way shares the same leading entries — which is what
/// lets [`PrefixTracker::identify`] recognise turn twenty as the conversation
/// that turn one started. Capped at `IDENTITY_DEPTH`.
///
/// [`PrefixCache::Warm`]: kompressor_engine::messages::PrefixCache::Warm
pub fn identity_chain(messages: &[&str]) -> Vec<u64> {
    identity_chain_in_scope(messages, &[])
}

/// The key [`PrefixTracker::floor_for`] files a history under: its whole
/// identity chain in the conversation's scope minus the model, so the same
/// history asked of another model hashes alike while another tenant, provider
/// or API family never does. Named arguments rather than a slice of the
/// identity scope, so that a component added to that scope cannot quietly
/// take the model's place here.
pub fn lineage_key(messages: &[&str], tenant: &str, provider: &str, family: &str) -> Option<u64> {
    identity_chain_in_scope(messages, &[tenant, provider, family])
        .last()
        .copied()
}

/// A stable identity chain for messages inside one tenant and provider/model
/// namespace. Namespace components are hashed before conversation messages,
/// with a distinct separator so user-controlled text cannot move a request
/// into another scope.
pub fn identity_chain_in_scope(messages: &[&str], scope: &[&str]) -> Vec<u64> {
    let mut out = Vec::with_capacity(messages.len().min(IDENTITY_DEPTH));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in scope {
        hash ^= 0xFE;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    for part in messages.iter().take(IDENTITY_DEPTH) {
        // The same separator `fingerprint` uses, and for the same reason:
        // `0xFF` cannot occur in a `&str`, so two different message splits
        // cannot hash alike.
        hash ^= 0xFF;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        out.push(hash);
    }
    out
}

pub fn fingerprint(head: &[&str]) -> Option<u64> {
    if head.is_empty() {
        return None;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (index, part) in head.iter().enumerate() {
        // Separated, so that `["ab"]` and `["a", "b"]` are different keys.
        // `0xFF` never occurs in a `&str`, which is valid UTF-8, so the
        // encoding is unambiguous for every input this can be given.
        if index > 0 {
            hash ^= 0xFF;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    Some(hash)
}
