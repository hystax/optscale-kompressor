//! Steps 2 to 6 of the pipeline: decide what body to forward.
//!
//! Every step that declines returns a passthrough: the client's own bytes, or
//! those bytes with the retrieve tool where the conversation is to have it.

use std::collections::BTreeMap;

use bytes::Bytes;
use http::{HeaderMap, Method};
use kompressor_core::auth::Identity;
use kompressor_core::config::{ColdRecompact, FrozenPrefix, ProxyConfig, RetrieveTool};
use kompressor_engine::estimate_tokens;
use kompressor_engine::messages::{Message, PrefixCache};
use kompressor_engine::options::{EngineOptions, EngineOptionsPatch};
use kompressor_engine::read_lifecycle::{Maturity, ReadDecision, ReadPolicy};
use kompressor_engine::refs::RefId;
use kompressor_wire::{ApiFamily, Walk, walker_for};
use serde_json::{Value, json};

use super::Prepared;
use super::compress::{compress_with_ledger, compressible_tokens, outside_tokens};
use super::ingress::{is_json, streams_by_header, unparsed_asks_to_stream};
use super::inline::{affordable_inline, wanted_fragments};
use super::prefix::{discard_would_break_the_prefix, record_discard, thaw_the_uncached_tail};
use super::tools::{offer_tool, passthrough_with_stable_tools};
use crate::failopen::Stage;
use crate::mode::ProxyMode;
use crate::recompact::Cold;
use crate::{ProxyState, tool};

/// The request being rewritten, as the steps below read it.
#[derive(Clone, Copy)]
pub(super) struct Request<'a> {
    pub(super) state: &'a ProxyState,
    pub(super) identity: &'a Identity,
    pub(super) mode: ProxyMode,
    pub(super) family: Option<ApiFamily>,
    pub(super) method: &'a Method,
    pub(super) headers: &'a HeaderMap,
    pub(super) request_id: &'a str,
    pub(super) provider: &'a str,
    pub(super) path_model: Option<&'a str>,
    pub(super) conversation: Option<u64>,
    /// Whether this request will ask for one-hour cache entries, decided before
    /// compression so a promotion is priced at the write it will cost.
    pub(super) long_ttl: bool,
    /// This request finds the provider's cache gone; see `cold_turn`.
    pub(super) cold: Option<Cold>,
    /// Whether the retrieve tool may be offered on this transport at all: not
    /// where the answer comes back in a framing the loop cannot read.
    pub(super) retrieve_allowed: bool,
}

impl Request<'_> {
    /// The recompaction this turn makes, if it makes one: a request with no
    /// conversation has no floor to lower and no ledger to extend.
    fn recompacting(&self) -> Option<Cold> {
        self.cold.filter(|_| self.conversation.is_some())
    }
}

