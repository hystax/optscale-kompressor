//! The timers, one per conversation.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::task::AbortHandle;

use super::ZERO_REFUSAL_MEMORY;
use super::ping::Ping;
use super::send::{Outcome, send};
use crate::ProxyState;

/// The pending timers, one per conversation.
#[derive(Default)]
pub struct KeepWarm {
    armed: Mutex<HashMap<u64, Armed>>,
    next_generation: Mutex<u64>,
    /// Waits left to lapse because
    /// [`cache_keep_warm_max_conversations`](kompressor_core::config::ProxyConfig::cache_keep_warm_max_conversations)
    /// were already being kept warm.
    refused: std::sync::atomic::AtomicU64,
    /// When each upstream last refused a ping for zero tokens. Upstreams are
    /// named by the configuration, so this does not grow.
    zero_refused: Mutex<HashMap<String, Instant>>,
    zero_refusals: std::sync::atomic::AtomicU64,
}

struct Armed {
    /// Distinguishes this timer from a later one for the same conversation, so
    /// a timer that ends on its own removes itself and not its successor.
    generation: u64,
    task: AbortHandle,
    /// Messages in the request this timer pings. See [`KeepWarm::cancel`].
    messages: usize,
}

/// How a timer is to run.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Schedule {
    pub(crate) interval: Duration,
    pub(crate) max_pings: u32,
}

impl KeepWarm {
    /// Stop pinging `conversation`. Called as the client's next request in it
    /// arrives, before that request is sent, with that request's message count
    /// where it is known.
    ///
    /// A conversation only grows, so a request with fewer messages than the one
    /// being pinged is not that conversation coming back: it is another one
    /// that opened the same way, which the proxy cannot tell apart until the
    /// two diverge, and it leaves the timer alone. Measured on the 18-trial
    /// keep-warm check of 2026-11-03 (`22-17-49`), three attempts of each task:
    /// a caffe-cifar-10 attempt's first request, two messages, was filed under
    /// an earlier attempt still waiting on its training run, cancelled that
    /// attempt's pings and armed its own; the earlier attempt came back 1,174 s
    /// later to an expired entry and wrote 14,314 tokens again.
    pub fn cancel(&self, conversation: u64, messages: Option<usize>) {
        if let Ok(mut armed) = self.armed.lock()
            && armed.get(&conversation).is_some_and(|previous| {
                messages.is_none_or(|messages| messages >= previous.messages)
            })
            && let Some(previous) = armed.remove(&conversation)
        {
            previous.task.abort();
        }
    }

