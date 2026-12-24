//! Backups taken over HTTP and on a schedule.

use crate::support::deployment::{
    Deployment, acting, backing_up, deployment, flushed, send, strays, unpack,
};
use axum::http::StatusCode;
use kompressor_core::config::{ApiKey, AuthMode, Config, RefsBackend};
use serde_json::{Value, json};

#[tokio::test]
async fn a_backup_is_a_tar_of_databases_that_open_and_hold_what_was_there() {
    let deployment = deployment(backing_up, kompressor_server::router);
    // Something in each database: a compression leaves a statistics row and
    // a stored fragment.
    let compressed = send(&deployment, "POST", "/v1/compress", &[]).await;
    assert_eq!(compressed.status, StatusCode::OK, "{}", compressed.json());
    let handle = String::from_utf8_lossy(&compressed.body)
        .split("ref:")
        .nth(1)
        .map(|rest| rest[..14].to_string())
        .expect("the compression stored a fragment");

    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[]).await;
    assert_eq!(status.status, StatusCode::OK);
    let status = status.json();
    assert_eq!(status["backup"]["allowed"], true, "{status}");
    assert_eq!(status["databases"][0]["name"], "stats.db");
    assert_eq!(status["databases"][1]["included"], true);
    assert!(status["databases"][1]["bytes"].as_u64().unwrap() > 0);

    let answer = send(&deployment, "POST", "/v1/maintenance/backup", &[]).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(answer.header("content-type"), "application/gzip");
    assert_eq!(answer.header("cache-control"), "no-store");
    assert_eq!(
        answer.header("content-length"),
        answer.body.len().to_string()
    );
    let disposition = answer.header("content-disposition");
    assert!(
        disposition.starts_with("attachment; filename=\"kompressor-backup-")
            && disposition.ends_with(".tar.gz\""),
        "{disposition}"
    );

    let entries = unpack(&answer.body);
    let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["manifest.json", "stats.db", "refs.db"]);
    let manifest: Value = serde_json::from_slice(&entries[0].1).unwrap();
    assert_eq!(manifest["format"], 1);
    assert_eq!(manifest["kompressor"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["skipped"], json!([]));

    // Restored somewhere else, both open and hold what was written: the
    // statistics row that was still queued when the backup was asked for,
    // and the fragment behind the handle.
    let restored = tempfile::tempdir().unwrap();
    for (name, bytes) in &entries[1..] {
        assert_eq!(
            manifest["databases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|database| database["name"] == *name)
                .map(|database| database["bytes"].as_u64().unwrap()),
            Some(bytes.len() as u64)
        );
        std::fs::write(restored.path().join(name), bytes).unwrap();
    }
    let stats = rusqlite::Connection::open(restored.path().join("stats.db")).unwrap();
    let events: i64 = stats
        .query_row("SELECT COUNT(*) FROM optimization_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(events, 1, "flushed into the snapshot");
    let refs = rusqlite::Connection::open(restored.path().join("refs.db")).unwrap();
    let held: i64 = refs
        .query_row(
            "SELECT COUNT(*) FROM refs WHERE ref = ?1",
            // The store keys a fragment by its handle without the `k_`.
            [handle.trim_start_matches("k_")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(held, 1, "{handle} is in the restored store");

    // Sent, the archive is gone from beside the databases, and the service
    // carries on: a second backup works.
    for _ in 0..50 {
        if strays(&deployment).is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(strays(&deployment), Vec::<String>::new());
    let again = send(&deployment, "POST", "/v1/maintenance/backup", &[]).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(unpack(&again.body).len(), 3);
    let _ = deployment.sink.flush();
}

#[tokio::test]
async fn backup_is_off_until_it_is_turned_on() {
    let deployment = deployment(|_| {}, kompressor_server::router);
    let answer = send(&deployment, "POST", "/v1/maintenance/backup", &[]).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    let message = answer.json()["error"]["message"].to_string();
    assert!(message.contains("maintenance.backup = true"), "{message}");
    assert!(
        message.contains("kompressor backup"),
        "the way that needs no setting: {message}"
    );

    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["backup"]["enabled"], false);
    assert_eq!(status["backup"]["allowed"], false);
    assert!(
        status["backup"]["reason"]
            .as_str()
            .unwrap()
            .contains("maintenance.backup")
    );
    assert_eq!(
        status["databases"].as_array().unwrap().len(),
        2,
        "still listed"
    );
    assert_eq!(
        strays(&deployment),
        Vec::<String>::new(),
        "nothing was written"
    );
    // A backup is taken, not fetched.
    let get = send(&deployment, "GET", "/v1/maintenance/backup", &[]).await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);
}

/// The archive is every tenant's data. A tenant's key reads that tenant's
/// reports; it does not take everyone's database home.
#[tokio::test]
async fn with_tenants_only_the_shared_secret_takes_a_backup() {
    let deployment = deployment(
        |config| {
            backing_up(config);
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
    let path = "/v1/maintenance/backup";
    assert_eq!(
        send(&deployment, "POST", path, &[]).await.status,
        StatusCode::UNAUTHORIZED
    );
    let key = [("x-kompressor-key", "sk-alpha")];
    assert_eq!(
        send(&deployment, "POST", path, &key).await.status,
        StatusCode::FORBIDDEN
    );
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &key)
        .await
        .json();
    assert_eq!(status["backup"]["enabled"], true);
    assert_eq!(status["backup"]["allowed"], false);
    assert!(
        status["backup"]["reason"]
            .as_str()
            .unwrap()
            .contains("x-kompressor-secret")
    );
    assert_eq!(strays(&deployment), Vec::<String>::new());

    let secret = [("x-kompressor-secret", "the-shared-secret")];
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &secret)
        .await
        .json();
    assert_eq!(status["backup"]["allowed"], true);
    let answer = send(&deployment, "POST", path, &secret).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(unpack(&answer.body)[0].0, "manifest.json");
    let wrong = [("x-kompressor-secret", "not-it")];
    assert_ne!(
        send(&deployment, "POST", path, &wrong).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_deployment_with_no_database_on_disk_says_so() {
    let deployment = deployment(
        |config| {
            backing_up(config);
            config.refs.backend = RefsBackend::Memory;
            config.stats.enabled = false;
        },
        kompressor_server::router,
    );
    let answer = send(&deployment, "POST", "/v1/maintenance/backup", &[]).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    let message = answer.json()["error"]["message"].to_string();
    assert!(message.contains("no database to back up"), "{message}");
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["databases"][0]["included"], false);
    assert_eq!(
        status["databases"][1]["reason"],
        "the ref store is in memory"
    );
}

/// The archives the schedule wrote are listed newest first and can be
/// downloaded by name — by that name only.
#[tokio::test]
async fn scheduled_archives_are_listed_and_downloaded_by_name() {
    use kompressor_core::backup::archive_name;
    let backups = tempfile::tempdir().unwrap();
    let dir = backups.path().to_path_buf();
    let hour = 3_600_000;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (older, newer) = (archive_name(now - 30 * hour), archive_name(now - 2 * hour));
    std::fs::write(dir.join(&older), b"older archive").unwrap();
    std::fs::write(dir.join(&newer), b"the newer archive").unwrap();
    std::fs::write(dir.join("notes.txt"), b"not an archive").unwrap();
    std::fs::write(dir.join("kompressor-backup-latest.tar.gz"), b"nor this").unwrap();

    let schedule_dir = dir.clone();
    let deployment = deployment(
        move |config| {
            backing_up(config);
            config.maintenance.backup_dir = schedule_dir;
            config.maintenance.backup_every = std::time::Duration::from_secs(24 * 3_600);
            config.maintenance.backup_keep = 5;
        },
        kompressor_server::router,
    );
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    let schedule = &status["schedule"];
    assert_eq!(schedule["dir"], dir.display().to_string());
    assert_eq!(
        (&schedule["every_s"], &schedule["keep"]),
        (&json!(86_400), &json!(5))
    );
    let names: Vec<&str> = schedule["archives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|archive| archive["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [newer.as_str(), older.as_str()]);
    assert_eq!(schedule["archives"][0]["bytes"], 17);
    let due = schedule["next_due_ms"].as_i64().unwrap();
    assert!(
        (due - (now + 22 * hour)).abs() < 5_000,
        "a day after the newest: {due}"
    );

    let answer = send(
        &deployment,
        "GET",
        &format!("/v1/maintenance/backups/{newer}"),
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, b"the newer archive");
    assert_eq!(answer.header("content-type"), "application/gzip");
    assert_eq!(
        answer.header("content-disposition"),
        format!("attachment; filename=\"{newer}\"")
    );
    assert!(
        dir.join(&newer).exists(),
        "a stored archive is sent, not consumed"
    );

    for not_served in [
        "notes.txt",
        "kompressor-backup-latest.tar.gz",
        "..%2Fstats.db",
        "%2Fetc%2Fpasswd",
        &archive_name(now),
    ] {
        let answer = send(
            &deployment,
            "GET",
            &format!("/v1/maintenance/backups/{not_served}"),
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{not_served}");
    }
}

/// Listing is for anyone who can read the dashboards; an archive is every
/// tenant's data and needs what taking one needs.
#[tokio::test]
async fn a_stored_archive_needs_what_taking_one_needs() {
    use kompressor_core::backup::archive_name;
    let backups = tempfile::tempdir().unwrap();
    let name = archive_name(1_795_158_930_000);
    std::fs::write(backups.path().join(&name), b"archive").unwrap();
    let dir = backups.path().to_path_buf();
    // A directory with backup over HTTP off: listed, not served.
    let off = deployment(
        {
            let dir = dir.clone();
            move |config| config.maintenance.backup_dir = dir
        },
        kompressor_server::router,
    );
    let status = send(&off, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    assert_eq!(status["schedule"]["archives"][0]["name"], name);
    let path = format!("/v1/maintenance/backups/{name}");
    assert_eq!(
        send(&off, "GET", &path, &[]).await.status,
        StatusCode::NOT_FOUND
    );

    let keyed = deployment(
        move |config| {
            backing_up(config);
            config.maintenance.backup_dir = dir;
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
    assert_eq!(
        send(&keyed, "GET", &path, &key).await.status,
        StatusCode::FORBIDDEN
    );
    let secret = [("x-kompressor-secret", "the-shared-secret")];
    assert_eq!(
        send(&keyed, "GET", &path, &secret).await.status,
        StatusCode::OK
    );
}

/// The status carries what the restore instructions need, and the page
/// spells them out for the shell rather than offering a button.
#[tokio::test]
async fn the_page_gives_restore_instructions_and_no_restore_route() {
    let deployment = deployment(backing_up, kompressor_server::stats_listener_router);
    let status = send(&deployment, "GET", "/v1/maintenance", &[])
        .await
        .json();
    assert_eq!(
        status["restore"]["config"],
        Value::Null,
        "built in a test, read from no file"
    );
    assert!(status["restore"]["systemd"].is_boolean());
    let page = String::from_utf8(send(&deployment, "GET", "/maintenance", &[]).await.body).unwrap();
    assert!(page.contains("kompressor restore ARCHIVE.tar.gz"));
    assert!(page.contains("id=\"history\"") && page.contains("id=\"last-backup\""));
    for path in ["/v1/maintenance/restore", "/v1/maintenance/backups/restore"] {
        let answer = send(&deployment, "POST", path, &[]).await;
        assert!(
            answer.status == StatusCode::NOT_FOUND
                || answer.status == StatusCode::METHOD_NOT_ALLOWED,
            "{path}: {}",
            answer.status
        );
    }
}

/// The configuration the deployment's files are under, for writing an
/// archive of them from outside the server.
fn files_of(deployment: &Deployment) -> Config {
    let mut config = Config::default();
    config.stats.path = deployment.dir.path().join("stats.db");
    config.refs.backend = RefsBackend::Sqlite;
    config.refs.path = deployment.dir.path().join("refs.db");
    config
}

/// A scheduled archive is verified as a restore would check it; the verdict
/// is kept and shown beside the archive, a damaged one fails, and only names
/// the schedule writes are opened.
#[tokio::test]
async fn a_scheduled_archive_is_verified_and_the_verdict_kept() {
    use kompressor_core::backup::{archive_name, write_archive, write_checksum};
    let backups = tempfile::tempdir().unwrap();
    let dir = backups.path().to_path_buf();
    let schedule_dir = dir.clone();
    let deployment = deployment(
        move |config| {
            acting(config);
            config.maintenance.backup_dir = schedule_dir;
        },
        kompressor_server::router,
    );
    flushed(&deployment);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let good = archive_name(now - 3_600_000);
    write_archive(&files_of(&deployment), &dir.join(&good)).unwrap();
    let sum = write_checksum(&dir.join(&good)).unwrap();
    let bad = archive_name(now - 7_200_000);
    std::fs::write(dir.join(&bad), b"not a gzip at all").unwrap();

    let answer = send(
        &deployment,
        "POST",
        &format!("/v1/maintenance/backups/{good}/verify"),
        &[],
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.json());
    let verified = &answer.json()["verified"];
    assert_eq!(verified["ok"], true, "{verified}");
    assert_eq!(verified["checksum"], "matches");
    assert_eq!(verified["sha256"], sum);
    assert_eq!(verified["databases"].as_array().unwrap().len(), 2);

    let answer = send(
        &deployment,
        "POST",
        &format!("/v1/maintenance/backups/{bad}/verify"),
        &[],
    )
    .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "a damaged archive is a verdict"
    );
    assert_eq!(answer.json()["verified"]["ok"], false);

    for not_ours in ["notes.txt", "..%2Fstats.db", &archive_name(now)] {
        let answer = send(
            &deployment,
            "POST",
            &format!("/v1/maintenance/backups/{not_ours}/verify"),
            &[],
        )
        .await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{not_ours}");
    }

    flushed(&deployment);
    let status = send(&deployment, "GET", "/v1/maintenance?format=json", &[])
        .await
        .json();
    let schedule = &status["schedule"];
    assert_eq!(schedule["verified"][&good]["ok"], true);
    assert_eq!(schedule["verified"][&bad]["ok"], false);
    assert_eq!(schedule["archives"][0]["name"], good.as_str());
    assert_eq!(schedule["archives"][0]["sha256"], sum);
    assert!(schedule["archives"][1]["sha256"].is_null());
    assert!(
        std::fs::read_dir(&dir).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".kompressor")),
        "nothing unpacked is left behind"
    );

    let refused = crate::support::deployment::deployment(
        |config: &mut Config| config.maintenance.backup_dir = dir.clone(),
        kompressor_server::router,
    );
    assert_eq!(
        send(
            &refused,
            "POST",
            &format!("/v1/maintenance/backups/{good}/verify"),
            &[]
        )
        .await
        .status,
        StatusCode::NOT_FOUND,
        "verifying is an action"
    );
}
