//! Who may ask for what: credentials, and one tenant kept from another.

use crate::support::{
    Harness, get_raw, keyed_config, now_ms, proxied_turn, seeded, stats_routes, text,
};
use axum::http::StatusCode;
use serde_json::json;

#[tokio::test]
async fn a_missing_or_unknown_credential_is_401_and_a_disabled_one_is_403() {
    let harness = Harness::with_config(keyed_config);
    let body = json!({"messages": [{"role": "user", "content": "hi"}]});

    let (status, refused, _) = harness.post_with("/v1/compress", body.clone(), &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(refused["error"]["code"], "unauthorized");

    let (status, _, _) = harness
        .post_with(
            "/v1/compress",
            body.clone(),
            &[("authorization", "Bearer sk-guessed")],
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "an unknown key reads the same as none: otherwise a guess is an oracle"
    );

    let (status, disabled, _) = harness
        .post_with("/v1/compress", body, &[("x-api-key", "sk-retired")])
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(disabled["error"]["code"], "forbidden");
}

#[tokio::test]
async fn the_config_endpoint_needs_a_credential_when_auth_is_on() {
    let harness = Harness::with_config(keyed_config);
    let (status, _) = harness.get("/v1/config").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // and is open when the deployment has no keys at all, which is the local
    // single-tenant default
    let open = Harness::memory();
    let (status, _) = open.get("/v2/config").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_report_cannot_be_asked_for_on_another_tenant() {
    let harness = Harness::with_stats();

    // with auth off there is one anonymous tenant, so naming another one is the
    // only way to ask across the boundary, and it is refused
    let (status, body) = harness.get("/v1/stats/summary?tenant=team-b").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "forbidden");
}

#[tokio::test]
async fn the_live_data_needs_a_key_where_keys_are_required_but_the_page_does_not() {
    let harness = Harness::with_stats_and(keyed_config, kompressor_server::router);
    let (status, _) = harness.get("/v1/stats/live?format=json").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // the page holds no data; it asks for the key and sends it with its polls
    let (status, page) = harness.get("/v1/stats/live?format=html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&page).contains("x-kompressor-key"));

    let (status, live, _) = harness
        .get_with("/v1/stats/live", &[("x-kompressor-key", "sk-alpha")])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(live["tenant"], "team-a");

    let (status, _, _) = harness
        .get_with(
            "/v1/stats/live?tenant=team-b",
            &[("x-kompressor-key", "sk-alpha")],
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a key reads only its own tenant"
    );
}

#[tokio::test]
async fn the_cache_data_needs_a_key_where_keys_are_required_but_the_page_does_not() {
    let harness = Harness::with_stats_and(keyed_config, kompressor_server::router);
    let (status, _) = harness.get("/v1/stats/cache?format=json").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, page) = harness.get("/v1/stats/cache?format=html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&page).contains("x-kompressor-key"));
    let (status, report, _) = harness
        .get_with("/v1/stats/cache", &[("x-kompressor-key", "sk-alpha")])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["tenant"], "team-a");
    let (status, _, _) = harness
        .get_with(
            "/v1/stats/cache?tenant=team-b",
            &[("x-kompressor-key", "sk-alpha")],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn analysis_diagnostics_require_keys_and_scope_every_new_report() {
    use kompressor_stats::context::{ProxyTiming, RunContext};
    let harness = Harness::with_stats_and(keyed_config, kompressor_server::stats_listener_router);
    let t = now_ms() - 120_000;
    for tenant in ["team-a", "team-b"] {
        let mut e = proxied_turn(t, tenant, 1000, 100, false);
        if let kompressor_stats::Event::ProxyRequest(p) = &mut e {
            p.context = Some(RunContext {
                build_version: "2.0.5".into(),
                config_fingerprint: "cfg-a".into(),
                experiment_id: Some("experiment-a".into()),
                run_id: "run-a".into(),
                settings: json!({"engine":{"mode":"recoverable"},"proxy":{"compress":true}}),
            });
            p.timing = Some(ProxyTiming::default());
        }
        harness.sink.send(e);
    }
    harness.sink.flush().unwrap();
    for suffix in ["retrievals", "latency", "compare"] {
        for version in ["v1", "v2"] {
            let path = format!(
                "/{version}/stats/analysis/{suffix}?from={t}&to={}&format=json",
                t + 1
            );
            assert_eq!(harness.get(&path).await.0, StatusCode::UNAUTHORIZED);
            let (status, data, _) = harness
                .get_with(&path, &[("x-kompressor-key", "sk-alpha")])
                .await;
            assert_eq!(status, StatusCode::OK, "{data}");
            assert_eq!(data["tenant"], "team-a");
            if suffix == "latency" {
                assert_eq!(data["requests"], 1);
            }
            if suffix == "compare" {
                assert_eq!(data["current"]["metrics"]["client_requests"], 1);
                assert_eq!(data["current"]["rows"][0]["dimension"]["run_id"], "run-a");
            }
            let (status, _, _) = harness
                .get_with(
                    &format!("{path}&tenant=team-b"),
                    &[("x-kompressor-key", "sk-alpha")],
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
    let (status, data, _) = harness
        .get_with(
            &format!(
                "/v1/stats/analysis/compare?from={t}&to={}&experiment_id=missing",
                t + 1
            ),
            &[("x-kompressor-key", "sk-alpha")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["current"]["metrics"]["client_requests"], 0);
    for path in [
        "/v1/stats/analysis/compare?compare_from=10",
        "/v1/stats/analysis/compare?compare_from=20&compare_to=10",
        "/v1/stats/analysis/compare?mode=invalid",
        "/v1/stats/analysis/latency?model=ignored",
        "/v1/stats/analysis/retrievals?conversation=0123456789abcdef",
        "/v1/stats/analysis?compare_from=1&compare_to=2",
    ] {
        assert_eq!(
            harness.get(path).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_json_lines_download_needs_the_same_key_as_the_json() {
    let harness = Harness::with_stats_and(keyed_config, kompressor_server::stats_listener_router);
    for path in [
        "/v1/stats/live?format=jsonl",
        "/v1/stats/cache?format=jsonl",
        "/v1/stats/analysis?format=jsonl",
    ] {
        let (status, _, _, _) = get_raw(&harness, path, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        let (status, content_type, _, body) =
            get_raw(&harness, path, &[("x-kompressor-key", "sk-alpha")]).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(content_type, "application/x-ndjson");
        assert!(body.contains("\"team-a\""), "{path}: the caller's tenant");
    }
    let (status, _, _, _) = get_raw(
        &harness,
        "/v1/stats/cache?format=jsonl&tenant=team-b",
        &[("x-kompressor-key", "sk-alpha")],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// The scorecards carry what every statistics route carries: a key where keys
/// are configured, and no way to name another tenant without being trusted.
#[tokio::test]
async fn the_scorecard_dashboards_need_a_key_and_keep_to_the_callers_tenant() {
    let harness = Harness::with_stats_and(keyed_config, kompressor_server::stats_listener_router);
    for name in ["models", "activity", "cohorts"] {
        let path = format!("/v1/stats/{name}");
        let (status, _, _, _) = get_raw(&harness, &path, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        let (status, _, _, body) =
            get_raw(&harness, &path, &[("x-kompressor-key", "sk-alpha")]).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let (status, _, _, _) = get_raw(
            &harness,
            &format!("{path}?tenant=team-b"),
            &[("x-kompressor-key", "sk-alpha")],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        // The page shell itself is served to anyone; the data is not.
        let (status, _, _, _) = get_raw(&harness, &format!("/{name}"), &[]).await;
        assert_eq!(status, StatusCode::OK, "/{name}");
    }
}

#[tokio::test]
async fn every_stats_route_applies_the_same_credentials() {
    let harness = Harness::with_stats_and(keyed_config, kompressor_server::router);
    let alpha = [("x-kompressor-key", "sk-alpha")];
    let (from, to) = seeded(&harness, "team-a", &alpha).await;
    // Something for team-b too, so a cross-tenant read has rows to leak.
    harness
        .sink
        .send(proxied_turn(from + 2, "team-b", 0, 9_000, false));
    harness.sink.flush().unwrap();

    for path in stats_routes("v1", from, to) {
        let sep = if path.contains('?') { '&' } else { '?' };
        let (status, body) = harness.get(&path).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: no key");
        assert_eq!(body["error"]["code"], "unauthorized", "{path}");

        let (status, _, _) = harness
            .get_with(&path, &[("x-kompressor-key", "sk-nobody")])
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: unknown key");

        let (status, _, _) = harness
            .get_with(&path, &[("x-kompressor-key", "sk-retired")])
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: disabled key");

        let (status, body, _) = harness.get_with(&path, &alpha).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");

        let (status, body, _) = harness
            .get_with(&format!("{path}{sep}tenant=team-a"), &alpha)
            .await;
        assert_eq!(status, StatusCode::OK, "{path}: naming its own tenant");
        if let Some(tenant) = body
            .get("tenant")
            .or_else(|| body.get("report").and_then(|r| r.get("tenant")))
        {
            assert_eq!(tenant, "team-a", "{path}");
        }

        let (status, body, _) = harness
            .get_with(&format!("{path}{sep}tenant=team-b"), &alpha)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: another tenant");
        assert_eq!(body["error"]["code"], "forbidden");

        let (status, _, _) = harness
            .get_with(
                &format!("{path}{sep}tenant=team-b"),
                &[("x-kompressor-secret", "wrong")],
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: wrong secret");
    }

    // The cluster secret may read any tenant: the trusted path automation
    // inside the deployment uses.
    let trusted = [("x-kompressor-secret", "cluster-secret")];
    for path in [
        "/v1/stats/live?tenant=team-b".to_string(),
        "/v1/stats/cache?window=2h&tenant=team-b".to_string(),
        format!("/v1/stats/analysis?from={from}&to={to}&tenant=team-b"),
        format!("/v1/stats/analysis/latency?from={from}&to={to}&tenant=team-b"),
    ] {
        let (status, body, _) = harness.get_with(&path, &trusted).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let tenant = body
            .get("tenant")
            .or_else(|| body["report"].get("tenant"))
            .unwrap();
        assert_eq!(tenant, "team-b", "{path}");
    }
    let (_, cache, _) = harness
        .get_with("/v1/stats/cache?window=2h&tenant=team-b", &trusted)
        .await;
    assert_eq!(cache["rows"], 1, "only team-b's row");
    let (_, cache, _) = harness.get_with("/v1/stats/cache?window=2h", &alpha).await;
    assert_eq!(cache["rows"], 2, "only team-a's rows");
}
