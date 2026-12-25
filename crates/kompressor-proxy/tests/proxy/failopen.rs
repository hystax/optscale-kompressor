//! What the client gets when something goes wrong on the way.

use std::time::Duration;

use crate::support::{
    Harness, NO_TIME_AT_ALL, answered, answering, chat_body, log_payload, without_our_tool,
};
use kompressor_core::config::RetrieveTool;
use kompressor_proxy::failopen::Stage;
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

#[tokio::test]
async fn an_encoded_request_the_engine_declines_reaches_the_upstream_byte_identical() {
    // The fail-open promise has to survive the detour through the decoder:
    // under the size gate nothing is rewritten, so the bytes that arrived are
    // the bytes that leave — not a re-encode that happens to mean the same.
    //
    // Asserted with the tool off, because that is the only state in which the
    // proxy touches nothing at all. With it on, the request is rewritten by
    // design and the byte-identity below could not hold; the second half checks
    // what still must — that rewriting does not lose the client's coding.
    let harness = Harness::with(|config| config.proxy.retrieve_tool = RetrieveTool::Never).await;
    answering(&harness).await;

    let body = chat_body("a short tool result");
    let encoded = zstd::stream::encode_all(body.to_string().as_bytes(), 3).unwrap();
    let reply = harness.post_zstd("/v1/chat/completions", &body).await;

    assert_eq!(reply.status, 200);
    assert_eq!(
        harness.upstream_raw_bodies().await[0],
        encoded,
        "an untouched request is forwarded exactly as it arrived, coding and all"
    );

    // And with the tool on: still zstd, still the same request underneath.
    let injecting = Harness::new().await;
    answering(&injecting).await;
    assert_eq!(
        injecting
            .post_zstd("/v1/chat/completions", &body)
            .await
            .status,
        200
    );
    let sent = &injecting.upstream_raw_bodies().await[0];
    let decoded = zstd::stream::decode_all(sent.as_slice())
        .expect("a rewritten body must still be zstd, or the coding header lies about it");
    assert_eq!(
        without_our_tool(&String::from_utf8(decoded).unwrap()),
        body.to_string(),
        "the rewrite adds the tool and changes nothing else"
    );
}

#[tokio::test]
async fn mode_off_forwards_the_request_exactly_as_it_arrived() {
    let harness = Harness::new().await;
    answering(&harness).await;

    let body = chat_body(&log_payload(400));
    let reply = harness
        .post_with(
            "/v1/chat/completions",
            &body,
            &[("x-kompressor-mode", "off")],
        )
        .await;

    assert_eq!(harness.upstream_bodies().await[0], body.to_string());
    assert_eq!(reply.header("x-kompressor-mode"), "off");
}

#[tokio::test]
async fn a_compression_that_runs_past_its_deadline_forwards_the_original_prompt() {
    let harness = Harness::with(|config| config.proxy.compress_timeout = NO_TIME_AT_ALL).await;
    answering(&harness).await;

    let body = chat_body(&log_payload(400));
    let reply = harness.post("/v1/chat/completions", &body).await;

    assert_eq!(reply.status, 200);
    assert_eq!(
        without_our_tool(&harness.upstream_bodies().await[0]),
        body.to_string(),
        "the deadline costs the saving, never the request"
    );
    assert_eq!(harness.failopen.count(Stage::Compress), 1);
}

#[tokio::test]
async fn a_body_that_is_not_json_is_forwarded_as_the_bytes_it_arrived_as() {
    let harness = Harness::new().await;
    answering(&harness).await;

    let reply = harness
        .send(
            http::Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{\"messages\": [ truncated"))
                .unwrap(),
        )
        .await;

    assert_eq!(reply.status, 200);
    assert_eq!(
        harness.upstream_bodies().await[0],
        "{\"messages\": [ truncated"
    );
    assert_eq!(harness.failopen.count(Stage::Parse), 1);
}

#[tokio::test]
async fn a_shape_no_walker_recognises_is_relayed_rather_than_guessed_at() {
    let harness = Harness::new().await;
    answering(&harness).await;

    let body = json!({"model": "gpt-5", "messages": "not the shape this api takes"});
    harness.post("/v1/chat/completions", &body).await;

    assert_eq!(harness.upstream_bodies().await[0], body.to_string());
    assert_eq!(harness.failopen.count(Stage::Walk), 1);
}

#[tokio::test]
async fn an_upstream_error_reaches_the_client_as_the_upstream_wrote_it() {
    let harness = Harness::new().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {"message": "rate limit exceeded", "type": "rate_limit_error"}
        })))
        .mount(&harness.server)
        .await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    assert_eq!(reply.status, 429, "a provider error is not ours to reshape");
    assert_eq!(reply.json()["error"]["message"], "rate limit exceeded");
}

#[tokio::test]
async fn a_request_larger_than_the_cap_is_refused_rather_than_half_forwarded() {
    let harness = Harness::with(|config| config.proxy.max_body_bytes = 512).await;
    answering(&harness).await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    assert_eq!(reply.status, 413);
    assert!(harness.upstream_bodies().await.is_empty());
}

#[tokio::test]
async fn an_unreachable_upstream_is_a_gateway_error_and_not_a_pretend_answer() {
    let harness = Harness::with(|config| {
        // a port nothing is listening on
        config.proxy.upstreams[0].base_url = "http://127.0.0.1:1".to_string();
    })
    .await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body("short"))
        .await;
    assert_eq!(reply.status, 502);
    assert_eq!(reply.json()["error"]["type"], "kompressor_proxy_error");
}

