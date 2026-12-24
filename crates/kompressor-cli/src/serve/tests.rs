use super::schedule::{
    maintenance, optimize_due, optimize_what_is_due, scheduled_backups, scheduled_optimize,
};
use super::shutdown::{hangup_ignored_in, is_stop_line};
use super::*;
use crate::error::CliError;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use kompressor_core::config::RefsBackend;
use kompressor_core::{AppCore, Config};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

fn test_config() -> Config {
    let mut config = Config::default();
    config.refs.backend = RefsBackend::Memory;
    config.stats.enabled = false;
    config
}

/// A bucket that keeps what is PUT to it, and refuses everything while
/// `down` is set. Returns its URL and what it holds.
#[allow(clippy::type_complexity)]
fn bucket(
    down: Arc<std::sync::atomic::AtomicBool>,
) -> (
    String,
    Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::atomic::Ordering;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let held = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let shared = held.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (held, down) = (shared.clone(), down.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut out = stream;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut words = line.split_whitespace();
                    let method = words.next().unwrap_or("").to_string();
                    let target = words.next().unwrap_or("").to_string();
                    let mut length = 0usize;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.trim_end().to_ascii_lowercase();
                        if header.is_empty() {
                            break;
                        }
                        if let Some(v) = header.strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0u8; length];
                    reader.read_exact(&mut body).unwrap();
                    let path = target
                        .split('?')
                        .next()
                        .unwrap()
                        .trim_start_matches("/bucket/");
                    let mut held = held.lock().unwrap();
                    let (status, reply) = if down.load(Ordering::SeqCst) {
                        (
                            503,
                            "<Error><Code>SlowDown</Code><Message>down</Message></Error>"
                                .to_string(),
                        )
                    } else if method == "PUT" {
                        held.insert(path.to_string(), body);
                        (200, String::new())
                    } else if method == "DELETE" {
                        held.remove(path);
                        (204, String::new())
                    } else {
                        let items: String = held
                            .iter()
                            .map(|(k, v)| {
                                format!(
                                    "<Contents><Key>{k}</Key><Size>{}</Size></Contents>",
                                    v.len()
                                )
                            })
                            .collect();
                        (
                            200,
                            format!(
                                "<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>"
                            ),
                        )
                    };
                    let _ = write!(
                        out,
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{reply}",
                        reply.len()
                    );
                }
            });
        }
    });
    (url, held)
}

/// With `maintenance.s3` on, each scheduled archive goes to the bucket
/// with its checksum; while the bucket is down the backups keep being
/// taken, the failure is on record, and once it is back the archive goes
/// up without another backup being needed.
#[tokio::test]
async fn scheduled_archives_are_uploaded_and_a_failed_upload_is_retried() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (url, held) = bucket(down.clone());
    let mut config = test_config();
    config.refs.backend = RefsBackend::Sqlite;
    config.refs.path = dir.path().join("refs.db");
    let backups = dir.path().join("backups");
    config.maintenance.backup_dir = backups.clone();
    // Long enough that only one backup is taken during the test; short
    // enough that the retry (capped at the interval) comes quickly.
    config.maintenance.backup_every = std::time::Duration::from_secs(2);
    config.maintenance.s3 = kompressor_core::config::S3Config {
        enabled: true,
        endpoint: url,
        bucket: "bucket".into(),
        prefix: "p".into(),
        access_key_id: "k".into(),
        secret_access_key: "s".into(),
        ..Default::default()
    };
    let core = Arc::new(AppCore::new(
        config.clone(),
        kompressor_core::build_ref_store(&config).unwrap(),
        kompressor_stats::null_sink(),
    ));
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = scheduled_backups(core, rx).expect("a schedule");

    // The backup is taken though the bucket refuses everything.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while kompressor_core::backup::list_archives(&backups).is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a backup is taken with the bucket down");
    assert!(held.lock().unwrap().is_empty());

    down.store(false, Ordering::SeqCst);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while held.lock().unwrap().len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the archive and its checksum are uploaded once the bucket is back");
    let name = kompressor_core::backup::list_archives(&backups)[0]
        .name
        .clone();
    {
        let held = held.lock().unwrap();
        assert!(held.contains_key(&format!("p/{name}")), "{:?}", held.keys());
        assert!(held.contains_key(&format!("p/{name}.sha256")));
    }

    stop.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("stops with the service")
        .unwrap();
}

