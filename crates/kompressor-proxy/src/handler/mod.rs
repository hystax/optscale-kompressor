//! The request pipeline: §12.3, in order.
//!
//! Every step can decline, and declining always means the same thing — forward
//! what the client sent. That is the property the whole crate is organised
//! around, so the pipeline is written as a sequence that produces *what to
//! send*, rather than as a chain that can fail into an error response. The only
//! statuses this proxy originates are a 404 for a path with no upstream, a 413
//! for a body over the cap, and a 502 when the upstream could not be reached at
//! all: a provider that answered is always relayed, status and body, exactly as
//! it answered.

mod compress;
mod ingress;
mod inline;
mod outbound;
mod prefix;
mod prepare;
mod recorder;
mod respond;
mod rewrite;
mod tools;
use crate::mode::ProxyMode;
use crate::retrieve::Budget;
use crate::upstream::Outbound;
use crate::{ProxyState, route, websocket};
use axum::extract::State;
use axum::response::Response;
use bytes::Bytes;
use http::StatusCode;
use kompressor_core::auth::Identity;
use kompressor_core::config::{ProxyConfig, Upstream};
use kompressor_engine::read_lifecycle::ReadDecision;
use kompressor_wire::{ApiFamily, detect_family};
use serde_json::Value;
use std::time::Instant;
use tracing::Instrument;

use self::ingress::{matched_upstream, model_for_upstream, read_body, relay_websocket, request_id};
use self::outbound::{outbound_request, server_side_retriever};
use self::prepare::{ask_for_retention, prepare};
use self::respond::{buffered_response, error_response, is_event_stream, stream_response};

pub(crate) use compress::{compress_with_deadline, compressible_tokens};
pub(crate) use ingress::{resolve_identity, resolve_mode};
pub(crate) use inline::QueryWords;
#[cfg(test)]
use inline::query_is_about;
pub(crate) use recorder::Recorder;

/// Handle one proxied request.
///
/// A thin wrapper so that every log line inside the pipeline — including the
/// ones the engine and the store emit — carries the request id the client can
/// correlate against, without the span being entered across an await.
pub(crate) async fn handle(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Response {
    let request_id = request_id(request.headers());
    let span = tracing::info_span!("proxy", request_id = %request_id);
    run(state, request, request_id).instrument(span).await
}

async fn run(state: ProxyState, request: axum::extract::Request, request_id: String) -> Response {
    let started = Instant::now();
    let (parts, body) = request.into_parts();
    let config = state.core.config();
    let proxy = &config.proxy;

    // Before a mount is chosen for it; see `has_dot_segment`.
    if route::has_dot_segment(parts.uri.path()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "the request path has a `.` or `..` segment",
            &request_id,
        );
    }

    // Classified before routing, not just before header policy: under a
    // subscription the same path belongs to a different host.
    let auth_mode = crate::authmode::classify(&parts.headers);
    let Some(matched) = matched_upstream(proxy, &parts, auth_mode) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "no upstream is configured for this path",
            &request_id,
        );
    };
    let upstream: &Upstream = &matched;
    let route = route::route_for(
        upstream,
        parts.uri.path(),
        parts.uri.query(),
        auth_mode.is_subscription(),
    );

    // Before the body is read, because there is not one: an upgrade is a GET
    // with a handshake attached. Left to fall through, it reaches the forward
    // path as a plain GET, the switch never happens, and the upstream answers
    // 405 on a path that takes POSTs — which is what a wrapped codex met seven
    // times per session before falling back to HTTPS.
    //
    // Gated, and on by default. The gate is `is_upgrade` and nothing else, so
    // this branch is the *only* thing the flag changes: an ordinary request
    // matches neither required header, falls past it, and takes the same
    // forward path it always did. Both transports are served at once.
    // See `ProxyConfig::websocket_relay` for what relaying costs.
    if proxy.websocket_relay && websocket::is_upgrade(&parts.headers) {
        return relay_websocket(&state, parts, upstream, &route, auth_mode, request_id).await;
    }

    let Some(arrived) = read_body(&state, &parts.headers, body, proxy.max_body_bytes).await else {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds the configured maximum",
            &request_id,
        );
    };

    let family = if upstream.api_family.eq_ignore_ascii_case("passthrough") {
        None
    } else {
        detect_family(&route.path)
    };
    // Kept apart from `arrived.decoded`, so a renamed model reads as a rewritten body and
    // is re-encoded rather than forwarded as the bytes that arrived.
    let body = model_for_upstream(arrived.decoded.clone(), family, route.origin());
    let identity = resolve_identity(&state, &parts.headers);
    let mode = resolve_mode(
        &state,
        &parts.headers,
        &identity,
        family.map(ApiFamily::provider),
    );
    tracing::debug!(
        tenant = %identity.tenant.as_str(),
        upstream = %upstream.name,
        mode = mode.as_str(),
        "routing"
    );
    let mut prepared = prepare(
        &state,
        &identity,
        mode,
        family,
        &parts.method,
        &parts.headers,
        body,
        &request_id,
        upstream.name.as_str(),
    )
    .await;
    // After every rewrite, so it rides on whatever goes out, compressed or
    // not, and before the capture, so the capture shows it.
    let retention = ask_for_retention(
        &state,
        family,
        upstream.name.as_str(),
        route.origin(),
        auth_mode.is_subscription(),
        &mut prepared,
    );

    // The client is back in this conversation, so whatever was keeping its
    // cache warm has done its job. Cancelled before this request is sent, so a
    // ping cannot race the request it was waiting for.
    if let Some(conversation) = prepared.prefix {
        state.keepwarm.cancel(conversation, prepared.messages);
    }

    let (outbound, keep_warm) = outbound_request(
        &state,
        proxy,
        &identity,
        family,
        &parts,
        upstream,
        &route,
        auth_mode,
        &request_id,
        arrived,
        &mut prepared,
    );
    let outbound = outbound.with_retention(retention).with_started(started);

    if config.log.payloads {
        tracing::debug!(
            injected = prepared.injected,
            stream = prepared.stream,
            saved_tokens = prepared.saved_tokens,
            execution = ?proxy.retrieve_execution,
            "prepared"
        );
    }
    let mut recorder = Recorder::new(
        &state,
        &identity,
        &request_id,
        family,
        &prepared,
        route.origin(),
        // Taken before `outbound` is moved into whichever path sends it.
        outbound.waited(),
    );
    recorder.timing = Some(outbound.timing());
    recorder.keep_warm = keep_warm;

    send(
        &state, proxy, identity, family, mode, outbound, prepared, recorder, request_id, started,
    )
    .await
}

