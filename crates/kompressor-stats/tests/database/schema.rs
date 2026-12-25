//! Creating the schema, and bringing an older database up to it.

use crate::support::{DAY, DAY0, T0, optimization};
use kompressor_stats::*;

#[test]
fn the_schema_applies_from_empty_and_applying_it_again_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");

    let conn = schema::open_read_write(&path).unwrap();
    assert_eq!(schema::apply(&conn).unwrap(), schema::latest_version());

    let objects = |conn: &rusqlite::Connection| -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT type || ':' || name FROM sqlite_master ORDER BY 1")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let before = objects(&conn);

    // a second migration run, and a second open, must both be no-ops
    assert_eq!(schema::apply(&conn).unwrap(), schema::latest_version());
    let reopened = schema::open_read_write(&path).unwrap();
    assert_eq!(objects(&reopened), before);
    assert!(before.iter().any(|o| o == "table:optimization_events"));
    assert!(before.iter().any(|o| o == "view:v_request_economy"));
}

/// A database already carrying V1 data has to reach the latest version
/// *and keep its rows*. The ladder is the only thing between an operator's
/// recorded history and a fresh empty file.
#[test]
fn an_existing_v1_database_upgrades_in_place_without_losing_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");

    // build a V1 file the way a older build would have left one
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(schema::MIGRATIONS[0].1).unwrap();
        conn.execute_batch("PRAGMA user_version = 1").unwrap();
        conn.execute(
            "INSERT INTO optimization_events (time_ms, tenant, request_id, surface, mode,
                    tokens_in, tokens_out, chars_in, chars_out, messages_total,
                    messages_compressed, messages_skipped, refs_emitted, ref_bytes_emitted,
                    content_types, protected_by_reason, engine_ms)
                 VALUES (1, '', 'r1', 'proxy', 'recoverable', 10, 5, 40, 20, 1, 1, 0, 0, 0,
                    '{}', '{}', 1.0)",
            [],
        )
        .unwrap();
    }

    let conn = schema::open_read_write(&path).unwrap();
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        schema::latest_version()
    );
    let rows: u32 = conn
        .query_row("SELECT count(*) FROM optimization_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the recorded event survived the upgrade");
    // the new column exists and reads as unrecorded for the old row
    let unrecorded: u32 = conn
        .query_row(
            "SELECT count(*) FROM v_outcomes WHERE outcome = 'unrecorded'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        unrecorded, 1,
        "a row written before the column existed is named, not folded into a real outcome"
    );
}

