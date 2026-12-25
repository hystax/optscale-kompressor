//! Compressing and classifying over HTTP.

use crate::support::{Harness, log_payload};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;

// ---------------------------------------------------------------------------
// compression
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_conversation_compresses_and_the_response_carries_both_messages_and_stats() {
    let harness = Harness::memory();
    let payload = log_payload(400);
    let (status, body) = harness
        .post(
            "/v1/compress",
            json!({
                "messages": [
                    {"role": "user", "content": "what happened in the build?"},
                    {"role": "user", "content": payload}
                ],
                "model": "claude-x",
                "provider": "anthropic"
            }),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    let messages = body["messages"].as_array().expect("messages come back");
    assert_eq!(messages.len(), 2);
    let compressed = messages[1]["content"].as_str().unwrap();
    assert!(
        compressed.chars().count() < payload.chars().count(),
        "the payload shrank"
    );
    assert!(body["stats"]["tokens_in"].as_u64().unwrap() > 0);
    assert!(
        body["stats"]["tokens_out"].as_u64().unwrap()
            < body["stats"]["tokens_in"].as_u64().unwrap()
    );
    assert_eq!(body["stats"]["compressed_messages"], 1);
    assert!(body["stats"]["by_type"].is_object());
}

#[tokio::test]
async fn unknown_message_fields_come_back_byte_identical() {
    let harness = Harness::memory();
    let original = json!({
        "role": "tool",
        "content": "short enough to be left alone",
        "tool_call_id": "call_1",
        "name": "Bash",
        "annotations": [{"kind": "citation", "index": 3}],
        "weird": {"nested": {"deep": [1, 2, {"x": null}]}}
    });
    let (status, body) = harness
        .post("/v1/compress", json!({ "messages": [original.clone()] }))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::to_string(&body["messages"][0]).unwrap(),
        serde_json::to_string(&original).unwrap(),
        "a message the engine did not touch is returned exactly as it arrived"
    );
}

#[tokio::test]
async fn unknown_fields_survive_a_message_that_was_compressed() {
    let harness = Harness::memory();
    let (status, body) = harness
        .post(
            "/v1/compress",
            json!({
                "messages": [{
                    "role": "user",
                    "content": log_payload(400),
                    "tool_call_id": "call_9",
                    "provenance": {"tool": "Bash", "exit": 0}
                }]
            }),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    let message = &body["messages"][0];
    assert_eq!(message["tool_call_id"], "call_9");
    assert_eq!(message["provenance"]["exit"], 0);
    assert!(
        message["content"].as_str().unwrap().chars().count() < log_payload(400).chars().count()
    );
}

#[tokio::test]
async fn block_content_compresses_per_slot_and_a_protected_slot_is_untouched() {
    let harness = Harness::memory();
    let free = log_payload(400);
    let pinned = log_payload(400);
    let (status, body) = harness
        .post(
            "/v1/compress",
            json!({
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": free},
                        {"type": "text", "text": pinned, "cache_control": {"type": "ephemeral"}},
                        {"type": "image", "source": {"type": "base64", "data": "AAAA"}}
                    ]
                }]
            }),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    let blocks = body["messages"][0]["content"].as_array().unwrap();
    assert!(
        blocks[0]["text"].as_str().unwrap().chars().count() < free.chars().count(),
        "the free slot compressed"
    );
    assert_eq!(
        blocks[1]["text"].as_str().unwrap(),
        pinned,
        "a cache breakpoint's bytes are load-bearing and must survive"
    );
    assert_eq!(
        blocks[2]["type"], "image",
        "an unreadable block is untouched"
    );
}

#[tokio::test]
async fn the_assistant_and_system_turns_come_back_unchanged_and_protected_by_reason_says_why() {
    let harness = Harness::memory();
    let payload = log_payload(400);
    let (status, body) = harness
        .post(
            "/v1/compress",
            json!({
                "messages": [
                    {"role": "system", "content": payload},
                    {"role": "assistant", "content": payload},
                    {"role": "user", "content": payload}
                ]
            }),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["messages"][0]["content"].as_str().unwrap(), payload);
    assert_eq!(body["messages"][1]["content"].as_str().unwrap(), payload);
    assert!(
        body["messages"][2]["content"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            < payload.chars().count()
    );

    let reasons = &body["stats"]["protected_by_reason"];
    assert_eq!(reasons["role:system"], 1);
    assert_eq!(reasons["role:assistant"], 1);
}

#[tokio::test]
async fn a_frozen_prefix_is_returned_byte_identical() {
    let harness = Harness::memory();
    let payload = log_payload(400);
    let (status, body) = harness
        .post(
            "/v1/compress",
            json!({
                "messages": [
                    {"role": "user", "content": payload},
                    {"role": "user", "content": payload}
                ],
                "frozen_message_count": 1
            }),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["messages"][0]["content"].as_str().unwrap(),
        payload,
        "the provider-cached prefix must come back unchanged or the cache is lost"
    );
    assert!(
        body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            < payload.chars().count()
    );
    assert_eq!(body["stats"]["protected_by_reason"]["frozen"], 1);
}

#[tokio::test]
async fn a_raw_payload_compresses_on_its_own_endpoint() {
    let harness = Harness::memory();
    let payload = log_payload(400);
    let (status, body) = harness
        .post("/v1/compress/raw", json!({ "content": payload }))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["content"].as_str().unwrap().chars().count() < payload.chars().count());
    assert_eq!(body["stats"]["compressed_messages"], 1);
}

#[tokio::test]
async fn detect_reports_the_type_the_strategy_and_the_kind() {
    let harness = Harness::memory();
    let (status, body) = harness
        .post("/v1/detect", json!({ "content": log_payload(400) }))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["content_type"], "build");
    assert_eq!(body["strategy"], "log");
    assert_eq!(body["kind"], "log");
    assert!(body["confidence"].as_f64().unwrap() > 0.0);
}

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unknown_option_key_is_refused_rather_than_ignored() {
    let harness = Harness::memory();
    let (status, body) = harness
        .post(
            "/v1/compress",
            json!({
                "messages": [{"role": "user", "content": "hi"}],
                "options": {"enable_smart_crushr": false}
            }),
        )
        .await;

    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a silently ignored typo is a knob that does not do what it says"
    );
    assert_eq!(body["error"]["code"], "invalid_request");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("enable_smart_crushr")
    );
}

#[tokio::test]
async fn an_out_of_range_option_is_refused_rather_than_clamped() {
    let harness = Harness::memory();
    let (status, _) = harness
        .post(
            "/v1/compress",
            json!({
                "messages": [{"role": "user", "content": "hi"}],
                "options": {"max_array_items": 0}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_body_that_is_not_json_is_400_and_one_of_the_wrong_shape_is_422() {
    let harness = Harness::memory();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/compress")
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let (status, body, _) = harness.send(request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_json");

    let (status, _) = harness
        .post(
            "/v1/compress",
            json!({"messages": [{"content": "no role"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = harness
        .post("/v1/retrieve", json!({"handle": "k_AAAAAAAAAAAA"}))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}
