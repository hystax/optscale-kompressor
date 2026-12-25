//! What the maintenance page says about a deployment.

use crate::support::deployment::{acting, backing_up, deployment, flushed, send, unpack};
use axum::http::StatusCode;
use kompressor_core::config::{ApiKey, AuthMode, Config};
use serde_json::{Value, json};

/// The page is at `/maintenance` on the statistics listener and at the data
/// route under a version prefix, and every other page links to it.
#[tokio::test]
async fn the_page_is_served_on_both_listeners_and_linked_from_the_others() {
    let html = [("accept", "text/html")];
    let listener = deployment(backing_up, kompressor_server::stats_listener_router);
    let page = send(&listener, "GET", "/maintenance", &[]).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.header("content-type").starts_with("text/html"));
    let text = String::from_utf8(page.body).unwrap();
    assert!(text.contains("Kompressor maintenance") && text.contains("Download backup"));
    assert!(
        text.contains("\"listener\":true"),
        "it knows where its data is"
    );
    for other in ["/", "/cache", "/analysis", "/refs", "/health"] {
        let page = send(&listener, "GET", other, &html).await;
        let text = String::from_utf8(page.body).unwrap();
        assert!(
            text.contains("id=\"maintenance-link\"") && text.contains("maintenance-link\").href"),
            "{other} links to Maintenance"
        );
    }
    // The data and the action are under /v1 and /v2 there too.
    for version in ["v1", "v2"] {
        let status = send(&listener, "GET", &format!("/{version}/maintenance"), &[]).await;
        assert_eq!(status.json()["backup"]["allowed"], true);
    }
    let answer = send(&listener, "POST", "/v1/maintenance/backup", &[]).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(unpack(&answer.body).len(), 3);

    let api = deployment(|_| {}, kompressor_server::router);
    let page = send(&api, "GET", "/v1/maintenance", &html).await;
    let text = String::from_utf8(page.body).unwrap();
    assert!(text.contains("\"listener\":false"));
    let bad = send(&api, "GET", "/v1/maintenance?format=xml", &[]).await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// The status describes each database as SQLite sees it, to anyone who can
/// read the dashboards, whether or not any action is turned on.
#[tokio::test]
async fn the_status_describes_each_database_with_nothing_turned_on() {
    let deployment = deployment(|_| {}, kompressor_server::router);
    send(&deployment, "POST", "/v1/compress", &[]).await;
    let _ = deployment.sink.flush();
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["actions"]["enabled"], false);
    assert_eq!(status["actions"]["allowed"], false);
    assert!(
        status["actions"]["reason"]
            .as_str()
            .unwrap()
            .contains("maintenance.actions = true")
    );
    assert_eq!(status["schedule"], Value::Null);
    assert!(status["now_ms"].as_i64().unwrap() > 0);

    let stats = &status["databases"][0];
    assert_eq!(stats["name"], "stats.db");
    assert_eq!(stats["schema_version"], stats["expected_schema_version"]);
    assert_eq!(
        stats["expected_schema_version"].as_u64(),
        Some(u64::from(kompressor_stats::schema::latest_version()))
    );
    assert!(stats["bytes"].as_u64().unwrap() >= stats["wal_bytes"].as_u64().unwrap());
    assert!(stats["reclaimable_bytes"].is_u64());
    assert_eq!(
        stats["checked"],
        Value::Null,
        "nothing has been checked yet"
    );
    assert_eq!(stats["error"], Value::Null);
    let refs = &status["databases"][1];
    assert_eq!(refs["schema_version"], 1);
    assert_eq!(
        refs["oldest_ms"],
        Value::Null,
        "a span is the statistics' to have"
    );

    // The actions themselves are refused, and say how to turn them on.
    for action in ["check", "checkpoint"] {
        let answer = send(
            &deployment,
            "POST",
            &format!("/v1/maintenance/databases/stats.db/{action}"),
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{action}");
        let message = answer.json()["error"]["message"].to_string();
        assert!(
            message.contains("kompressor db"),
            "the way that needs no setting: {message}"
        );
    }
}

