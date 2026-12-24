//! From an event to a row: the sink, the batch, the constraints, the shutdown.

use std::time::Duration;

use crate::support::{Harness, T0, optimization, proxy, proxy_in};
use kompressor_engine::types::{Kind, Mode};
use kompressor_stats::*;

/// The observation rides on the event and comes back out of the report:
/// the writer's column list and the reader's are the same list.
#[test]
fn a_prefix_observation_survives_the_writer() {
    use kompressor_stats::context::{DRIFT_TOOL_SET, PrefixObservation};
    let harness = Harness::new();
    let seen = PrefixObservation {
        compared: true,
        drift_out: DRIFT_TOOL_SET,
        tools_bytes: 2_585,
        body_bytes: 5_170,
        ..PrefixObservation::default()
    };
    let observed = match proxy_in(T0, "acme", "req-1", "c0ffee") {
        Event::ProxyRequest(mut event) => {
            event.prefix = Some(seen);
            Event::ProxyRequest(event)
        }
        other => other,
    };
    harness.write(vec![observed, proxy(T0 + 1, "acme", "req-2")]);

    let report = harness.reader().prefix("acme", 0, i64::MAX).unwrap();
    assert!(report.available);
    assert_eq!(
        (report.requests, report.observed, report.compared),
        (2, 1, 1)
    );
    let tool_set = report
        .drift
        .iter()
        .find(|s| s.segment == "tool_set")
        .unwrap();
    assert_eq!(tool_set.proxy_turns, 1);
    assert_eq!(report.composition[0].tools_share, 0.5);
}

#[test]
fn an_event_sent_through_the_sink_is_readable_after_flush() {
    let harness = Harness::new();
    harness.write(vec![optimization(T0, "acme", "req-1", 1_000, 400)]);

    let summary = harness.reader().summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.requests, 1);
    assert_eq!(summary.tokens_in, 1_000);
    assert_eq!(summary.tokens_out, 400);
    assert_eq!(summary.saved_gross, 600);
    assert_eq!(summary.saved_net, 600);
}

#[test]
fn a_keep_warm_ping_is_written_as_one() {
    let harness = Harness::new();
    let ping = match proxy(T0 + 1, "acme", "req-1.keepwarm1") {
        Event::ProxyRequest(mut row) => {
            row.keep_warm = true;
            Event::ProxyRequest(row)
        }
        other => other,
    };
    harness.write(vec![proxy(T0, "acme", "req-1"), ping]);
    let conn = rusqlite::Connection::open(harness.path()).unwrap();
    let flags: Vec<(String, i64)> = conn
        .prepare("SELECT request_id, keep_warm FROM proxy_requests ORDER BY time_ms")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        flags,
        vec![("req-1".to_string(), 0), ("req-1.keepwarm1".to_string(), 1)]
    );
}

#[test]
fn writer_connections_enforce_foreign_keys() {
    let harness = Harness::new();
    let writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    let on: i64 = writer
        .connection()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(on, 1);
}

#[test]
fn a_json_column_rejects_text_that_is_not_json() {
    let dir = tempfile::tempdir().unwrap();
    let conn = schema::open_read_write(&dir.path().join("stats.db")).unwrap();

    let insert = |content_types: &str| {
        conn.execute(
            "INSERT INTO optimization_events (
                    time_ms, tenant, request_id, surface, mode, tokens_in, tokens_out,
                    chars_in, chars_out, messages_total, messages_compressed, messages_skipped,
                    refs_emitted, ref_bytes_emitted, content_types, protected_by_reason, engine_ms)
                 VALUES (1,'acme','req','api','recoverable',1,1,1,1,1,1,0,0,0,?1,'{}',0.0)",
            [content_types],
        )
    };
    assert!(insert(r#"{"json":2}"#).is_ok());
    let err = insert("{oops").expect_err("the CHECK constraint fires");
    assert!(
        err.to_string().to_lowercase().contains("constraint"),
        "unexpected error: {err}"
    );
}

#[test]
fn the_surface_column_rejects_a_surface_outside_the_four() {
    let dir = tempfile::tempdir().unwrap();
    let conn = schema::open_read_write(&dir.path().join("stats.db")).unwrap();
    let err = conn
        .execute(
            "INSERT INTO optimization_events (
                    time_ms, tenant, request_id, surface, mode, tokens_in, tokens_out,
                    chars_in, chars_out, messages_total, messages_compressed, messages_skipped,
                    refs_emitted, ref_bytes_emitted, content_types, protected_by_reason, engine_ms)
                 VALUES (1,'acme','req','webhook','recoverable',1,1,1,1,1,1,0,0,0,'{}','{}',0.0)",
            [],
        )
        .expect_err("the CHECK constraint fires");
    assert!(err.to_string().to_lowercase().contains("constraint"));
}