pub(super) async fn rewrite(request: &Request<'_>, body: Bytes) -> Prepared {
    let Request {
        state,
        identity,
        mode,
        family,
        method,
        headers: request_headers,
        request_id,
        conversation,
        ..
    } = *request;
    // This provider's settings: `proxy.providers` applied over the defaults.
    let config = state.core.config_for(family.map(ApiFamily::provider));
    let proxy = &config.proxy;
    let Some(family) = family else {
        let stream = unparsed_asks_to_stream(&body, request_headers);
        return Prepared::passthrough(body, stream, None);
    };
    if mode.is_off() || !proxy.enabled || method != Method::POST || !is_json(request_headers) {
        let stream = unparsed_asks_to_stream(&body, request_headers);
        // The model still goes on the row, so the control arm can be priced
        // per model like the treated one; the body is forwarded untouched.
        let model = mode.is_off().then(|| stated_model(&body)).flatten();
        return Prepared::passthrough(body, stream, model);
    }

    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        state.failopen.record(Stage::Parse, &"body is not JSON");
        let stream = unparsed_asks_to_stream(&body, request_headers);
        return Prepared::passthrough(body, stream, None);
    };
    let stream = value
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| streams_by_header(request_headers));

    // The walker is used and dropped before the engine runs: it is a boxed
    // trait object that is not `Send`, and holding one across the compression
    // await would make this whole future unspawnable.
    let walked = walker_for(family).walk(&value);
    let Some(mut walk) = walked else {
        state
            .failopen
            .record(Stage::Walk, &"unrecognised request shape");
        return Prepared::passthrough(body, stream, None);
    };
    if let Some(model) = request.path_model {
        walk.model = Some(model.to_owned());
    }
    let model = walk.model.clone();

    // The same estimator the engine uses. Gating here on a cheap `len/4` while
    // measuring the saving with this one makes the skip decision and the
    // reported saving answers to two different questions.
    // Resolved before the token gate, not after. The gate's early return still
    // has to decide whether to offer the retrieve tool, and that decision is the
    // engine's effective mode rather than the proxy's patch -- offering it on
    // some turns of a conversation and not others is what moves the prefix.
    let options = engine_options(request, proxy, family);

    thaw_what_is_not_cached(request, proxy, &mut walk);

    let as_it_arrived = AsItArrived {
        proxy,
        engine_mode: options.mode,
        family,
        body,
        stream,
        model,
        retrieve_allowed: request.retrieve_allowed,
    };

    // Recoverable means the model can ask for what was elided. A `tool_choice`
    // of `"none"`, or one forcing a different tool, takes that away for this
    // request: it would answer from markers it is not allowed to resolve.
    if options.mode == kompressor_engine::Mode::Recoverable
        && proxy.retrieve_tool != RetrieveTool::Never
        && tool::choice_forbids_retrieval(&value, family)
    {
        tracing::debug!(
            request_id,
            "tool_choice forbids the retrieve tool; forwarding as it arrived"
        );
        return as_it_arrived.forward();
    }

    let before = compressible_tokens(&walk);
    if before < proxy.min_tokens {
        tracing::debug!(
            tokens = before,
            "below proxy.min_tokens; forwarding as it arrived"
        );
        return as_it_arrived.forward();
    }

    let Some((saved, read_decisions)) =
        compress_walk(request, proxy, &options, family, &value, &mut walk, before).await
    else {
        return as_it_arrived.forward();
    };

    let rewritten = kompressor_wire::apply_walk(&mut value, &walk);
    let after = compressible_tokens(&walk);
    if rewritten > 0 && after >= before && !discard_would_break_the_prefix(state, conversation) {
        // the engine guards this per slot; the total is guarded here because a
        // body that grew is a body we should never have touched
        state
            .failopen
            .record(Stage::Discarded, &"compression did not shrink the prompt");
        record_discard(state, identity, request_id);
        return as_it_arrived.forward();
    }

    let injected = request.retrieve_allowed
        && offer_tool(
            state,
            proxy,
            options.mode,
            family,
            &as_it_arrived.body,
            &walk,
            &mut value,
        );

    let strip_usage = stream && proxy.force_usage && force_usage(&mut value, family);

    if rewritten == 0 && !injected && !strip_usage {
        // nothing was changed, so the provider sees the client's own bytes
        return as_it_arrived.untouched();
    }

    finish(
        request,
        as_it_arrived,
        value,
        Rewritten {
            saved,
            slots: rewritten,
            read_decisions,
            injected,
            strip_usage,
        },
    )
}

/// Take the freeze off messages the marker covers and the provider has not
/// cached.
///
/// Before the token gate, not after it: a turn whose only new content is
/// the marked final message measures as nothing while that message is
/// pinned, goes out whole, and is compressed the turn after — the very
/// rewrite this exists to prevent. Read without recording, because the
/// floor is set by the first request that gets past the gate.
///
/// A turn that finds the cache gone thaws everything: nothing is cached to
/// keep, and what it sends is what every later turn will send. The floor
/// itself is lowered only once that body is on its way (`commit_recompaction`), so a turn
/// that falls open here leaves the conversation exactly as it was.
fn thaw_what_is_not_cached(request: &Request<'_>, proxy: &ProxyConfig, walk: &mut Walk) {
    let Request {
        state,
        conversation,
        ..
    } = *request;
    let recompacting = request.recompacting();
    if proxy.frozen_prefix == FrozenPrefix::FirstSeen
        && let Some(held) = recompacting
            .map(|_| 0)
            .or_else(|| conversation.and_then(|key| state.prefixes.held_floor(key)))
        && held < walk.frozen_message_count
    {
        thaw_the_uncached_tail(walk, held);
    }
}

