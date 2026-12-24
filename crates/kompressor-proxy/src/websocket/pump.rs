//! Moving frames between the two sockets.

use std::sync::{Arc, Mutex};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use http::header::{HeaderName, HeaderValue};
use kompressor_core::auth::Identity;
use tokio_tungstenite::tungstenite::Message as Upstream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use super::frame::{observe_upstream, rewrite_frame};
use crate::ProxyState;
use crate::mode::ProxyMode;
use crate::piggyback::Piggyback;

/// Where to record relayed frames, when `KOMPRESSOR_WS_CAPTURE` names a file.
///
/// A debugging aid and not a feature: it answers the one question that decides
/// whether this transport can be compressed at all — whether a request arrives
/// as a single JSON message or is built up incrementally — and that cannot be
/// answered by reading anyone's protocol documentation.
///
/// Off unless the variable is set, and it is a path rather than a boolean
/// because **the file holds the conversation**: prompts, tool output, the
/// model's replies. It is the same content the proxy already forwards, but
/// written to disk it outlives the request, so the operator picks where.
fn capture_path() -> Option<std::path::PathBuf> {
    std::env::var_os("KOMPRESSOR_WS_CAPTURE").map(std::path::PathBuf::from)
}

/// Append one frame to the capture file, if capturing.
///
/// Best-effort: a capture that cannot be written must never break the session
/// it is observing, so every error here is dropped.
fn capture(path: &Option<std::path::PathBuf>, direction: &str, kind: &str, bytes: &[u8]) {
    let Some(path) = path else { return };
    let record = serde_json::json!({
        "at_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        "dir": direction,
        "kind": kind,
        "bytes": bytes.len(),
        // Lossy on purpose: a binary frame is exactly the case worth knowing
        // about, and it must not be able to abort the capture.
        "text": String::from_utf8_lossy(bytes),
    });
    // Through the shared writer, which holds a lock. Both pump directions run
    // concurrently by construction, so appending from each of them without one
    // interleaves a client frame with an upstream frame mid-line and the file
    // stops being JSON -- the same hazard the HTTP capture hit, found there by
    // a test and fixed in both places at once.
    crate::bodycapture::append_line(path, &record.to_string());
}

/// What the relay needs to compress a frame, carried for the session's life.
pub(super) struct Session {
    pub(super) state: ProxyState,
    pub(super) identity: Identity,
    pub(super) mode: ProxyMode,
    pub(super) provider: String,
}

/// The upstream's end of a relayed session.
pub(super) type UpstreamSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Why the upstream could not be dialled.
pub(super) enum DialError {
    /// It answered the handshake with something other than 101: the status,
    /// and the `Retry-After` it sent with it, if any.
    Refused(http::StatusCode, Option<HeaderValue>),
    /// It could not be reached, or did not answer in time.
    Unreachable(String),
}

/// Open the upstream's websocket, no longer than `within` (zero: unbounded).
///
/// Done before the client's own upgrade is accepted, so that what the upstream
/// says can still be said to the client. Accepted first, the client had its
/// 101 before the dial began: an upstream that answers the handshake with
/// 401, 429 or -- having no websocket on that path at all -- 404 or 405 was a
/// session that opened and dropped with no reason given, on every attempt,
/// where the status is what tells a client to fall back to HTTPS. And the dial
/// had no bound, so an upstream that accepted nothing held the open socket
/// until the operating system gave up on it.
pub(super) async fn dial(
    url: &str,
    headers: Vec<(HeaderName, HeaderValue)>,
    within: std::time::Duration,
) -> Result<UpstreamSocket, DialError> {
    use tokio_tungstenite::tungstenite::Error;
    let mut request =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(url)
            .map_err(|error| DialError::Unreachable(error.to_string()))?;
    for (name, value) in headers {
        request.headers_mut().insert(name, value);
    }
    let connecting = tokio_tungstenite::connect_async(request);
    let connected = if within.is_zero() {
        connecting.await
    } else {
        match tokio::time::timeout(within, connecting).await {
            Ok(connected) => connected,
            Err(_) => {
                return Err(DialError::Unreachable(format!(
                    "no websocket handshake from the upstream within {within:?}"
                )));
            }
        }
    };
    match connected {
        Ok((upstream, _response)) => Ok(upstream),
        Err(Error::Http(response)) => Err(DialError::Refused(
            response.status(),
            response.headers().get(http::header::RETRY_AFTER).cloned(),
        )),
        Err(error) => Err(DialError::Unreachable(error.to_string())),
    }
}

