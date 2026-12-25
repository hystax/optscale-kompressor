//! Turning the upstream's answer into the client's.

use std::time::Instant;

use axum::body::Body;
use axum::response::Response;
use http::{HeaderMap, StatusCode};
use kompressor_wire::ApiFamily;
use serde_json::{Value, json};

use super::Prepared;
use super::recorder::Recorder;
use crate::mode::ProxyMode;
use crate::retrieve::{Budget, Retriever};
use crate::stream::{ClientChunk, StreamRelay};
use crate::upstream::Outbound;
use crate::{ProxyState, bodycapture, headers, nonstream};

#[allow(clippy::too_many_arguments)]
pub(super) async fn buffered_response(
    state: ProxyState,
    outbound: Outbound,
    upstream: reqwest::Response,
    family: Option<ApiFamily>,
    retriever: Option<Retriever>,
    budget: Budget,
    prepared: Prepared,
    recorder: Recorder,
    request_id: String,
    mode: ProxyMode,
    started: Instant,
) -> Response {
    let path = outbound.path();
    let proxy = &state.core.config().proxy;
    let relayed = match nonstream::run(
        outbound.with_timeout(proxy.upstream_read_timeout),
        upstream,
        family,
        retriever.as_ref(),
        budget,
        &state.failopen,
        proxy.max_body_bytes,
    )
    .await
    {
        Ok(relayed) => relayed,
        Err(error) => {
            let message = match error {
                crate::upstream::BodyError::TooLarge { .. } => {
                    "the upstream response exceeded proxy.max_body_bytes"
                }
                crate::upstream::BodyError::Transport(ref cause)
                    if cause.is_body() || cause.is_decode() =>
                {
                    "the upstream response was incomplete"
                }
                crate::upstream::BodyError::Transport(_) => "the upstream could not be reached",
            };
            tracing::warn!(request_id = %request_id, %path, %error, "{message}; answered 502");
            recorder.finish(None, 0, 0, None, started, Some(error.to_string()));
            return error_response(StatusCode::BAD_GATEWAY, message, &request_id);
        }
    };

    log_upstream_status(relayed.status, &request_id, &path);
    let mut response_headers = headers::client_headers(&relayed.headers);
    headers::annotate(
        &mut response_headers,
        &request_id,
        mode.as_str(),
        prepared.saved_tokens,
        relayed.rounds,
    );
    let mut recorder = recorder;
    let mut relayed = relayed;
    recorder.exchange = relayed.exchange.take();
    if family == Some(ApiFamily::AnthropicMessages) {
        recorder.stop_reason = serde_json::from_slice::<Value>(&relayed.body)
            .ok()
            .and_then(|body| body.get("stop_reason")?.as_str().map(str::to_string));
    }
    recorder.finish(
        Some(relayed.status.as_u16()),
        relayed.rounds,
        relayed.injected_tokens,
        relayed.usage.as_ref(),
        started,
        None,
    );

    let mut response = Response::new(Body::from(relayed.body));
    *response.status_mut() = relayed.status;
    *response.headers_mut() = response_headers;
    response
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_response(
    state: ProxyState,
    outbound: Outbound,
    upstream: reqwest::Response,
    family: Option<ApiFamily>,
    retriever: Option<Retriever>,
    budget: Budget,
    prepared: Prepared,
    recorder: Recorder,
    request_id: String,
    mode: ProxyMode,
    started: Instant,
) -> Response {
    let status = upstream.status();
    log_upstream_status(status, &request_id, &outbound.path());
    let mut response_headers = headers::client_headers(upstream.headers());
    // Rounds are reported as zero on a streamed response and cannot be
    // anything else: the headers go out before the first frame arrives, and a
    // retrieve round happens after it. The count the operator needs is on the
    // request's stats event, which is written when the relay finishes.
    headers::annotate(
        &mut response_headers,
        &request_id,
        mode.as_str(),
        prepared.saved_tokens,
        0,
    );

    // A family we do not walk has no turn to intercept, so its stream skips the
    // machine entirely and is piped through. Buffering it to look for a tool
    // call we could not have injected would hold every token back until the
    // provider finished the answer.
    let Some(family) = family else {
        // Piped as it was sent, so the length it was sent with still holds,
        // and a client that sizes a download or keeps the connection by it
        // still can. (`client_headers` drops it for the replies the proxy
        // rewrites; a reply reqwest decoded no longer carries one.)
        if let Some(length) = upstream.headers().get(http::header::CONTENT_LENGTH) {
            response_headers.insert(http::header::CONTENT_LENGTH, length.clone());
        }
        recorder.finish(Some(status.as_u16()), 0, 0, None, started, None);
        let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
        *response.status_mut() = status;
        *response.headers_mut() = response_headers;
        return response;
    };

    let config = state.core.config();
    let relay = StreamRelay {
        outbound,
        family,
        retriever,
        budget,
        buffer_limit: config.proxy.stream_buffer_bytes,
        hold_ceiling: config.proxy.max_body_bytes,
        buffer_timeout: config.proxy.stream_buffer_timeout,
        intercept_limit: config.proxy.stream_intercept_bytes,
        intercept_timeout: config.proxy.stream_intercept_timeout,
        keepalive: config.proxy.stream_keepalive,
        content_grace: config.proxy.stream_content_grace_bytes,
        strip_usage: prepared.strip_usage,
        failopen: state.failopen.clone(),
        log_payloads: config.log.payloads,
        capture: bodycapture::path(),
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<ClientChunk>(32);
    let mut recorder = recorder;
    tokio::spawn(async move {
        let mut outcome = relay.run(upstream, tx).await;
        recorder.stop_reason = outcome.stop_reason.clone();
        recorder.exchange = outcome.exchange.take();
        // A stream the client walked out on still gets a row, and the row says
        // so. Without the note it is a healthy 200 carrying usage for tokens
        // that reached nobody, which is worse than no row at all: it is a row
        // that lies.
        let failure = if outcome.client_gone {
            Some("client disconnected before the stream completed".to_string())
        } else if outcome.upstream_error {
            outcome
                .error_detail
                .clone()
                .or_else(|| Some("upstream stream ended early".to_string()))
        } else {
            None
        };
        recorder.finish(
            Some(status.as_u16()),
            outcome.rounds,
            outcome.injected_tokens,
            outcome.usage.as_ref(),
            started,
            failure,
        );
    });

    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    }));
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    response
}

