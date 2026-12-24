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

use self::pump::{Session, pump};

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
    let mut response = upgrade.on_upgrade(move |client| async move {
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

        let failure = pump(client, &url, headers, &request_id, &context)
            .await
            .err()
            .map(|error| {
                // A relay failure is the session ending, not a request failing:
                // the handshake has already been answered, so there is no status
                // code left to send.
                tracing::warn!(%error, request_id = %request_id, "websocket relay ended");
                error.to_string()
            });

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
                request_id: request_id.clone(),
                api_family: ApiFamily::OpenAiResponses.as_str().to_string(),
                model: None,
                upstream: url.clone(),
                // The handshake succeeded; 101 is what the client was told, and
                // it keeps relayed sessions separable from forwarded 200s.
                status: Some(101),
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
    });
    response.headers_mut().insert(
        HeaderName::from_static(UPSTREAM_HEADER),
        HeaderValue::from_static("relayed"),
    );
    response
}

#[cfg(test)]
mod tests;
