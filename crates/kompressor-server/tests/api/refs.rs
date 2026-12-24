//! Retrieving a fragment over HTTP, and the fragment browser.

use crate::support::{Harness, handle_in, keyed_config, log_payload, text};
use axum::http::StatusCode;
use kompressor_core::Config;
use serde_json::json;

// ---------------------------------------------------------------------------
// retrieval
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_handle_minted_by_compress_resolves_through_retrieve() {
    let harness = Harness::memory();
    let (_, compressed) = harness
        .post(
            "/v1/compress",
            json!({"messages": [{"role": "user", "content": log_payload(400)}]}),
        )
        .await;
    let handle = handle_in(&compressed["messages"]);

    let (status, body) = harness.post("/v1/retrieve", json!({ "ref": handle })).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["found"], true);
    assert_eq!(body["expired"], false);
    assert_eq!(body["ranged"], false);
    assert!(body["total_lines"].as_u64().unwrap() > 0);
    assert!(!body["content"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn a_ranged_retrieval_returns_less_than_the_whole_fragment() {
    let harness = Harness::memory();
    let (_, compressed) = harness
        .post(
            "/v1/compress",
            json!({"messages": [{"role": "user", "content": log_payload(400)}]}),
        )
        .await;
    let handle = handle_in(&compressed["messages"]);

    let (_, whole) = harness.post("/v1/retrieve", json!({ "ref": handle })).await;
    let (status, window) = harness
        .post(
            "/v1/retrieve",
            json!({ "ref": handle, "range": {"lines": {"start": 1, "end": 3}} }),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(window["ranged"], true);
    assert!(
        window["content"].as_str().unwrap().len() < whole["content"].as_str().unwrap().len(),
        "a range is what keeps a retrieval from costing more than the compression saved"
    );
}

#[tokio::test]
async fn a_handle_does_not_resolve_for_another_api_keys_tenant() {
    let harness = Harness::with_config(keyed_config);
    let (status, compressed, _) = harness
        .post_with(
            "/v1/compress",
            json!({"messages": [{"role": "user", "content": log_payload(400)}]}),
            &[("authorization", "Bearer sk-alpha")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let handle = handle_in(&compressed["messages"]);

    let (_, mine, _) = harness
        .post_with(
            "/v1/retrieve",
            json!({ "ref": handle }),
            &[("authorization", "Bearer sk-alpha")],
        )
        .await;
    assert_eq!(mine["found"], true);

    let (status, theirs, _) = harness
        .post_with(
            "/v1/retrieve",
            json!({ "ref": handle }),
            &[("x-api-key", "sk-bravo")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        theirs["found"], false,
        "the tenant is part of the key, not a filter applied afterwards"
    );
}

#[tokio::test]
async fn a_handle_nobody_minted_is_a_miss_that_tells_the_model_to_regenerate() {
    let harness = Harness::memory();
    let (status, body) = harness
        .post("/v1/retrieve", json!({ "ref": "k_AAAAAAAAAAAA" }))
        .await;

    assert_eq!(status, StatusCode::OK, "a miss is an answer, not an error");
    assert_eq!(body["found"], false);
    let hint = body["hint"].as_str().unwrap();
    assert!(hint.contains("Re-run") && hint.contains("rather than reconstructing"));
}

// ---------------------------------------------------------------------------
// ref browser
// ---------------------------------------------------------------------------

fn browsable(config: &mut Config) {
    config.refs.browse = true;
}

fn browsable_and_keyed(config: &mut Config) {
    browsable(config);
    keyed_config(config);
}

/// Compress a log big enough to elide, as `key`'s tenant, and return a handle.
async fn mint(harness: &Harness, key: Option<&str>, request_id: &str) -> String {
    let headers: Vec<(&str, &str)> = key.map(|k| ("x-kompressor-key", k)).into_iter().collect();
    let (status, compressed, _) = harness
        .post_with(
            "/v1/compress",
            json!({
                "messages": [{"role": "user", "content": log_payload(400)}],
                "request_id": request_id,
            }),
            &headers,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    handle_in(&compressed["messages"])
}

#[tokio::test]
async fn the_ref_browser_is_off_until_the_deployment_turns_it_on() {
    let harness = Harness::memory();
    mint(&harness, None, "req-off").await;
    for path in ["/v1/refs", "/v1/refs/k_AAAAAAAAAAAA"] {
        let (status, body) = harness.get(path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(
            text(&body["error"]["message"]).contains("refs.browse"),
            "{path} says how"
        );
    }
    let (status, _) = harness.delete_with("/v1/refs/k_AAAAAAAAAAAA", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The page itself is served, and explains from its first fetch.
    let (status, page) = harness.get("/v1/refs?format=html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&page).contains("Kompressor refs"));
}

#[tokio::test]
async fn a_minted_fragment_can_be_listed_searched_inspected_and_deleted() {
    let harness = Harness::with_stats_and(browsable, kompressor_server::router);
    let handle = mint(&harness, None, "req-browse-1").await;
    let (_, retrieved) = harness.post("/v1/retrieve", json!({ "ref": handle })).await;
    assert_eq!(retrieved["found"], true);
    harness.sink.flush().expect("the batch commits");

    let (status, page) = harness.get("/v1/refs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page["total"].as_u64().unwrap() >= 1);
    assert!(page["held"]["live_refs"].as_u64().unwrap() >= 1);
    let listed: Vec<&str> = page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["handle"].as_str().unwrap())
        .collect();
    assert!(
        listed.contains(&handle.as_str()),
        "{listed:?} lists {handle}"
    );
    assert!(!page["kinds"].as_array().unwrap().is_empty());

    for search in [handle.clone(), format!("ref:{handle}")] {
        let (_, found) = harness.get(&format!("/v1/refs?q={search}")).await;
        assert_eq!(found["total"], 1, "{search}");
        assert_eq!(found["entries"][0]["handle"], handle.as_str());
        assert_eq!(found["entries"][0]["request_id"], "req-browse-1");
    }
    let (_, by_request) = harness.get("/v1/refs?request_id=req-browse-1").await;
    assert!(by_request["total"].as_u64().unwrap() >= 1);
    let (_, nothing) = harness.get("/v1/refs?q=no-such-text-anywhere").await;
    assert_eq!(nothing["total"], 0);

    let (status, detail) = harness.get(&format!("/v1/refs/{handle}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["handle"], handle.as_str());
    assert!(text(&detail["fragment"]).contains("worker heartbeat"));
    assert!(detail["lines"].as_u64().unwrap() > 0);
    assert_eq!(detail["expired"], false);
    assert_eq!(detail["retrievals"]["retrievals"], 1);
    assert_eq!(detail["retrievals"]["hits"], 1);
    assert_eq!(detail["retrievals"]["recent"][0]["found"], true);

    // Looking is not asking: neither the list nor the detail filed a
    // retrieval or moved the fragment's clock.
    let last_accessed = detail["last_accessed"].clone();
    harness.get(&format!("/v1/refs/{handle}")).await;
    harness.sink.flush().expect("the batch commits");
    let (_, again) = harness.get(&format!("/v1/refs/{handle}")).await;
    assert_eq!(again["retrievals"]["retrievals"], 1);
    assert_eq!(again["last_accessed"], last_accessed);

    let (status, deleted) = harness
        .delete_with(&format!("/v1/refs/{handle}"), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["removed"], true);

    let (_, after) = harness.post("/v1/retrieve", json!({ "ref": handle })).await;
    assert_eq!(after["found"], false, "a deleted fragment is a miss");
    let (status, _) = harness.get(&format!("/v1/refs/{handle}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = harness
        .delete_with(&format!("/v1/refs/{handle}"), &[])
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleting twice finds nothing"
    );
}

#[tokio::test]
async fn the_ref_browser_shows_each_key_only_its_own_tenant() {
    let harness = Harness::with_config(browsable_and_keyed);
    let alpha = mint(&harness, Some("sk-alpha"), "req-a").await;
    let alpha_key = [("x-kompressor-key", "sk-alpha")];
    let bravo_key = [("x-kompressor-key", "sk-bravo")];

    let (status, _) = harness.get("/v1/refs").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, page, _) = harness.get_with("/v1/refs", &alpha_key).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["tenant"], "team-a");
    assert!(page["total"].as_u64().unwrap() >= 1);

    let (status, page, _) = harness.get_with("/v1/refs", &bravo_key).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["total"], 0, "bravo holds nothing");

    let (status, _, _) = harness
        .get_with(&format!("/v1/refs/{alpha}"), &bravo_key)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another tenant's handle is not there"
    );
    let (status, _) = harness
        .delete_with(&format!("/v1/refs/{alpha}"), &bravo_key)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = harness.get_with("/v1/refs?tenant=team-a", &bravo_key).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = harness
        .delete_with(&format!("/v1/refs/{alpha}?tenant=team-a"), &bravo_key)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // the cluster secret acts for a named tenant, as on the other reports
    let (status, page, _) = harness
        .get_with(
            "/v1/refs?tenant=team-a",
            &[("x-kompressor-secret", "cluster-secret")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(page["total"].as_u64().unwrap() >= 1);

    let (_, still, _) = harness
        .get_with(&format!("/v1/refs/{alpha}"), &alpha_key)
        .await;
    assert_eq!(
        still["handle"],
        alpha.as_str(),
        "bravo's delete changed nothing"
    );
}

#[tokio::test]
async fn the_ref_browser_refuses_parameters_it_does_not_serve() {
    let harness = Harness::with_config(browsable);
    for query in [
        "limit=0",
        "limit=201",
        "preview=5000",
        "order=random",
        "expired=maybe",
        "format=xml",
        "refresh=0",
        "colour=red",
    ] {
        let (status, body) = harness.get(&format!("/v1/refs?{query}")).await;
        assert!(status.is_client_error(), "{query} answered {status}");
        assert!(body["error"]["message"].is_string(), "{query} says why");
    }
    let (status, _) = harness.get("/v1/refs/too-short").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = harness.get("/v1/refs/k_AAAAAAAAAAAA?history=999").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_statistics_listener_serves_the_ref_browser_beside_the_dashboard() {
    let harness = Harness::with_stats_and(browsable, kompressor_server::stats_listener_router);
    let (status, page) = harness.get("/refs").await;
    assert_eq!(status, StatusCode::OK);
    let page = text(&page);
    assert!(page.contains("Kompressor refs"));
    assert!(
        page.contains("\"endpoint\":\"/v1/refs\""),
        "the page at /refs must fetch the JSON path, not itself"
    );
    let (status, list) = harness.get("/v1/refs").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["total"], 0);

    let (_, dashboard) = harness.get("/").await;
    assert!(
        text(&dashboard).contains("\"refs\":true"),
        "the dashboard links it"
    );
}