#[test]
fn a_v4_database_gains_the_v5_columns_without_losing_its_rows() {
    // The ladder is applied to databases that already hold a run's worth of
    // data, so the interesting question is not "does V5 parse" but "does an
    // existing v4 file come out the other side intact and queryable". Both
    // halves of V5 are additive for exactly that reason: the columns are
    // nullable and the rewritten `v_skip_reasons` COALESCEs the token side,
    // so rows written before this migration still answer the count question
    // they always did.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let ladder: Vec<&(u32, &str)> = schema::MIGRATIONS
        .iter()
        .filter(|(version, _)| *version <= 4)
        .collect();
    for (version, sql) in &ladder {
        conn.execute_batch(sql).unwrap();
        conn.pragma_update(None, "user_version", *version).unwrap();
    }
    conn.execute(
        "INSERT INTO optimization_events (time_ms, tenant, request_id, surface, mode,
                 tokens_in, tokens_out, chars_in, chars_out, messages_total,
                 messages_compressed, messages_skipped, refs_emitted, ref_bytes_emitted,
                 content_types, protected_by_reason, engine_ms, skipped_by_reason)
             VALUES (1,'acme','req-old','proxy','recoverable',100,40,400,160,3,1,2,0,0,
                     '{}','{}',1.0,'{\"opaque\":1,\"below_min_chars\":1}')",
        [],
    )
    .unwrap();

    let reached = schema::apply(&conn).unwrap();
    assert_eq!(reached, schema::latest_version());

    let kept: i64 = conn
        .query_row("SELECT COUNT(*) FROM optimization_events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 1, "the pre-existing row survives the migration");

    // The old row has no token side; it must still answer the count
    // question rather than vanish from the view or error.
    let (messages, tokens): (i64, i64) = conn
        .query_row(
            "SELECT messages, tokens FROM v_skip_reasons WHERE reason = 'opaque'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(messages, 1);
    assert_eq!(
        tokens, 0,
        "unweighted history reads as zero, not as an error"
    );

    // And the new columns exist to be written.
    conn.execute(
        "UPDATE optimization_events SET skipped_tokens_by_reason = '{\"opaque\":0}'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO proxy_requests (time_ms, tenant, request_id, api_family,
                 upstream, stream, retrieve_rounds, retrieve_tokens_injected, conversation)
             VALUES (1,'acme','req-old','anthropic_messages','x',0,0,0,'00000000deadbeef')",
        [],
    )
    .unwrap();
    let turns: i64 = conn
        .query_row(
            "SELECT turns FROM v_conversations WHERE conversation = '00000000deadbeef'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(turns, 1);
}

#[test]
fn the_migration_ladder_is_ordered_numerically_and_has_no_duplicates() {
    let mut seen = 0u32;
    for (version, _) in schema::MIGRATIONS {
        assert!(
            *version > seen,
            "migration {version} does not follow {seen}: the ladder must be strictly increasing"
        );
        seen = *version;
    }
    assert_eq!(schema::latest_version(), seen);
}

#[test]
fn upgrading_does_not_mark_rows_the_old_rollup_never_counted() {
    // The v6 backfill decided "already archived" from the DATE alone, while
    // a rollup is keyed (day, tenant, mode, surface). A tenant whose rows
    // landed on a day some *other* tenant had been rolled up for was marked
    // as already counted, skipped by the next archive pass, and then
    // deleted — losing the only copy.
    let dir = tempfile::tempdir().unwrap();
    let config = StatsConfig::at(dir.path().join("stats.db"));
    {
        let mut writer = StatsWriter::open(&config).unwrap();
        writer
            .write_batch(&[optimization(T0, "acme", "rolled", 100, 20)])
            .unwrap();
        writer.rollup(DAY0).unwrap();
        // Arrives after the rollup, and for a different tenant: nothing has
        // ever archived it.
        writer
            .write_batch(&[optimization(T0 + 10, "globex", "never-rolled", 900, 90)])
            .unwrap();
        writer
            .connection()
            .execute_batch(
                "ALTER TABLE optimization_events DROP COLUMN rolled_up;
                     ALTER TABLE retrieval_events DROP COLUMN rolled_up;
                     DROP VIEW IF EXISTS v_retrieval_hit_rate;
                     ALTER TABLE retrieval_events DROP COLUMN withheld;
                     ALTER TABLE proxy_requests DROP COLUMN rolled_up;
                     ALTER TABLE proxy_requests DROP COLUMN strip_usage;
                     ALTER TABLE proxy_requests DROP COLUMN cache_write_1h_tokens;
                     ALTER TABLE proxy_requests DROP COLUMN keep_warm;
                     ALTER TABLE retrieval_events DROP COLUMN context_json;
                     DROP TABLE request_context;
                     DROP TABLE daily_analysis;
                     DROP TABLE daily_analysis_conversations;
                     ALTER TABLE proxy_requests DROP COLUMN timing_json;
                     ALTER TABLE proxy_requests DROP COLUMN analysis_archived;
                     ALTER TABLE optimization_events DROP COLUMN analysis_archived;
                     ALTER TABLE retrieval_events DROP COLUMN analysis_archived;
                     ALTER TABLE retrieval_events DROP COLUMN range_status;
                     ALTER TABLE proxy_requests DROP COLUMN prefix_json;
                     DROP TABLE backups;
                     DROP TABLE maintenance_events;
                     PRAGMA user_version = 5;",
            )
            .unwrap();
    }
    let mut writer = StatsWriter::open(&config).unwrap();
    writer.maintain(T0 + DAY).unwrap();

    let reader = StatsReader::open(&config.path).unwrap();
    assert_eq!(
        reader.rollups("acme", DAY0, DAY0).unwrap()[0].requests,
        1,
        "the already-archived tenant must not be counted twice"
    );
    let globex = reader.rollups("globex", DAY0, DAY0).unwrap();
    assert_eq!(
        globex.len(),
        1,
        "the tenant that was never archived must survive the upgrade"
    );
    assert_eq!(globex[0].requests, 1);
    assert_eq!(globex[0].tokens_in, 900);
}

#[test]
fn upgrading_existing_manual_rollups_prevents_retention_double_counting() {
    let dir = tempfile::tempdir().unwrap();
    let config = StatsConfig::at(dir.path().join("stats.db"));
    {
        let mut writer = StatsWriter::open(&config).unwrap();
        writer
            .write_batch(&[optimization(T0, "acme", "old", 100, 20)])
            .unwrap();
        writer.rollup(DAY0).unwrap();
        writer
            .connection()
            .execute_batch(
                "ALTER TABLE optimization_events DROP COLUMN rolled_up;
                ALTER TABLE retrieval_events DROP COLUMN rolled_up;
                DROP VIEW IF EXISTS v_retrieval_hit_rate;
                ALTER TABLE retrieval_events DROP COLUMN withheld;
                ALTER TABLE proxy_requests DROP COLUMN rolled_up;
                ALTER TABLE proxy_requests DROP COLUMN strip_usage;
                ALTER TABLE proxy_requests DROP COLUMN cache_write_1h_tokens;
                ALTER TABLE proxy_requests DROP COLUMN keep_warm;
                ALTER TABLE retrieval_events DROP COLUMN context_json;
                     DROP TABLE request_context;
                     DROP TABLE daily_analysis;
                     DROP TABLE daily_analysis_conversations;
                     ALTER TABLE proxy_requests DROP COLUMN timing_json;
                     ALTER TABLE proxy_requests DROP COLUMN analysis_archived;
                     ALTER TABLE optimization_events DROP COLUMN analysis_archived;
                     ALTER TABLE retrieval_events DROP COLUMN analysis_archived;
                     ALTER TABLE retrieval_events DROP COLUMN range_status;
                     ALTER TABLE proxy_requests DROP COLUMN prefix_json;
                     DROP TABLE backups;
                     DROP TABLE maintenance_events;
                     PRAGMA user_version = 5;",
            )
            .unwrap();
    }
    let mut writer = StatsWriter::open(&config).unwrap();
    writer.maintain(T0 + DAY).unwrap();
    let reader = StatsReader::open(&config.path).unwrap();
    assert_eq!(reader.rollups("acme", DAY0, DAY0).unwrap()[0].requests, 1);
}