/// Send the request, and answer the client with what came back.
#[allow(clippy::too_many_arguments)]
async fn send(
    state: &ProxyState,
    proxy: &ProxyConfig,
    identity: Identity,
    family: Option<ApiFamily>,
    mode: ProxyMode,
    outbound: Outbound,
    prepared: Prepared,
    recorder: Recorder,
    request_id: String,
    started: Instant,
) -> Response {
    let retriever = server_side_retriever(
        state,
        proxy,
        &identity,
        &request_id,
        family,
        &prepared,
        &outbound,
    );
    let budget = Budget::new(
        proxy.retrieve_max_rounds,
        proxy.retrieve_max_tokens_per_request,
    );

    // Dispatch on the actual response. The stream flag is only a hint:
    // providers can return a JSON completion or SSE regardless of the flag.
    // Both paths must intercept our tools without resending the first turn.
    let upstream = match outbound.send().await {
        Ok(response) => response,
        Err(error) => {
            let path = outbound.path();
            tracing::warn!(request_id = %request_id, %path, %error, "the upstream could not be reached; answered 502");
            recorder.finish(None, 0, 0, None, started, Some(error.to_string()));
            return error_response(
                StatusCode::BAD_GATEWAY,
                "the upstream could not be reached",
                &request_id,
            );
        }
    };

    // An endpoint of no family this proxy walks is piped, whatever it
    // answers with. There is no turn in it to intercept, so reading it whole
    // first buys nothing and costs the caller the stream: a model server's
    // NDJSON chat arrived all at once when generation had finished, chunked
    // audio likewise, and anything past `max_body_bytes` -- a file download --
    // was a 502. `stream_response` already pipes such a family; it was only
    // reached for `text/event-stream`.
    if family.is_none()
        || (upstream.status().is_success() && is_event_stream(upstream.headers(), prepared.stream))
    {
        stream_response(
            state.clone(),
            outbound,
            upstream,
            family,
            retriever,
            budget,
            prepared,
            recorder,
            request_id,
            mode,
            started,
        )
        .await
    } else {
        buffered_response(
            state.clone(),
            outbound,
            upstream,
            family,
            retriever,
            budget,
            prepared,
            recorder,
            request_id,
            mode,
            started,
        )
        .await
    }
}