/// With a schedule, `serve` takes a backup without being asked — at once
/// when the directory holds none — keeps taking them, prunes to
/// `backup_keep`, and stops with the service. With none, there is no task.
#[tokio::test]
async fn scheduled_backups_are_taken_pruned_and_stop_on_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config();
    let (_, idle) = tokio::sync::watch::channel(false);
    let unscheduled = Arc::new(AppCore::new(
        config.clone(),
        kompressor_core::build_ref_store(&config).unwrap(),
        kompressor_stats::null_sink(),
    ));
    assert!(scheduled_backups(unscheduled, idle).is_none());

    config.refs.backend = RefsBackend::Sqlite;
    config.refs.path = dir.path().join("refs.db");
    let backups = dir.path().join("backups");
    config.maintenance.backup_dir = backups.clone();
    // One a second: archives are named to the second.
    config.maintenance.backup_every = std::time::Duration::from_secs(1);
    config.maintenance.backup_keep = 2;
    let core = Arc::new(AppCore::new(
        config.clone(),
        kompressor_core::build_ref_store(&config).unwrap(),
        kompressor_stats::null_sink(),
    ));
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = scheduled_backups(core, rx).expect("a schedule");

    let listed = || kompressor_core::backup::list_archives(&backups);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut seen = std::collections::BTreeSet::new();
        while seen.len() < 3 {
            seen.extend(listed().into_iter().map(|archive| archive.name));
            // One over while the new archive is written: the old one
            // goes only once its replacement is there.
            assert!(listed().len() <= 3, "backup_keep, and the one in hand");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("three backups, the first of them at once");
    assert!(listed().iter().all(|archive| archive.bytes > 0));

    stop.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("stops with the service")
        .unwrap();
    let after = listed().len();
    assert_eq!(after, 2, "settled at backup_keep");
    tokio::time::sleep(std::time::Duration::from_millis(1_300)).await;
    assert_eq!(listed().len(), after, "and takes no more");
}

#[test]
fn an_optimize_is_due_an_interval_after_the_last() {
    let day = std::time::Duration::from_secs(86_400);
    let now = 10 * 86_400_000;
    assert!(optimize_due(None, day, now), "never done: due now");
    assert!(!optimize_due(Some(now - 3_600_000), day, now));
    assert!(optimize_due(Some(now - 86_400_000), day, now));
    assert!(
        optimize_due(Some(now + 3_600_000), day, now),
        "a record from the future"
    );
}

/// Each database on disk is optimized when due, put on record as the
/// schedule's work, and not again within the interval.
#[tokio::test]
async fn scheduled_optimizes_are_recorded_and_not_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config();
    config.refs.backend = RefsBackend::Sqlite;
    config.refs.path = dir.path().join("refs.db");
    let (sink, events) = kompressor_stats::writer::capturing_sink(32);
    let core = Arc::new(AppCore::new(
        config.clone(),
        kompressor_core::build_ref_store(&config).unwrap(),
        sink,
    ));
    let every = std::time::Duration::from_secs(3_600);
    let done_here = std::sync::Mutex::new(BTreeMap::new());
    optimize_what_is_due(&core, every, &done_here);
    let work: Vec<_> = events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::Event::Maintenance(work) => Some(work),
            _ => None,
        })
        .collect();
    assert_eq!(work.len(), 1, "the ref store; statistics are off: {work:?}");
    assert_eq!(work[0].target, "refs.db");
    assert_eq!(work[0].action, "optimize");
    assert_eq!(work[0].origin, "schedule");
    assert!(work[0].ok, "{work:?}");
    assert!(
        kompressor_store::sqlite::facts(&config.refs.path)
            .unwrap()
            .analyzed
    );
    optimize_what_is_due(&core, every, &done_here);
    assert!(events.drain().is_empty(), "not again within the interval");

    let mut off = config.clone();
    off.maintenance.optimize_every = std::time::Duration::ZERO;
    let (_, idle) = tokio::sync::watch::channel(false);
    let unscheduled = Arc::new(AppCore::new(
        off.clone(),
        kompressor_core::build_ref_store(&off).unwrap(),
        kompressor_stats::null_sink(),
    ));
    assert!(scheduled_optimize(unscheduled, idle).is_none());
}

#[test]
fn a_stop_line_is_recognised_with_any_line_ending_and_a_bom() {
    for line in [
        &b"stop"[..],
        b"stop\n",
        b"stop\r\n",
        b"  stop  \r\n",
        b"\xEF\xBB\xBFstop\r\n",
    ] {
        assert!(is_stop_line(line), "{line:?} is a stop");
    }
    for line in [
        &b""[..],
        b"\n",
        b"stopp\n",
        b"please stop\n",
        b"\xFF\xFEs\x00t\x00o\x00p\x00\n",
        b"\xEF\xBB\xBF\xEF\xBB\xBFstop\n",
    ] {
        assert!(!is_stop_line(line), "{line:?} is not a stop");
    }
}

