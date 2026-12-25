//! What every endpoint shares: errors, limits, request ids, health, metrics.

use crate::support::{Harness, handle_in, keyed_config, log_payload};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use std::sync::Arc;
use tower::ServiceExt;

#[tokio::test]
async fn a_body_over_the_configured_limit_is_413_in_the_same_envelope() {
    let harness = Harness::with_config(|config| config.server.max_body_bytes = 2048);
    let (status, body) = harness
        .post(
            "/v1/compress",
            json!({"messages": [{"role": "user", "content": log_payload(400)}]}),
        )
        .await;

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body["error"]["code"], "payload_too_large",
        "a refusal from a layer reads the same as one from a handler"
    );
    assert!(body["error"]["request_id"].is_string());
}

#[tokio::test]
async fn an_error_carries_the_request_id_the_caller_supplied() {
    let harness = Harness::memory();
    let (status, body, echoed) = harness
        .post_with(
            "/v1/compress",
            json!({"messages": "not a list"}),
            &[("x-request-id", "trace-abc-123")],
        )
        .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["request_id"], "trace-abc-123");
    assert_eq!(echoed, "trace-abc-123");
}

#[tokio::test]
async fn a_request_id_that_could_forge_a_log_line_is_replaced() {
    let harness = Harness::memory();
    let (status, _, echoed) = harness
        .post_with(
            "/v1/compress",
            json!({"messages": []}),
            &[("x-request-id", "abc def")],
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_ne!(echoed, "abc def");
    assert_eq!(echoed.len(), 26, "a generated identifier took its place");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saturated_engine_refuses_with_a_retry_after_rather_than_queueing() {
    let harness = Arc::new(Harness::with_config(|config| {
        config.server.max_inflight_compressions = 1;
        // Nothing waits: a caller that cannot have the engine now is told so
        // now, because its right move is to send the prompt uncompressed.
        config.server.queue_timeout = std::time::Duration::from_millis(0);
    }));
    let payload = log_payload(4000);

    let mut inflight = Vec::new();
    for _ in 0..24 {
        let harness = harness.clone();
        let payload = payload.clone();
        inflight.push(tokio::spawn(async move {
            let request = Request::builder()
                .method("POST")
                .uri("/v1/compress")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "messages": [{"role": "user", "content": payload}]
                    }))
                    .unwrap(),
                ))
                .unwrap();
            let response = harness.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let retry_after = response
                .headers()
                .get("retry-after")
                .map(|value| value.to_str().unwrap().to_string());
            (status, retry_after)
        }));
    }

    let mut refused = 0;
    for task in inflight {
        let (status, retry_after) = task.await.unwrap();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            refused += 1;
            assert!(
                retry_after.is_some(),
                "a refusal tells the caller when to come back"
            );
        } else {
            assert_eq!(status, StatusCode::OK);
        }
    }
    assert!(
        refused > 0,
        "one permit and no queue means some of twenty-four callers are turned away"
    );
}

#[tokio::test]
async fn an_unknown_path_is_refused_in_the_same_envelope() {
    let harness = Harness::memory();
    let (status, body) = harness.get("/v1/nonsense").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

// ---------------------------------------------------------------------------
// the /v2 aliases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_v2_aliases_behave_identically_to_v1() {
    let harness = Harness::memory();
    let body = json!({"messages": [{"role": "user", "content": log_payload(400)}]});

    let (v1_status, v1) = harness.post("/v1/compress", body.clone()).await;
    let (v2_status, v2) = harness.post("/v2/compress", body).await;

    assert_eq!(v1_status, v2_status);
    assert_eq!(
        v1["messages"], v2["messages"],
        "an existing client pointing at /v2 must not have to be rewritten"
    );

    let handle = handle_in(&v2["messages"]);
    let (status, retrieved) = harness.post("/v2/retrieve", json!({ "ref": handle })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retrieved["found"], true);

    let (status, _) = harness
        .post("/v2/compress/raw", json!({"content": log_payload(400)}))
        .await;
    assert_eq!(status, StatusCode::OK);
    // the reporting routes are aliased too: this deployment has statistics off,
    // so the answer is "disabled" rather than the router's own "no such path"
    let (_, stats) = harness.get("/v2/stats/summary").await;
    assert!(
        stats["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disabled")
    );
}

// ---------------------------------------------------------------------------
// operational endpoints
// ---------------------------------------------------------------------------

#[tokio::test]
async fn healthz_answers_even_when_the_store_is_broken_and_readyz_does_not() {
    let harness = Harness::broken_store();

    let (status, body) = harness.get("/healthz").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a liveness probe that consults a dependency turns a broken database into a restart loop"
    );
    assert_eq!(body["status"], "ok");

    let (status, body) = harness.get("/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["checks"]["ref_store"], false);
}

#[tokio::test]
async fn readyz_passes_when_the_store_and_the_stats_writer_answer() {
    let harness = Harness::with_stats();
    let (status, body) = harness.get("/readyz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ready");
    assert_eq!(body["checks"]["stats"], true);
}

#[tokio::test]
async fn the_config_endpoint_never_shows_a_configured_key_or_secret() {
    let harness = Harness::with_config(keyed_config);
    let (status, body, _) = harness
        .get_with("/v1/config", &[("authorization", "Bearer sk-alpha")])
        .await;

    assert_eq!(status, StatusCode::OK);
    let rendered = body.as_str().expect("TOML comes back as text");
    assert!(!rendered.contains("sk-alpha"));
    assert!(!rendered.contains("sk-retired"));
    assert!(!rendered.contains("cluster-secret"));
    assert!(rendered.contains("team-a"), "non-secret fields survive");
}

#[tokio::test]
async fn metrics_report_counters_that_moved() {
    let harness = Harness::memory();
    let before = counter_total(&harness, "kompressor_tokens_in_total").await;

    let (status, compressed) = harness
        .post(
            "/v1/compress",
            json!({"messages": [{"role": "user", "content": log_payload(400)}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let handle = handle_in(&compressed["messages"]);
    harness.post("/v1/retrieve", json!({ "ref": handle })).await;

    let (status, body) = harness.get("/metrics").await;
    assert_eq!(status, StatusCode::OK);
    let rendered = body.as_str().expect("Prometheus text");
    assert!(rendered.contains("kompressor_compress_requests_total"));
    assert!(rendered.contains("kompressor_compress_duration_seconds"));
    assert!(rendered.contains("kompressor_retrievals_total"));
    assert!(rendered.contains("kompressor_refs_emitted_total"));
    assert!(rendered.contains("kompressor_refs_live"));

    let after = counter_total(&harness, "kompressor_tokens_in_total").await;
    assert!(
        after > before,
        "the compression that just happened is counted: {before} -> {after}"
    );
}

/// Sum every sample of `name` in the exposition.
async fn counter_total(harness: &Harness, name: &str) -> f64 {
    let (_, body) = harness.get("/metrics").await;
    let text = body.as_str().unwrap_or_default().to_string();
    text.lines()
        .filter(|line| line.starts_with(name))
        .filter_map(|line| line.rsplit(' ').next())
        .filter_map(|value| value.parse::<f64>().ok())
        .sum()
}