/// What a declined request falls back to: the client's bytes, and what is
/// needed to add the retrieve tool to them.
struct AsItArrived<'a> {
    proxy: &'a ProxyConfig,
    engine_mode: kompressor_engine::Mode,
    family: ApiFamily,
    body: Bytes,
    stream: bool,
    model: Option<String>,
    retrieve_allowed: bool,
}

impl AsItArrived<'_> {
    /// The client's bytes, with the retrieve tool where the conversation is
    /// meant to have it.
    fn forward(self) -> Prepared {
        passthrough_with_stable_tools(
            self.proxy,
            self.engine_mode,
            self.family,
            self.body,
            self.stream,
            self.model,
            self.retrieve_allowed,
        )
    }

    /// The client's bytes exactly.
    fn untouched(self) -> Prepared {
        Prepared::passthrough(self.body, self.stream, self.model)
    }
}

/// What the rewrite did to the request.
struct Rewritten {
    saved: u32,
    slots: usize,
    read_decisions: Vec<(u64, ReadDecision)>,
    injected: bool,
    strip_usage: bool,
}

/// Serialize the rewritten request, or fall back when it came out larger.
fn finish(
    request: &Request<'_>,
    as_it_arrived: AsItArrived<'_>,
    value: Value,
    done: Rewritten,
) -> Prepared {
    let Request {
        state,
        identity,
        request_id,
        conversation,
        ..
    } = *request;
    let recompacting = request.recompacting();
    let Rewritten {
        saved,
        slots: rewritten,
        read_decisions,
        injected,
        strip_usage,
    } = done;
    match serde_json::to_vec(&value) {
        Ok(out) => {
            let out = Bytes::from(out);
            if out.len() > as_it_arrived.body.len()
                && rewritten > 0
                && !discard_would_break_the_prefix(state, conversation)
            {
                state
                    .failopen
                    .record(Stage::Discarded, &"the rewritten body is larger");
                record_discard(state, identity, request_id);
                return as_it_arrived.forward();
            }
            tracing::info!(
                saved_tokens = saved,
                rewritten_slots = rewritten,
                injected_tool = injected,
                "compressed"
            );
            // Not committed here. This body still has to be re-encoded the
            // way it arrived, and if that fails the client's original goes
            // out instead; `run` lowers the freeze and extends the ledger
            // once it knows which.
            let recompacted = recompacting
                .zip(conversation)
                .map(|(kind, key)| (kind, state.recompact.would_hold(key, &read_decisions)));
            let pending_recompaction = recompacting
                .zip(conversation)
                .map(|(_, key)| (key, read_decisions));
            let AsItArrived { stream, model, .. } = as_it_arrived;
            Prepared {
                json: Some(value),
                saved_tokens: saved,
                injected,
                strip_usage,
                prefix: conversation,
                recompacted,
                pending_recompaction,
                // The rest is stamped by `prepare`, on every outcome alike.
                ..Prepared::passthrough(out, stream, model)
            }
        }
        Err(error) => {
            state.failopen.record(Stage::Discarded, &error);
            as_it_arrived.untouched()
        }
    }
}

/// The model a body names, when it parses.
fn stated_model(body: &Bytes) -> Option<String> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