#[tokio::test]
async fn maintenance_purges_samples_and_stops_on_shutdown() {
    use kompressor_store::types::{PutMeta, RefStore, Tenant};
    let clock = kompressor_store::clock::ManualClock::at(1);
    let store = Arc::new(kompressor_store::memory::MemoryRefStore::new().with_clock(clock.clock()));
    store
        .put_many(
            &Tenant::anonymous(),
            &[(kompressor_engine::refs::ref_for("old"), "old".into())],
            &PutMeta::new(kompressor_engine::types::Kind::Text).with_ttl(1),
        )
        .unwrap();
    let mut config = test_config();
    config.refs.purge_interval = std::time::Duration::from_millis(10);
    let (sink, events) = kompressor_stats::writer::capturing_sink(32);
    let core = Arc::new(AppCore::new(config, store.clone(), sink));
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = maintenance(core, rx);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if events.drain().iter().any(|event| {
                matches!(
                    event,
                    kompressor_stats::Event::StoreSample {
                        live_refs: 0,
                        live_bytes: 0,
                        ..
                    }
                )
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store.purge_expired(u64::MAX).unwrap(),
        0,
        "the timer already removed the expired row"
    );
    stop.send(true).unwrap();
    task.await.unwrap();
    events.drain();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(events.drain().is_empty());
}

#[tokio::test]
async fn every_listener_answers_the_probes_whatever_it_serves() {
    // A proxy-only listener is the case that matters: its router is a
    // catch-all, so a missing probe route is not a 404 but a request
    // relayed to the provider.
    for surfaces in [
        Surfaces {
            api: false,
            mcp: false,
            proxy: true,
        },
        Surfaces {
            api: false,
            mcp: true,
            proxy: false,
        },
        Surfaces {
            api: true,
            mcp: false,
            proxy: false,
        },
    ] {
        let response = app(surfaces)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/healthz")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .expect("the router answers");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::OK,
            "{surfaces:?} served no /healthz"
        );
    }
}

#[test]
fn per_surface_addresses_group_only_surfaces_sharing_an_address() {
    let mut config = test_config();
    config.server.api_listen = "127.0.0.1:9001".into();
    config.server.mcp_listen = "127.0.0.1:9001".into();
    let groups = listener_groups(
        &config,
        Surfaces::resolve(false, false, false),
        "127.0.0.1:9000",
    );
    assert_eq!(groups.len(), 2);
    let private = groups.get("127.0.0.1:9001").unwrap();
    assert!(private.api && private.mcp && !private.proxy);
    let shared = groups.get("127.0.0.1:9000").unwrap();
    assert!(!shared.api && !shared.mcp && shared.proxy);
}

/// The first start creates both databases and the second finds them as
/// the first left them: what the Maintenance page says of a migration.
#[test]
fn each_database_opening_is_on_record_with_what_was_found() {
    let dir = tempfile::tempdir().expect("dir");
    let config = || {
        let mut config = Config::default();
        config.refs.path = dir.path().join("refs.db");
        config.stats.path = dir.path().join("stats.db");
        config
    };
    let found = |core: &AppCore| -> Vec<(String, Option<u32>, u32)> {
        core.runtime()
            .openings()
            .into_iter()
            .map(|opened| (opened.database, opened.from, opened.to))
            .collect()
    };
    let (refs, stats) = (
        kompressor_store::sqlite::latest_version(),
        kompressor_stats::schema::latest_version(),
    );
    let (core, running) = build_core(config()).expect("first start");
    assert_eq!(
        found(&core),
        [
            ("refs.db".into(), None, refs),
            ("stats.db".into(), None, stats)
        ]
    );
    drop(core);
    running.stats.shutdown().expect("statistics stop");
    let (core, running) = build_core(config()).expect("second start");
    assert_eq!(
        found(&core),
        [
            ("refs.db".into(), Some(refs), refs),
            ("stats.db".into(), Some(stats), stats)
        ]
    );
    running.stats.shutdown().expect("statistics stop");

    let (core, _running) = build_core(test_config()).expect("no files");
    assert_eq!(found(&core), [], "nothing on disk, nothing opened");
}

fn app(surfaces: Surfaces) -> Router {
    let (core, _running) = build_core(test_config()).expect("core builds");
    compose(&core, surfaces, reqwest::Client::new().into())
}

async fn status(app: Router, method: &str, path: &str, body: &str) -> StatusCode {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    app.oneshot(request).await.unwrap().status()
}

/// The merge itself is the thing being tested: three routers that each claim
/// paths, one of which claims *everything* left over, have to compose without
/// any of them shadowing another.
#[test]
fn every_combination_of_surfaces_composes() {
    for (api, mcp, proxy) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
        (true, true, false),
        (true, false, true),
        (false, true, true),
        (true, true, true),
    ] {
        let _ = app(Surfaces { api, mcp, proxy });
    }
}

