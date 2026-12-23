//! A request the provider's edge refuses is sent again on a new connection.
//!
//! A pooled connection opened before a VPN came up stays on the old route, and
//! the edge refuses every request on it for the network it comes from; see
//! `kompressor_proxy::client`.

mod support;

use std::time::Duration;

use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

use kompressor_proxy::UpstreamClient;
use support::{Harness, chat_body, log_payload};

fn edge_refusal() -> ResponseTemplate {
    ResponseTemplate::new(403).set_body_json(json!({
        "error": {"type": "forbidden", "message": "Request not allowed"}
    }))
}

fn answered() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "chatcmpl-1",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 900, "completion_tokens": 2}
    }))
}

/// A client that can be replaced at once, rather than ten seconds after it
/// was built.
fn rebuilding() -> UpstreamClient {
    UpstreamClient::rebuilding_with_floor(
        || reqwest::Client::builder().build(),
        None,
        Duration::ZERO,
    )
    .unwrap()
}

#[tokio::test]
async fn a_request_the_edge_refused_is_answered_on_a_new_connection() {
    let harness = Harness::with_client(|_| {}, rebuilding()).await;
    Mock::given(any())
        .respond_with(edge_refusal())
        .up_to_n_times(1)
        .mount(&harness.server)
        .await;
    Mock::given(any())
        .respond_with(answered())
        .mount(&harness.server)
        .await;

    let body = chat_body(&log_payload(400));
    let reply = harness.post("/v1/chat/completions", &body).await;

    assert_eq!(
        reply.status, 200,
        "the client never sees the stale connection's refusal"
    );
    let sent = harness.upstream_bodies().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1], "the same request, sent again");
}

#[tokio::test]
async fn a_refusal_on_the_new_connection_too_is_relayed_after_one_retry() {
    let harness = Harness::with_client(|_| {}, rebuilding()).await;
    Mock::given(any())
        .respond_with(edge_refusal())
        .mount(&harness.server)
        .await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    assert_eq!(reply.status, 403);
    assert_eq!(reply.json()["error"]["type"], "forbidden");
    assert_eq!(
        harness.upstream_bodies().await.len(),
        2,
        "one retry, not a loop"
    );
}

#[tokio::test]
async fn the_apis_own_403_is_relayed_without_a_retry() {
    let harness = Harness::with_client(|_| {}, rebuilding()).await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "type": "error",
            "error": {"type": "permission_error", "message": "not for this key"}
        })))
        .mount(&harness.server)
        .await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    assert_eq!(reply.status, 403);
    assert_eq!(reply.json()["error"]["message"], "not for this key");
    assert_eq!(
        harness.upstream_bodies().await.len(),
        1,
        "a new connection changes no key"
    );
}

#[tokio::test]
async fn a_client_handed_in_ready_made_relays_the_refusal() {
    let harness = Harness::new().await;
    Mock::given(any())
        .respond_with(edge_refusal())
        .mount(&harness.server)
        .await;

    let reply = harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    assert_eq!(reply.status, 403);
    assert_eq!(reply.json()["error"]["type"], "forbidden");
    assert_eq!(
        harness.upstream_bodies().await.len(),
        1,
        "the same client would only reuse the same connection"
    );
}