/// Whether the upstream's response is the event stream the client asked for.
///
/// `asked_for_stream` is what the request said, and it decides the case where
/// the upstream says nothing: **chatgpt.com returns the Responses SSE stream
/// with no `Content-Type` at all** (measured 2026-09-22 against
/// `/backend-api/codex/responses`). Requiring the header there sent every
/// subscription stream down the buffered path — the relay never ran, so a
/// `optscale_kompressor_retrieve` call was never intercepted and reached the client
/// instead, which rejected it and answered from what was left. A wrong answer,
/// caused by compression, from a missing header.
///
/// A type that *is* present is still believed over what we asked for: an
/// upstream that says `application/json` is answering something other than the
/// stream, and treating that as SSE would hand the client an empty body.
pub(super) fn is_event_stream(headers: &HeaderMap, asked_for_stream: bool) -> bool {
    match headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    {
        Some(value) => value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream")),
        None => asked_for_stream,
    }
}

/// Say when the provider refused a request, at a level the default log keeps.
///
/// Refusals are relayed untouched, which is right, but they used to leave no
/// line at all: a client reporting "authentication failed" pointed at a log
/// showing nothing, and the log could not say whether the 401 came from the
/// provider or the request never arrived. The request id joins this line to
/// the stats row.
fn log_upstream_status(status: StatusCode, request_id: &str, path: &str) {
    if status.is_server_error() {
        tracing::warn!(request_id = %request_id, %path, status = status.as_u16(), "the upstream answered with an error");
    } else if status.is_client_error() {
        tracing::info!(request_id = %request_id, %path, status = status.as_u16(), "the upstream refused the request");
    }
}

/// The proxy's own errors, in the shape every provider client already parses.
pub(super) fn error_response(status: StatusCode, message: &str, request_id: &str) -> Response {
    let body = json!({"error": {"message": message, "type": "kompressor_proxy_error"}});
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    if let Ok(value) = http::HeaderValue::from_str(request_id) {
        response
            .headers_mut()
            .insert(http::HeaderName::from_static(headers::REQUEST_ID), value);
    }
    response
}
