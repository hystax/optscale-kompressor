//! The dashboard pages, their data and their downloads.

use crate::support::{Harness, get_raw, keyed_config, log_payload, now_ms, proxied_turn, text};
use axum::http::StatusCode;
use serde_json::{Value, json};

#[tokio::test]
async fn a_browser_gets_the_dashboard_and_a_client_gets_json() {
    let harness = Harness::with_stats();
    let browser = [("accept", "text/html,application/xhtml+xml,*/*;q=0.8")];
    let (status, page, _) = harness.get_with("/v1/stats/live", &browser).await;
    assert_eq!(status, StatusCode::OK);
    let page = text(&page);
    assert!(page.starts_with("<!doctype html>"));
    assert!(
        page.contains("\"window\":\"1h\""),
        "the settings are filled in"
    );

    let (status, forced, _) = harness
        .get_with("/v1/stats/live?format=json", &browser)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        forced["totals"].is_object(),
        "an explicit format beats the Accept header"
    );

    let (_, page) = harness
        .get("/v1/stats/live?format=html&window=24h&refresh=5")
        .await;
    assert!(text(&page).contains("\"refresh\":5"));
}

#[tokio::test]
async fn the_statistics_listener_serves_the_dashboard_and_nothing_that_compresses() {
    let harness = Harness::with_stats_and(|_| {}, kompressor_server::stats_listener_router);
    let (status, page) = harness.get("/").await;
    assert_eq!(status, StatusCode::OK);
    let page = text(&page);
    assert!(page.contains("Kompressor live"));
    assert!(
        page.contains("\"endpoint\":\"/v1/stats/live\""),
        "the page at / must poll the JSON path, not itself"
    );

    let (status, live) = harness.get("/v1/stats/live").await;
    assert_eq!(status, StatusCode::OK);
    assert!(live["server"].is_object());

    let (status, health) = harness.get("/healthz").await;
    assert_eq!(
        (status, health["status"].as_str()),
        (StatusCode::OK, Some("ok"))
    );

    let (status, _) = harness
        .post("/v1/compress/raw", json!({"content": log_payload(10)}))
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a stats port is not a compression port"
    );
}

#[tokio::test]
async fn the_cache_view_classifies_each_turn_and_names_the_cause() {
    let harness = Harness::with_stats();
    let (status, empty) = harness.get("/v1/stats/cache").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["window"], "6h");
    assert_eq!(empty["rows"], 0);
    let tenant = text(&empty["tenant"]);

    const MIN: i64 = 60_000;
    let t0 = now_ms() - 60 * MIN;
    for event in [
        proxied_turn(t0, &tenant, 0, 40_000, false),
        // a ping holds the cache across a seven-minute pause
        proxied_turn(t0 + 4 * MIN, &tenant, 40_000, 0, true),
        proxied_turn(t0 + 7 * MIN, &tenant, 40_000, 2_000, false),
        // then a twenty-minute pause nobody bridged
        proxied_turn(t0 + 27 * MIN, &tenant, 0, 42_500, false),
    ] {
        harness.sink.send(event);
    }
    harness.sink.flush().expect("the batch commits");

    let (status, report) = harness
        .get("/v1/stats/cache?window=2h&conversation=0123456789abcdef")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["rows"], 4);
    assert_eq!(report["clients"]["requests"], 3);
    assert_eq!(report["keep_warm"]["pings"], 1);
    assert_eq!(report["keep_warm"]["warm"], 1);
    assert_eq!(report["keep_warm"]["bridged"], 1);
    assert_eq!(report["losses"]["ttl_expiry_events"], 1);
    assert_eq!(report["losses"]["ttl_expiry_tokens"], 42_000);
    assert_eq!(report["losses"]["prefix_change_events"], 0);
    assert_eq!(report["conversations_total"], 1);
    assert_eq!(
        report["conversations"][0]["conversation"],
        "0123456789abcdef"
    );
    let kinds: Vec<&str> = report["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["first", "hit", "hit", "miss"]);
    assert_eq!(report["turns"][3]["cause"], "ttl_expiry");
    assert!(report["totals"]["saved_share"].as_f64().unwrap() > 0.0);

    // without a conversation named, no turns are listed
    let (_, report) = harness.get("/v2/stats/cache?window=2h").await;
    assert!(report["turns"].is_null());
}

