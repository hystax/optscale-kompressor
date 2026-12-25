//! Recognising an upgrade and opening the upstream half.

use axum::response::Response;
use http::StatusCode;
use http::header::{HeaderMap, HeaderName, HeaderValue};

/// Every frame on this transport is an OpenAI Responses request, so it runs
/// under `proxy.providers.openai`.
pub(super) const PROVIDER: &str = "openai";

/// Announces on the handshake that this turn was relayed, not compressed.
///
/// The HTTP path reports what it did in `x-kompressor-mode`; a transport that
/// reports nothing would let a session look compressed because the proxy was in
/// the path at all.
pub const UPSTREAM_HEADER: &str = "x-kompressor-websocket";

/// Does this request want to become a websocket?
///
/// Both headers are required and both are matched case-insensitively on the
/// value as well as the name: `Connection` is a comma-separated list that may
/// read `keep-alive, Upgrade`, and browsers and CLIs disagree about the casing
/// of `websocket`. Matching only `connection == "upgrade"` misses the common
/// case, which is worse than not looking at all — the request would fall
/// through to the GET path that produced the 405 this module exists to remove.
pub fn is_upgrade(headers: &HeaderMap) -> bool {
    let connection_upgrades = headers
        .get(http::header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        });
    let wants_websocket = headers
        .get(http::header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("websocket"));
    connection_upgrades && wants_websocket
}

/// The upstream websocket URL for an already-routed HTTP one.
///
/// Only the scheme changes. The path and query are the ones routing already
/// decided, which matters under a subscription: the same `/v1/responses` goes
/// to a different host under a different prefix depending on the credential,
/// and re-deriving any of that here would be a second place for it to be wrong.
pub fn upstream_url(http_url: &str) -> String {
    if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url.to_string()
    }
}

/// Headers to carry onto the upstream handshake.
///
/// Authorisation has to travel or the upstream refuses the handshake, and it is
/// the same credential the HTTP path forwards. Everything the handshake owns is
/// dropped: `tokio-tungstenite` generates its own `sec-websocket-key`, and
/// forwarding the client's `host`, `connection` or `upgrade` would describe our
/// listener to a server that is not it.
/// `upstream` applies the same credential policy the forward path does.
/// Without it this transport answered to a different set of rules than
/// everything else on the same mount: it forwarded the client's
/// `Authorization` even where `forward_auth = false` said to strip it, and
/// never supplied the replacement credential the operator configured — so a
/// deployment holding its own provider key worked over HTTP and was refused
/// over websocket, or leaked the client's key to an upstream configured never
/// to see it.
pub fn handshake_headers(
    from: &HeaderMap,
    upstream: &kompressor_core::config::Upstream,
) -> Vec<(HeaderName, HeaderValue)> {
    const CARRIED: &[&str] = &[
        "authorization",
        "openai-organization",
        "openai-project",
        "openai-beta",
        "chatgpt-account-id",
        "originator",
        "user-agent",
        "session_id",
    ];
    const CREDENTIAL: [&str; 3] = ["authorization", "x-api-key", "api-key"];
    let mut out: Vec<(HeaderName, HeaderValue)> = CARRIED
        .iter()
        .filter(|name| upstream.forward_auth || !CREDENTIAL.contains(name))
        .filter_map(|name| {
            let value = from.get(*name)?;
            let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
            Some((name, value.clone()))
        })
        .collect();
    // Configured headers last, and they replace rather than accompany: an
    // upstream that supplies its own credential must not also receive the
    // client's.
    for (name, value) in &upstream.headers {
        let (Ok(name), Ok(value)) = (name.parse::<HeaderName>(), HeaderValue::from_str(value))
        else {
            continue;
        };
        out.retain(|(existing, _)| existing != name);
        out.push((name, value));
    }
    out
}

/// The refusal when an upgrade arrives that cannot be relayed.
///
/// Says which transport failed, because the alternative is the client reading a
/// generic error and retrying the handshake six more times.
pub fn refused(request_id: &str, why: &str) -> Response {
    let body = serde_json::json!({
        "error": {
            "type": "kompressor_websocket_refused",
            "message": why,
            "request_id": request_id,
        }
    });
    let mut response = Response::new(axum::body::Body::from(body.to_string()));
    *response.status_mut() = StatusCode::BAD_GATEWAY;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}
