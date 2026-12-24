//! What a request and its answer leave behind for the next one.

use super::pricing::is_a_cache_loss;
use super::retrieved::RETRIEVED_CONVERSATIONS;
use super::{PrefixTracker, REMEMBER, Seen};

impl PrefixTracker {
    /// Record what the provider reported for this prefix.
    ///
    /// `prompt_tokens` is the *whole* billed prompt, cached part included. On
    /// OpenAI that is the reported `prompt_tokens`; on Anthropic the reported
    /// `input_tokens` is only the uncached remainder, and the caller must add
    /// the cache reads and writes back. Passed raw, it made every Anthropic
    /// run read as 1000 — 41,116 cached over 8 "prompt" tokens — so the engine
    /// priced every promotion at the most demanding bar there is.
    pub fn record(
        &self,
        fingerprint: u64,
        cache_read: Option<u32>,
        prompt_tokens: Option<u32>,
        rounds: u32,
    ) {
        // Both or neither: a prompt total without its cached part would read as
        // a cache miss and drag the measured rate down.
        if let (Some(read), Some(prompt)) = (cache_read, prompt_tokens)
            && prompt > 0
            && let Ok(mut billed) = self.billed.lock()
        {
            billed.0 = billed.0.saturating_add(u64::from(read));
            billed.1 = billed.1.saturating_add(u64::from(prompt));
        }
        let Ok(mut seen) = self.seen.lock() else {
            return;
        };
        if seen.len() >= REMEMBER && !seen.contains_key(&fingerprint) {
            // Oldest out. A scan rather than a real LRU: this runs once per
            // request at the cap, over at most `REMEMBER` entries, against a
            // network round trip.
            if let Some(oldest) = seen
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| *key)
            {
                seen.remove(&oldest);
            }
        }
        // `None` means the response carried no usage, which is not evidence —
        // and must not *erase* evidence either. One request can finish more
        // than once here (an abandoned stream, an error path), and the later
        // call carries no usage: left to overwrite, it wiped the `Some(0)` the
        // real response had just recorded and the next turn saw nothing known.
        // Measured: the cold path never fired because of exactly this.
        //
        // The timestamp still advances, because the prefix *was* used just now
        // and the age rule should say so.
        let known =
            cache_read.or_else(|| seen.get(&fingerprint).and_then(|prior| prior.cache_read));
        // Sticky: one served read is enough to establish that this prefix can
        // be cached at all, which is what makes a later zero meaningful.
        let was_warm = known.is_some_and(|read| read > 0)
            || seen.get(&fingerprint).is_some_and(|prior| prior.was_warm);
        // The watermark is set at request time and must survive the response
        // that follows it; this insert would otherwise wipe it every turn.
        let floor = seen.get(&fingerprint).and_then(|prior| prior.floor);
        let idled_past_ttl = seen
            .get(&fingerprint)
            .is_some_and(|prior| prior.idled_past_ttl);
        let most_messages = seen
            .get(&fingerprint)
            .map_or(0, |prior| prior.most_messages);
        // Like `known`: a usage-less finish says nothing about writes either.
        let rewritten =
            cache_read.is_none() && seen.get(&fingerprint).is_some_and(|prior| prior.rewritten);
        let opened_with = seen.get(&fingerprint).and_then(|prior| prior.opened_with);

        // Within one conversation the prefix only grows, so the cache read the
        // provider reports should never fall. When it does, something outside
        // this proxy dropped the prefix, and the next turn pays full price for
        // everything after the first missing byte.
        //
        // Said out loud with its context, because the alternative is
        // reconstructing it from a stats dump afterwards. Observed three times
        // across sixteen runs and growing: -9,216 on a build that predates the
        // retrieve work, -14,336 later, and once a *total* loss — 29,056 to
        // zero on a prefix that had grown by 117 tokens, recovering completely
        // on the very next turn. That shape is provider-side eviction rather
        // than a rewrite of ours, which would not recover in one step; this
        // line exists so the next occurrence carries its own evidence.
        if let Some(prior) = seen.get(&fingerprint)
            && let (Some(before), Some(now)) = (prior.cache_read, known)
            && is_a_cache_loss(before, now, prior.rounds, rounds)
        {
            tracing::warn!(
                conversation = format!("{fingerprint:016x}"),
                was = before,
                now,
                lost = before - now,
                since_previous_ms = self.since(prior.at).as_millis() as u64,
                "the provider served less of this prefix from cache than last turn \
                         (observed, not attributed: expiry, eviction, a changed request \
                         and a rewrite all read the same here)"
            );
        }
        seen.insert(
            fingerprint,
            Seen {
                at: self.now(),
                cache_read: known,
                floor,
                was_warm,
                rounds,
                idled_past_ttl,
                most_messages,
                rewritten,
                opened_with,
            },
        );
    }

    /// Record how much of the conversation's first request the provider held
    /// in its cache once it had answered it: `cached` is what it read plus
    /// what it wrote. Called beside [`PrefixTracker::record`], and only for
    /// the request that opened the conversation; the first figure filed
    /// stands.
    pub fn record_opening(&self, fingerprint: u64, cached: u32) {
        if let Ok(mut seen) = self.seen.lock()
            && let Some(entry) = seen.get_mut(&fingerprint)
            && entry.opened_with.is_none()
        {
            entry.opened_with = Some(cached);
        }
    }

    /// How many tokens of the conversation's first request the provider held
    /// in its cache after answering it. `None` for a conversation not seen
    /// before, or whose first answer has not arrived.
    ///
    /// That much is not this conversation's alone. Another conversation that
    /// opens with the same bytes — a second run of the same task, with the
    /// same instructions, tools and first message — reads and renews the
    /// same entry, so the provider can go on serving it after everything
    /// this conversation wrote later has lapsed. A read no longer than this
    /// is therefore no sign that this conversation's cache was alive.
    pub fn opened_with(&self, fingerprint: u64) -> Option<u32> {
        let seen = self.seen.lock().ok()?;
        seen.get(&fingerprint)?.opened_with
    }

    /// Record that the response just filed by [`PrefixTracker::record`] also
    /// wrote this prefix to the cache. Called beside it, for the same usage.
    pub fn record_rewritten(&self, fingerprint: u64) {
        if let Ok(mut seen) = self.seen.lock()
            && let Some(entry) = seen.get_mut(&fingerprint)
        {
            entry.rewritten = true;
        }
    }
}

impl PrefixTracker {
    /// Record how many messages this conversation's request carried, for
    /// [`Self::predicted_cold`] to compare the next one with.
    pub fn note_messages(&self, fingerprint: u64, messages: usize) {
        if let Ok(mut seen) = self.seen.lock()
            && let Some(entry) = seen.get_mut(&fingerprint)
        {
            entry.most_messages = entry.most_messages.max(messages);
        }
    }

    /// The turn `conversation` is on.
    pub(super) fn turn(&self, conversation: u64) -> u64 {
        self.turns
            .lock()
            .ok()
            .and_then(|turns| turns.get(&conversation).copied())
            .unwrap_or(0)
    }

    /// Count one more client request in `conversation`, returning its turn.
    pub(super) fn advance_turn(&self, conversation: u64) -> u64 {
        let Ok(mut turns) = self.turns.lock() else {
            return 0;
        };
        if turns.len() >= RETRIEVED_CONVERSATIONS
            && !turns.contains_key(&conversation)
            && let Some(&victim) = turns.keys().next()
        {
            turns.remove(&victim);
        }
        let turn = turns.entry(conversation).or_insert(0);
        *turn += 1;
        *turn
    }
}