/// The engine options this request runs under: the operator's, with the mode
/// this request asked for and the read lifecycle withheld where it would break
/// the prefix.
fn engine_options(request: &Request<'_>, proxy: &ProxyConfig, family: ApiFamily) -> EngineOptions {
    let Request {
        state,
        identity,
        mode,
        conversation,
        ..
    } = *request;
    state.core.options_for_provider(
        identity,
        Some(family.provider()),
        Some(&EngineOptionsPatch {
            mode: mode.engine_mode(),
            // The proxy's own knob can withhold the read lifecycle but never
            // grant it: `proxy.stale_read = false` is an operator saying "not
            // on this surface", while leaving it true means "whatever the
            // engine is configured to do" rather than overriding it.
            //
            // `first_seen` withholds it too, because the two cannot both be
            // had. Compressing history only pays while the provider's cache
            // keeps hitting, and that rests on the prefix-monotonic invariant
            // `crossturn` states: a message is matched only against strictly
            // earlier ones, so appending a turn never rewrites an earlier one.
            // Stale-read is the single transform that breaks it — a later
            // write to the same path replaces the read before it — and a
            // rewrite inside the cached prefix costs a re-write of everything
            // from that byte on.
            //
            // Measured, turn five to turn six of a Harbor run: the read went
            // out and was cached, the edit arrived, and 4,324 cached tokens
            // were written again at 1.25x. The trade does not come back: at
            // Opus rates, re-writing a 20,000-token suffix to remove a
            // 2,000-token read needs ~125 further turns to break even, against
            // sessions that run 20 to 70.
            //
            // `cold_recompact` is what lets the two be had together: the
            // replacement is then decided only on a turn whose cache is
            // already lost and replayed on every other, so `first_seen` no
            // longer has to withhold it.
            enable_stale_read: (!proxy.stale_read
                || (proxy.frozen_prefix == FrozenPrefix::FirstSeen
                    // A request with no conversation has no ledger to replay
                    // from, and would decide on every run.
                    && (proxy.cold_recompact == ColdRecompact::Off || conversation.is_none())))
            .then_some(false),
            ..Default::default()
        }),
    )
}

/// Compress the walked messages in place, freezing what the provider still has
/// cached. Returns the tokens saved and what was decided about file reads, or
/// `None` when the engine declined.
async fn compress_walk(
    request: &Request<'_>,
    proxy: &ProxyConfig,
    options: &EngineOptions,
    family: ApiFamily,
    value: &Value,
    walk: &mut Walk,
    before: u32,
) -> Option<(u32, Vec<(u64, ReadDecision)>)> {
    let Request {
        state,
        identity,
        request_id,
        provider,
        conversation,
        long_ttl,
        ..
    } = *request;
    // Is the freeze protecting a cache that still exists? Fingerprinted over
    // the frozen messages as they arrived, before the engine touches them —
    // that is what the provider cached on, and it has to be the same bytes
    // next turn for the lookup to mean anything.
    //
    // The identity `prefix_identity` already resolved, passed in rather than
    // derived a second time. Two derivations of "which conversation is this"
    // is a bug waiting for the day they disagree, and that day came: this one
    // read `take(frozen_count.min(1))` while the other read `take(1)`, so they
    // agreed only while something was frozen AND the head was one message.
    // When the identity became a learned prefix the two diverged on every
    // request, the floor was filed under one key and looked up under another,
    // and three first_seen tests went from compressing to compressing nothing.
    let prefix_cache = conversation
        .map(|key| state.prefixes.state(key))
        .unwrap_or(PrefixCache::Warm);
    if prefix_cache == PrefixCache::Cold {
        tracing::info!(
            request_id,
            frozen = walk.frozen_message_count,
            "the provider reported no cache read for this prefix last turn; \
             lifting the freeze"
        );
    }

    let frozen = frozen_messages(request, proxy, walk);
    if prefix_cache == PrefixCache::Cold {
        lift_protection(walk);
    }

    // Counts beside the ids: the engine prices a promotion's prefix rewrite
    // against how often the fragment would otherwise be fetched again, and this
    // is the only place that number is known.
    let fetches = state.prefixes.demand(conversation);
    let keep_inline = fragments_to_keep(request, proxy, &walk.messages, &fetches, before);

    let messages = std::mem::take(&mut walk.messages);

    let ledger = reads_ledger(request, proxy);

    // `proxy.elision_gate = "net_cost"`: the engine prices each new message's
    // elision against this conversation's prompt, and replays its pins.
    let options = &crate::netgate::gated_options(
        options.clone(),
        proxy,
        &state.prefixes,
        conversation,
        family,
        walk.model.as_deref(),
        long_ttl,
        before.saturating_add(outside_tokens(value)),
    );
    let (messages, saved, read_decisions) = compress_with_ledger(
        state,
        identity,
        messages,
        frozen,
        prefix_cache,
        options,
        request_id,
        family,
        walk.model.as_deref(),
        provider,
        // What this conversation has already fetched back, plus anything this
        // turn appears to be asking about. Empty for almost every request, and
        // the engine short-circuits on empty.
        keep_inline,
        fetches,
        // Measured from what this provider has actually reported, not assumed.
        state.prefixes.cache_hit_per_mille(),
        outside_tokens(value),
        // At the TTL this request will ask for: a rewrite under one-hour
        // entries is written at 2x, not 1.25x.
        Some(
            state
                .prefixes
                .promotion_pricing(crate::prefixcache::CachePrices::for_model(
                    family,
                    walk.model.as_deref(),
                    long_ttl,
                )),
        ),
        conversation,
        time_to_compress(state, proxy, conversation),
        ledger,
    )
    .await?;
    walk.messages = messages;
    Some((saved, read_decisions))
}

