//! Filing what one request did.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kompressor_core::AppCore;
use kompressor_core::auth::Identity;
use kompressor_stats::events::{Event, ProxyRequestEvent};
use kompressor_wire::ApiFamily;
use serde_json::Value;

use super::Prepared;
use crate::keepwarm::KeepWarmPlan;
use crate::{ProxyState, prefixcache};

/// Holds the half-built proxy event until the request is over.
pub(crate) struct Recorder {
    pub(super) core: Arc<AppCore>,
    event: ProxyRequestEvent,
    /// Where to file what the provider reports about this request's frozen
    /// prefix. This is the half that makes the next turn's decision possible:
    /// without it the tracker never learns anything and every prefix stays
    /// `Warm` forever, which is the state this feature exists to leave.
    pub(super) prefixes: Arc<prefixcache::PrefixTracker>,
    pub(super) prefix: Option<u64>,
    /// Provider wait, accumulated by the `Outbound` this request sends through.
    /// Shared rather than copied so the retrieve loop's extra rounds are in it.
    pub(super) waited: Arc<AtomicU64>,
    pub(super) timing: Option<Arc<std::sync::Mutex<kompressor_stats::context::ProxyTiming>>>,
    /// The keep-warm ping to arm if the response stops on `tool_use`, or on
    /// `end_turn` with a background task running.
    pub(crate) keep_warm: Option<KeepWarmPlan>,
    /// How the model stopped, where the path that relayed it could tell.
    pub(crate) stop_reason: Option<String>,
    /// For the two things a response settles about a recompaction.
    pub(super) recompact: Arc<crate::recompact::Recompact>,
    /// This request's place among all requests, by arrival.
    pub(super) ticket: u64,
    /// This request was recompacted on a *predicted* lapse, so the provider's
    /// answer can be held against the prediction.
    pub(super) predicted_cold: bool,
    /// What this request's retrieve loop appended, set by the path that ran
    /// it, and where to file it: `proxy.retrieve_replay`.
    pub(crate) exchange: Option<Vec<Value>>,
    pub(super) replay_anchor: Option<crate::replay::Anchor>,
    pub(super) replay: Arc<crate::replay::ReplayLedger>,
    /// Counts this request among those under way for as long as it is.
    _under_way: kompressor_core::runtime::Entered,
}

impl Recorder {
    pub(super) fn new(
        // The state rather than its pieces: `core` and `prefixes` both come
        // from here, and threading them separately pushed this past the
        // argument limit for no gain in clarity.
        state: &ProxyState,
        identity: &Identity,
        request_id: &str,
        family: Option<ApiFamily>,
        prepared: &Prepared,
        upstream: &str,
        // The provider wait, accumulated by the `Outbound` this request sends
        // through. Shared so the retrieve loop's extra rounds land in it.
        waited: Arc<AtomicU64>,
    ) -> Recorder {
        let event = ProxyRequestEvent {
            prefix: prepared.observation.clone(),
            context: None,
            timing: None,
            time_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            tenant: identity.tenant.as_str().to_string(),
            request_id: request_id.to_string(),
            api_family: family
                .map(ApiFamily::as_str)
                .unwrap_or("passthrough")
                .to_string(),
            model: prepared.model.clone(),
            upstream: upstream.to_string(),
            status: None,
            stream: prepared.stream,
            // Recorded because a stripped usage frame is a request the client
            // cannot account for, and an agent's self-reported totals then
            // fall short of what this proxy measured.
            strip_usage: prepared.strip_usage,
            prompt_tokens: None,
            completion_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            shadow_prompt_tokens: None,
            // Hex rather than the raw u64: SQLite integers are signed, so
            // half the fingerprint space would be written as a negative
            // number and read back as one. A fixed-width string groups and
            // sorts cleanly and is the same value on every proxy.
            conversation: prepared.prefix.map(|prefix| format!("{prefix:016x}")),
            retrieve_rounds: 0,
            retrieve_tokens_injected: 0,
            upstream_ms: None,
            total_ms: None,
            error: None,
            keep_warm: false,
        };
        Recorder {
            _under_way: state.core.runtime().enter(event.stream),
            core: state.core.clone(),
            event,
            waited,
            timing: None,
            prefixes: state.prefixes.clone(),
            prefix: prepared.prefix,
            keep_warm: None,
            stop_reason: None,
            recompact: state.recompact.clone(),
            ticket: prepared.ticket,
            predicted_cold: prepared
                .recompacted
                .is_some_and(|(kind, _)| kind == crate::recompact::Cold::Predicted),
            exchange: None,
            replay_anchor: prepared.replay_anchor,
            replay: state.replay.clone(),
        }
    }

