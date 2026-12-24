//! How far into a conversation the provider has cached.

use std::time::Instant;

use super::{Lineage, PrefixTracker, REMEMBER, Seen};

impl PrefixTracker {
    /// Lower the conversation's freeze to nothing, for good.
    ///
    /// Called once a recompaction of the whole conversation has gone upstream:
    /// the provider now holds every message in its compressed form, so
    /// freezing any of them again would send the client's originals and miss.
    /// The floor may fall and never rises, so this holds from here on.
    pub fn lower_floor(&self, fingerprint: u64) {
        if let Ok(mut seen) = self.seen.lock()
            && let Some(entry) = seen.get_mut(&fingerprint)
        {
            entry.floor = Some(0);
        }
    }

    /// The floor [`Self::floor`] holds for this conversation, without filing
    /// one. `None` until a request has set it, and on a poisoned lock.
    pub fn held_floor(&self, fingerprint: u64) -> Option<usize> {
        self.seen
            .lock()
            .ok()?
            .get(&fingerprint)
            .and_then(|entry| entry.floor)
    }

    /// A poisoned lock answers with `observed`, which is the current behaviour
    /// and cannot be wrong.
    pub fn floor(&self, fingerprint: u64, observed: usize) -> usize {
        let Ok(mut seen) = self.seen.lock() else {
            return observed;
        };
        if let Some(entry) = seen.get_mut(&fingerprint) {
            // `min`, never `max`: an eviction that lost the watermark would
            // otherwise let the floor climb back up and strand the bytes
            // already cached in compressed form.
            let held = entry.floor.map_or(observed, |held| held.min(observed));
            entry.floor = Some(held);
            return held;
        }
        // The cap is enforced here as well as in `record`. This runs at
        // request time, before any response, so by the time `record` sees the
        // fingerprint it is already in the table — its own "not yet held"
        // test was never true again and nothing was ever evicted: one entry
        // leaked per conversation, for the life of the process.
        if seen.len() >= REMEMBER
            && let Some(oldest) = seen
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| *key)
        {
            seen.remove(&oldest);
        }
        seen.insert(
            fingerprint,
            Seen {
                at: self.now(),
                cache_read: None,
                floor: Some(observed),
                was_warm: false,
                // Filed at request time, before any response: no round has
                // happened yet, and nothing has been read from cache to drop.
                rounds: 0,
                idled_past_ttl: false,
                most_messages: 0,
                rewritten: false,
                opened_with: None,
            },
        );
        observed
    }

    /// [`Self::floor`], except that a conversation seen for the first time
    /// under a new model, carrying a history this proxy already sent under
    /// another one, starts from that conversation's floor instead of the
    /// client's marker.
    ///
    /// `lineage` is the request's identity chain with the model left out of
    /// scope — the same history under any model hashes alike — and `model`
    /// the model it asks for.
    ///
    /// The marker is the right first floor for a conversation the proxy
    /// joins: the client may have cached it before anything came through
    /// here. It is the wrong one for a conversation the proxy has carried all
    /// along, moved to another model mid-flight. The provider caches per
    /// model, so nothing is cached under the new one yet and no floor can cost
    /// a read; freezing to the marker only sends whole, for the rest of the
    /// session, whatever the earlier model's turns had compressed.
    ///
    /// Measured on 2026-11-10 (`11-03-18`): Opus 5.5's safety classifier
    /// refused the biology tasks and Claude Code carried on under
    /// `claude-opus-5` (`model_refusal_fallback`, 76 of 192 requests). The
    /// first request under the fallback was the refused one again, its tool
    /// result already in it and marked, so the floor froze all four messages;
    /// every later turn kept that result whole, and dna-insert compressed
    /// 3.8–5.2% per attempt where the requests before the switch compressed
    /// about 30%. Starting from the sibling's floor, the result compresses to
    /// the same bytes the earlier model was sent.
    ///
    /// Only a sibling under a DIFFERENT model is taken: two attempts at one
    /// Harbor task replay each other's opening under the same model, and
    /// there the marker rule stands.
    pub fn floor_for(
        &self,
        fingerprint: u64,
        observed: usize,
        lineage: Option<u64>,
        model: &str,
    ) -> usize {
        let sibling = lineage.and_then(|key| {
            let mut lineages = self.lineages.lock().ok()?;
            let before = lineages.get(&key).cloned();
            if lineages.len() >= REMEMBER
                && !lineages.contains_key(&key)
                && let Some(oldest) = lineages
                    .iter()
                    .min_by_key(|(_, entry)| entry.at)
                    .map(|(key, _)| *key)
            {
                lineages.remove(&oldest);
            }
            lineages.insert(
                key,
                Lineage {
                    fingerprint,
                    model: model.to_string(),
                    at: Instant::now(),
                },
            );
            before.filter(|prior| prior.fingerprint != fingerprint && prior.model != model)
        });
        let first_sight = self
            .seen
            .lock()
            .map(|seen| !seen.contains_key(&fingerprint))
            .unwrap_or(false);
        let seeded = match sibling {
            Some(prior) if first_sight => self
                .held_floor(prior.fingerprint)
                .map_or(observed, |held| held.min(observed)),
            _ => observed,
        };
        self.floor(fingerprint, seeded)
    }

    /// Has the provider ever served this prefix from cache?
    ///
    /// The question a discard has to ask before it throws a rewrite away.
    /// Discarding forwards the client's ORIGINAL bytes, so the provider caches
    /// those — and a later turn that does compress the same messages sends
    /// different bytes and misses from there on. The flip is raw-to-compressed,
    /// so suppressing the reverse would not help; what has to stop is caching
    /// raw bytes for messages a later turn will rewrite.
    ///
    /// Before anything is cached a discard is free, and the guard it protects
    /// is worth keeping: a body that grew is a body we should never have
    /// touched. Once there is a cached prefix, a marginally larger body costs a
    /// few hundred tokens and a missed prefix costs the re-read of everything
    /// after the first changed byte, which on this traffic is four orders of
    /// magnitude more.
    ///
    /// Measured: a 39-request Opus run discarded turns four and five, compressed
    /// from turn six, and lost exactly `cw[4] + cw[5]` = 8,299 cached tokens at
    /// that transition — 11.1% of everything it wrote.
    pub fn has_been_cached(&self, fingerprint: u64) -> bool {
        self.seen
            .lock()
            .map(|seen| seen.get(&fingerprint).is_some_and(|entry| entry.was_warm))
            .unwrap_or(false)
    }
}