/// How long this request may wait for compression.
///
/// Longer once a turn of the conversation has gone out compressed: the
/// provider's cache then holds the compressed history, and forwarding the
/// original writes it all again. See `ProxyConfig::compress_timeout_cached`.
fn time_to_compress(
    state: &ProxyState,
    proxy: &ProxyConfig,
    conversation: Option<u64>,
) -> std::time::Duration {
    if conversation.is_some_and(|key| state.prefixes.was_compressed(key)) {
        proxy.compress_timeout.max(proxy.compress_timeout_cached)
    } else {
        proxy.compress_timeout
    }
}

/// How many leading messages the engine must leave alone.
///
/// How much of this conversation the provider has actually cached, which is
/// not what the client's marker says. Claude Code marks its *final*
/// message, so the marker-derived floor covers the messages that arrived
/// this turn — bytes that are about to be cached, not bytes that are. See
/// `PrefixTracker::floor`.
fn frozen_messages(request: &Request<'_>, proxy: &ProxyConfig, walk: &Walk) -> usize {
    let Request {
        state,
        request_id,
        conversation,
        ..
    } = *request;
    let frozen = match proxy.frozen_prefix {
        FrozenPrefix::Marker => walk.frozen_message_count,
        FrozenPrefix::FirstSeen if request.recompacting().is_some() => 0,
        FrozenPrefix::FirstSeen => conversation
            .map(|key| state.prefixes.floor(key, walk.frozen_message_count))
            // Nothing frozen means no prefix to have an opinion about, and the
            // marker count is already zero.
            .unwrap_or(walk.frozen_message_count),
    };
    if frozen < walk.frozen_message_count {
        tracing::debug!(
            request_id,
            marker = walk.frozen_message_count,
            cached = frozen,
            "the client's marker freezes further than the provider has cached; \
             compressing the difference"
        );
    }
    frozen
}

/// Let the engine's rewrite reach what was protected only while it was cached.
///
/// `cache_control` protects in four places, and lifting three of them
/// changes nothing while the fourth holds. `SlotOrigin::protected` is the
/// fourth: `apply_walk` skips a protected origin, so the engine's rewrite
/// never reaches the body it came from. Measured — the engine reported
/// `before=10404 after=556` on a cold prefix and the request went out
/// byte-identical.
///
/// Cleared here rather than in the walker because the walker has no way to
/// know: it runs before anything has asked the tracker, and its trait takes
/// the body alone. The reason lives on the slot, so the origin is matched
/// back to it by index.
fn lift_protection(walk: &mut Walk) {
    let liftable: Vec<bool> = walk
        .origins
        .iter()
        .map(
            |origin| match walk.messages.get(origin.message).map(|m| &m.content) {
                Some(kompressor_engine::messages::MessageContent::Blocks(slots)) => {
                    slots.get(origin.slot).is_some_and(|slot| {
                        slot.protection == kompressor_engine::messages::Protection::WhileCached
                    })
                }
                _ => false,
            },
        )
        .collect();
    for (origin, lift) in walk.origins.iter_mut().zip(liftable) {
        if lift {
            origin.protected = false;
        }
    }
}

