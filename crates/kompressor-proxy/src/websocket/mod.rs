//! Relaying a websocket upgrade to the upstream that can answer it.
//!
//! # What this fixes
//!
//! Codex opens `/v1/responses` over a websocket first and falls back to HTTPS
//! only when that fails. Without this module the upgrade reached the ordinary
//! forward path, where it is a GET with some curious headers: the switching
//! handshake never happens, the GET goes upstream on its own, and the provider
//! answers `405 Method Not Allowed` because that path takes POSTs. Measured
//! against a wrapped codex, which then logged seven failed connects, waited
//! about eight seconds, and fell back — every session, to reach a transport it
//! would have used immediately if the proxy had simply got out of the way.
//!
//! The eight seconds are the small part. The fallback is not ours and we do not
//! control it: a client that stops falling back, or ships with it off, talks to
//! the provider over a transport this proxy cannot see. Nothing is compressed,
//! every health check stays green, and no error is printed anywhere — the exact
//! silent failure the agent catalogue is written to avoid, reached through the
//! transport layer instead of through a variable name.
//!
//! # What it does, and what it does not
//!
//! Requests are compressed; everything else is relayed byte for byte. A
//! `response.create` frame on its way upstream goes through the same engine the
//! HTTP path uses — see `rewrite_frame` — and every other frame, in either
//! direction, is carried untouched.
//!
//! The retrieve loop is **not** implemented here. Over HTTP the proxy holds a
//! whole response, spots an `optscale_kompressor_retrieve` call and answers it inside the
//! round trip, invisibly. Over a websocket the turn is a live event stream, so
//! intercepting a tool call means participating in the protocol rather than
//! relaying it — a second implementation of CCR rather than a port of the
//! first. So this transport does not offer the tool, because a call nobody
//! answers is worse than no tool at all.
//!
//! **Content still comes back, by another route.** `crate::piggyback` watches
//! the model's output for a handle this connection elided and appends the
//! original to the client's next `response.create`. Not mid-turn and not a tool
//! — the restore lands on the following frame — but it is the difference
//! between a marker the model can recover from and one it cannot. Handles also
//! resolve through the other surfaces: the HTTP proxy, the API,
//! `kompressor mcp serve`.

mod frame;
mod handshake;
mod pump;

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;
use http::header::{HeaderName, HeaderValue};
use kompressor_core::auth::Identity;
use kompressor_stats::events::{Event, ProxyRequestEvent};
use kompressor_wire::ApiFamily;

use crate::ProxyState;
use crate::mode::ProxyMode;

use self::pump::{DialError, Session, pump};

pub use handshake::{UPSTREAM_HEADER, handshake_headers, is_upgrade, refused, upstream_url};

/// Accept the upgrade and pump frames until either side hangs up.
#[allow(clippy::too_many_arguments)]
pub async fn relay(
    state: ProxyState,
    identity: Identity,
    mode: ProxyMode,
    provider: String,
    upgrade: WebSocketUpgrade,
    url: String,
    headers: Vec<(HeaderName, HeaderValue)>,
    request_id: String,
) -> Response {
    let context = Session {
        state,
        identity,
        mode,
        provider,
    };
    let started = Instant::now();
    let time_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0);

    // Before the client is told anything; see `pump::dial`.
    let within = context.state.core.config().proxy.upstream_connect_timeout;
    let upstream = match pump::dial(&url, headers, within).await {
        Ok(upstream) => upstream,
        Err(error) => {
            let (status, retry_after, why) = match error {
                // Only an error is the upstream's to hand on. A 200 or a
                // redirect in answer to an upgrade is not a refusal the client
                // can act on, and sent on as it came it would read as success
                // with a body that is ours.
                DialError::Refused(status, retry_after)
                    if status.is_client_error() || status.is_server_error() =>
                {
                    (
                        status,
                        retry_after,
                        format!("the upstream refused the websocket handshake with {status}"),
                    )
                }
                DialError::Refused(status, _) => (
                    http::StatusCode::BAD_GATEWAY,
                    None,
                    format!("the upstream answered the websocket handshake with {status}"),
                ),
                DialError::Unreachable(why) => (
                    http::StatusCode::BAD_GATEWAY,
                    None,
                    format!("the upstream websocket could not be opened: {why}"),
                ),
            };
            tracing::warn!(error = %why, request_id = %request_id, "websocket relay refused");
            record(
                &context,
                &request_id,
                &url,
                time_ms,
                started,
                status.as_u16(),
                Some(why.clone()),
            );
            let mut response = refused(&request_id, &why);
            // The upstream's own answer, so a client that falls back on 404 or
            // 405, or backs off on 429, still does.
            *response.status_mut() = status;
            if let Some(retry_after) = retry_after {
                response
                    .headers_mut()
                    .insert(http::header::RETRY_AFTER, retry_after);
            }
            return response;
        }
    };

    let mut response = upgrade.on_upgrade(move |client| async move {
        let failure = pump(client, upstream, &url, &request_id, &context)
            .await
            .err()
            .map(|error| {
                // A relay failure is the session ending, not a request failing:
                // the handshake has already been answered, so there is no status
                // code left to send.
                tracing::warn!(%error, request_id = %request_id, "websocket relay ended");
                error.to_string()
            });
        // The handshake succeeded; 101 is what the client was told, and it
        // keeps relayed sessions separable from forwarded 200s.
        record(&context, &request_id, &url, time_ms, started, 101, failure);
    });
    response.headers_mut().insert(
        HeaderName::from_static(UPSTREAM_HEADER),
        HeaderValue::from_static("relayed"),
    );
    response
}

/// File the connection's one row: an opened session under 101, a refused one
/// under what the client was answered with.
fn record(
    context: &Session,
    request_id: &str,
    url: &str,
    time_ms: i64,
    started: Instant,
    status: u16,
    failure: Option<String>,
) {
    // One row for the connection, because the connection is what has an
    // identity here: every frame on it shares `request_id`, and the HTTP
    // path's unit — a request — does not exist on this transport.
    //
    // Without it a relayed session is invisible to every per-request
    // report. `kompressor stats summary`, the HTML report and the Harbor
    // bench all read `proxy_requests`, so traffic over this transport
    // contributed compression events and nothing else: no duration, no
    // tenant attribution, and nowhere for a relay failure to land except a
    // log line nobody is tailing. That is the silent failure this module's
    // own doc exists to argue against, reached through the stats layer.
    context
        .state
        .core
        .stats()
        .send(Event::ProxyRequest(ProxyRequestEvent {
            prefix: None,
            context: None,
            timing: None,
            time_ms,
            tenant: context.identity.tenant.as_str().to_string(),
            request_id: request_id.to_string(),
            api_family: ApiFamily::OpenAiResponses.as_str().to_string(),
            model: None,
            upstream: url.to_string(),
            status: Some(status),
            stream: true,
            // **Null, not zero.** The relay never reads a `response.completed`
            // frame, so it does not know what the provider billed. Zero
            // would read as "this cost nothing" and quietly deflate every
            // cost report; null reads as "not measured from here", which is
            // the truth. Same reasoning as `opaque` in the skip taxonomy.
            prompt_tokens: None,
            completion_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            shadow_prompt_tokens: None,
            conversation: None,
            // The retrieve tool is deliberately not offered on this
            // transport, so these are genuinely zero rather than unknown.
            retrieve_rounds: 0,
            retrieve_tokens_injected: 0,
            upstream_ms: None,
            total_ms: Some(started.elapsed().as_secs_f64() * 1000.0),
            error: failure,
            keep_warm: false,
            strip_usage: false,
        }));
}

#[cfg(test)]
mod tests;