#[tokio::test]
async fn a_cache_query_it_cannot_honour_is_refused() {
    let harness = Harness::with_stats();
    for query in [
        "window=2w",
        "conversations=501",
        "conversation=XYZ",
        "format=xml",
        "refresh=0",
        "colour=red",
    ] {
        let (status, body) = harness.get(&format!("/v1/stats/cache?{query}")).await;
        assert!(status.is_client_error(), "{query} answered {status}");
        assert!(body["error"]["message"].is_string(), "{query} says why");
    }
    let harness = Harness::memory();
    let (status, body) = harness.get("/v1/stats/cache").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(text(&body["error"]["message"]).contains("disabled"));
}

#[tokio::test]
async fn the_statistics_listener_serves_the_cache_page_beside_the_dashboard() {
    let harness = Harness::with_stats_and(|_| {}, kompressor_server::stats_listener_router);
    let (status, page) = harness.get("/cache?window=24h").await;
    assert_eq!(status, StatusCode::OK);
    let page = text(&page);
    assert!(page.contains("Kompressor cache"));
    assert!(
        page.contains("\"endpoint\":\"/v1/stats/cache\""),
        "the page at /cache must poll the JSON path, not itself"
    );
    assert!(page.contains("\"window\":\"24h\""));
    assert!(
        page.contains("\"refs\":false"),
        "the ref browser is off here"
    );
    let (status, report) = harness.get("/v1/stats/cache").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["rows"], 0);
    let (_, dashboard) = harness.get("/").await;
    assert!(
        text(&dashboard).contains("cache-link"),
        "the dashboard links it"
    );
}

fn jsonl_lines(body: &str) -> Vec<Value> {
    assert!(body.ends_with('\n'), "every line is terminated");
    body.lines()
        .map(|line| serde_json::from_str(line).expect("every line is one JSON value"))
        .collect()
}