/// The fragments to leave inline this turn, within what the request can afford.
///
/// Both routes to keeping a fragment inline: fetched twice already, or
/// asked about now. The second is the only recovery path a relayed
/// websocket has, because that transport runs no retrieve loop.
fn fragments_to_keep(
    request: &Request<'_>,
    proxy: &ProxyConfig,
    messages: &[Message],
    fetches: &[(RefId, u32)],
    before: u32,
) -> Vec<RefId> {
    let Request {
        state,
        identity,
        conversation,
        ..
    } = *request;
    let mut keep_inline: Vec<RefId> = fetches.iter().map(|(id, _)| *id).collect();
    let wanted = wanted_fragments(state, identity, conversation, messages);
    for &(id, _) in &wanted {
        if !keep_inline.contains(&id) {
            keep_inline.push(id);
        }
    }
    affordable_inline(
        messages,
        keep_inline,
        before,
        proxy.keep_inline_max_percent,
        |id| {
            if let Some((_, tokens)) = wanted.iter().find(|(found, _)| found == id) {
                return *tokens;
            }
            state
                .core
                .peek(identity, id)
                .map(|fragment| estimate_tokens(&fragment, ""))
                .unwrap_or(0)
        },
    )
}

/// The conversation's record of file reads, and what may be decided about them
/// this turn.
///
/// With `cold_recompact` on the read lifecycle replays this conversation's
/// ledger on every turn, and decides only on the one being recompacted.
fn reads_ledger(
    request: &Request<'_>,
    proxy: &ProxyConfig,
) -> Option<(BTreeMap<u64, ReadDecision>, Option<ReadPolicy>)> {
    let Request {
        state,
        conversation,
        ..
    } = *request;
    (proxy.cold_recompact != ColdRecompact::Off && proxy.frozen_prefix == FrozenPrefix::FirstSeen)
        .then_some(conversation)
        .flatten()
        .map(|key| {
            // Staleness is always decided on a recompacted turn; what else
            // is, is the operator's.
            let decide = request.recompacting().map(|_| ReadPolicy {
                superseded: proxy.superseded_reads,
                matured: proxy.matured_reads.then_some(Maturity {
                    quiesce_turns: proxy.matured_quiesce_turns,
                    max_hold_turns: proxy.matured_max_hold_turns,
                    min_bytes: proxy.matured_min_bytes,
                }),
            });
            (state.recompact.reads(key), decide)
        })
}

/// Ask for usage on a streamed OpenAI completion, reporting whether we had to.
///
/// Only OpenAI Chat has this knob: Responses reports usage in its
/// `response.completed` event and Anthropic in `message_delta`, both
/// unconditionally.
pub(super) fn force_usage(value: &mut Value, family: ApiFamily) -> bool {
    if family != ApiFamily::OpenAiChat {
        return false;
    }
    // Only where the body itself asks to stream. The caller's idea of
    // "streaming" also takes `Accept: text/event-stream` when the body has no
    // flag, and `stream_options` on a request without `"stream": true` is one
    // the provider answers with 400: a completion that would have succeeded,
    // refused because of what was added to it here.
    if value.get("stream").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let already = value
        .pointer("/stream_options/include_usage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if already {
        return false;
    }
    let Some(object) = value.as_object_mut() else {
        return false;
    };
    match object.get_mut("stream_options") {
        Some(Value::Object(options)) => {
            options.insert("include_usage".to_string(), json!(true));
        }
        _ => {
            object.insert("stream_options".to_string(), json!({"include_usage": true}));
        }
    }
    true
}
