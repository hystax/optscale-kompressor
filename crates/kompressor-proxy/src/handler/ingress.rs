//! What a request is and whom it is from, before anything is done to it.

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::FromRequestParts;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;
use bytes::Bytes;
use http::HeaderMap;
use kompressor_core::auth::{Credentials, Identity};
use kompressor_core::config::{ProxyConfig, Upstream};
use kompressor_wire::{ApiFamily, detect_family};
use serde_json::Value;

use crate::authmode::AuthMode;
use crate::failopen::Stage;
use crate::intercept::InterceptedOrigin;
use crate::mode::ProxyMode;
use crate::route::{self, Route};
use crate::{ProxyState, bodycodec, headers, websocket};

/// The body with a namespaced Anthropic model name made one the API accepts.
///
/// Gateways such as OpenRouter name Claude models `anthropic/<id>`, and
/// clients configured for one keep the namespace: Harbor's claude-code agent
/// hands it to Claude Code, which sends it on every subagent request. Anthropic's
/// own API answers that name with a 404, so each subagent died on its first call
/// ("Agent terminated early due to an API error: There's an issue with the
/// selected model"). Measured on the three 1.5.14 Harbor runs of 2026-11-02:
/// every subagent launched failed this way, two in `protein-assembly` and
/// `dna-assembly` on the last one, while the main agent ran on the bare name
/// `suite.sh` sets.
///
/// Only Messages requests bound for `api.anthropic.com`, the one place the
/// namespace can never be right: a gateway behind this proxy wants it kept.
/// Every other body comes back untouched, and so does one that does not parse.
pub(super) fn model_for_upstream(body: Bytes, family: Option<ApiFamily>, origin: &str) -> Bytes {
    const NAMESPACE: &str = "anthropic/";
    let anthropic_api = origin
        .strip_prefix("https://")
        .is_some_and(|host| host == "api.anthropic.com" || host.starts_with("api.anthropic.com:"));
    if family != Some(ApiFamily::AnthropicMessages)
        || !anthropic_api
        || !body
            .windows(NAMESPACE.len())
            .any(|window| window == NAMESPACE.as_bytes())
    {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let Some(model) = value
        .get("model")
        .and_then(Value::as_str)
        .and_then(|model| model.strip_prefix(NAMESPACE))
        .map(str::to_string)
    else {
        return body;
    };
    value["model"] = Value::String(model);
    match serde_json::to_vec(&value) {
        Ok(out) => Bytes::from(out),
        Err(_) => body,
    }
}

pub(super) fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .ends_with("json")
        })
}

/// Some SDKs signal streaming with `Accept` rather than in the body.
pub(super) fn streams_by_header(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"))
}

/// Whether a body we deliberately did not parse is asking for a stream.
///
/// A request in `off` mode, in a family we do not walk, or with a body that is
/// not JSON is never parsed — and sending a streamed completion down the
/// buffered path would hold the whole answer back until the provider finished
/// writing it. A client watching tokens appear would see nothing at all for the
/// length of the answer, which is a far worse regression than not compressing.
///
/// The scan is deliberately loose. A false positive costs nothing: the relay
/// buffers a response that turns out not to be an event stream. A false
/// negative is the stall.
pub(super) fn unparsed_asks_to_stream(body: &[u8], headers: &HeaderMap) -> bool {
    if streams_by_header(headers) {
        return true;
    }
    let Some(at) = body.windows(8).position(|window| window == br#""stream""#) else {
        return false;
    };
    let mut rest = body[at + 8..]
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace);
    if rest.next() != Some(b':') {
        return false;
    }
    let tail: Vec<u8> = rest.skip_while(u8::is_ascii_whitespace).take(4).collect();
    tail == b"true"
}

/// The inbound request id, or a new one.
///
/// Accepting the client's is what lets a trace started in the client's logs be
/// followed through the compression event, the retrieval events and the proxy
/// event without a join on timestamps.
pub(super) fn request_id(headers: &HeaderMap) -> String {
    headers
        .get(headers::REQUEST_ID)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .map(str::to_string)
        .unwrap_or_else(new_request_id)
}

/// A sortable, collision-free-enough identifier without pulling in a uuid
/// dependency: milliseconds since the epoch, then a process-wide counter.
fn new_request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("kp-{millis:012x}-{seq:08x}")
}