#[test]
fn the_writer_thread_flushes_what_it_had_and_shuts_down_cleanly() {
    // long enough that nothing commits on the timer: only shutdown can
    let mut harness = Harness::with_config(|config| {
        config.flush_interval = Duration::from_secs(600);
        config.batch_max = 10_000;
    });
    for i in 0..7 {
        harness
            .sink
            .send(optimization(T0, "acme", &format!("req-{i}"), 100, 10));
    }
    harness.shutdown();

    let summary = harness.reader().summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.requests, 7, "the final commit kept the whole batch");
    assert_eq!(summary.saved_gross, 7 * 90);
    assert_eq!(harness.sink.dropped(), 0);

    // sending into a stopped writer is still not an error for the caller
    harness
        .sink
        .send(optimization(T0, "acme", "req-late", 1, 1));
    assert!(matches!(
        harness.sink.flush(),
        Err(StatsError::WriterGone) | Ok(())
    ));
}

#[test]
fn a_batch_whose_commit_fails_is_counted_as_dropped() {
    let mut harness = Harness::with_config(|config| {
        config.flush_interval = Duration::from_secs(600);
        config.batch_max = 10_000;
    });
    // make every insert into the table abort, so the next commit fails
    let writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.connection().execute_batch("CREATE TRIGGER reject_insert BEFORE INSERT ON optimization_events BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
    for i in 0..3 {
        harness
            .sink
            .send(optimization(T0, "acme", &format!("req-{i}"), 100, 10));
    }
    assert!(harness.sink.flush().is_err(), "the commit fails");
    assert_eq!(
        harness.sink.dropped(),
        3,
        "a failed commit counts its whole batch as dropped"
    );
    harness.shutdown();
}

#[test]
fn the_batch_cap_commits_before_the_interval_expires() {
    let harness = Harness::with_config(|config| {
        config.flush_interval = Duration::from_secs(600);
        config.batch_max = 4;
    });
    for i in 0..4 {
        harness
            .sink
            .send(optimization(T0, "acme", &format!("req-{i}"), 100, 10));
    }

    // no flush() call: the cap alone has to have committed the batch
    let reader = harness.reader();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let requests = reader.summary("acme", 0, i64::MAX).unwrap().requests;
        if requests == 4 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the batch cap never committed; saw {requests} rows"
        );
        std::thread::yield_now();
    }
}

#[test]
fn a_disabled_config_starts_no_thread_and_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    let mut config = StatsConfig::at(&path);
    config.enabled = false;

    let (sink, handle) = spawn(&config).unwrap();
    assert!(!sink.is_enabled());
    sink.send(optimization(T0, "acme", "req-1", 100, 10));
    sink.flush().unwrap();
    handle.shutdown().unwrap();

    assert_eq!(sink.dropped(), 0);
    assert!(!path.exists(), "a disabled sink must not create the file");
}

#[test]
fn the_null_sink_swallows_events_and_never_fails() {
    let sink = null_sink();
    assert!(!sink.is_enabled());
    sink.send(optimization(T0, "acme", "req-1", 100, 10));
    assert!(sink.flush().is_ok());
    assert_eq!(sink.dropped(), 0);
}

#[test]
fn surfaces_round_trip_through_the_spelling_the_check_constraint_allows() {
    for surface in [Surface::Api, Surface::Mcp, Surface::Proxy, Surface::Cli] {
        assert_eq!(Surface::parse(surface.as_str()), Some(surface));
        assert_eq!(
            serde_json::to_string(&surface).unwrap(),
            format!("\"{surface}\"")
        );
    }
    assert_eq!(Surface::parse("webhook"), None);
}

#[test]
fn record_type_accumulates_under_the_engines_own_type_names() {
    let mut event = OptimizationEvent::new(T0, "acme", "req-1", Surface::Cli, Mode::Lossless);
    event.record_type(Kind::SourceCode, 1);
    event.record_type(Kind::SourceCode, 2);
    event.record_protected("role:system", 1);

    assert_eq!(event.content_types.get("source_code"), Some(&3));
    assert_eq!(event.protected_by_reason.get("role:system"), Some(&1));
}

#[test]
fn an_event_round_trips_through_its_tagged_json_form() {
    let event = optimization(T0, "acme", "req-1", 100, 10);
    let json = serde_json::to_string(&event).unwrap();
    assert!(json.starts_with("{\"optimization\":"), "{json}");

    let back: Event = serde_json::from_str(&json).unwrap();
    assert_eq!(back.time_ms(), T0);
    assert_eq!(back.tenant(), Some("acme"));

    let sample: Event = StoreSample {
        time_ms: T0,
        live_refs: 1,
        live_bytes: 2,
    }
    .into();
    assert_eq!(sample.tenant(), None, "the store sweep is process-wide");
}

/// `strip_usage` has to survive the write, or it cannot answer the question
/// it exists for: whether a request the client could not account for is
/// where an agent's totals and the proxy's part company.
#[test]
fn whether_usage_was_stripped_survives_the_write() {
    let harness = Harness::new();
    let stripped = match proxy(T0, "acme", "req-stripped") {
        Event::ProxyRequest(mut e) => {
            e.strip_usage = true;
            Event::ProxyRequest(e)
        }
        other => other,
    };
    harness.write(vec![proxy(T0, "acme", "req-kept"), stripped]);

    let conn = rusqlite::Connection::open(harness.path()).unwrap();
    let read = |id: &str| -> i64 {
        conn.query_row(
            "SELECT strip_usage FROM proxy_requests WHERE request_id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(read("req-stripped"), 1);
    assert_eq!(read("req-kept"), 0, "and the default is not sticky");
}