#[tokio::test]
async fn every_dashboard_downloads_its_report_as_json_lines() {
    let harness = Harness::with_stats();
    let (status, _) = harness
        .post(
            "/v1/compress/raw",
            json!({"content": log_payload(400), "request_id": "export-1"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let t = now_ms() - 60_000;
    harness
        .sink
        .send(proxied_turn(t, &tenant, 0, 40_000, false));
    harness
        .sink
        .send(proxied_turn(t + 1_000, &tenant, 40_000, 0, false));
    harness.sink.flush().expect("the batch commits");

    let from = t - 1;
    let to = now_ms() + 1;
    for (path, name, list) in [
        (
            "/v1/stats/live?format=jsonl&window=15m".to_string(),
            "live",
            "recent",
        ),
        (
            "/v1/stats/cache?format=jsonl&window=2h".to_string(),
            "cache",
            "conversations",
        ),
        (
            format!("/v1/stats/analysis?format=jsonl&from={from}&to={to}"),
            "analysis",
            "report.conversations",
        ),
        (
            format!("/v1/stats/analysis/latency?format=jsonl&from={from}&to={to}"),
            "analysis-latency",
            "",
        ),
        (
            format!("/v2/stats/analysis/retrievals?format=jsonl&from={from}&to={to}"),
            "analysis-retrievals",
            "",
        ),
    ] {
        let (status, content_type, disposition, body) = get_raw(&harness, &path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(content_type, "application/x-ndjson", "{path}");
        assert!(
            disposition.starts_with(&format!("attachment; filename=\"kompressor-{name}-"))
                && disposition.ends_with(".jsonl\""),
            "{path}: {disposition}"
        );
        let lines = jsonl_lines(&body);
        assert_eq!(lines[0]["record"], "summary", "{path}: the summary leads");
        assert!(
            lines
                .iter()
                .skip(1)
                .all(|line| line["record"].is_string() && line["record"] != "summary"),
            "{path}: every other line names its list"
        );
        if !list.is_empty() {
            assert!(
                lines.iter().any(|line| line["record"] == list),
                "{path}: has {list} rows"
            );
        }
    }

    // The rows match what the JSON form reports.
    let (_, live) = harness.get("/v1/stats/live?window=15m").await;
    let (_, _, _, body) = get_raw(&harness, "/v1/stats/live?format=jsonl&window=15m", &[]).await;
    let lines = jsonl_lines(&body);
    assert_eq!(lines[0]["totals"], live["totals"]);
    assert_eq!(lines[0]["server"]["version"], env!("CARGO_PKG_VERSION"));
    let recent: Vec<_> = lines.iter().filter(|l| l["record"] == "recent").collect();
    assert_eq!(recent.len(), live["recent"].as_array().unwrap().len());
    assert_eq!(recent[0]["request_id"], "export-1");

    let (_, cache) = harness.get("/v1/stats/cache?window=2h").await;
    let (_, _, _, body) = get_raw(&harness, "/v1/stats/cache?format=jsonl&window=2h", &[]).await;
    let lines = jsonl_lines(&body);
    assert_eq!(lines[0]["rows"], 2);
    assert_eq!(lines[0]["totals"], cache["totals"]);
    let timeline = lines.iter().filter(|l| l["record"] == "timeline").count();
    assert_eq!(timeline, cache["timeline"].as_array().unwrap().len());

    // An unknown format is still refused.
    let (status, _) = harness.get("/v1/stats/cache?format=csv").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// The prefix view over HTTP: a loss the proxy caused is reported as its own,
/// under both version prefixes, as JSON lines, and as a page.
#[tokio::test]
async fn the_prefix_dashboard_says_which_segment_moved_and_who_moved_it() {
    use kompressor_stats::context::{DRIFT_TOOL_SET, PrefixObservation};

    let harness = Harness::with_stats();
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let t = now_ms() - 60_000;
    let observed = |time_ms, read, write, seen: PrefixObservation| match proxied_turn(
        time_ms, &tenant, read, write, false,
    ) {
        kompressor_stats::Event::ProxyRequest(mut event) => {
            event.prefix = Some(seen);
            kompressor_stats::Event::ProxyRequest(event)
        }
        other => other,
    };
    let sized = PrefixObservation {
        body_bytes: 1_000,
        tools_bytes: 600,
        tools_count: 20,
        ..PrefixObservation::default()
    };
    let stable = PrefixObservation {
        compared: true,
        ..sized.clone()
    };
    let moved = PrefixObservation {
        drift_out: DRIFT_TOOL_SET,
        ..stable.clone()
    };
    // Written, read back, then not read back two seconds later.
    harness.sink.send(observed(t, 0, 40_000, sized));
    harness.sink.send(observed(t + 1_000, 40_000, 0, stable));
    harness.sink.send(observed(t + 2_000, 0, 40_000, moved));
    harness.sink.flush().expect("the batch commits");

    for version in ["v1", "v2"] {
        let (status, report) = harness
            .get(&format!("/{version}/stats/prefix?window=1h"))
            .await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["available"], true);
        assert_eq!(
            (&report["observed"], &report["compared"], &report["stable"]),
            (&json!(3), &json!(2), &json!(1))
        );
        assert_eq!(report["losses"]["total"]["events"], 1, "{report}");
        assert_eq!(report["losses"]["proxy"]["lost_tokens"], 40_000);
        assert_eq!(report["losses"]["client"]["events"], 0);
        let tool_set = report["drift"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["segment"] == "tool_set")
            .unwrap_or_else(|| panic!("no tool_set row in {report}"));
        assert_eq!(
            (&tool_set["proxy_turns"], &tool_set["proxy_losses"]),
            (&json!(1), &json!(1))
        );
        let model = &report["composition"][0];
        assert_eq!(model["tools_share"], 0.6);
        assert_eq!(model["undeferred_requests"], 3);
        // What the page's columns read: tool search beside deferral, and a
        // predicted lapse broken out by what became of the prefix.
        assert_eq!(model["tool_search_requests"], 0);
        for score in report["cold"].as_array().unwrap() {
            for outcome in [
                "confirmed",
                "wrong",
                "partial",
                "drift",
                "unknown",
                "missed",
            ] {
                assert!(score[outcome].is_u64(), "{outcome} in {score}");
            }
        }
    }

    let path = "/v1/stats/prefix?format=jsonl&window=1h";
    let (status, content_type, _, body) = get_raw(&harness, path, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(content_type, "application/x-ndjson");
    let lines = jsonl_lines(&body);
    assert_eq!(lines[0]["record"], "summary");
    assert!(lines.iter().any(|line| line["record"] == "drift"), "{body}");

    let (status, page) = harness.get("/v1/stats/prefix?format=html").await;
    assert_eq!(status, StatusCode::OK);
    let page = text(&page);
    assert!(page.contains("\"view\":\"prefix\""));
    assert!(page.contains("RENDER.prefix = ") && page.contains("api: \"stats/prefix\""));

    let (status, _) = harness.get("/v1/stats/prefix?nonsense=1").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// The advisor over HTTP: a row per opt-in setting, each marked with whether
/// this deployment has it on, under both version prefixes and as a page.
#[tokio::test]
async fn the_advisor_gives_a_verdict_per_setting_and_says_what_is_on() {
    use kompressor_stats::context::PrefixObservation;

    let harness = Harness::with_stats();
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let t = now_ms() - 3_000_000;
    // A hundred and twenty turns of one conversation, each read back in full,
    // carrying tool definitions a twentieth of which is schema bookkeeping.
    for turn in 0..120u32 {
        let seen = PrefixObservation {
            compared: turn > 0,
            body_bytes: 10_000,
            tools_bytes: 4_000,
            tools_count: 12,
            tools_compactable_bytes: 200,
            ..PrefixObservation::default()
        };
        let read = if turn == 0 {
            0
        } else {
            40_000 + 10 * (turn - 1)
        };
        let write = if turn == 0 { 40_000 } else { 10 };
        let event = match proxied_turn(t + i64::from(turn) * 1_000, &tenant, read, write, false) {
            kompressor_stats::Event::ProxyRequest(mut event) => {
                event.prefix = Some(seen);
                kompressor_stats::Event::ProxyRequest(event)
            }
            other => other,
        };
        harness.sink.send(event);
    }
    harness.sink.flush().expect("the batch commits");

    for version in ["v1", "v2"] {
        let (status, report) = harness
            .get(&format!("/{version}/stats/advisor?window=1h"))
            .await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["available"], true);
        assert_eq!(report["compared"], 119);
        let advice = report["advice"].as_array().unwrap();
        assert_eq!(advice.len(), 8);
        let of = |setting: &str| {
            advice
                .iter()
                .find(|row| row["setting"] == setting)
                .unwrap_or_else(|| panic!("no {setting} in {report}"))
        };
        assert_eq!(of("tools_compact")["verdict"], "turn_on");
        assert_eq!(of("tools_compact")["value"], "true");
        assert_eq!(of("tools_compact")["measure"], 0.05);
        assert_eq!(of("tools_order")["verdict"], "not_worth_it");
        assert_eq!(of("cold_recompact")["verdict"], "not_worth_it");
        assert_eq!(of("prompt_cache_key")["verdict"], "not_enough_data");
        // Nothing is on in the default deployment, and it says so rather
        // than leaving the column blank.
        for row in advice {
            assert_eq!(row["enabled"], false, "{}", row["setting"]);
        }
        assert_eq!(of("tool deferral")["built"], false);
        assert_eq!(report["effects"]["recompactions_observed"], 0);
    }

    let path = "/v1/stats/advisor?format=jsonl&window=1h";
    let (status, content_type, _, body) = get_raw(&harness, path, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(content_type, "application/x-ndjson");
    assert!(
        jsonl_lines(&body)
            .iter()
            .any(|line| line["record"] == "advice"),
        "{body}"
    );

    let (status, page) = harness.get("/v1/stats/advisor?format=html").await;
    assert_eq!(status, StatusCode::OK);
    let page = text(&page);
    assert!(page.contains("\"view\":\"advisor\""));
    assert!(page.contains("RENDER.advisor = ") && page.contains("api: \"stats/advisor\""));
}

/// The three scorecard views — models, activity, cohorts — over HTTP: the
/// JSON under both version prefixes, the JSON-lines download, the page shell,
/// and the pages on the statistics listener.
#[tokio::test]
async fn the_scorecard_dashboards_answer_with_what_was_recorded() {
    let harness = Harness::with_stats();
    let (status, _) = harness
        .post(
            "/v1/compress/raw",
            json!({"content": log_payload(400), "request_id": "score-1"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let t = now_ms() - 60_000;
    harness
        .sink
        .send(proxied_turn(t, &tenant, 0, 40_000, false));
    harness
        .sink
        .send(proxied_turn(t + 1_000, &tenant, 40_000, 0, false));
    harness
        .sink
        .send(proxied_turn(t + 2_000, &tenant, 40_000, 0, true));
    harness.sink.flush().expect("the batch commits");

    let (status, models) = harness.get("/v1/stats/models?window=1h").await;
    assert_eq!(status, StatusCode::OK, "{models}");
    assert_eq!(models["window"], "1h");
    let opus = models["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == "claude-opus-5-5")
        .unwrap_or_else(|| panic!("no opus card in {models}"));
    assert_eq!(
        (&opus["client_requests"], &opus["pings"]),
        (&json!(2), &json!(1))
    );
    assert_eq!(opus["billed"]["read"], 80_000);
    assert_eq!(opus["billed"]["write_5m"], 40_000);
    // The compression made through the API has no model: a card of its own.
    assert!(
        models["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["engine_runs"].as_u64() == Some(1) && m["saved_gross"].as_i64() > Some(0)),
        "{models}"
    );

    let (status, activity) = harness.get("/v2/stats/activity?window=1h").await;
    assert_eq!(status, StatusCode::OK, "{activity}");
    assert_eq!(activity["requests"], 2);
    let cells = activity["cells"].as_array().unwrap();
    assert!(!cells.is_empty() && cells.len() <= 2, "{activity}");
    assert_eq!(
        cells
            .iter()
            .map(|c| c["pings"].as_u64().unwrap())
            .sum::<u64>(),
        1
    );
    assert!(activity["busiest"]["weekday"].as_u64().unwrap() < 7);
    assert!(activity["peak_window_share"].as_f64().unwrap() > 0.99);

    let (status, cohorts) = harness.get("/v1/stats/cohorts?window=1h").await;
    assert_eq!(status, StatusCode::OK, "{cohorts}");
    assert_eq!(cohorts["conversations"], 1);
    let rows = cohorts["cohorts"].as_array().unwrap();
    assert_eq!(rows.len(), 6, "every cohort is listed, empty or not");
    let two_to_four = rows.iter().find(|r| r["turns"] == "2–4").unwrap();
    assert_eq!(
        (
            &two_to_four["conversations"],
            &two_to_four["client_turns"],
            &two_to_four["pings"]
        ),
        (&json!(1), &json!(2), &json!(1))
    );
    assert_eq!(two_to_four["cost_share"], 1.0);

    for name in ["models", "activity", "cohorts"] {
        let path = format!("/v1/stats/{name}?format=jsonl&window=1h");
        let (status, content_type, disposition, body) = get_raw(&harness, &path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(content_type, "application/x-ndjson", "{path}");
        assert!(
            disposition.starts_with(&format!("attachment; filename=\"kompressor-{name}-")),
            "{path}: {disposition}"
        );
        assert_eq!(jsonl_lines(&body)[0]["record"], "summary", "{path}");

        let (status, page) = harness.get(&format!("/v1/stats/{name}?format=html")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        let page = text(&page);
        assert!(
            page.contains(&format!("\"view\":\"{name}\"")),
            "{name}: the shell names its view"
        );
        assert!(
            page.contains(&format!("RENDER.{name} = ")),
            "{name}: the page can draw the view it was opened on"
        );
        assert!(
            page.contains(&format!("api: \"stats/{name}\"")),
            "{name}: and links to it"
        );

        // A parameter no view knows is refused, as on every other dashboard.
        let (status, _) = harness.get(&format!("/v1/stats/{name}?nonsense=1")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
    }

    let listener = Harness::with_stats_and(|_| {}, kompressor_server::stats_listener_router);
    for name in ["models", "activity", "cohorts"] {
        let (status, page) = listener.get(&format!("/{name}")).await;
        assert_eq!(status, StatusCode::OK, "/{name}");
        assert!(
            text(&page).contains(&format!("\"view\":\"{name}\"")),
            "/{name}"
        );
        let (status, body) = listener.get(&format!("/v1/stats/{name}")).await;
        assert_eq!(status, StatusCode::OK, "/v1/stats/{name}: {body}");
    }
}

/// Context growth, missed savings and tool overhead over HTTP: the figures of
/// what was recorded, the download, the page, and the listener's pages, under
/// the same key and tenant rules as every other dashboard.
#[tokio::test]
async fn the_footprint_dashboards_answer_with_what_was_recorded() {
    const VIEWS: [&str; 3] = ["context-growth", "missed-savings", "tool-overhead"];
    let harness = Harness::with_stats();
    let (status, _) = harness
        .post(
            "/v1/compress/raw",
            json!({"content": log_payload(400), "request_id": "footprint-1"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, empty) = harness.get("/v1/stats/cache").await;
    let tenant = text(&empty["tenant"]);
    let t = now_ms() - 60_000;
    harness
        .sink
        .send(proxied_turn(t, &tenant, 0, 40_000, false));
    harness
        .sink
        .send(proxied_turn(t + 1_000, &tenant, 240_000, 0, false));
    harness
        .sink
        .send(proxied_turn(t + 2_000, &tenant, 240_000, 0, true));
    harness.sink.flush().expect("the batch commits");

    let (status, context) = harness.get("/v1/stats/context-growth").await;
    assert_eq!(status, StatusCode::OK, "{context}");
    assert_eq!(context["window"], "7d", "these views default to a week");
    assert_eq!(context["turns"], 2, "the ping is not a turn");
    assert_eq!(context["large_conversations"], 1);
    let (status, missed) = harness.get("/v2/stats/missed-savings?window=1h").await;
    assert_eq!(status, StatusCode::OK, "{missed}");
    assert_eq!(missed["runs"], 1);
    let (status, tools) = harness.get("/v1/stats/tool-overhead?window=1h").await;
    assert_eq!(status, StatusCode::OK, "{tools}");
    assert_eq!(tools["available"], true);
    assert_eq!(tools["requests"], 2);

    for name in VIEWS {
        let path = format!("/v1/stats/{name}?format=jsonl&window=1h");
        let (status, content_type, _, body) = get_raw(&harness, &path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(content_type, "application/x-ndjson", "{path}");
        assert_eq!(jsonl_lines(&body)[0]["record"], "summary", "{path}");
        let (status, page) = harness.get(&format!("/v1/stats/{name}?format=html")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        let page = text(&page);
        assert!(page.contains(&format!("\"view\":\"{name}\"")), "{name}");
        assert!(page.contains(&format!("RENDER[\"{name}\"] = ")), "{name}");
        assert!(page.contains(&format!("api: \"stats/{name}\"")), "{name}");
        let (status, _) = harness.get(&format!("/v1/stats/{name}?nonsense=1")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
    }

    let keyed = Harness::with_stats_and(keyed_config, kompressor_server::stats_listener_router);
    let key = [("x-kompressor-key", "sk-alpha")];
    for name in VIEWS {
        let path = format!("/v1/stats/{name}");
        let (status, _, _, _) = get_raw(&keyed, &path, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        let (status, _, _, body) = get_raw(&keyed, &path, &key).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let other = format!("{path}?tenant=team-b");
        let (status, _, _, _) = get_raw(&keyed, &other, &key).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        let (status, _, _, _) = get_raw(&keyed, &format!("/{name}"), &[]).await;
        assert_eq!(status, StatusCode::OK, "/{name}: the shell holds no data");
    }
}

#[tokio::test]
async fn every_dashboard_page_offers_the_download() {
    let harness = Harness::with_stats();
    for path in [
        "/v1/stats/live?format=html",
        "/v1/stats/cache?format=html",
        "/v1/stats/analysis?format=html",
    ] {
        let (status, page) = harness.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let page = text(&page);
        assert!(page.contains("id=\"download\""), "{path}: has the button");
        assert!(page.contains("\"jsonl\""), "{path}: asks for jsonl");
    }
}