/// What the compression stage decided to send.
pub(crate) struct Prepared {
    /// The bytes that go upstream.
    pub(crate) body: Bytes,
    /// The parsed outgoing body, kept only when a retrieve round may need to
    /// extend it.
    pub(crate) json: Option<Value>,
    /// Estimated prompt tokens the compression removed.
    saved_tokens: u32,
    /// The retrieve tool was added, so the model may call it.
    injected: bool,
    /// The client asked for a streamed response.
    stream: bool,
    /// We added `include_usage`; the client did not ask for it.
    strip_usage: bool,
    pub(crate) model: Option<String>,
    /// The frozen prefix this request carried, so the cache-read count the
    /// provider reports can be filed against it for next turn. `None` when
    /// nothing was frozen — there is no prefix to have an opinion about.
    pub(crate) prefix: Option<u64>,
    /// How many messages the request carried, stamped with `prefix`: what tells
    /// the conversation coming back from another that opened the same way.
    pub(crate) messages: Option<usize>,
    /// The request asked for one-hour cache entries, which outlast any pause a
    /// keep-warm ping would bridge.
    pub(crate) one_hour: bool,
    /// What was observed of the request's cacheable prefix, stamped by
    /// `prepare` for the statistics row. Never read to decide anything.
    observation: Option<kompressor_stats::context::PrefixObservation>,
    /// The conversation's opening, for `prompt_cache_key`.
    opening: Option<u64>,
    /// This turn found the provider's cache gone and was recompacted, with
    /// how many stale reads the conversation's ledger now holds.
    recompacted: Option<(crate::recompact::Cold, usize)>,
    /// The `anthropic-beta` header to send in place of the client's, when
    /// `proxy.sticky_beta` put back tokens the request left out.
    betas: Option<http::HeaderValue>,
    /// A recompaction to commit once this body is certain to go upstream as
    /// rewritten: the conversation, and what the turn decided about its reads.
    pending_recompaction: Option<(u64, Vec<(u64, ReadDecision)>)>,
    /// The conversation's reservation for that recompaction, taken when the
    /// turn was found cold. Committed with it, and released by being dropped
    /// on every other way out of the request.
    reservation: Option<crate::recompact::Reservation>,
    /// This request's place among all requests, by arrival
    /// ([`crate::recompact::Recompact::ticket`]).
    ticket: u64,
    /// Bytes `proxy.tools_compact` took out of the tool definitions.
    tools_compacted_bytes: usize,
    /// Bytes it would take out, where it is not applied.
    tools_compactable_bytes: usize,
    /// Bytes of earlier-turn reasoning taken out of the conversation.
    reasoning_elided_bytes: usize,
    /// Where this request's retrieve exchange is filed, under
    /// `proxy.retrieve_replay`.
    replay_anchor: Option<crate::replay::Anchor>,
    /// What replayed retrieve exchanges added to this body, for the savings to
    /// be charged with.
    replayed: crate::replay::Size,
}

impl Prepared {
    /// The request as it arrived, untouched.
    fn passthrough(body: Bytes, stream: bool, model: Option<String>) -> Prepared {
        Prepared {
            prefix: None,
            messages: None,
            one_hour: false,
            observation: None,
            opening: None,
            recompacted: None,
            betas: None,
            pending_recompaction: None,
            reservation: None,
            ticket: 0,
            tools_compacted_bytes: 0,
            tools_compactable_bytes: 0,
            reasoning_elided_bytes: 0,
            replay_anchor: None,
            replayed: Default::default(),
            body,
            json: None,
            saved_tokens: 0,
            injected: false,
            stream,
            strip_usage: false,
            model,
        }
    }
}

/// What `prefix_identity` learned while it had the body open.
struct Identified {
    fingerprint: u64,
    /// Messages the request carried.
    messages: usize,
    /// The request as the client sent it, reduced for the drift comparison.
    incoming: crate::drift::Segments,
    /// Conversation text the engine can see, in bytes.
    text_bytes: u64,
    /// How long the conversation had been idle as this request arrived.
    idle: Option<crate::drift::Idle>,
    /// The names of the tools the client sent, in its order.
    tool_names: Vec<String>,
    /// The conversation's opening, which stays the same on every turn and
    /// across a restart: what `prompt_cache_key` is derived from.
    opening: u64,
    family: ApiFamily,
    /// What a recompaction would decide about this conversation's file reads
    /// right now, in bytes. Measured for the statistics; acted on nowhere.
    reads: kompressor_engine::messages::ReadOpportunity,
    /// Retrieve exchanges to splice back in, under `proxy.retrieve_replay`.
    replay: crate::replay::Plan,
    /// Where this request's own exchange would be filed, if its loop runs.
    replay_anchor: Option<crate::replay::Anchor>,
}

#[cfg(test)]
mod tests;