#[test]
fn selecting_nothing_runs_everything() {
    let all = Surfaces::resolve(false, false, false);
    assert!(all.api && all.mcp && all.proxy);
    let one = Surfaces::resolve(false, false, true);
    assert!(!one.api && !one.mcp && one.proxy);
}

/// The proxy's catch-all must not shadow a route another surface named.
#[tokio::test]
async fn the_proxy_catch_all_does_not_swallow_the_api() {
    let surfaces = Surfaces {
        api: true,
        mcp: true,
        proxy: true,
    };
    assert_eq!(
        status(app(surfaces), "GET", "/healthz", "").await,
        StatusCode::OK,
        "the ops route still answers with the proxy merged in"
    );

    let body = r#"{"messages":[{"role":"user","content":"hello"}]}"#;
    let code = status(app(surfaces), "POST", "/v1/compress", body).await;
    assert_eq!(
        code,
        StatusCode::OK,
        "the api route still answers with the proxy merged in"
    );
}

/// And with the proxy present, a path no surface named reaches it rather
/// than 404ing — that is the whole point of its fallback.
#[tokio::test]
async fn an_unclaimed_path_reaches_the_proxy() {
    let with_proxy = status(
        app(Surfaces {
            api: true,
            mcp: false,
            proxy: true,
        }),
        "POST",
        "/v1/chat/completions",
        "{}",
    )
    .await;
    // No upstream is configured in the test config, so the proxy answers for
    // itself; what matters is that it answered at all.
    assert_ne!(
        with_proxy,
        StatusCode::METHOD_NOT_ALLOWED,
        "the proxy took the request"
    );

    let without_proxy = status(
        app(Surfaces {
            api: true,
            mcp: false,
            proxy: false,
        }),
        "POST",
        "/v1/chat/completions",
        "{}",
    )
    .await;
    assert_eq!(without_proxy, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_mcp_surface_is_mounted_where_config_says() {
    let surfaces = Surfaces {
        api: false,
        mcp: true,
        proxy: false,
    };
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    let request = Request::builder()
        .method("POST")
        .uri("/mcp")
        // a real client always sends Host; the transport requires it
        .header("host", "kompressor.internal")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(Body::from(body))
        .unwrap();
    let response = app(surfaces).oneshot(request).await.unwrap();
    assert!(
        response.status().is_success(),
        "tools/list answered {}",
        response.status()
    );
}

#[test]
fn an_unparseable_listen_address_is_a_usage_error() {
    let err = "not:an:address".parse::<SocketAddr>();
    assert!(err.is_err());
}

fn stats_config(listen: &str, enabled: bool) -> Config {
    let mut config = Config::default();
    config.server.stats_listen = listen.to_string();
    config.stats.enabled = enabled;
    config
}

#[tokio::test]
async fn the_statistics_listener_binds_only_when_named_and_statistics_are_on() {
    assert!(
        bind_stats_listener(&stats_config("", true), &[])
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        bind_stats_listener(&stats_config("127.0.0.1:0", false), &[])
            .await
            .unwrap()
            .is_none(),
        "with nothing recorded there is nothing to show; a warning, not a failure"
    );
    let (addr, _listener) = bind_stats_listener(&stats_config("127.0.0.1:0", true), &[])
        .await
        .unwrap()
        .expect("binds");
    assert!(addr.ip().is_loopback());
}

#[tokio::test]
async fn a_statistics_address_that_is_not_one_or_is_taken_is_refused() {
    let bad = bind_stats_listener(&stats_config("localhost:abc", true), &[]).await;
    assert!(matches!(bad, Err(CliError::Usage(_))));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let surfaces = Surfaces::resolve(true, false, false);
    let shared = [(addr, listener, surfaces)];
    let clash = bind_stats_listener(&stats_config(&addr.to_string(), true), &shared).await;
    match clash {
        Err(CliError::Usage(message)) => assert!(message.contains("surface listener")),
        other => panic!(
            "sharing a surface's address must be refused, got {:?}",
            other.map(|o| o.map(|(a, _)| a))
        ),
    }
}

/// `nohup` leaves SIGHUP ignored, and the proxy must then outlive the
/// terminal as asked rather than stop with it.
#[cfg(unix)]
#[test]
fn a_hangup_nohup_ignored_is_left_alone() {
    let status = |ignored: &str| format!("Name:\tkompressor\nSigIgn:\t{ignored}\nSigCgt:\t0\n");
    assert!(hangup_ignored_in(&status("0000000000000001")));
    assert!(hangup_ignored_in(&status("0000000000001001")));
    assert!(!hangup_ignored_in(&status("0000000000001000")));
    // Unreadable counts as ignored: the default is kept, not guessed at.
    assert!(hangup_ignored_in("Name:\tkompressor\n"));
}
