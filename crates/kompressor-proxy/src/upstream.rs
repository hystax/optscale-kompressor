//! The one request the proxy sends, and the rounds that follow it.
//!
//! Held as a struct rather than rebuilt per round because a retrieve round is
//! the *same* request with a longer tail: same URL, same headers, same base
//! prompt. Rebuilding it would be an invitation to let something drift between
//! rounds, and a base prompt that drifts is a provider cache prefix that
//! misses — which costs more than the whole compression saved.

use kompressor_stats::context::ProxyTiming;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use serde_json::Value;

use crate::bodycodec::BodyEncoding;
use crate::client::{self, Lease, UpstreamClient};
use crate::retention;

/// A request in flight to the provider.
pub(crate) struct Outbound {
    /// Asked for a client on every send, not once: a retrieve round minutes
    /// after the first send goes on whatever connection is current then.
    upstream: UpstreamClient,
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Bytes,
    /// The parsed body, kept only when the proxy may need to extend it.
    json: Option<Value>,
    /// Applied to buffered requests only: a streamed response is long-lived by
    /// design, and a total timeout on it would cut off the answer mid-sentence.
    timeout: Option<Duration>,
    /// The coding `body` is in, and the one any replacement has to be put back
    /// into. The client's `content-encoding` is forwarded unchanged, so a body
    /// this proxy rewrites has to keep the promise that header makes.
    encoding: BodyEncoding,
    /// Microseconds spent waiting on the provider, accumulated across every
    /// send this request makes.
    ///
    /// Shared rather than returned because the retrieve loop sends more than
    /// once — `nonstream` can go several rounds against the provider inside one
    /// client request, and a number that described only the last of them would
    /// understate the wait by exactly the part the loop added. Accumulating at
    /// the one place every path goes through is what stops the two disagreeing.
    waited_us: Arc<AtomicU64>,
    timing: Arc<Mutex<ProxyTiming>>,
    started: Instant,
    /// Set when the proxy added `prompt_cache_retention` or `prompt_cache_key`,
    /// so a refusal of either can be answered by sending without it. See
    /// [`crate::retention`].
    retention: Option<retention::Guard>,
}

impl Outbound {
    /// The path this request is sent to, for log lines. The query is left
    /// out: it is the client's, and nothing a log reader needs.
    pub(crate) fn path(&self) -> String {
        self.url
            .parse::<http::Uri>()
            .map(|uri| uri.path().to_string())
            .unwrap_or_default()
    }

    pub(crate) fn new(
        upstream: UpstreamClient,
        method: Method,
        url: String,
        headers: HeaderMap,
        body: Bytes,
        encoding: BodyEncoding,
    ) -> Outbound {
        Outbound {
            upstream,
            method,
            url,
            headers,
            body,
            json: None,
            timeout: None,
            encoding,
            waited_us: Arc::new(AtomicU64::new(0)),
            timing: Arc::new(Mutex::new(ProxyTiming::default())),
            started: Instant::now(),
            retention: None,
        }
    }

    pub(crate) fn with_started(mut self, started: Instant) -> Self {
        self.started = started;
        self
    }
    pub(crate) fn timing(&self) -> Arc<Mutex<ProxyTiming>> {
        self.timing.clone()
    }

    /// The body carries a `prompt_cache_retention` the proxy added.
    pub(crate) fn with_retention(mut self, guard: Option<retention::Guard>) -> Outbound {
        self.retention = guard;
        self
    }

    /// Keep the parsed body so later rounds can append to it.
    pub(crate) fn with_json(mut self, json: Value) -> Outbound {
        self.json = Some(json);
        self
    }

    /// Bound a buffered request's total time.
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Outbound {
        self.timeout = Some(timeout);
        self
    }

    /// The parsed body, if one was kept.
    pub(crate) fn json(&self) -> Option<&Value> {
        self.json.as_ref()
    }

