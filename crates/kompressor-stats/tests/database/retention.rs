//! What retention deletes, and what it must archive first.

use crate::support::{DAY, DAY0, Harness, T0, optimization, proxy, proxy_in, retrieval};
use kompressor_stats::*;

#[test]
fn scheduled_retention_does_not_count_manually_rolled_rows_twice() {
    let mut harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "old", 100, 20),
        retrieval(T0 + 1, "acme", Some("old"), "k_rrrrrrrrrrrr", true, 5),
    ]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.rollup(DAY0).unwrap();
    writer
        .write_batch(&[optimization(T0 + 2, "acme", "late", 100, 20)])
        .unwrap();
    writer.maintain(T0 + DAY).unwrap();
    let rows = harness.reader().rollups("acme", DAY0, DAY0).unwrap();
    assert_eq!(rows[0].requests, 2);
    assert_eq!(rows[0].retrievals, 1);
    assert_eq!(rows[0].saved_gross(), 160);
}

#[test]
fn zero_retention_days_disables_pruning_rather_than_pruning_everything() {
    // The trap this guards: `retention_days = 0` reads as "off", and taken
    // literally is a cutoff of *now* — every row before this midnight
    // deleted, hourly, for ever. The most destructive setting a knob has
    // must not be spelled the same way as turning it off.
    let config = StatsConfig {
        retention_days: 0,
        ..StatsConfig::at("unused.db")
    };
    assert_eq!(config.retention_cutoff_ms(T0), None);
    // And a real window still produces one.
    let config = StatsConfig {
        retention_days: 2,
        ..StatsConfig::at("unused.db")
    };
    assert_eq!(config.retention_cutoff_ms(T0), Some(T0 - 2 * DAY));
}