/// Resolve the tenant, falling back to the anonymous one.
///
/// A proxy that answered 401 to its own credential check would turn a working
/// provider call into our error — the one thing §12.8 forbids. An unresolvable
/// credential costs attribution, not the request.
///
/// **It also costs isolation, and that is the part worth stating.** Every
/// `AuthError` — missing, unknown, disabled — resolves here to
/// [`Identity::anonymous`], which is a real tenant with a fragment store and a
/// live retrieve path. Two callers with absent, mistyped or revoked keys share
/// it, and handles are content digests rather than access tokens, so one can
/// resolve a handle the other minted.
///
/// Failing open on *attribution* and failing open on *isolation* are different
/// decisions, and §12.8 only requires the first: forwarding the request
/// uncompressed would satisfy the rule and keep the namespaces apart. The
/// current behaviour is the simpler one and is kept deliberately — a
/// deployment running without `auth.mode` is the common case and every caller
/// in it is anonymous by design — but a deployment that *does* configure keys
/// is relying on this path never being reached. Narrowing it means refusing to
/// compress rather than refusing the request; see §12.8 before changing it.
pub(crate) fn resolve_identity(state: &ProxyState, headers: &HeaderMap) -> Identity {
    let bearer = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_key);
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let credentials = Credentials {
        bearer,
        api_key: header("x-api-key"),
        kompressor_key: header("x-kompressor-key"),
        secret: header("x-kompressor-secret"),
        requested_tenant: header("x-kompressor-tenant"),
    };
    match state.core.auth().resolve(&credentials) {
        Ok(identity) => identity,
        Err(error) => {
            state.failopen.record(Stage::Auth, &error);
            Identity::anonymous()
        }
    }
}

/// Take the key out of an `Authorization: Bearer` value, accepting any case of
/// the scheme and any whitespace between scheme and key, as the HTTP API and
/// MCP surfaces do.
///
/// A proxy that matched only the exact `Bearer ` prefix sent a lowercase
/// `bearer <valid-key>` to the anonymous tenant, while compression and fragment
/// storage carried on under that shared identity.
fn bearer_key(value: &str) -> Option<&str> {
    let (scheme, rest) = value.trim().split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(rest.trim()).filter(|rest| !rest.is_empty())
}

/// The request's mode: its own header, then the tenant's, then the provider's
/// (`proxy.providers`), then the deployment's.
///
/// `proxy.compress = false` — the deployment's, or the provider's — is checked
/// before any of them: it is the
/// deployment saying it does not compress, and a switch a client header can
/// turn back on is not one.
///
/// Resolving it here rather than short-circuiting further down is what makes
/// the run say so. The mode is what the response reports on
/// `x-kompressor-mode`, so a proxy forwarding everything unchanged while
/// announcing `recoverable` is a control arm that cannot be told from a
/// compressed one after the fact.
///
/// `proxy.enabled` is checked too, for an embedder that mounts
/// [`proxy_router`](crate::proxy_router) directly. It is not the same switch:
/// under `serve` a disabled proxy is never mounted and every proxied path 404s,
/// so it cannot be a baseline over the same network path.
pub(crate) fn resolve_mode(
    state: &ProxyState,
    headers: &HeaderMap,
    identity: &Identity,
    provider: Option<&str>,
) -> ProxyMode {
    let config = state.core.config_for(provider);
    let proxy = &config.proxy;
    if !proxy.compress || !proxy.enabled {
        return ProxyMode::Off;
    }
    if let Some(mode) = headers
        .get(headers::MODE)
        .and_then(|value| value.to_str().ok())
        .and_then(ProxyMode::parse)
    {
        return mode;
    }
    if let Some(mode) = identity.mode {
        return ProxyMode::On(mode);
    }
    ProxyMode::On(config.engine.mode)
}