    /// Arm the keep-warm ping if this request left the client owing the model
    /// a tool result, which is the one case where its next request is sure to
    /// come and to extend this conversation.
    fn arm_keep_warm(&mut self, started: Instant) {
        let Some(plan) = self.keep_warm.take() else {
            return;
        };
        let succeeded = self.event.error.is_none()
            && self
                .event
                .status
                .is_some_and(|status| (200..300).contains(&status));
        let prompt = self
            .event
            .prompt_tokens
            .unwrap_or(0)
            .saturating_add(self.event.cache_read_tokens.unwrap_or(0))
            .saturating_add(self.event.cache_write_tokens.unwrap_or(0));
        if !succeeded || prompt < crate::keepwarm::MIN_PREFIX_TOKENS {
            return;
        }
        let schedule = match self.stop_reason.as_deref() {
            Some("tool_use") => plan.schedule,
            Some("end_turn") => match plan.background {
                Some(schedule) => schedule,
                None => return,
            },
            _ => return,
        };
        let keepwarm = plan.state.keepwarm.clone();
        keepwarm.arm(plan.state, plan.ping, schedule, started);
    }

    pub(super) fn finish(
        mut self,
        status: Option<u16>,
        rounds: u32,
        injected: u32,
        usage: Option<&Value>,
        started: Instant,
        error: Option<String>,
    ) {
        self.event.timing = self
            .timing
            .as_ref()
            .map(|t| t.lock().unwrap_or_else(|e| e.into_inner()).clone());
        self.event.status = status;
        self.event.retrieve_rounds = rounds;
        self.event.retrieve_tokens_injected = injected;
        self.event.total_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
        // Left null when nothing was sent — a request refused before the
        // provider was reached waited zero, and writing a 0.0 would put it in
        // the same bucket as one that answered instantly.
        let waited = self.waited.load(Ordering::Relaxed);
        self.event.upstream_ms = (waited > 0).then_some(waited as f64 / 1000.0);
        // Filed only for an answer the client was given: an exchange whose
        // final answer it never saw has nowhere in its history to go.
        if self.event.error.is_none()
            && error.is_none()
            && let (Some(anchor), Some(exchange)) = (self.replay_anchor, self.exchange.take())
        {
            self.replay.record(anchor, exchange);
        }
        self.event.error = error;
        if let Some(usage) = usage {
            self.event.prompt_tokens = billed(usage, &["prompt_tokens", "input_tokens"]);
            self.event.completion_tokens = billed(usage, &["completion_tokens", "output_tokens"]);
            self.event.cache_read_tokens =
                billed(usage, &["cache_read_input_tokens"]).or_else(|| {
                    usage
                        .pointer("/prompt_tokens_details/cached_tokens")
                        .or_else(|| usage.pointer("/input_tokens_details/cached_tokens"))
                        .and_then(Value::as_u64)
                        .map(|tokens| tokens as u32)
                });
            self.event.cache_write_tokens = billed(usage, &["cache_creation_input_tokens"]);
            // The TTL split, which prices the write: 1.25x input for five-minute
            // entries, 2x for one-hour ones.
            self.event.cache_write_1h_tokens = usage
                .pointer("/cache_creation/ephemeral_1h_input_tokens")
                .and_then(Value::as_u64)
                .map(|tokens| tokens as u32);
        }
        // The provider has answered with usage: the tracker is about to hold
        // what it says of the prefix as it now stands, so a recompaction this
        // conversation was waiting on is settled — by this request if it was
        // sent no earlier than the recompaction. One that was in flight when
        // the recompaction went out is answering for the prefix before it.
        let predates = self
            .prefix
            .is_some_and(|prefix| self.recompact.predates(prefix, self.ticket));
        if let (Some(prefix), Some(_)) = (self.prefix, usage) {
            self.recompact.settled(prefix, self.ticket);
        }
        // A lapse was predicted and the whole conversation rewritten on it.
        // Was the cache alive after all? Having rewritten the conversation,
        // there is only one sign left: the provider can still read whatever
        // precedes the first rewritten message, so a read that reaches past
        // the instructions and tools into the messages says their entry was
        // there. A read of the opening alone says nothing — other
        // conversations keep that cached — and a turn with retrieve rounds
        // sums a later round's read of what an earlier one wrote. A cache
        // that was alive up to a first message that was itself rewritten
        // cannot be told from one that had lapsed, which is why the margin
        // has to be measured before this is relied on, not after.
        // The classifier is `PrefixObservation::prediction_was_wrong`, which
        // the prefix report counts by too.
        if std::mem::take(&mut self.predicted_cold)
            && self
                .event
                .prefix
                .as_ref()
                .is_some_and(|seen| seen.prediction_was_wrong(self.event.cache_read_tokens, rounds))
        {
            tracing::warn!(
                request_id = %self.event.request_id,
                cache_read = self.event.cache_read_tokens,
                "a predicted cache lapse was served from cache"
            );
            self.recompact.wrong_prediction();
        }
        // Filed only when this request actually froze a prefix. `None` for
        // cache reads means the response carried no usage at all, which is not
        // evidence either way and is stored as such.
        if let Some(prefix) = self.prefix {
            // Anthropic reports `input_tokens` as the uncached remainder, with
            // reads and writes beside it; OpenAI's `prompt_tokens` already
            // includes its cached part. The tracker needs the whole prompt
            // either way, and the event keeps the provider's own figure.
            let anthropic = usage.is_some_and(|usage| {
                usage.get("cache_read_input_tokens").is_some()
                    || usage.get("cache_creation_input_tokens").is_some()
            });
            let written = self.event.cache_write_tokens.unwrap_or(0);
            let prompt = if anthropic {
                self.event.prompt_tokens.map(|uncached| {
                    uncached
                        .saturating_add(self.event.cache_read_tokens.unwrap_or(0))
                        .saturating_add(written)
                })
            } else {
                self.event.prompt_tokens
            };
            // What the provider read for a request sent before the
            // conversation was recompacted is not evidence about the prefix
            // it holds now: filed as no evidence, or a late "read nothing,
            // wrote nothing" would have the next turn recompacted again.
            let cache_read = self.event.cache_read_tokens.filter(|_| !predates);
            self.prefixes.record(prefix, cache_read, prompt, rounds);
            // The request that opened the conversation: what the provider
            // holds of it now is what another conversation opening with the
            // same bytes can keep alive, and so no evidence about this one.
            let opens = self
                .event
                .prefix
                .as_ref()
                .is_some_and(|seen| seen.idle_ms.is_none());
            if let (true, false, Some(read)) = (opens, predates, self.event.cache_read_tokens) {
                self.prefixes
                    .record_opening(prefix, read.saturating_add(written));
            }
            if anthropic && written > 0 && !predates {
                self.prefixes.record_rewritten(prefix);
            }
            if anthropic
                && written > 0
                && self.event.cache_read_tokens.is_some()
                && prompt.is_some_and(|prompt| prompt > 0)
            {
                self.prefixes.record_cache_writes(written);
            }
        }
        self.arm_keep_warm(started);
        self.core.stats().send(Event::ProxyRequest(self.event));
    }
}

/// The first of several spellings a provider might use for the same number.
fn billed(usage: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter()
        .find_map(|key| usage.get(*key).and_then(Value::as_u64))
        .map(|tokens| tokens as u32)
}