#[tokio::test]
async fn a_broken_non_sse_reply_to_a_stream_request_is_not_an_empty_success() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let harness =
        Harness::with(|config| config.proxy.upstreams[0].base_url = format!("http://{addr}")).await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0; 8192];
        assert!(socket.read(&mut buf).await.unwrap() > 0);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{}").await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let mut body = chat_body("short");
    body["stream"] = json!(true);
    let reply = harness.post("/v1/chat/completions", &body).await;
    server.await.unwrap();
    assert_eq!(reply.status, 502);
    assert!(reply.text().contains("upstream response was incomplete"));
    assert!(harness.events.drain().iter().any(|event| matches!(event, kompressor_stats::events::Event::ProxyRequest(e) if e.error.is_some())));
}

/// Tier 3.2: replies are bounded by `proxy.max_body_bytes` like requests.
/// A declared length over it is refused before reading; the buffered path
/// answers 502 naming the limit and records the error, never a cut body.
#[tokio::test]
async fn a_reply_larger_than_the_cap_is_a_gateway_error_not_a_cut_body() {
    let harness = Harness::with(|config| config.proxy.max_body_bytes = 4096).await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(vec![b' '; 10_000], "application/json"),
        )
        .mount(&harness.server)
        .await;
    for stream in [false, true] {
        let mut body = chat_body("short");
        body["stream"] = json!(stream);
        let reply = harness.post("/v1/chat/completions", &body).await;
        assert_eq!(reply.status, 502, "stream={stream}");
        assert!(
            String::from_utf8_lossy(&reply.body).contains("max_body_bytes"),
            "stream={stream}: {:?}",
            reply.body
        );
        assert!(harness.events.drain().iter().any(|event| matches!(event,
            kompressor_stats::events::Event::ProxyRequest(e)
                if e.error.as_deref().is_some_and(|m| m.contains("max_body_bytes")))));
    }
}

/// The same bound holds for a chunked reply that declares no length: the read
/// stops at the first chunk past the cap.
#[tokio::test]
async fn an_undeclared_reply_past_the_cap_stops_at_the_cap() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let harness = Harness::with(|config| {
        config.proxy.upstreams[0].base_url = format!("http://{addr}");
        config.proxy.max_body_bytes = 4096;
    })
    .await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0; 8192];
        assert!(socket.read(&mut buf).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        for _ in 0..8 {
            // Ignore a reset: the proxy may stop reading and hang up.
            if socket.write_all(b"400\r\n").await.is_err()
                || socket.write_all(&[b' '; 1024]).await.is_err()
                || socket.write_all(b"\r\n").await.is_err()
            {
                return;
            }
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
    });
    let reply = harness
        .post("/v1/chat/completions", &chat_body("short"))
        .await;
    let _ = server.await;
    assert_eq!(reply.status, 502);
    assert!(String::from_utf8_lossy(&reply.body).contains("max_body_bytes"));
}

#[tokio::test]
async fn a_slow_provider_is_bounded_only_where_a_bound_cannot_truncate_an_answer() {
    let harness = Harness::with(|config| {
        config.proxy.upstream_read_timeout = Duration::from_millis(50);
    })
    .await;
    Mock::given(any())
        .respond_with(answered().set_delay(Duration::from_millis(400)))
        .mount(&harness.server)
        .await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body("short"))
        .await;
    assert_eq!(reply.status, 502);
}

#[tokio::test]
async fn the_provider_wait_is_recorded_and_is_not_the_whole_request() {
    // `upstream_ms` shipped null on every row for the life of the column: it
    // was constructed as `None` and nothing ever assigned it. A Harbor run
    // therefore reported 337 s of wall clock with 3.3 s attributable to the
    // engine and 333.7 s attributable to nothing — which is the one number
    // that would have substantiated "the proxy adds no measurable latency".
    let harness = Harness::new().await;
    answering(&harness).await;

    harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    let waits: Vec<f64> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::ProxyRequest(e) => {
                let timing = e.timing.as_ref().expect("HTTP proxy records phase timing");
                assert_eq!(timing.attempts_total, 1);
                assert_eq!(timing.attempts.len(), 1);
                assert_eq!(timing.attempts[0].status, Some(200));
                assert!(!timing.attempts[0].failed);
                assert!(timing.first_head_ms.unwrap() >= timing.attempts[0].duration_ms);
                assert!(
                    e.context
                        .as_ref()
                        .is_some_and(|c| c.build_version == env!("CARGO_PKG_VERSION"))
                );
                e.upstream_ms
            }
            _ => None,
        })
        .collect();

    assert_eq!(waits.len(), 1, "one request, one recorded wait");
    assert!(
        waits[0] > 0.0,
        "a request that reached the provider waited longer than zero"
    );
    // The bound that makes it a *measurement* rather than a copy of total_ms:
    // a local mock answers in single-digit milliseconds, so a value up near a
    // second would mean the timer is spanning something other than the send.
    assert!(
        waits[0] < 1000.0,
        "a local mock should answer in well under a second, got {}ms",
        waits[0]
    );
}

#[tokio::test]
async fn a_provider_that_never_answers_still_records_the_wait() {
    // The failure took time and the row has to say so. Dropping the wait on
    // the error path would make every timeout look instantaneous, which is the
    // opposite of what someone reading these rows is looking for.
    let harness = Harness::with(|config| {
        // Nothing listens here.
        config.proxy.upstreams[0].base_url = "http://127.0.0.1:1".to_string();
    })
    .await;

    harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    let waits: Vec<Option<f64>> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::ProxyRequest(e) => Some(e.upstream_ms),
            _ => None,
        })
        .collect();

    assert_eq!(
        waits.len(),
        1,
        "an unreachable provider still records a row"
    );
    assert!(
        waits[0].is_some_and(|ms| ms > 0.0),
        "a refused connection still waited; got {:?}",
        waits[0]
    );
}