/// The upstream this request is for, or `None` when no path rule names one.
///
/// A request the intercept decrypted already named its host, and is kept
/// on it; one sent to this listener directly is routed by path alone. See
/// `route::match_upstream_for_origin` for what path-only routing did to an
/// intercepted request.
pub(super) fn matched_upstream<'a>(
    proxy: &'a ProxyConfig,
    parts: &http::request::Parts,
    auth_mode: AuthMode,
) -> Option<Cow<'a, Upstream>> {
    match parts.extensions.get::<InterceptedOrigin>() {
        Some(origin) => Some(route::match_upstream_for_origin(
            proxy,
            &origin.host,
            origin.port,
            parts.uri.path(),
            auth_mode.is_subscription(),
        )),
        None => route::match_upstream(proxy, parts.uri.path()).map(Cow::Borrowed),
    }
}

/// Accept a websocket handshake and relay the session.
pub(super) async fn relay_websocket(
    state: &ProxyState,
    mut parts: http::request::Parts,
    upstream: &Upstream,
    route: &Route<'_>,
    auth_mode: AuthMode,
    request_id: String,
) -> Response {
    let url = websocket::upstream_url(&route.url);
    let carried = websocket::handshake_headers(&parts.headers, upstream);
    // Resolved here rather than inside the relay: both read the *handshake*
    // headers, and once the socket is open there are no headers left to
    // read. The tenant and the mode belong to the session, not to a frame.
    let identity = resolve_identity(state, &parts.headers);
    let mode = resolve_mode(
        state,
        &parts.headers,
        &identity,
        detect_family(&route.path).map(ApiFamily::provider),
    );
    let provider = upstream.name.clone();
    match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => {
            // Requests on this socket are compressed; what is missing is
            // the provider's own token counts, which never arrive because
            // the relay sees no `response.completed`. Recorded at info
            // because a session whose savings cannot be measured should be
            // visible in the log rather than inferred from a silent gap in
            // the cost report.
            // The auth mode is what chose that upstream, so it is logged
            // beside it: a subscription sent to the API host is otherwise
            // a 401 with no visible cause.
            tracing::info!(
                request_id = %request_id,
                upstream = %route.origin(),
                auth_mode = auth_mode.as_str(),
                "relaying a websocket; requests are compressed, usage is not reported"
            );
            websocket::relay(
                state.clone(),
                identity,
                mode,
                provider,
                upgrade,
                url,
                carried,
                request_id,
            )
            .await
        }
        // The headers said websocket and the handshake did not parse.
        // Falling through to the GET path would reproduce the 405.
        Err(error) => {
            tracing::warn!(%error, request_id = %request_id, "malformed websocket upgrade");
            websocket::refused(&request_id, "the websocket handshake could not be read")
        }
    }
}

/// A request body, read whole.
pub(super) struct Arrived {
    /// What arrived, in the coding it arrived in.
    pub(super) wire: Bytes,
    /// The same body, readable.
    pub(super) decoded: Bytes,
    pub(super) encoding: bodycodec::BodyEncoding,
}

/// Read the body and decode it, or `None` for one over the cap.
pub(super) async fn read_body(
    state: &ProxyState,
    headers: &HeaderMap,
    body: axum::body::Body,
    max_body_bytes: usize,
) -> Option<Arrived> {
    let body = match axum::body::to_bytes(body, max_body_bytes).await {
        Ok(body) => body,
        Err(error) => {
            // the body cannot be forwarded because it was never fully read;
            // this is the one request-shaped failure the proxy must report
            tracing::warn!(%error, "request body exceeded proxy.max_body_bytes");
            return None;
        }
    };

    // Decoded before anything looks at it. A client may compress the request
    // body, and codex always does — `content-encoding: zstd` under a
    // `content-type: application/json`, so the type says nothing. Reading the
    // raw bytes there yields a body that will not parse, and the request is
    // forwarded whole while every health check stays green.
    //
    // `wire` keeps what arrived. A request this proxy does not rewrite is
    // forwarded exactly as it came, so a decode that was not needed costs the
    // upstream nothing and a re-encode never has to be byte-identical.
    let encoding = bodycodec::BodyEncoding::from_headers(headers);
    let wire = body.clone();
    let body = match encoding.decode(&body, max_body_bytes) {
        Some(decoded) => decoded,
        None => {
            // Unreadable at its stated coding. Nothing here can be parsed, so
            // this takes the same path a body that is not JSON takes.
            state
                .failopen
                .record(Stage::Parse, &"the body could not be decoded");
            body
        }
    };

    Some(Arrived {
        wire,
        decoded: body,
        encoding,
    })
}