    /// Replace the body with an extended one.
    ///
    /// Returns false when the new body will not serialize, in which case the
    /// request in flight is unchanged and the caller falls back to what it
    /// already has.
    pub(crate) fn set_json(&mut self, value: Value) -> bool {
        let bytes = match serde_json::to_vec(&value) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, "could not serialize the next retrieve round");
                return false;
            }
        };
        // Put it back in the coding the request arrived in. A retrieve round
        // re-sends this body to the same upstream under the same headers, so a
        // plain one here would be read as whatever `content-encoding` claims.
        let Some(encoded) = self.encoding.encode(&bytes) else {
            tracing::warn!(
                encoding = ?self.encoding,
                "could not re-encode the next retrieve round"
            );
            return false;
        };
        self.body = encoded;
        self.json = Some(value);
        true
    }

    /// Send it.
    ///
    /// The time this takes is **to the response head**, not to the last byte:
    /// `reqwest` resolves here once the status and headers arrive and streams
    /// the body lazily afterwards. For a streamed completion that is the right
    /// boundary and not a shortcut — what follows it is the model generating
    /// while this proxy relays, so counting it as provider latency would make
    /// every long answer look like a slow upstream. What the caller gets is the
    /// wait before the provider said anything, which is the half a proxy can
    /// be blamed for being slow on top of.
    ///
    /// A body carrying a `prompt_cache_retention` this proxy added is sent
    /// without it once the upstream has refused it, and the request that is
    /// refused is sent again without it, so the setting can cost a round trip
    /// but never a request.
    ///
    /// A `403` from the provider's edge — the network refused, not the key —
    /// replaces the shared client and sends the request once more on a new
    /// connection: the one refused may be on a route the network has since
    /// left (see [`crate::client`]). The edge refused it before the API saw
    /// it, so sending it again cannot do anything twice. Every other answer
    /// comes back as it arrived.
    pub(crate) async fn send(&self) -> reqwest::Result<reqwest::Response> {
        let lease = self.upstream.get();
        let response = self.send_on(&lease).await?;
        match after_edge_refusal(&self.upstream, &lease, response, &self.path()).await? {
            EdgeRefusal::Relay(response) => Ok(response),
            EdgeRefusal::Retry(fresh) => self.send_on(&fresh).await,
        }
    }

    async fn send_on(&self, lease: &Lease) -> reqwest::Result<reqwest::Response> {
        let Some(guard) = &self.retention else {
            return self.send_body(lease, self.body.clone()).await;
        };
        if guard.refused() {
            // A retrieve round extends the body it was given, field and all.
            let body = guard
                .strip(&self.body, self.encoding)
                .unwrap_or_else(|| self.body.clone());
            return self.send_body(lease, body).await;
        }
        // Once per field this request was given: an upstream that reports one
        // unknown parameter at a time refuses the second only after the first
        // is gone, and the client sent neither.
        let mut body = self.body.clone();
        for _ in 0..=guard.fields() {
            let response = self.send_body(lease, body.clone()).await?;
            if response.status() != StatusCode::BAD_REQUEST {
                return Ok(response);
            }
            // An error is small; reading it is the only way to know whose it is.
            let (bytes, head) = match sniff(response).await? {
                Sniffed::Passed(response) => return Ok(response),
                Sniffed::Read { bytes, head } => (bytes, head),
            };
            // Stripped from the original each time: every field refused so
            // far comes out, and a refusal that names nothing new ends it.
            match guard
                .refuse_named(&bytes)
                .then(|| guard.strip(&self.body, self.encoding))
                .flatten()
            {
                Some(stripped) if stripped != body => body = stripped,
                _ => return Ok(head.rebuild(bytes.into())),
            }
        }
        self.send_body(lease, body).await
    }

    async fn send_body(&self, lease: &Lease, body: Bytes) -> reqwest::Result<reqwest::Response> {
        let mut request = lease
            .client
            .request(self.method.clone(), &self.url)
            .headers(self.headers.clone())
            .body(body);
        if let Some(timeout) = self.timeout {
            request = request.timeout(timeout);
        }
        let began = Instant::now();
        let result = request.send().await;
        if let Ok(response) = &result {
            // Which address answered, so a connection on a route the network
            // has left can be seen for what it is.
            tracing::debug!(
                path = %self.path(),
                status = response.status().as_u16(),
                remote = ?response.remote_addr(),
                version = ?response.version(),
                generation = lease.generation,
                "upstream answered"
            );
        }
        if let Err(error) = &result {
            // Display alone drops the nested transport cause. Keep phase and
            // classification without logging credentials, payloads or URL queries.
            tracing::warn!(
                phase = "send", connect = error.is_connect(), timeout = error.is_timeout(),
                request = error.is_request(), cause = ?std::error::Error::source(error),
                "upstream request failed"
            );
        }
        // Recorded whether or not the provider answered: a request that failed
        // after nine seconds waited nine seconds, and dropping that would make
        // the failures look instant.
        self.waited_us.fetch_add(
            began.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
        self.timing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_attempt(
                began.elapsed().as_secs_f64() * 1000.0,
                self.started.elapsed().as_secs_f64() * 1000.0,
                result.as_ref().ok().map(|r| r.status().as_u16()),
                result.is_err(),
            );
        result
    }

    /// A handle on the accumulated provider wait, for the caller that records
    /// it. Cloned before the `Outbound` is moved into the path that sends it.
    pub(crate) fn waited(&self) -> Arc<AtomicU64> {
        self.waited_us.clone()
    }
}

