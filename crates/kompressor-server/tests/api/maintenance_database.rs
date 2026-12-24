//! What the maintenance page does to a database: check, vacuum, trim, erase.

use crate::support::deployment::{
    Deployment, acting, deployment, dispatch, flushed, post_json, send,
};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use kompressor_core::config::{ApiKey, AuthMode, Config};
use serde_json::{Value, json};

#[tokio::test]
async fn a_database_is_checked_and_checkpointed_while_the_service_runs() {
    let deployment = deployment(acting, kompressor_server::router);
    send(&deployment, "POST", "/v1/compress", &[]).await;
    let _ = deployment.sink.flush();

    let wal = deployment.dir.path().join("refs.db-wal");
    assert!(
        std::fs::metadata(&wal).unwrap().len() > 0,
        "the fragment is in the log"
    );
    let answer = send(
        &deployment,
        "POST",
        "/v1/maintenance/databases/refs.db/checkpoint",
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let done = answer.json();
    assert_eq!(done["database"], "refs.db");
    assert_eq!(done["complete"], true, "{done}");
    assert!(done["wal_bytes_before"].as_u64().unwrap() > 0);
    assert_eq!(done["wal_bytes_after"], 0);
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);

    for name in ["stats.db", "refs.db"] {
        let answer = send(
            &deployment,
            "POST",
            &format!("/v1/maintenance/databases/{name}/check"),
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let checked = &answer.json()["checked"];
        assert_eq!(checked["ok"], true, "{checked}");
        assert_eq!(checked["problems"], json!([]));
    }
    // The result is on the status until the service restarts.
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["actions"]["allowed"], true);
    for database in status["databases"].as_array().unwrap() {
        assert_eq!(database["checked"]["ok"], true, "{database}");
        assert!(database["checked"]["at_ms"].as_i64().unwrap() > 0);
    }
    // And the service carries on writing.
    assert_eq!(
        send(&deployment, "POST", "/v1/compress", &[]).await.status,
        StatusCode::OK
    );

    let unknown = send(
        &deployment,
        "POST",
        "/v1/maintenance/databases/config.toml/check",
        &[],
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert!(
        unknown.json()["error"]["message"]
            .to_string()
            .contains("stats.db and refs.db")
    );
    // Turning actions on does not turn backup on.
    assert_eq!(
        send(&deployment, "POST", "/v1/maintenance/backup", &[])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

/// A damaged file is a failed check with SQLite's account of it, reported
/// as an answer rather than as a server error, and kept on the status.
#[tokio::test]
async fn a_damaged_database_is_reported_as_a_failed_check() {
    let deployment = deployment(acting, kompressor_server::router);
    for _ in 0..3 {
        send(&deployment, "POST", "/v1/compress", &[]).await;
    }
    send(
        &deployment,
        "POST",
        "/v1/maintenance/databases/refs.db/checkpoint",
        &[],
    )
    .await;
    let path = deployment.dir.path().join("refs.db");
    let mut bytes = std::fs::read(&path).unwrap();
    assert!(bytes.len() > 4_096 * 3, "{} bytes", bytes.len());
    for byte in &mut bytes[4_096..4_096 * 2] {
        *byte = 0xAB;
    }
    std::fs::write(&path, bytes).unwrap();

    let answer = send(
        &deployment,
        "POST",
        "/v1/maintenance/databases/refs.db/check",
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    let checked = &answer.json()["checked"];
    assert_eq!(checked["ok"], false, "{checked}");
    assert!(!checked["problems"].as_array().unwrap().is_empty());
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["databases"][1]["checked"]["ok"], false);
    assert_eq!(
        status["databases"][0]["checked"],
        Value::Null,
        "the other was not checked"
    );
}

#[tokio::test]
async fn with_tenants_only_the_shared_secret_runs_an_action() {
    let deployment = deployment(
        |config| {
            acting(config);
            config.auth.mode = AuthMode::ApiKeys;
            config.auth.secret = "the-shared-secret".to_string();
            config.auth.keys = vec![ApiKey {
                key: "sk-alpha".to_string(),
                tenant: "alpha".to_string(),
                ..Default::default()
            }];
        },
        kompressor_server::router,
    );
    let path = "/v1/maintenance/databases/refs.db/checkpoint";
    let key = [("x-kompressor-key", "sk-alpha")];
    assert_eq!(
        send(&deployment, "POST", path, &[]).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&deployment, "POST", path, &key).await.status,
        StatusCode::FORBIDDEN
    );
    // A tenant still sees what the databases are.
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &key)
        .await
        .json();
    assert_eq!(status["actions"]["enabled"], true);
    assert_eq!(status["actions"]["allowed"], false);
    assert!(status["databases"][1]["schema_version"].is_u64());
    let secret = [("x-kompressor-secret", "the-shared-secret")];
    assert_eq!(
        send(&deployment, "POST", path, &secret).await.status,
        StatusCode::OK
    );
}

fn rows(deployment: &Deployment, table: &str) -> i64 {
    rusqlite::Connection::open(deployment.dir.path().join("stats.db"))
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// A vacuum hands free pages back and an optimize gives the planner its
/// figures, on both databases, with the service writing before and after.
#[tokio::test]
async fn a_database_is_vacuumed_and_optimized_while_the_service_runs() {
    let deployment = deployment(acting, kompressor_server::router);
    for _ in 0..3 {
        send(&deployment, "POST", "/v1/compress", &[]).await;
    }
    let _ = deployment.sink.flush();
    // Free pages to reclaim: rows deleted behind the service's back.
    {
        let conn = rusqlite::Connection::open(deployment.dir.path().join("refs.db")).unwrap();
        conn.execute("DELETE FROM refs", []).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    let before = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert!(
        before["databases"][1]["reclaimable_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(before["databases"][0]["analyzed"], false);

    for name in ["stats.db", "refs.db"] {
        let answer = send(
            &deployment,
            "POST",
            &format!("/v1/maintenance/databases/{name}/vacuum"),
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let done = answer.json();
        assert_eq!(done["database"], name);
        assert_eq!(done["folded"], true, "{done}");
        assert!(done["bytes_after"].as_u64().unwrap() <= done["bytes_before"].as_u64().unwrap());

        let answer = send(
            &deployment,
            "POST",
            &format!("/v1/maintenance/databases/{name}/optimize"),
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        // An emptied table has nothing to describe; the statistics do.
        let described = answer.json()["described"].as_u64().unwrap();
        assert!(described > 0 || name == "refs.db", "{name}: {described}");
    }
    let after = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    for database in after["databases"].as_array().unwrap() {
        assert_eq!(database["reclaimable_bytes"], 0, "{database}");
        assert_eq!(database["analyzed"], true, "{database}");
    }
    assert!(
        after["databases"][1]["bytes"].as_u64().unwrap()
            < before["databases"][1]["bytes"].as_u64().unwrap()
    );
    // The slot a vacuum held is free again, and the service carries on.
    let recorded = rows(&deployment, "optimization_events");
    assert_eq!(
        send(&deployment, "POST", "/v1/compress", &[]).await.status,
        StatusCode::OK
    );
    let _ = deployment.sink.flush();
    assert!(rows(&deployment, "optimization_events") > recorded);
    assert_eq!(
        send(
            &deployment,
            "POST",
            "/v1/maintenance/databases/stats.db/vacuum",
            &[]
        )
        .await
        .status,
        StatusCode::OK
    );
}

fn erasing(config: &mut Config) {
    config.maintenance.erase = true;
}

/// Erasing is its own setting, has to be asked for word for word, and
/// leaves an empty database the service goes on writing to.
#[tokio::test]
async fn the_statistics_are_erased_only_when_asked_for_in_so_many_words() {
    let path = "/v1/maintenance/statistics/erase";
    let asked = json!({"confirm": "nuke all stats"});

    // Off by default, and the housekeeping setting does not turn it on.
    let guarded = deployment(acting, kompressor_server::router);
    let refused = post_json(&guarded, path, asked.clone()).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert!(
        refused.json()["error"]["message"]
            .to_string()
            .contains("maintenance.erase = true")
    );
    let status = send(&guarded, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["erase"]["enabled"], false);
    assert_eq!(status["erase"]["allowed"], false);

    let deployment = deployment(erasing, kompressor_server::router);
    for _ in 0..3 {
        send(&deployment, "POST", "/v1/compress", &[]).await;
    }
    let _ = deployment.sink.flush();
    let recorded = rows(&deployment, "optimization_events");
    assert!(recorded >= 3);

    // Not without the words: no body, another phrase, a near miss.
    for body in [
        Value::Null,
        json!({}),
        json!({"confirm": true}),
        json!({"confirm": "yes"}),
        json!({"confirm": "Nuke all stats"}),
    ] {
        let answer = post_json(&deployment, path, body.clone()).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            answer.json()["error"]["message"]
                .to_string()
                .contains("nuke all stats"),
            "the refusal says what to send"
        );
    }
    assert_eq!(
        send(&deployment, "POST", path, &[]).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(rows(&deployment, "optimization_events"), recorded);

    let answer = post_json(&deployment, path, asked.clone()).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let erased = &answer.json()["erased"];
    assert!(erased["rows"].as_i64().unwrap() >= recorded, "{erased}");
    assert!(erased["bytes_after"].as_u64().unwrap() <= erased["bytes_before"].as_u64().unwrap());
    assert_eq!(rows(&deployment, "optimization_events"), 0);

    // The fragments are not statistics, and the schema is where it was.
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["erase"]["allowed"], true);
    assert_eq!(status["retention"]["refs"]["live_refs"], 1);
    let stats = &status["databases"][0];
    assert_eq!(stats["schema_version"], stats["expected_schema_version"]);
    assert_eq!(stats["oldest_ms"], Value::Null);
    // The same writer carries on into the same file.
    send(&deployment, "POST", "/v1/compress", &[]).await;
    let _ = deployment.sink.flush();
    assert!(rows(&deployment, "optimization_events") >= 1);
    // Erasing does not turn the housekeeping on.
    assert_eq!(
        send(
            &deployment,
            "POST",
            "/v1/maintenance/databases/stats.db/vacuum",
            &[]
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
}

/// What works on every tenant's data is not a tenant's to ask for.
#[tokio::test]
async fn with_tenants_only_the_shared_secret_erases_or_reads_the_breakdown() {
    let deployment = deployment(
        |config| {
            erasing(config);
            config.auth.mode = AuthMode::ApiKeys;
            config.auth.secret = "the-shared-secret".to_string();
            config.auth.keys = vec![ApiKey {
                key: "sk-alpha".to_string(),
                tenant: "alpha".to_string(),
                ..Default::default()
            }];
        },
        kompressor_server::router,
    );
    let key = [("x-kompressor-key", "sk-alpha")];
    let secret = [("x-kompressor-secret", "the-shared-secret")];
    let space = "/v1/maintenance/databases/stats.db/space";
    assert_eq!(
        send(&deployment, "GET", space, &[]).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&deployment, "GET", space, &key).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&deployment, "GET", space, &secret).await.status,
        StatusCode::OK
    );
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &key)
        .await
        .json();
    assert_eq!(status["space"]["allowed"], false);
    assert_eq!(status["erase"]["enabled"], true);
    assert_eq!(status["erase"]["allowed"], false);

    let erase = |headers: [(&'static str, &'static str); 1]| {
        Request::builder()
            .method("POST")
            .uri("/v1/maintenance/statistics/erase")
            .header("content-type", "application/json")
            .header(headers[0].0, headers[0].1)
            .body(Body::from(json!({"confirm": "nuke all stats"}).to_string()))
            .unwrap()
    };
    assert_eq!(
        dispatch(&deployment, erase(key)).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        dispatch(&deployment, erase(secret)).await.status,
        StatusCode::OK
    );
}

/// Midnight UTC ten days ago: recent enough that retention leaves it alone.
fn base_day_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    now.div_euclid(86_400_000) * 86_400_000 - 10 * 86_400_000
}

/// Seed `n` requests of `tenant`, each with its copy of the settings, on the
/// UTC day `day` days after [`base_day_ms`].
fn requests(deployment: &Deployment, tenant: &str, run: &str, day: i64, n: usize) {
    let conn = rusqlite::Connection::open(deployment.dir.path().join("stats.db")).unwrap();
    let time = base_day_ms() + day * 86_400_000;
    for i in 0..n {
        let id = format!("{tenant}-{run}-{day}-{i}");
        conn.execute(
            "INSERT INTO proxy_requests (time_ms, tenant, request_id, api_family, upstream,
                status, stream, prompt_tokens)
             VALUES (?1, ?2, ?3, 'anthropic', 'u', 200, 0, 1200)",
            rusqlite::params![time + i as i64, tenant, id],
        )
        .unwrap();
        let context = json!({
            "build_version": "t", "config_fingerprint": "f", "experiment_id": null,
            "run_id": run, "settings": {"padding": "x".repeat(2_000)},
        });
        conn.execute(
            "INSERT INTO request_context (tenant, request_id, time_ms, model, mode, context)
             VALUES (?1, ?2, ?3, 'm', 'recoverable', ?4)",
            rusqlite::params![tenant, id, time + i as i64, context.to_string()],
        )
        .unwrap();
    }
}

/// Trimming is an action; deleting rows is the danger zone's and must be
/// spelled out. Both rehearse exactly, and both go on record.
#[tokio::test]
async fn statistics_are_trimmed_and_deleted_by_scope() {
    let path = "/v1/maintenance/statistics/delete";
    let off = deployment(|_| {}, kompressor_server::router);
    let trim = json!({"kind": "context", "scope": {"run_id": "bench"}, "dry_run": true});
    assert_eq!(
        post_json(&off, path, trim.clone()).await.status,
        StatusCode::NOT_FOUND
    );

    let deployment = deployment(acting, kompressor_server::router);
    requests(&deployment, "default", "bench", 0, 6);
    requests(&deployment, "default", "prod", 0, 4);
    requests(&deployment, "default", "prod", 3, 5);

    let preview = post_json(&deployment, path, trim).await;
    assert_eq!(preview.status, StatusCode::OK, "{:?}", preview.json());
    let purged = &preview.json()["purged"];
    assert_eq!(purged["dry_run"], true);
    assert_eq!(purged["tables"]["request_context"], 6);
    assert!(purged["content_bytes"].as_u64().unwrap() > 6 * 2_000);
    assert_eq!(
        rows(&deployment, "request_context WHERE context IS NULL"),
        0,
        "a rehearsal"
    );

    let done = post_json(
        &deployment,
        path,
        json!({"kind": "context", "scope": {"run_id": "bench"}}),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK);
    assert_eq!(
        rows(&deployment, "request_context WHERE context IS NULL"),
        6
    );
    assert_eq!(
        rows(&deployment, "proxy_requests"),
        15,
        "every request stays"
    );

    let rows_by_day = json!({"kind": "rows", "scope": {"before_ms": base_day_ms() + 86_400_000}});
    assert_eq!(
        post_json(&deployment, path, rows_by_day.clone())
            .await
            .status,
        StatusCode::NOT_FOUND,
        "deleting rows needs maintenance.erase"
    );

    let dangerous = deployment_with_erase();
    requests(&dangerous, "default", "prod", 0, 4);
    requests(&dangerous, "default", "prod", 3, 5);
    let unconfirmed = post_json(&dangerous, path, rows_by_day.clone()).await;
    assert_eq!(unconfirmed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(String::from_utf8_lossy(&unconfirmed.body).contains("delete statistics"));
    let mut rehearsal = rows_by_day.clone();
    rehearsal["dry_run"] = json!(true);
    let rehearsed = post_json(&dangerous, path, rehearsal).await.json();
    assert_eq!(rehearsed["purged"]["tables"]["proxy_requests"], 4);
    assert_eq!(rows(&dangerous, "proxy_requests"), 9);
    let mut confirmed = rows_by_day;
    confirmed["confirm"] = json!("delete statistics");
    let deleted = post_json(&dangerous, path, confirmed).await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert_eq!(deleted.json()["purged"]["rolled_up"], true);
    assert_eq!(rows(&dangerous, "proxy_requests"), 5);
    assert_eq!(
        rows(&dangerous, "daily_requests"),
        1,
        "the day was rolled up first"
    );

    let empty = post_json(
        &dangerous,
        path,
        json!({"kind": "rows", "scope": {}, "dry_run": true}),
    )
    .await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    let unknown = post_json(
        &dangerous,
        path,
        json!({"kind": "rows", "scope": {"day": 1}}),
    )
    .await;
    assert_eq!(
        unknown.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an unknown filter is no filter"
    );

    flushed(&deployment);
    flushed(&dangerous);
    let recorded = |d: &Deployment| -> Vec<String> {
        rusqlite::Connection::open(d.dir.path().join("stats.db"))
            .unwrap()
            .prepare("SELECT action FROM maintenance_events ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        recorded(&deployment),
        ["trim"],
        "a rehearsal is not on record"
    );
    assert_eq!(recorded(&dangerous), ["delete"]);
}

fn deployment_with_erase() -> Deployment {
    deployment(
        |config| {
            acting(config);
            erasing(config);
        },
        kompressor_server::router,
    )
}

/// With no authentication, the only thing between a page of another site and
/// an erase is who the browser says sent it.
#[tokio::test]
async fn a_page_of_another_site_cannot_erase_or_vacuum() {
    let deployment = deployment(
        |config| {
            acting(config);
            erasing(config);
        },
        kompressor_server::router,
    );
    for _ in 0..3 {
        send(&deployment, "POST", "/v1/compress", &[]).await;
    }
    flushed(&deployment);
    let recorded = rows(&deployment, "optimization_events");
    assert!(recorded >= 3);

    let erase = "/v1/maintenance/statistics/erase";
    let vacuum = "/v1/maintenance/databases/stats.db/vacuum";
    let post = async |path: &str, headers: &[(&str, &str)]| {
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", "127.0.0.1:8817");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = Body::from(json!({"confirm": "nuke all stats"}).to_string());
        dispatch(&deployment, request.body(body).expect("a request")).await
    };
    for headers in [
        &[
            ("sec-fetch-site", "cross-site"),
            ("content-type", "text/plain"),
        ][..],
        // Another port of this machine is another origin.
        &[("sec-fetch-site", "same-site")],
        &[("origin", "https://evil.example")],
        &[("origin", "http://127.0.0.1:9999")],
        &[("origin", "null")],
    ] {
        for path in [erase, vacuum] {
            let answer = post(path, headers).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path} {headers:?}");
            assert_eq!(answer.json()["error"]["code"], "cross_site");
        }
    }
    assert_eq!(rows(&deployment, "optimization_events"), recorded);

    // The page itself, over HTTPS or plain HTTP, and a client that is no browser.
    for headers in [
        &[("sec-fetch-site", "same-origin")][..],
        &[("origin", "http://127.0.0.1:8817")],
        &[],
    ] {
        let answer = post(vacuum, headers).await;
        assert_eq!(answer.status, StatusCode::OK, "{headers:?}");
    }
    let answer = post(erase, &[("sec-fetch-site", "same-origin")]).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(rows(&deployment, "optimization_events"), 0);
}
