//! The headers in both directions.

use crate::support::{Harness, answering, anthropic_body, chat_body, log_payload};

/// The uncompressed control arm: served, measured, and not compressing.
///
/// A baseline is only worth the money if it still produces the numbers the
/// compressed run is compared against, and if it can be told apart from a
/// compressed run afterwards. So this asserts all three: the upstream gets the
/// bytes that arrived, the response says `off`, and a row is still recorded
/// with the provider's usage on it.
///
/// `proxy.enabled = false` is not this switch and cannot be: `serve` does not
/// mount the proxy router at all when it is false, so every proxied path
/// answers 404 and the baseline loses the network hop it exists to keep.
#[tokio::test]
async fn the_control_arm_forwards_unchanged_says_so_and_still_records() {
    let harness = Harness::with(|config| config.proxy.compress = false).await;
    answering(&harness).await;

    let body = chat_body(&log_payload(400));
    let reply = harness.post("/v1/chat/completions", &body).await;

    assert_eq!(harness.upstream_bodies().await[0], body.to_string());
    assert_eq!(reply.header("x-kompressor-mode"), "off");

    let rows: Vec<_> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::ProxyRequest(e) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(rows.len(), 1, "a forwarded request is still a recorded one");
    assert_eq!(
        rows[0].model.as_deref(),
        body["model"].as_str(),
        "the control arm is priced per model like the treated one"
    );
    assert!(
        rows[0].conversation.is_some(),
        "and grouped into conversations, or its cache losses go unseen"
    );
    assert!(
        rows[0].prompt_tokens.is_some_and(|tokens| tokens > 0),
        "the control arm's prompt tokens are the baseline -- without them the \
         run is an expensive way to prove the proxy can forward bytes"
    );
}

/// A deployment that says it does not compress is not talked out of it.
#[tokio::test]
async fn a_request_header_cannot_turn_compression_back_on() {
    let harness = Harness::with(|config| config.proxy.compress = false).await;
    answering(&harness).await;

    let body = chat_body(&log_payload(400));
    let reply = harness
        .post_with(
            "/v1/chat/completions",
            &body,
            &[("x-kompressor-mode", "recoverable")],
        )
        .await;

    assert_eq!(harness.upstream_bodies().await[0], body.to_string());
    assert_eq!(reply.header("x-kompressor-mode"), "off");
}

#[tokio::test]
async fn client_credentials_reach_the_provider_and_connection_headers_end_here() {
    let harness = Harness::new().await;
    answering(&harness).await;

    harness
        .post_with(
            "/v1/messages",
            &anthropic_body(&log_payload(400)),
            &[
                ("x-api-key", "ant-live-key"),
                ("anthropic-version", "2023-06-01"),
                ("anthropic-beta", "prompt-caching-2024-07-31"),
                ("authorization", "Bearer sk-live"),
                ("accept-encoding", "gzip"),
                ("x-kompressor-mode", "recoverable"),
            ],
        )
        .await;

    let headers = harness.upstream_headers().await;
    assert_eq!(headers["x-api-key"], "ant-live-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(headers["anthropic-beta"], "prompt-caching-2024-07-31");
    assert_eq!(headers["authorization"], "Bearer sk-live");
    assert_eq!(
        headers["accept-encoding"], "identity",
        "a compressed response is one the retrieve loop cannot read"
    );
    assert!(!headers.contains_key("x-kompressor-mode"));
    assert!(headers.contains_key("x-request-id"));
}

#[tokio::test]
async fn the_response_says_what_the_proxy_did_and_carries_the_clients_own_request_id() {
    let harness = Harness::new().await;
    answering(&harness).await;

    let reply = harness
        .post_with(
            "/v1/chat/completions",
            &chat_body(&log_payload(400)),
            &[("x-request-id", "client-trace-42")],
        )
        .await;

    assert_eq!(reply.header("x-request-id"), "client-trace-42");
    assert_eq!(reply.header("x-kompressor-mode"), "recoverable");
    assert_eq!(reply.header("x-kompressor-retrieve-rounds"), "0");
    assert!(
        reply
            .header("x-kompressor-saved-tokens")
            .parse::<u32>()
            .unwrap()
            > 0
    );
    assert_eq!(
        harness.upstream_headers().await["x-request-id"],
        "client-trace-42",
        "one id joins the client's logs, ours and the provider's"
    );
}