    /// How many waits were not kept warm because the deployment was already
    /// keeping as many conversations warm as it allows.
    pub fn refused(&self) -> u64 {
        self.refused.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many pings an upstream refused for asking zero tokens. Each went
    /// again for one, and only that one is filed.
    pub fn zero_refusals(&self) -> u64 {
        self.zero_refusals
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether `upstream` refused a zero-token ping within
    /// [`ZERO_REFUSAL_MEMORY`] of `now`.
    pub(super) fn zero_refused(&self, upstream: &str, now: Instant) -> bool {
        self.zero_refused.lock().is_ok_and(|refused| {
            refused
                .get(upstream)
                .is_some_and(|at| now.saturating_duration_since(*at) < ZERO_REFUSAL_MEMORY)
        })
    }

    /// Remember that `upstream` refused a zero-token ping at `now`.
    pub(super) fn refuse_zero(&self, upstream: &str, now: Instant) {
        self.zero_refusals
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let first = self
            .zero_refused
            .lock()
            .is_ok_and(|mut refused| refused.insert(upstream.to_string(), now).is_none());
        // Once for each upstream, then quietly: it is asked again every hour.
        if first {
            tracing::warn!(
                upstream,
                "a keep-warm ping with `max_tokens: 0` was refused; pings to this \
                 upstream ask for one token instead"
            );
        } else {
            tracing::debug!(upstream, "keep-warm: zero tokens still refused");
        }
    }

    /// How many conversations have a timer running. For tests and `/metrics`.
    pub fn armed(&self) -> usize {
        self.armed.lock().map(|armed| armed.len()).unwrap_or(0)
    }

    /// Start pinging `ping`'s conversation, replacing any timer it had.
    ///
    /// `cached_at` is when the provider last read the prefix: the start of the
    /// request that cached it, not its end, because a long answer eats into
    /// the five minutes too.
    pub(crate) fn arm(
        &self,
        state: ProxyState,
        mut ping: Ping,
        schedule: Schedule,
        cached_at: Instant,
    ) {
        if schedule.max_pings == 0 {
            return;
        }
        let conversation = ping.conversation;
        let generation = {
            let Ok(mut next) = self.next_generation.lock() else {
                return;
            };
            *next += 1;
            *next
        };
        // Held across the spawn, so a timer that ends at once cannot look for
        // its entry before the entry exists.
        let Ok(mut armed) = self.armed.lock() else {
            return;
        };
        // Nor does such a request replace the timer with one of its own; see
        // `cancel`.
        if armed
            .get(&conversation)
            .is_some_and(|current| ping.messages < current.messages)
        {
            return;
        }
        // Every timer holds the body it re-sends — a whole prompt, megabytes
        // late in a long conversation — until its wait ends, so what is armed
        // at once is memory held and, an interval later, that many requests
        // upstream. A conversation that already has a timer is replacing it,
        // not adding one, and is never refused.
        let limit = state
            .core
            .config_for(Some("anthropic"))
            .proxy
            .cache_keep_warm_max_conversations;
        if limit > 0 && armed.len() >= limit && !armed.contains_key(&conversation) {
            let refused = self
                .refused
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Once, then quietly: a deployment at its limit is at it for
            // every response until a wait ends.
            if refused == 0 {
                tracing::warn!(
                    limit,
                    "proxy.cache_keep_warm_max_conversations reached; a waiting \
                     conversation is not being kept warm, and its cache will lapse \
                     if the wait outlasts the provider's lifetime"
                );
            } else {
                tracing::debug!(
                    limit,
                    refused = refused + 1,
                    "keep-warm not armed: at the limit"
                );
            }
            return;
        }
        let messages = ping.messages;
        let keepwarm = state.keepwarm.clone();
        let task = tokio::spawn(async move {
            let mut due = cached_at + schedule.interval;
            let mut stopped = false;
            for sent in 1..=schedule.max_pings {
                tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
                let began = Instant::now();
                if send(&state, &mut ping, sent).await == Outcome::Stop {
                    stopped = true;
                    break;
                }
                due = began + schedule.interval;
            }
            // Reached only while the client is still away: its next request
            // aborts this task. So the wait has outlasted what it was given,
            // and from here the cache lapses as if nothing had kept it — the
            // one outcome a report of "keep-warm on" does not suggest. Said
            // here because a run configured with one ping was read as a run
            // with keep-warm, and lost its cache 473 s after that ping
            // (2026-11-22 `06-14-11`).
            if !stopped {
                tracing::info!(
                    request_id = %ping.request_id,
                    pings = schedule.max_pings,
                    interval_s = schedule.interval.as_secs_f32(),
                    "keep-warm ran out of pings with the client still away; \
                     the cache lapses if the wait outlasts its lifetime"
                );
            }
            if let Ok(mut armed) = keepwarm.armed.lock()
                && armed
                    .get(&conversation)
                    .is_some_and(|current| current.generation == generation)
            {
                armed.remove(&conversation);
            }
        });
        if let Some(previous) = armed.insert(
            conversation,
            Armed {
                generation,
                task: task.abort_handle(),
                messages,
            },
        ) {
            previous.task.abort();
        }
    }
}

#[cfg(test)]
#[path = "timer_tests.rs"]
mod tests;