#[test]
fn the_request_economy_survives_retention_as_a_daily_total() {
    // `daily_rollups` aggregates the engine's own events only, so without a
    // second archive the billed-prompt side — what the provider charged and
    // how much of it was a cache read — vanished at the horizon with
    // nothing left behind.
    let mut harness = Harness::new();
    harness.write(vec![
        proxy(T0, "acme", "old-1"),
        proxy(T0 + 1_000, "acme", "old-2"),
        proxy(T0 + DAY, "acme", "recent"),
    ]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    assert_eq!(writer.maintain(T0 + DAY).unwrap().proxy_requests, 2);

    let conn = rusqlite::Connection::open(harness.path()).unwrap();
    let (requests, prompt, cache_read, completion): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT requests, prompt_tokens, cache_read_tokens, completion_tokens
                   FROM daily_requests WHERE day = ?1 AND tenant = 'acme'",
            rusqlite::params![DAY0],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the pruned day was archived");
    assert_eq!(requests, 2, "both old requests counted");
    assert_eq!(prompt, 2 * 4_200);
    assert_eq!(cache_read, 2 * 3_000);
    assert_eq!(completion, 2 * 180);

    // Repeating a pass must not double the archive.
    writer.maintain(T0 + DAY).unwrap();
    let again: i64 = conn
        .query_row(
            "SELECT requests FROM daily_requests WHERE day = ?1",
            rusqlite::params![DAY0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(again, 2, "a second pass archived nothing twice");
}

#[test]
fn a_conversation_archived_in_two_passes_is_counted_once() {
    // The reason this is a set and not a column. A DISTINCT count has to be
    // summed when a day is archived more than once — late rows force that —
    // and summing counts double-counts every conversation in both passes.
    // `INSERT OR IGNORE` on the identity is a union, so the answer is the
    // same however the archiving is split.
    let mut harness = Harness::new();
    harness.write(vec![proxy_in(T0, "acme", "first", "conv-a")]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.maintain(T0 + DAY).unwrap();

    // The same conversation, same day, arriving after that day was archived.
    writer
        .write_batch(&[
            proxy_in(T0 + 10, "acme", "late-same", "conv-a"),
            proxy_in(T0 + 20, "acme", "late-new", "conv-b"),
        ])
        .unwrap();
    writer.maintain(T0 + DAY).unwrap();

    let conn = rusqlite::Connection::open(harness.path()).unwrap();
    let (requests, conversations): (i64, i64) = conn
        .query_row(
            "SELECT requests, conversations FROM v_daily_requests
                  WHERE day = ?1 AND tenant = 'acme'",
            rusqlite::params![DAY0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(requests, 3, "every request is counted");
    assert_eq!(conversations, 2, "conv-a once, conv-b once");
}

#[test]
fn a_request_with_no_conversation_is_not_counted_as_one() {
    // A passthrough request belongs to no conversation; counting it would
    // inflate the one number this table exists to get right.
    //
    // This guards the BEHAVIOUR, not the `IS NOT NULL` filter: the column is
    // NOT NULL and `INSERT OR IGNORE` drops the violation anyway, so the
    // test passes with the filter removed. Two mechanisms, one outcome —
    // worth knowing before concluding the filter is load-bearing.
    let mut harness = Harness::new();
    harness.write(vec![proxy(T0, "acme", "no-conversation")]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.maintain(T0 + DAY).unwrap();

    let conn = rusqlite::Connection::open(harness.path()).unwrap();
    let (requests, conversations): (i64, i64) = conn
        .query_row(
            "SELECT requests, conversations FROM v_daily_requests WHERE day = ?1",
            rusqlite::params![DAY0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(requests, 1);
    assert_eq!(conversations, 0);
}

#[test]
fn a_zero_day_cap_is_a_no_op_rather_than_a_delete() {
    // A zero cap archives nothing, and the prune horizon fell through to
    // the full cutoff — every eligible row deleted with no copy taken.
    let mut harness = Harness::new();
    harness.write(vec![optimization(T0, "acme", "old", 100, 20)]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    assert_eq!(writer.maintain_bounded(T0 + DAY, 0).unwrap().total(), 0);
    assert_eq!(
        harness
            .reader()
            .summary("acme", 0, i64::MAX)
            .unwrap()
            .requests,
        1,
        "the row is still here"
    );
}

#[test]
fn a_capped_pass_finds_the_earliest_days_across_sparse_tenants() {
    // Day discovery seeks each tenant's next day on its own index rather
    // than sorting every row. The earliest days overall must still be the
    // ones archived, whichever tenant and table holds them, and the prune
    // must stop at the last of them. Tenant "b" has day 2 only in
    // `retrieval_events`; tenant "c" has rows only in
    // `protected_ref_events`, which is pruned but never archived.
    let midnight = T0.div_euclid(DAY) * DAY;
    let at = |d: i64| midnight + d * DAY + 3_600_000;
    let mut harness = Harness::new();
    harness.write(vec![
        optimization(at(0), "a", "a0", 1_000, 100),
        optimization(at(5), "a", "a5", 1_000, 100),
        optimization(at(1), "b", "b1", 1_000, 100),
        retrieval(at(2), "b", Some("b1"), "k_AbC123dEf456", true, 10),
        optimization(at(3), "b", "b3", 1_000, 100),
        Event::ProtectedRefs(ProtectedRefEvent {
            time_ms: at(0),
            tenant: "c".to_string(),
            request_id: None,
            refs: vec![],
            reasons: vec![],
            messages: 0,
            touched: 0,
        }),
    ]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    let conn = rusqlite::Connection::open(harness.path()).unwrap();
    let days = |conn: &rusqlite::Connection| -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT DISTINCT day FROM daily_rollups ORDER BY day")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let left = |conn: &rusqlite::Connection| -> (i64, i64, i64) {
        conn.query_row(
            "SELECT (SELECT count(*) FROM optimization_events),
                        (SELECT count(*) FROM retrieval_events),
                        (SELECT count(*) FROM protected_ref_events)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };

    let counts = writer.maintain_bounded(midnight + 6 * DAY, 2).unwrap();
    assert_eq!(days(&conn), ["2023-11-14", "2023-11-15"]);
    assert_eq!(counts.optimization_events, 2);
    assert_eq!(counts.protected_ref_events, 1, "a tenant in no event table");
    assert_eq!(left(&conn), (2, 1, 0), "days 2, 3 and 5 wait");

    writer.maintain_bounded(midnight + 6 * DAY, 2).unwrap();
    assert_eq!(left(&conn), (1, 0, 0));
    writer.maintain_bounded(midnight + 6 * DAY, 2).unwrap();
    assert_eq!(
        days(&conn),
        [
            "2023-11-14",
            "2023-11-15",
            "2023-11-16",
            "2023-11-17",
            "2023-11-19"
        ]
    );
    assert_eq!(left(&conn), (0, 0, 0));
    let total: i64 = conn
        .query_row("SELECT sum(requests) FROM daily_rollups", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total, 4, "every compression archived exactly once");
}

#[test]
fn a_capped_pass_never_prunes_a_day_it_has_not_archived() {
    // The cap keeps one transaction small, which is only safe if the delete
    // stops where the archiving stopped. Pruning to the full cutoff while
    // rolling up a prefix of the backlog would drop days with no rollup —
    // silent, and unrecoverable.
    let mut harness = Harness::new();
    let days: Vec<_> = (0..4)
        .map(|d| optimization(T0 + d * DAY, "acme", &format!("day-{d}"), 1_000, 100))
        .collect();
    harness.write(days);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();

    // Four days are old enough; allow two per pass.
    let counts = writer.maintain_bounded(T0 + 4 * DAY, 2).unwrap();
    assert_eq!(counts.optimization_events, 2, "only the archived days went");

    let conn = rusqlite::Connection::open(harness.path()).unwrap();
    let archived: i64 = conn
        .query_row("SELECT COUNT(DISTINCT day) FROM daily_rollups", [], |r| {
            r.get(0)
        })
        .unwrap();
    let left: i64 = conn
        .query_row("SELECT COUNT(*) FROM optimization_events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(archived, 2);
    assert_eq!(left, 2, "the unarchived days are still there");

    // The backlog clears on later passes, losing nothing.
    writer.maintain_bounded(T0 + 4 * DAY, 2).unwrap();
    let archived: i64 = conn
        .query_row("SELECT COUNT(DISTINCT day) FROM daily_rollups", [], |r| {
            r.get(0)
        })
        .unwrap();
    let left: i64 = conn
        .query_row("SELECT COUNT(*) FROM optimization_events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(archived, 4);
    assert_eq!(left, 0);
}

#[test]
fn scheduled_retention_archives_complete_days_and_is_safe_to_repeat() {
    let mut harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "old", 10_000, 2_000),
        optimization(T0 + DAY, "acme", "recent", 100, 20),
    ]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    assert_eq!(writer.maintain(T0 + DAY).unwrap().optimization_events, 1);
    assert_eq!(writer.maintain(T0 + DAY).unwrap().total(), 0);
    assert_eq!(
        harness.reader().rollups("acme", DAY0, DAY0).unwrap()[0].requests,
        1
    );
    assert_eq!(
        harness
            .reader()
            .summary("acme", 0, i64::MAX)
            .unwrap()
            .requests,
        1
    );
    // Late-arriving old events add to the archive instead of erasing it.
    writer
        .write_batch(&[optimization(T0 + 1, "acme", "late", 100, 20)])
        .unwrap();
    writer.maintain(T0 + DAY).unwrap();
    let rollups = harness.reader().rollups("acme", DAY0, DAY0).unwrap();
    assert_eq!(rollups[0].requests, 2);
    assert_eq!(rollups[0].saved_gross(), 8_080);
}

#[test]
fn retention_rollup_and_prune_roll_back_together_on_failure() {
    let mut harness = Harness::new();
    harness.write(vec![optimization(T0, "acme", "old", 100, 20)]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.connection().execute_batch("CREATE TRIGGER reject_prune BEFORE DELETE ON optimization_events BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
    assert!(writer.maintain(T0 + DAY).is_err());
    assert!(
        harness
            .reader()
            .rollups("acme", DAY0, DAY0)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        harness
            .reader()
            .summary("acme", 0, i64::MAX)
            .unwrap()
            .requests,
        1
    );
    writer
        .connection()
        .execute_batch("DROP TRIGGER reject_prune;")
        .unwrap();
    writer.maintain(T0 + DAY).unwrap();
    assert_eq!(
        harness.reader().rollups("acme", DAY0, DAY0).unwrap()[0].requests,
        1
    );
}

#[test]
fn starting_the_writer_runs_retention_on_existing_data() {
    let mut harness = Harness::new();
    harness.write(vec![optimization(T0, "acme", "old", 100, 20)]);
    harness.shutdown();
    let (sink, handle) = spawn(&StatsConfig::at(harness.path())).unwrap();
    sink.flush().unwrap();
    handle.shutdown().unwrap();
    assert_eq!(
        harness
            .reader()
            .summary("acme", 0, i64::MAX)
            .unwrap()
            .requests,
        0
    );
    assert_eq!(
        harness.reader().rollups("acme", DAY0, DAY0).unwrap()[0].requests,
        1
    );
}

#[test]
fn prune_removes_old_rows_while_rollup_preserves_their_aggregate() {
    let mut harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 10_000, 2_000),
        retrieval(T0 + 5, "acme", Some("req-1"), "k_rrrrrrrrrrrr", true, 1_000),
        retrieval(T0 + 6, "acme", Some("req-1"), "k_ssssssssssss", false, 0),
        proxy(T0, "acme", "req-1"),
        Event::StoreSample {
            time_ms: T0,
            live_refs: 3,
            live_bytes: 30,
        },
    ]);
    harness.shutdown();

    let config = StatsConfig::at(harness.path());
    let mut writer = StatsWriter::open(&config).unwrap();
    assert_eq!(writer.rollup(DAY0).unwrap(), 1);

    let counts = writer.prune(T0 + 86_400_000).unwrap();
    assert_eq!(counts.optimization_events, 1);
    assert_eq!(counts.retrieval_events, 2);
    assert_eq!(counts.proxy_requests, 1);
    assert_eq!(counts.store_samples, 1);
    assert_eq!(counts.total(), 5);
    drop(writer);

    let reader = harness.reader();
    assert_eq!(reader.summary("acme", 0, i64::MAX).unwrap().requests, 0);

    let rollups = reader.rollups("acme", DAY0, DAY0).unwrap();
    assert_eq!(rollups.len(), 1, "the aggregate outlived the rows");
    assert_eq!(rollups[0].requests, 1);
    assert_eq!(rollups[0].saved_gross(), 8_000);
    assert_eq!(rollups[0].retrievals, 2);
    assert_eq!(rollups[0].retrieval_hits, 1);
    assert_eq!(rollups[0].retrieved_tokens, 1_000);
    assert_eq!(rollups[0].saved_net(), 7_000);
    assert!(reader.rollups("globex", DAY0, DAY0).unwrap().is_empty());
}