/// Every backup is on record, with what asked for it, and the status says
/// when the last one was.
#[tokio::test]
async fn a_backup_is_recorded_and_the_status_says_when_the_last_one_was() {
    let deployment = deployment(backing_up, kompressor_server::router);
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    let last = &status["last_backup"];
    assert_eq!(last["ok_ms"], Value::Null);
    assert_eq!(last["history"], json!([]));
    assert_eq!(last["max_age_s"], Value::Null, "no backups asked for");
    assert_eq!(last["stale"], false, "and so none is missed");

    let answer = send(&deployment, "POST", "/v1/maintenance/backup", &[]).await;
    assert_eq!(answer.status, StatusCode::OK);
    let _ = deployment.sink.flush();
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    let last = &status["last_backup"];
    let taken = last["ok_ms"].as_i64().expect("on record");
    assert!((status["now_ms"].as_i64().unwrap() - taken).abs() < 60_000);
    assert_eq!(last["failed_ms"], Value::Null);
    let entry = &last["history"][0];
    assert_eq!(
        (
            &entry["origin"],
            &entry["destination"],
            &entry["ok"],
            &entry["databases"]
        ),
        (&json!("http"), &json!("download"), &json!(true), &json!(2))
    );
    assert_eq!(entry["bytes"].as_u64(), Some(answer.body.len() as u64));

    // The Health page has the same answer, not judged: nothing was asked for.
    let health = send(&deployment, "GET", "/v1/stats/health?format=json", &[])
        .await
        .json();
    let check = health["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "last_backup")
        .unwrap_or_else(|| panic!("no last_backup check in {health}"));
    assert_eq!(check["level"], "info");
    assert_eq!(check["unit"], "age");
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .starts_with("taken 0 min ago"),
        "{check}"
    );
}

#[tokio::test]
async fn backup_status_keeps_the_last_success_beyond_the_history_page() {
    let deployment = deployment(backing_up, kompressor_server::router);
    for time_ms in (1..=12).chain([i64::MAX]) {
        deployment.sink.send(kompressor_stats::Event::Backup(
            kompressor_stats::BackupEvent {
                time_ms,
                origin: "schedule".into(),
                destination: "bucket".into(),
                bytes: 0,
                databases: 0,
                ok: time_ms == 1 || time_ms == i64::MAX,
                error: None,
            },
        ));
    }
    deployment.sink.flush().unwrap();
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    let last = &status["last_backup"];
    assert_eq!(last["history"].as_array().unwrap().len(), 10);
    assert_eq!(last["ok_ms"], 1);
    assert_eq!(last["failed_ms"], 12);
}

/// With backups expected, an old one — or none — is stale on the page and a
/// warning on Health; a fresh archive in the directory clears it.
#[tokio::test]
async fn a_backup_older_than_expected_is_stale_and_a_health_warning() {
    use kompressor_core::backup::archive_name;
    let backups = tempfile::tempdir().unwrap();
    let dir = backups.path().to_path_buf();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let hour = 3_600_000;
    let scheduled = {
        let dir = dir.clone();
        move |config: &mut Config| {
            config.maintenance.backup_dir = dir;
            config.maintenance.backup_every = std::time::Duration::from_secs(24 * 3_600);
        }
    };
    let deployment = deployment(scheduled, kompressor_server::router);
    let health_level = |health: Value| {
        health["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "last_backup")
            .map(|check| (check["level"].clone(), check["detail"].clone()))
            .unwrap()
    };

    // None yet, and a daily one is expected.
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(
        status["last_backup"]["max_age_s"],
        2 * 86_400,
        "one missed is a warning"
    );
    assert_eq!(status["last_backup"]["stale"], true);
    let (level, detail) = health_level(
        send(&deployment, "GET", "/v1/stats/health?format=json", &[])
            .await
            .json(),
    );
    assert_eq!(level, "warn");
    assert_eq!(detail, "none on record; one is expected");

    // Three days old.
    std::fs::write(dir.join(archive_name(now - 72 * hour)), b"archive").unwrap();
    // One a wrong clock dated far ahead does not hide that.
    std::fs::write(dir.join(archive_name(now + 9_000 * hour)), b"archive").unwrap();
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["last_backup"]["stale"], true);
    assert_eq!(
        status["last_backup"]["ok_ms"].as_i64(),
        Some((now - 72 * hour) / 1_000 * 1_000)
    );
    let (level, detail) = health_level(
        send(&deployment, "GET", "/v1/stats/health?format=json", &[])
            .await
            .json(),
    );
    assert_eq!(level, "warn");
    assert_eq!(detail, "taken 3 d ago");

    // An hour old.
    std::fs::write(dir.join(archive_name(now - hour)), b"archive").unwrap();
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["last_backup"]["stale"], false);
    let (level, _) = health_level(
        send(&deployment, "GET", "/v1/stats/health?format=json", &[])
            .await
            .json(),
    );
    assert_eq!(level, "ok");
}