/// Why a buffered upstream reply could not be read whole.
#[derive(Debug)]
pub(crate) enum BodyError {
    /// The connection failed or the body ended early.
    Transport(reqwest::Error),
    /// The body is, or would grow, larger than `proxy.max_body_bytes`.
    TooLarge { limit: usize },
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::Transport(error) => error.fmt(f),
            BodyError::TooLarge { limit } => write!(
                f,
                "the upstream response is larger than proxy.max_body_bytes ({limit} bytes)"
            ),
        }
    }
}

impl From<reqwest::Error> for BodyError {
    fn from(error: reqwest::Error) -> Self {
        BodyError::Transport(error)
    }
}

/// What to do with an answer, as [`after_edge_refusal`] decides it.
pub(crate) enum EdgeRefusal {
    /// Hand it on: it is not the edge's refusal, or no new connection is to be
    /// had. Rebuilt from what was read when the body had to be looked at.
    Relay(reqwest::Response),
    /// The edge refused the network: send the same request again on this.
    Retry(Lease),
}

/// Whether `response`, sent on `lease`, is the provider's edge refusing the
/// network the connection is on, and if so, the new client to send again on.
///
/// The one place both callers decide this: the request path
/// ([`Outbound::send`]) and the keep-warm pings, which would otherwise stop
/// keeping a conversation warm over a connection the VPN has left behind. See
/// [`crate::client`].
pub(crate) async fn after_edge_refusal(
    upstream: &UpstreamClient,
    lease: &Lease,
    response: reqwest::Response,
    path: &str,
) -> reqwest::Result<EdgeRefusal> {
    if response.status() != StatusCode::FORBIDDEN {
        return Ok(EdgeRefusal::Relay(response));
    }
    let (bytes, head) = match sniff(response).await? {
        Sniffed::Passed(response) => return Ok(EdgeRefusal::Relay(response)),
        Sniffed::Read { bytes, head } => (bytes, head),
    };
    if !client::is_edge_refusal(&bytes) {
        return Ok(EdgeRefusal::Relay(head.rebuild(bytes.into())));
    }
    let Some(fresh) = upstream.reconnect(lease) else {
        tracing::info!(
            %path,
            generation = lease.generation,
            "the upstream's edge refused the request on a new connection too; relaying it"
        );
        return Ok(EdgeRefusal::Relay(head.rebuild(bytes.into())));
    };
    tracing::info!(
        %path,
        generation = fresh.generation,
        "sending the request the edge refused again on a new connection"
    );
    Ok(EdgeRefusal::Retry(fresh))
}

/// How much of a 400 or 403 reply is read to see whose refusal it is. Such a
/// refusal is a short JSON error; a longer reply is relayed as it is.
const REFUSAL_SNIFF_LIMIT: usize = 64 * 1024;

/// A reply read to see what it says, or passed on because it is too long to be
/// a refusal.
enum Sniffed {
    Read { bytes: Bytes, head: Head },
    Passed(reqwest::Response),
}

/// What a response is rebuilt from once its body has been read.
struct Head {
    status: StatusCode,
    version: http::Version,
    headers: HeaderMap,
}

impl Head {
    fn rebuild(&self, body: reqwest::Body) -> reqwest::Response {
        let mut rebuilt = http::Response::new(body);
        *rebuilt.status_mut() = self.status;
        *rebuilt.version_mut() = self.version;
        *rebuilt.headers_mut() = self.headers.clone();
        reqwest::Response::from(rebuilt)
    }
}

