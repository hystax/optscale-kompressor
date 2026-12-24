//! How long a cached prefix is expected to live.

use std::time::Duration;

use super::PrefixTracker;

/// Anthropic's default cache lifetime, which `CacheTtl::Adaptive` watches for.
const PROVIDER_CACHE_TTL: Duration = Duration::from_secs(300);

impl PrefixTracker {
    /// Whether this request should ask for one-hour cache entries under
    /// `CacheTtl::Adaptive`: the conversation has gone quiet past the
    /// provider's five-minute TTL, on this request or an earlier one.
    ///
    /// Measured from the previous request's end, which undercounts the
    /// start-to-start gap the provider times entries by. Noticing a gap late
    /// costs one expiry; inventing one costs a doubled write price on every
    /// later turn.
    ///
    /// The request that finds the gap already answers `true`. Its prefix has
    /// expired, so it rewrites it whatever it asks for, and asking for an hour
    /// costs 2x on that one write. Waiting a request instead costs the whole
    /// prefix twice: a request asking for an hour does not read the five-minute
    /// entry its predecessor wrote. Measured on the 89-task tuned run, all 11
    /// conversations that switched one request late rewrote the prefix again
    /// 2-43 s after the first rewrite, 208K tokens at the one-hour price.
    ///
    /// Only a request that carries more messages than any before it under this
    /// identity can find the gap. One that does not is a new agent opening
    /// with the same bytes, not this conversation coming back: Claude Code
    /// opens every trial of a task with an identical two-message request, so
    /// those share an identity however far apart they start. Measured on the
    /// 2026-11-09 keep-warm run: a crack-7z trial opening 36 minutes after the
    /// previous one was switched to an hour, and because one-hour requests do
    /// not read five-minute entries it missed the 13,690-token system and
    /// tools prefix every task had kept warm, then wrote 17,401 tokens twice
    /// at the one-hour price.
    pub fn long_ttl(&self, fingerprint: u64, messages: usize) -> bool {
        let Ok(mut seen) = self.seen.lock() else {
            return false;
        };
        let Some(entry) = seen.get_mut(&fingerprint) else {
            return false;
        };
        let continues = messages > entry.most_messages;
        entry.most_messages = entry.most_messages.max(messages);
        if continues && self.since(entry.at) > PROVIDER_CACHE_TTL {
            entry.idled_past_ttl = true;
        }
        entry.idled_past_ttl
    }

    /// How long the conversation has been idle — since its last response or
    /// its last keep-warm read — whether the provider has ever served it
    /// from cache, and whether a request of `messages` messages continues it:
    /// carries more than any before it. `None` for a conversation not seen
    /// before.
    ///
    /// These are the inputs of [`Self::predicted_cold`], read as it reads
    /// them. Read-only, and for the record only: what the next response
    /// reports is scored against them to learn how well a lapse can be
    /// predicted on the request that finds it. Nothing decides what to send
    /// from this.
    pub fn idle(&self, fingerprint: u64, messages: usize) -> Option<(Duration, bool, bool)> {
        let seen = self.seen.lock().ok()?;
        let entry = seen.get(&fingerprint)?;
        Some((
            self.since(entry.at),
            entry.was_warm,
            messages > entry.most_messages,
        ))
    }

    /// Whether this request is arriving after the conversation's cache entry
    /// must have expired: the provider has served it from cache before, the
    /// request continues it, and it has been idle — since its last response or
    /// keep-warm read — for longer than `lifetime`.
    ///
    /// An inference, where [`Self::state`] reports evidence. It is the only
    /// way to act on the turn that *finds* a lapse: the provider's own answer
    /// arrives with that turn's response, after its prefix has been written
    /// again. `lifetime` is the caller's — what the conversation's last
    /// request asked for, plus a margin — because a wrong `true` rewrites a
    /// live prefix. Read-only.
    ///
    /// `messages` must exceed what the conversation has carried: a request
    /// that does not is another conversation opening with the same bytes, as
    /// in [`Self::long_ttl`].
    pub fn predicted_cold(&self, fingerprint: u64, messages: usize, lifetime: Duration) -> bool {
        let Ok(seen) = self.seen.lock() else {
            return false;
        };
        let aged = self
            .aged
            .lock()
            .ok()
            .and_then(|aged| aged.get(&fingerprint).copied())
            .unwrap_or_default();
        seen.get(&fingerprint).is_some_and(|entry| {
            entry.was_warm
                && messages > entry.most_messages
                && self.since(entry.at) + aged > lifetime
        })
    }

    /// A keep-warm ping just read this conversation's prefix from cache.
    ///
    /// The prefix was used, so the clock that decides whether the conversation
    /// sat idle past the provider's TTL starts again. Without this a pause the
    /// pings bridged would still flip `CacheTtl::Adaptive` to one-hour entries,
    /// paying for the very lapse they prevented.
    pub fn kept_warm(&self, fingerprint: u64) {
        if let Ok(mut seen) = self.seen.lock()
            && let Some(entry) = seen.get_mut(&fingerprint)
        {
            entry.at = self.now();
        }
    }
}