/// The breakdown accounts for the file table by table, and the status says
/// what keeps it bounded and how much room there is.
#[tokio::test]
async fn the_status_says_where_the_space_is_and_what_keeps_it_bounded() {
    let deployment = deployment(
        |config| config.maintenance.backup_dir = config.stats.path.with_file_name("backups"),
        kompressor_server::router,
    );
    std::fs::create_dir_all(deployment.dir.path().join("backups")).unwrap();
    send(&deployment, "POST", "/v1/compress", &[]).await;
    let _ = deployment.sink.flush();

    // With nothing turned on, as the rest of the description is.
    let answer = send(
        &deployment,
        "GET",
        "/v1/maintenance/databases/stats.db/space",
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let space = answer.json();
    let objects = space["objects"].as_array().unwrap();
    let table = objects
        .iter()
        .find(|object| object["name"] == "optimization_events")
        .expect("the table is listed");
    assert_eq!(table["kind"], "table");
    assert!(table["rows"].as_u64().unwrap() >= 1);
    assert!(
        objects
            .iter()
            .any(|object| object["kind"] == "index" && object["table"] == "optimization_events")
    );
    assert_eq!(
        space["bytes"].as_u64().unwrap(),
        objects
            .iter()
            .map(|object| object["bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    let sizes: Vec<u64> = objects
        .iter()
        .map(|object| object["bytes"].as_u64().unwrap())
        .collect();
    assert!(
        sizes.windows(2).all(|pair| pair[0] >= pair[1]),
        "largest first"
    );

    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["space"]["allowed"], true);
    let retention = &status["retention"];
    assert_eq!(retention["stats"]["retention_days"], 90);
    assert!(retention["stats"]["cutoff_ms"].as_i64().unwrap() < status["now_ms"].as_i64().unwrap());
    assert_eq!(retention["stats"]["every_s"], 3_600);
    assert_eq!(retention["stats"]["backlog_days"], 0, "nothing is old yet");
    // The writer's first pass runs as it starts.
    assert_eq!(retention["stats"]["last"]["error"], Value::Null);
    assert_eq!(retention["stats"]["last"]["removed"]["proxy_requests"], 0);
    assert!(retention["refs"]["every_s"].as_u64().unwrap() > 0);
    assert_eq!(retention["refs"]["live_refs"], 1);
    assert_eq!(
        retention["refs"]["last"],
        Value::Null,
        "the sweep is `serve`'s to run, and this is not `serve`"
    );

    let storage = &status["storage"];
    assert_eq!(storage["volumes"][0]["role"], "data");
    assert!(storage["volumes"][0]["free_bytes"].as_u64().unwrap() > 0);
    #[cfg(unix)]
    {
        assert_eq!(storage["backups_share_disk"], true);
        assert_eq!(storage["volumes"].as_array().unwrap().len(), 1);
    }
    assert_eq!(
        storage["growth_bytes_per_day"],
        Value::Null,
        "not from a minute of requests"
    );
}

/// The page says what is running — version, since when, from which binary
/// and configuration — and, to a caller who may act for every tenant, the
/// effective configuration with its secrets taken out.
#[tokio::test]
async fn the_status_says_what_is_running_and_shows_the_configuration() {
    let deployment = deployment(
        |config| {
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
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &key)
        .await
        .json();
    let build = &status["build"];
    assert_eq!(build["version"], env!("CARGO_PKG_VERSION"));
    assert!(build["started_at_ms"].as_i64().unwrap() > 0);
    assert!(build["uptime_s"].is_u64());
    assert_eq!(
        build["restart_pending"], false,
        "the test binary is what runs"
    );
    assert!(
        build["binary"]
            .as_str()
            .is_some_and(|path| !path.is_empty())
    );
    assert!(build["commit"].is_null() || build["commit"].as_str().is_some_and(|c| !c.is_empty()));

    assert_eq!(
        build["profile"],
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    assert!(build["built_at_ms"].as_i64().unwrap() > 1_700_000_000_000);
    assert!(build["target"].as_str().unwrap().contains('/'));
    assert_eq!(build["code_aware"], kompressor_engine::CODE_AWARE);

    // How it is set and what it is doing, with no key or secret in it.
    let running = &status["running"];
    assert_eq!(running["mode"], "recoverable");
    assert_eq!(running["auth"]["mode"], "api_keys");
    assert_eq!(running["auth"]["keys"], 1);
    assert_eq!(running["auth"]["secret"], true);
    assert_eq!(running["process"]["pid"], std::process::id());
    assert_eq!(running["load"]["requests"], 0);
    assert_eq!(running["load"]["backup_running"], false);
    assert!(running["load"]["engine_limit"].as_u64().unwrap() > 0);
    assert!(running["listeners"].is_array() && running["features"].is_array());
    assert!(running["env"].is_array() && running["opened"].is_array());
    assert!(running["memory"].is_null(), "no proxy in this deployment");
    let text = running.to_string();
    assert!(!text.contains("sk-alpha") && !text.contains("the-shared-secret"));

    let path = "/v1/maintenance/config";
    assert_eq!(
        send(&deployment, "GET", path, &key).await.status,
        StatusCode::FORBIDDEN
    );
    let shown = send(&deployment, "GET", path, &secret).await;
    assert_eq!(shown.status, StatusCode::OK);
    let text = String::from_utf8(shown.body).unwrap();
    assert!(text.contains("[maintenance]"), "{text}");
    assert!(!text.contains("the-shared-secret"), "secrets are taken out");
    assert!(!text.contains("sk-alpha"), "and so are keys");
}

/// Each action is put on record — what, on what, by whom, what came of it —
/// and the status shows the newest of each per database and the history.
#[tokio::test]
async fn maintenance_work_is_on_record_and_shown_per_database() {
    let deployment = deployment(acting, kompressor_server::router);
    for (database, action) in [
        ("stats.db", "check"),
        ("refs.db", "checkpoint"),
        ("refs.db", "vacuum"),
        ("stats.db", "optimize"),
    ] {
        let answer = send(
            &deployment,
            "POST",
            &format!("/v1/maintenance/databases/{database}/{action}"),
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{database} {action}");
    }
    flushed(&deployment);
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    let history = status["history"].as_array().unwrap();
    let actions: Vec<&str> = history
        .iter()
        .map(|w| w["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        ["optimize", "vacuum", "checkpoint", "check"],
        "newest first"
    );
    assert!(
        history
            .iter()
            .all(|w| w["origin"] == "http" && w["ok"] == true)
    );
    assert!(
        history[0]["actor"].is_null(),
        "no one in particular without auth"
    );
    assert!(history[1]["bytes_before"].is_i64() && history[1]["bytes_after"].is_i64());

    let database = |name: &str| {
        status["databases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == name)
            .unwrap()
            .clone()
    };
    let (stats, refs) = (database("stats.db"), database("refs.db"));
    assert_eq!(stats["last"]["check"]["ok"], true);
    assert_eq!(stats["last"]["optimize"]["target"], "stats.db");
    assert!(stats["last"]["vacuum"].is_null());
    assert!(refs["last"]["vacuum"]["time_ms"].is_i64());
    assert_eq!(stats["checked"]["ok"], true);
    assert_eq!(
        refs["auto_vacuum"], 2,
        "a new ref store is incremental, and a vacuum keeps it so"
    );
}

/// A vacuum holds the writer for as long as it takes; the service is as ready
/// as it was.
#[tokio::test]
async fn the_service_stays_ready_while_a_job_holds_the_statistics_writer() {
    let deployment = deployment(|_| {}, kompressor_server::router);
    let (started_tx, started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let sink = deployment.sink.clone();
    let job = std::thread::spawn(move || {
        sink.exclusive(move || {
            started_tx.send(()).unwrap();
            let _ = released.recv();
        })
    });
    started.recv().unwrap();
    let during = send(&deployment, "GET", "/readyz", &[]).await;
    release.send(()).unwrap();
    job.join().unwrap().unwrap();
    assert_eq!(during.status, StatusCode::OK, "{}", during.json());
    assert!(!deployment.sink.is_held());
    let after = send(&deployment, "GET", "/readyz", &[]).await;
    assert_eq!(after.status, StatusCode::OK);
}