/// Read up to [`REFUSAL_SNIFF_LIMIT`] of `response`.
///
/// A reply past the limit goes on unread, or with what was read put back in
/// front, so the caller's own bound still applies to the whole of it.
async fn sniff(response: reqwest::Response) -> reqwest::Result<Sniffed> {
    if response
        .content_length()
        .is_some_and(|declared| declared > REFUSAL_SNIFF_LIMIT as u64)
    {
        return Ok(Sniffed::Passed(response));
    }
    let head = Head {
        status: response.status(),
        version: response.version(),
        headers: response.headers().clone(),
    };
    let mut response = response;
    let mut read = bytes::BytesMut::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > REFUSAL_SNIFF_LIMIT - read.len() {
            use futures_util::StreamExt;
            // Relay the crossing chunk directly. It can be much larger than
            // the sniff budget, so never copy it into the prefix.
            let front =
                futures_util::stream::iter([Ok::<_, reqwest::Error>(read.freeze()), Ok(chunk)]);
            let body = reqwest::Body::wrap_stream(front.chain(response.bytes_stream()));
            return Ok(Sniffed::Passed(head.rebuild(body)));
        }
        read.extend_from_slice(&chunk);
    }
    Ok(Sniffed::Read {
        bytes: read.freeze(),
        head,
    })
}

/// The whole body of `response`, or an error once it passes `limit` bytes.
///
/// `Response::bytes` buffered whatever the provider sent, however large;
/// requests were bounded by `proxy.max_body_bytes` and replies by nothing.
/// A declared length over the limit is refused before anything is read, and
/// an undeclared one stops at the first chunk past it. Either way the caller
/// gets an error, never a truncated body it could relay as complete.
pub(crate) async fn read_bounded(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Bytes, BodyError> {
    if response
        .content_length()
        .is_some_and(|declared| declared > limit as u64)
    {
        return Err(BodyError::TooLarge { limit });
    }
    let mut body = bytes::BytesMut::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - body.len() {
            return Err(BodyError::TooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

/// Run alone so unrelated test allocations cannot inflate the high-water mark.
#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
#[ignore = "peak RSS measurement, run with --ignored --nocapture --test-threads=1"]
async fn buffered_reply_peak_memory() {
    fn kib(field: &str) -> usize {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix(field))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }
    let limit = kompressor_core::config::Config::default()
        .proxy
        .max_body_bytes;
    for size in [limit, limit + 1] {
        // Generate one chunk at a time, without another copy of the reply.
        let chunks = (0..size).step_by(65536).map(move |start| {
            Ok::<_, std::io::Error>(Bytes::from(vec![b'x'; (size - start).min(65536)]))
        });
        let response = http::Response::new(reqwest::Body::wrap_stream(futures_util::stream::iter(
            chunks,
        )));
        std::fs::write("/proc/self/clear_refs", "5").unwrap();
        let before = kib("VmRSS:");
        let result = read_bounded(response.into(), limit).await;
        let peak = kib("VmHWM:");
        println!(
            "buffered reply bytes={size} baseline_kib={before} peak_kib={peak} increase_kib={}",
            peak.saturating_sub(before)
        );
        if size == limit {
            assert_eq!(result.unwrap().len(), limit);
        } else {
            assert!(matches!(result, Err(BodyError::TooLarge { .. })));
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn bounded_reply_accepts_exact_limit_and_rejects_one_more() {
    for len in [8, 9] {
        for declared in [false, true] {
            let bytes = Bytes::from(vec![42; len]);
            let body = if declared {
                reqwest::Body::from(bytes.clone())
            } else {
                reqwest::Body::wrap_stream(futures_util::stream::iter([
                    Ok::<_, std::io::Error>(bytes.slice(..4)),
                    Ok(bytes.slice(4..)),
                ]))
            };
            let response = http::Response::new(body);
            let result = read_bounded(response.into(), 8).await;
            if len == 8 {
                assert_eq!(result.unwrap(), bytes);
            } else {
                assert!(matches!(result, Err(BodyError::TooLarge { limit: 8 })));
            }
        }
    }
}