/// Move frames both ways until one side closes.
pub(super) async fn pump(
    client: WebSocket,
    upstream: UpstreamSocket,
    url: &str,
    request_id: &str,
    session: &Session,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!(request_id = %request_id, %url, "websocket relay open");

    let (mut client_tx, mut client_rx) = client.split();
    let (mut upstream_tx, mut upstream_rx) = upstream.split();
    let recording = capture_path();
    let recording_up = recording.clone();

    // One per connection, shared by both directions: the frames going upstream
    // are where fragments are restored, and the frames coming back are the only
    // place a request for one can appear.
    let piggyback = Arc::new(Mutex::new(Piggyback::default()));
    let piggyback_up = Arc::clone(&piggyback);

    // Both directions run until either finishes. `select!` rather than joining
    // them: when one side closes, the other has nobody left to talk to, and
    // holding it open leaks a task per abandoned session.
    let to_upstream = async {
        while let Some(message) = client_rx.next().await {
            let message = match message {
                Ok(message) => message,
                Err(error) => {
                    tracing::debug!(%error, "client frame error");
                    break;
                }
            };
            // What arrived, before this relay touches it. Labelled for what it
            // is: the old name said `client->upstream`, which is what the frame
            // was *for* rather than what it was, and left a capture with no
            // record of the bytes actually sent -- the wrong side entirely for
            // asking which byte of a prefix moved.
            match &message {
                Message::Text(text) => {
                    capture(&recording_up, "client->proxy", "text", text.as_bytes())
                }
                Message::Binary(data) => capture(&recording_up, "client->proxy", "binary", data),
                _ => {}
            }
            // The only place this relay is not a relay. A frame that does not
            // compress, or is not a shape we know, goes out exactly as it came.
            let message = match &message {
                Message::Text(text) => {
                    match rewrite_frame(session, text.as_str(), request_id, &piggyback_up).await {
                        Some(rewritten) => Message::Text(rewritten.into()),
                        None => message,
                    }
                }
                _ => message,
            };
            // And what leaves, after any rewrite. Recorded whether or not the
            // frame changed: a diff needs both sides of every turn, and "the
            // record is missing because nothing happened" is indistinguishable
            // from "the record is missing because the capture dropped it".
            match &message {
                Message::Text(text) => {
                    capture(&recording_up, "proxy->upstream", "text", text.as_bytes())
                }
                Message::Binary(data) => capture(&recording_up, "proxy->upstream", "binary", data),
                _ => {}
            }
            if upstream_tx.send(to_tungstenite(message)).await.is_err() {
                break;
            }
        }
        let _ = upstream_tx.close().await;
    };

    let to_client = async {
        while let Some(message) = upstream_rx.next().await {
            let message = match message {
                Ok(message) => message,
                Err(error) => {
                    tracing::debug!(%error, "upstream frame error");
                    break;
                }
            };
            // `Frame` is a raw frame tungstenite only produces for callers that
            // asked for them; there is nothing meaningful to relay, so it is
            // dropped rather than guessed at.
            match &message {
                Upstream::Text(text) => {
                    capture(&recording, "upstream->client", "text", text.as_bytes());
                    observe_upstream(text.as_str(), &piggyback);
                }
                Upstream::Binary(data) => capture(&recording, "upstream->client", "binary", data),
                _ => {}
            }
            let Some(message) = from_tungstenite(message) else {
                continue;
            };
            if client_tx.send(message).await.is_err() {
                break;
            }
        }
        let _ = client_tx.close().await;
    };

    tokio::select! {
        _ = to_upstream => {},
        _ = to_client => {},
    }
    tracing::info!(request_id = %request_id, "websocket relay closed");
    Ok(())
}

/// axum's frame to tungstenite's.
fn to_tungstenite(message: Message) -> Upstream {
    match message {
        Message::Text(text) => Upstream::Text(text.as_str().into()),
        Message::Binary(data) => Upstream::Binary(data),
        Message::Ping(data) => Upstream::Ping(data),
        Message::Pong(data) => Upstream::Pong(data),
        Message::Close(frame) => Upstream::Close(frame.map(|frame| {
            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: CloseCode::from(frame.code),
                reason: frame.reason.as_str().into(),
            }
        })),
    }
}

/// tungstenite's frame to axum's. `None` for one that cannot be relayed.
fn from_tungstenite(message: Upstream) -> Option<Message> {
    Some(match message {
        Upstream::Text(text) => Message::Text(text.as_str().into()),
        Upstream::Binary(data) => Message::Binary(data),
        Upstream::Ping(data) => Message::Ping(data),
        Upstream::Pong(data) => Message::Pong(data),
        Upstream::Close(frame) => Message::Close(frame.map(|frame| CloseFrame {
            code: frame.code.into(),
            reason: frame.reason.as_str().into(),
        })),
        Upstream::Frame(_) => return None,
    })
}
