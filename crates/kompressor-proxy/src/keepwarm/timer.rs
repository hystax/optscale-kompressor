//! The timers, one per conversation.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::task::AbortHandle;

use super::ZERO_REFUSAL_MEMORY;
use super::ping::Ping;
use super::returns::{Odds, Returns, TRACKED, WaitKind};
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
    /// The waits whose client has not come back yet, by conversation: every
    /// wait that was armed, for as long as its return can still be counted,
    /// which is longer than its pings go on.
    watched: Mutex<HashMap<u64, Watched>>,
    /// When clients have come back, which is what
    /// [`cache_keep_warm_learned_stop`](kompressor_core::config::ProxyConfig::cache_keep_warm_learned_stop)
    /// decides on.
    returns: Mutex<Returns>,
    /// Waits whose pings were stopped short of their cap for not being worth
    /// their price.
    learned_stops: std::sync::atomic::AtomicU64,
    /// The client's latest request in each conversation: when it arrived and
    /// how many messages it carried. What [`Self::arm`] checks a timer
    /// against; see [`Self::overtaken`].
    latest: Mutex<HashMap<u64, (Instant, usize)>>,
}

/// How many conversations' latest requests are remembered, and for how long.
/// A response is armed moments after its stream ends, so the window an entry
/// is needed for is seconds; the numbers only bound the table.
const LATEST_KEPT: usize = 4096;
const LATEST_FOR: Duration = Duration::from_secs(600);

/// A wait being watched for its client's return.
struct Watched {
    kind: WaitKind,
    interval: Duration,
    /// When the provider last read the prefix for the client: where the
    /// pings are counted from.
    cached_at: Instant,
    /// Messages in the request waited on. See [`KeepWarm::cancel`].
    messages: usize,
}

