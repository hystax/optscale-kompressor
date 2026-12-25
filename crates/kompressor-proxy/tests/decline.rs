//! Declining means forwarding what the client sent.
//!
//! The pipeline is a row of steps, each of which can decline, and the promise
//! is the same for all of them: the upstream gets the client's own bytes. One
//! request per step here, built to make that step decline, and compared byte
//! for byte. The bodies are indented, so one that was parsed and serialized
//! again on the way would not match.

mod support;

use std::time::Duration;

use axum::body::Body;
use http::Request;
use kompressor_core::config::{Config, RetrieveTool};
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

use kompressor_proxy::failopen::Stage;
use support::{Harness, anthropic_body, chat_body, log_payload, responses_body};

const CHAT: &str = "/v1/chat/completions";
const JSON: &str = "application/json";

/// A proxy that offers no tool, so nothing but compression changes a body.
async fn proxy(configure: impl FnOnce(&mut Config)) -> Harness {
    let harness = Harness::with(|config| {
        config.proxy.retrieve_tool = RetrieveTool::Never;
        configure(config);
    })
    .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": []})))
        .mount(&harness.server)
        .await;
    harness
}

fn indented(body: &Value) -> Vec<u8> {
    serde_json::to_vec_pretty(body).unwrap()
}

fn request(path: &str, content_type: &str) -> http::request::Builder {
    Request::post(path).header("content-type", content_type)
}

async fn arrives_as_sent(harness: &Harness, step: &str, sent: Request<Body>, body: &[u8]) {
    let reply = harness.send(sent).await;
    assert_eq!(reply.status, 200, "{step}");
    let upstream = harness.upstream_raw_bodies().await;
    assert_eq!(upstream.len(), 1, "{step}: one request, not a retry");
    assert!(
        upstream[0] == body,
        "{step}: the upstream was sent something else: {}",
        String::from_utf8_lossy(&upstream[0])
    );
}

async fn post_arrives_as_sent(harness: &Harness, step: &str, path: &str, body: &[u8]) {
    let sent = request(path, JSON).body(Body::from(body.to_vec())).unwrap();
    arrives_as_sent(harness, step, sent, body).await;
}

#[tokio::test]
async fn the_request_these_tests_send_is_one_the_proxy_would_otherwise_rewrite() {
    let harness = proxy(|_| {}).await;
    let body = indented(&chat_body(&log_payload(400)));
    let sent = request(CHAT, JSON).body(Body::from(body.clone())).unwrap();
    assert_eq!(harness.send(sent).await.status, 200);
    assert!(
        harness.upstream_raw_bodies().await[0].len() < body.len(),
        "or every byte-equal below would hold for a proxy that did nothing"
    );
}

#[tokio::test]
async fn a_request_the_proxy_is_told_to_leave_alone_arrives_as_it_was_sent() {
    let body = indented(&chat_body(&log_payload(400)));

    let harness = proxy(|config| config.proxy.enabled = false).await;
    post_arrives_as_sent(&harness, "proxy.enabled = false", CHAT, &body).await;

    let harness = proxy(|config| config.proxy.compress = false).await;
    post_arrives_as_sent(&harness, "proxy.compress = false", CHAT, &body).await;

    let harness = proxy(|_| {}).await;
    let sent = request(CHAT, JSON)
        .header("x-kompressor-mode", "off")
        .body(Body::from(body.clone()))
        .unwrap();
    arrives_as_sent(&harness, "the mode header says off", sent, &body).await;
}

#[tokio::test]
async fn a_request_that_is_not_a_conversation_arrives_as_it_was_sent() {
    let body = indented(&chat_body(&log_payload(400)));

    let harness = proxy(|_| {}).await;
    post_arrives_as_sent(&harness, "a path of no family", "/v1/embeddings", &body).await;

    let harness = proxy(|_| {}).await;
    let sent = request(CHAT, "text/plain")
        .body(Body::from(body.clone()))
        .unwrap();
    arrives_as_sent(&harness, "not declared as JSON", sent, &body).await;
}

#[tokio::test]
async fn a_body_the_proxy_cannot_read_arrives_as_it_was_sent() {
    let harness = proxy(|_| {}).await;
    let truncated = b"{\n  \"model\": \"gpt-4o\",\n  \"messages\": [";
    post_arrives_as_sent(&harness, "not JSON", CHAT, truncated).await;
    assert_eq!(harness.failopen.count(Stage::Parse), 1);

    // Parses, and holds nothing a walker of its family would recognise.
    for (path, body) in [
        (CHAT, json!({"model": "gpt-4o", "temperature": 0.5})),
        (
            "/v1/messages",
            json!({"model": "claude-opus-4-6", "max_tokens": 5}),
        ),
        ("/v1/responses", json!({"model": "gpt-5", "store": false})),
        (CHAT, json!({"model": "gpt-4o", "messages": "not a list"})),
        (CHAT, json!(["an", "array"])),
    ] {
        let harness = proxy(|_| {}).await;
        let step = format!("no messages in {body}");
        post_arrives_as_sent(&harness, &step, path, &indented(&body)).await;
    }
}

#[tokio::test]
async fn a_request_too_small_to_compress_arrives_as_it_was_sent_in_every_family() {
    for (path, body) in [
        (CHAT, chat_body("a short tool result")),
        ("/v1/messages", anthropic_body("a short tool result")),
        ("/v1/responses", responses_body("a short tool result")),
    ] {
        let harness = proxy(|_| {}).await;
        post_arrives_as_sent(&harness, "under min_tokens", path, &indented(&body)).await;
    }
}

#[tokio::test]
async fn a_compression_that_comes_to_nothing_leaves_the_request_as_it_was_sent() {
    // Past its deadline.
    let body = indented(&chat_body(&log_payload(400)));
    let harness = proxy(|config| config.proxy.compress_timeout = Duration::ZERO).await;
    post_arrives_as_sent(&harness, "the deadline passed", CHAT, &body).await;

    // Nothing in it worth taking out.
    let prose = "Every sentence of this paragraph says one thing and says it once. ";
    let harness = proxy(|config| config.proxy.min_tokens = 1).await;
    let body = indented(&chat_body(prose));
    post_arrives_as_sent(&harness, "nothing to remove", CHAT, &body).await;
}

#[tokio::test]
async fn a_rewrite_that_cannot_be_encoded_again_sends_the_bytes_that_arrived() {
    let body = indented(&chat_body(&log_payload(400)));
    let encoded = zstd::stream::encode_all(body.as_slice(), 3).unwrap();
    let harness = proxy(|_| {}).await;
    harness.state.fail_next_encode_for_test();
    let sent = request(CHAT, JSON)
        .header("content-encoding", "zstd")
        .body(Body::from(encoded.clone()))
        .unwrap();
    arrives_as_sent(&harness, "re-encoding failed", sent, &encoded).await;
}

#[tokio::test]
async fn a_forbidden_retrieve_tool_leaves_the_conversation_as_it_was_sent() {
    // The one decline that cannot be byte-equal: it exists only where the tool
    // is offered, and the tool block has to be there on every turn. What the
    // model is told is still exactly what the client wrote.
    let harness = proxy(|config| config.proxy.retrieve_tool = RetrieveTool::Always).await;
    let mut body = chat_body(&log_payload(400));
    body["tool_choice"] = json!("none");
    assert_eq!(harness.post(CHAT, &body).await.status, 200);
    let sent = &harness.upstream_json().await[0];
    assert_eq!(sent["messages"], body["messages"]);
    assert_eq!(sent["tool_choice"], "none");
}