/// The most waits watched at once. A wait is watched for
/// [`TRACKED`] intervals at most, so this is only ever approached by a
/// deployment arming thousands of waits an hour, and past it a wait goes
/// uncounted, not unpinged.
const MAX_WATCHED: usize = 4_096;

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
    /// What the wait is on, for counting when its client comes back. `None`
    /// for a wait that ends at a known time, which says nothing about the
    /// others and is pinged to that time whatever they did.
    pub(crate) kind: Option<WaitKind>,
    /// What a ping costs and saves, when pings that are not worth their price
    /// are to be left unsent. `None` sends every ping up to `max_pings`.
    pub(crate) odds: Option<Odds>,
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
        // Serialize arrival and removal with arm's stale check and insertion.
        let Ok(mut armed) = self.armed.lock() else {
            return;
        };
        let now = Instant::now();
        self.returned(conversation, messages, now);
        self.arrived(conversation, messages, now);
        if armed
            .get(&conversation)
            .is_some_and(|previous| messages.is_none_or(|messages| messages >= previous.messages))
            && let Some(previous) = armed.remove(&conversation)
        {
            previous.task.abort();
        }
    }

    /// Note the client's request in `conversation` at `now`.
    fn arrived(&self, conversation: u64, messages: Option<usize>, now: Instant) {
        let (Some(messages), Ok(mut latest)) = (messages, self.latest.lock()) else {
            return;
        };
        if latest.len() >= LATEST_KEPT && !latest.contains_key(&conversation) {
            latest.retain(|_, (at, _)| now.saturating_duration_since(*at) < LATEST_FOR);
            if latest.len() >= LATEST_KEPT {
                latest.clear();
            }
        }
        let entry = latest.entry(conversation).or_insert((now, messages));
        // The furthest the conversation has got, as `cancel` reads it: a
        // shorter request is another conversation that opened the same way.
        if messages >= entry.1 {
            *entry = (now, messages);
        }
    }

    /// Whether the client has already come back past a request of `messages`
    /// messages that began at `began`.
    ///
    /// A streamed response is armed when its stream *ends here*, which is
    /// after its last frame reached the client. A client quick enough has its
    /// next request in -- and `cancel` run, finding nothing to stop -- before
    /// that. The timer armed then belongs to a request the conversation has
    /// moved past, and if the newer request arms none of its own (it ended
    /// the turn), nothing ever replaces it: it pings a finished conversation
    /// to its cap. Strictly more messages, so a request is never overtaken by
    /// its own arrival.
    fn overtaken(&self, conversation: u64, messages: usize, began: Instant) -> bool {
        self.latest.lock().is_ok_and(|latest| {
            latest
                .get(&conversation)
                .is_some_and(|(at, seen)| *seen > messages && *at >= began)
        })
    }

    /// The client of `conversation` is back at `now`: file how long its wait
    /// lasted, under the rule [`Self::cancel`] reads `messages` by.
    fn returned(&self, conversation: u64, messages: Option<usize>, now: Instant) {
        let Some(wait) = self.watched.lock().ok().and_then(|mut watched| {
            watched
                .get(&conversation)
                .is_some_and(|wait| messages.is_none_or(|messages| messages >= wait.messages))
                .then(|| watched.remove(&conversation))
                .flatten()
        }) else {
            return;
        };
        self.record_wait(
            wait.kind,
            wait.interval,
            Some(now.saturating_duration_since(wait.cached_at)),
        );
    }

    /// Watch a wait that has just been armed, and file as never answered the
    /// ones watched for longer than a return is counted.
    fn watch(&self, conversation: u64, wait: Watched, now: Instant) {
        let mut lapsed = Vec::new();
        if let Ok(mut watched) = self.watched.lock() {
            watched.retain(|_, old| {
                let open = now.saturating_duration_since(old.cached_at)
                    <= old.interval.saturating_mul(TRACKED as u32 + 1);
                if !open {
                    lapsed.push((old.kind, old.interval));
                }
                open
            });
            if watched.len() < MAX_WATCHED || watched.contains_key(&conversation) {
                watched.insert(conversation, wait);
            }
        }
        for (kind, interval) in lapsed {
            self.record_wait(kind, interval, None);
        }
    }

    /// File one wait: its client came back `after` the cached request began,
    /// or with `None` never did. Pings were due every `interval`.
    pub fn record_wait(&self, kind: WaitKind, interval: Duration, after: Option<Duration>) {
        if let Ok(mut returns) = self.returns.lock() {
            returns.record(kind, interval, after);
        }
    }

    /// Whether ping `ping` of a wait is worth what it costs. See
    /// [`super::returns`].
    fn worth_sending(&self, kind: WaitKind, ping: u32, max_pings: u32, odds: Odds) -> bool {
        self.returns
            .lock()
            .is_ok_and(|returns| returns.worth_sending(kind, ping, max_pings, odds))
    }

    /// How many waits stopped pinging short of their cap because the clients
    /// of waits that long had stopped coming back.
    pub fn learned_stops(&self) -> u64 {
        self.learned_stops
            .load(std::sync::atomic::Ordering::Relaxed)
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
        // Hold through insertion so neither cancel nor a completed timer can miss it.
        let Ok(mut armed) = self.armed.lock() else {
            return;
        };
        if self.overtaken(conversation, ping.messages, cached_at) {
            return;
        }
        let generation = {
            let Ok(mut next) = self.next_generation.lock() else {
                return;
            };
            *next += 1;
            *next
        };
        // Nor does such a request replace the timer with one of its own; see
        // `cancel`.
        if armed
            .get(&conversation)
            .is_some_and(|current| ping.messages < current.messages)
        {
            return;
        }
        // Before the limit below: a wait left unpinged still says when its
        // client came back.
        if let Some(kind) = schedule.kind {
            self.watch(
                conversation,
                Watched {
                    kind,
                    interval: schedule.interval,
                    cached_at,
                    messages: ping.messages,
                },
                Instant::now(),
            );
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
                // Asked at each ping, not once when armed: other waits end
                // while this one runs.
                if let (Some(kind), Some(odds)) = (schedule.kind, schedule.odds)
                    && !keepwarm.worth_sending(kind, sent, schedule.max_pings, odds)
                {
                    keepwarm
                        .learned_stops
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tracing::info!(
                        request_id = %ping.request_id,
                        pings = sent - 1,
                        of = schedule.max_pings,
                        "keep-warm stopped short of its cap: clients that have waited \
                         this long have not been coming back often enough to pay for \
                         another ping; the cache lapses if this one does"
                    );
                    stopped = true;
                    break;
                }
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
