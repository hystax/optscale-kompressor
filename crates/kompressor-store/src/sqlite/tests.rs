use super::admin::{
    checkpoint, facts, in_use, integrity_check, optimize, space, vacuum, vacuum_incremental,
};
use super::*;
use crate::RefStore;
use crate::browse::{BrowseQuery, RefBrowse};
use crate::clock::Clock;
use crate::clock::ManualClock;
use crate::types::PutMeta;
use crate::types::{Lookup, StoreError, Tenant};
use kompressor_engine::refs::RefId;
use kompressor_engine::refs::ref_for;
use kompressor_engine::types::Kind;
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::atomic::Ordering;
use tempfile::TempDir;

fn meta() -> PutMeta {
    PutMeta::new(Kind::Log)
}

/// `serve` and `mcp serve` share the file. A store of a fragment waits for
/// the other's write rather than failing, which sent the request whole.
#[test]
fn a_put_waits_for_another_process_to_finish_writing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("refs.db");
    let store = SqliteRefStore::open(&path).unwrap();
    let batch = |n: usize| {
        let text = format!("{n} {}", "x".repeat(600));
        vec![(ref_for(&text), text)]
    };
    store
        .put_many(&Tenant::anonymous(), &batch(0), &meta())
        .unwrap();
    let other = Connection::open(&path).unwrap();
    other
        .execute_batch("BEGIN IMMEDIATE; UPDATE refs SET last_accessed = last_accessed;")
        .unwrap();
    std::thread::scope(|scope| {
        let put = scope.spawn(|| store.put_many(&Tenant::anonymous(), &batch(1), &meta()));
        std::thread::sleep(std::time::Duration::from_millis(200));
        other.execute_batch("COMMIT").unwrap();
        put.join().unwrap().expect("waited for the lock");
    });
}

#[test]
fn another_writers_eviction_is_counted_before_selecting_victims() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("refs.db");
    let mut store = SqliteRefStore::open_with(
        &path,
        SqliteOptions {
            max_bytes: None,
            ..Default::default()
        },
    )
    .unwrap();
    let batch = ["a", "b"].map(|c| {
        let body = c.repeat(60);
        (ref_for(&body), body)
    });
    store
        .put_many(&Tenant::anonymous(), &batch, &meta())
        .unwrap();
    store.max_bytes = Some(100);

    // Commit the competing deletion exactly when eviction asks for its
    // write lock. A total read before this point still counts both rows.
    let other = Connection::open(&path).unwrap();
    other
        .execute_batch("BEGIN IMMEDIATE; DELETE FROM refs WHERE ref = (SELECT min(ref) FROM refs);")
        .unwrap();
    static WRITER: std::sync::Mutex<Option<Connection>> = std::sync::Mutex::new(None);
    *WRITER.lock().unwrap() = Some(other);
    let mut conn = store.conn.lock();
    conn.busy_handler(Some(|_| {
        WRITER
            .lock()
            .unwrap()
            .take()
            .is_some_and(|other| other.execute_batch("COMMIT").is_ok())
    }))
    .unwrap();
    store
        .enforce_byte_cap(&mut conn, store.clock.now())
        .unwrap();
    drop(conn);
    assert_eq!(store.stats().unwrap().live_bytes, 60);
    assert_eq!(stored(&store), 60);
}

#[test]
fn rolled_back_eviction_is_retried_on_the_next_put() {
    let store = SqliteRefStore::open_in_memory(SqliteOptions {
        max_bytes: Some(100),
        ..Default::default()
    })
    .unwrap();
    let tenant = Tenant::anonymous();
    let batch = ["a", "b", "c"].map(|c| {
        let body = c.repeat(46);
        (ref_for(&body), body)
    });
    // Fail after one successful delete. The whole eviction rolls back,
    // while the original put has already committed.
    store
        .conn
        .lock()
        .execute_batch(
            "
            CREATE TRIGGER fail_second BEFORE DELETE ON refs
            WHEN (SELECT count(*) FROM refs) = 2
            BEGIN SELECT RAISE(ABORT, 'stop'); END;
        ",
        )
        .unwrap();
    store.put_many(&tenant, &batch, &meta()).unwrap();
    assert_eq!(store.stats().unwrap().live_bytes, 138);
    assert_eq!(stored(&store), 138);
    store
        .conn
        .lock()
        .execute_batch("DROP TRIGGER fail_second")
        .unwrap();
    store.put_many(&tenant, &batch[..1], &meta()).unwrap();
    assert_eq!(store.stats().unwrap().live_bytes, 46);
    assert_eq!(stored(&store), 46);
}

#[test]
fn stale_reader_cannot_erase_or_backdate_a_concurrent_reissue() {
    use std::sync::Barrier;
    let dir = TempDir::new().unwrap();
    let clock = ManualClock::at(100);
    let open = || {
        SqliteRefStore::open_with(
            dir.path().join("refs.db"),
            SqliteOptions {
                clock: clock.clock(),
                max_bytes: Some(10),
            },
        )
        .unwrap()
    };
    let reader = open();
    let tenant = Tenant::new("t");
    let id = ref_for("payload");
    let put = |store: &SqliteRefStore| {
        store
            .put_many(&tenant, &[(id, "payload".into())], &meta().with_ttl(2))
            .unwrap()
    };
    put(&reader);
    let writer = open();
    let gate = Barrier::new(2);
    for (at, expired) in [(103, true), (105, false)] {
        clock.set(at);
        std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                reader
                    .lookup(&tenant, &id, true, || {
                        gate.wait();
                        gate.wait();
                    })
                    .unwrap()
            });
            gate.wait();
            clock.set(at + 1);
            if expired {
                put(&writer);
            }
            clock.set(at + 2);
            let touched = writer.touch_many(&tenant, &[id]);
            gate.wait();
            assert_eq!(touched.unwrap(), 1);
            assert_eq!(
                matches!(task.join().unwrap(), Lookup::Expired { .. }),
                expired
            );
        });
        let Lookup::Hit(row) = reader.get(&tenant, &id, false).unwrap() else {
            panic!("lost reissue")
        };
        assert_eq!(row.last_accessed, at + 2);
        assert_eq!(stored(&reader), 7);
        assert_eq!(stored(&writer), 7);
    }
    clock.set(109);
    assert!(reader.get(&tenant, &id, false).unwrap().is_hit());
    clock.set(110);
    assert!(matches!(
        reader.get(&tenant, &id, false).unwrap(),
        Lookup::Expired { .. }
    ));
    assert_eq!(stored(&reader), 0);
    writer.purge_expired(111).unwrap();
    assert_eq!(stored(&writer), 0);
}

#[test]
fn stale_expiry_cleanup_preserves_a_reissued_ref() {
    let clock = ManualClock::at(100);
    let store = SqliteRefStore::open_in_memory(SqliteOptions {
        clock: clock.clock(),
        max_bytes: None,
    })
    .unwrap();
    let tenant = Tenant::new("t");
    let id = ref_for("payload");
    for now in [100, 103] {
        clock.set(now);
        store
            .put_many(&tenant, &[(id, "payload".to_string())], &meta().with_ttl(1))
            .unwrap();
    }
    // A reader saw the first issuance expire at 101, then lost the race.
    let conn = store.conn.lock();
    let mut delete = conn.prepare_cached(SQL_DELETE_EXPIRED).unwrap();
    for (now, bytes) in [(103, None), (104, None), (105, Some(7))] {
        assert_eq!(
            delete
                .query_row(params!["t", id.body(), now], |r| r.get::<_, i64>(0))
                .optional()
                .unwrap(),
            bytes
        );
    }
}

/// The batch check answers what a [`RefStore::verify`] per fragment does.
#[test]
fn a_batch_is_retained_only_when_every_fragment_is() {
    let clock = ManualClock::at(100);
    let store = SqliteRefStore::open_in_memory(SqliteOptions {
        clock: clock.clock(),
        max_bytes: None,
    })
    .unwrap();
    let tenant = Tenant::new("t");
    // Not ASCII: lengths are bytes, not characters.
    let batch: Vec<(RefId, String)> = ["one", "zw\u{f6}lf", "three"]
        .iter()
        .map(|text| (ref_for(text), (*text).to_string()))
        .collect();
    store
        .put_many(&tenant, &batch, &meta().with_ttl(5))
        .unwrap();
    let check = |refs: &[(RefId, String)]| store.first_unretained(&tenant, refs).unwrap();
    assert_eq!(check(&[]), None);
    assert_eq!(check(&batch), None);
    assert_eq!(
        store
            .first_unretained(&Tenant::new("other"), &batch)
            .unwrap(),
        Some(batch[0].0)
    );

    let absent = (ref_for("absent"), "absent".to_string());
    let mut with_absent = batch.clone();
    with_absent.insert(1, absent.clone());
    assert_eq!(check(&with_absent), Some(absent.0));
    let mut cut = batch.clone();
    cut[2].1.push('!');
    assert_eq!(check(&cut), Some(batch[2].0));

    // Live on the deadline, dead past it, as `verify` has it.
    clock.set(105);
    assert_eq!(check(&batch), None);
    clock.set(106);
    assert_eq!(check(&batch), Some(batch[0].0));
    assert!(!store.verify(&tenant, &batch[0].0).unwrap().is_hit());
}

/// The byte cap counts live bytes, so eviction must spend live bytes.
///
/// The twin of the memory store's test: candidates came from every row,
/// including expired ones, so deleting an expired row debited a total that
/// never included it and the loop stopped over the cap.
#[test]
fn an_expired_row_does_not_pay_for_a_live_one() {
    let dir = TempDir::new().unwrap();
    let clock = ManualClock::at(100);
    let store = SqliteRefStore::open_with(
        dir.path().join("refs.db"),
        SqliteOptions {
            clock: clock.clock(),
            max_bytes: Some(100),
        },
    )
    .unwrap();
    let tenant = Tenant::new("t");

    let dead = "x".repeat(100);
    store
        .put_many(
            &tenant,
            &[(ref_for(&dead), dead.clone())],
            &meta().with_ttl(1),
        )
        .unwrap();

    clock.set(103);
    for fill in ["a", "b"] {
        let live = fill.repeat(60);
        store
            .put_many(
                &tenant,
                &[(ref_for(&live), live.clone())],
                &meta().with_ttl(10_000),
            )
            .unwrap();
    }

    let live_bytes = store.stats().unwrap().live_bytes;
    assert!(
        live_bytes <= 100,
        "cap is 100 and eviction left {live_bytes} live bytes"
    );
}

/// Tier 2.3: a sweep longer than one batch pages through the key with a
/// cursor and lets go of the lock between batches. Expired rows go, live
/// ones stay whichever side of the cursor a concurrent writer touches,
/// the byte bound is exact afterwards and the cap then evicts only live
/// rows, least recently used first.
#[test]
fn a_paged_purge_removes_exactly_the_dead_rows_while_writers_run() {
    let dir = TempDir::new().unwrap();
    let clock = ManualClock::at(10_000);
    let store = SqliteRefStore::open_with(
        dir.path().join("refs.db"),
        SqliteOptions {
            clock: clock.clock(),
            max_bytes: None,
        },
    )
    .unwrap();
    let tenant = Tenant::new("t");
    let mut ids: Vec<RefId> = (0..3 * BATCH_ROWS)
        .map(|i| ref_for(&format!("row {i}")))
        .collect();
    ids.sort_by(|a, b| a.body().cmp(b.body()));
    {
        let mut conn = store.conn.lock();
        let tx = conn.transaction().unwrap();
        for (i, id) in ids.iter().enumerate() {
            // Every other row, in key order, ran out at 2,000.
            let at: i64 = if i % 2 == 0 {
                1_000
            } else {
                9_900 - i as i64 % 100
            };
            tx.execute(
                "INSERT INTO refs VALUES ('t', ?1, x'00', 10, 'log', NULL, ?2, ?2, 1000, 1000000)",
                params![id.body(), at],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let live: Vec<RefId> = ids.iter().skip(1).step_by(2).copied().collect();
    let removed = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            // Touch live rows at both ends of the key while the sweep runs,
            // and add new ones.
            for round in 0..50 {
                store
                    .touch_many(&tenant, &[live[0], live[live.len() - 1]])
                    .unwrap();
                store
                    .put_many(
                        &tenant,
                        &[(ref_for(&format!("new {round}")), "fresh".into())],
                        &meta(),
                    )
                    .unwrap();
            }
        });
        let removed = store.purge_expired(10_000).unwrap();
        writer.join().unwrap();
        removed
    });
    assert_eq!(removed, (3 * BATCH_ROWS / 2) as u64);
    for id in &live {
        assert!(store.get(&tenant, id, false).unwrap().is_hit(), "{id:?}");
    }
    let (rows, bytes): (i64, i64) = store
        .conn
        .lock()
        .query_row("SELECT count(*), sum(bytes) FROM refs", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(rows as usize, live.len() + 50);
    assert_eq!(
        store.purge_expired(10_000).unwrap(),
        0,
        "nothing left behind"
    );
    assert_eq!(stored(&store), bytes as u64, "the sweep re-seeds the bound");

    // Mixed live and dead rows under a cap: the dead are purged first and
    // never counted, then the least recently used live rows are evicted.
    let capped = SqliteRefStore::open_with(
        dir.path().join("refs.db"),
        SqliteOptions {
            clock: clock.clock(),
            max_bytes: Some(10 * 1_000),
        },
    )
    .unwrap();
    clock.set(10_050);
    capped
        .conn
        .lock()
        .execute(
            "UPDATE refs SET last_accessed = 1000 WHERE ref = ?1",
            [live[1].body()],
        )
        .unwrap();
    capped.purge_expired(10_050).unwrap();
    let (rows, bytes): (i64, i64) = capped
        .conn
        .lock()
        .query_row("SELECT count(*), sum(bytes) FROM refs", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(bytes <= 9_000, "under 90% of the cap: {bytes}");
    assert!(rows > 0);
    assert!(
        !capped.get(&tenant, &live[1], false).unwrap().is_hit(),
        "expired by then"
    );
    assert!(
        capped.get(&tenant, &live[0], false).unwrap().is_hit(),
        "most recently used"
    );
}

/// Tier 2.5: the facets, the count and the page come from one snapshot,
/// so a narrowed page is always exactly as long as its count says while
/// another connection evicts rows underneath.
#[test]
fn a_browse_page_agrees_with_its_count_while_rows_are_removed() {
    use crate::browse::{BrowseQuery, RefBrowse};
    let dir = TempDir::new().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    let tenant = Tenant::new("t");
    let rows: Vec<(RefId, String)> = (0..3_000)
        .map(|i| {
            let text = format!("fragment {i} é");
            (ref_for(&text), text)
        })
        .collect();
    store.put_many(&tenant, &rows, &meta()).unwrap();
    let ids: Vec<RefId> = rows.iter().map(|(id, _)| *id).collect();
    std::thread::scope(|scope| {
        let evictor = scope.spawn(|| {
            for chunk in ids.chunks(25) {
                store.remove(&tenant, chunk).unwrap();
            }
        });
        while !evictor.is_finished() {
            let query = BrowseQuery {
                kind: Some("log".into()),
                offset: 2_900,
                limit: 50,
                ..BrowseQuery::default()
            };
            let page = store.browse(&tenant, &query).unwrap();
            let facets: u64 = page.kinds.iter().map(|(_, n)| n).sum();
            assert_eq!(page.total, facets, "one kind, one snapshot");
            assert_eq!(
                page.entries.len() as u64,
                page.total.saturating_sub(2_900).min(50),
                "the page holds what the count promised"
            );
        }
        evictor.join().unwrap();
    });
}

fn stored(store: &SqliteRefStore) -> u64 {
    store.stored_bytes.load(Ordering::Relaxed)
}

/// The bound charges a re-store the difference, not the whole fragment
/// again: on a long conversation every turn re-stores the same handles,
/// and a bound that grew with each turn would make the scan it exists to
/// skip run on every put.
#[test]
fn re_storing_a_fragment_does_not_grow_the_byte_bound() {
    let dir = TempDir::new().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    let tenant = Tenant::new("t");
    let body = "x".repeat(100);
    for _ in 0..10 {
        store
            .put_many(&tenant, &[(ref_for(&body), body.clone())], &meta())
            .unwrap();
    }
    assert_eq!(stored(&store), 100);

    store.remove(&tenant, &[ref_for(&body)]).unwrap();
    assert_eq!(stored(&store), 0);
}

/// A reopened store seeds its bound from the file, so rows written by an
/// earlier run still count against the cap without a scan per put.
#[test]
fn a_reopened_store_still_enforces_the_cap_on_rows_it_did_not_write() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("refs.db");
    let tenant = Tenant::new("t");
    {
        let store = SqliteRefStore::open_with(
            &path,
            SqliteOptions {
                clock: Clock::system(),
                max_bytes: None,
            },
        )
        .unwrap();
        for fill in ["a", "b", "c"] {
            let body = fill.repeat(100);
            store
                .put_many(&tenant, &[(ref_for(&body), body.clone())], &meta())
                .unwrap();
        }
    }
    let store = SqliteRefStore::open_with(
        &path,
        SqliteOptions {
            clock: Clock::system(),
            max_bytes: Some(200),
        },
    )
    .unwrap();
    assert_eq!(stored(&store), 300);
    let body = "d".repeat(10);
    store
        .put_many(&tenant, &[(ref_for(&body), body.clone())], &meta())
        .unwrap();
    let live = store.stats().unwrap().live_bytes;
    assert!(live <= 180, "cap 200 evicts to 90%, left {live}");
    assert_eq!(stored(&store), live, "the scan re-seeds the bound");
}

/// The purge pass makes the bound exact again, whatever drifted.
#[test]
fn a_purge_re_reads_the_true_total() {
    let dir = TempDir::new().unwrap();
    let clock = ManualClock::at(100);
    let store = SqliteRefStore::open_with(
        dir.path().join("refs.db"),
        SqliteOptions {
            clock: clock.clock(),
            max_bytes: None,
        },
    )
    .unwrap();
    let tenant = Tenant::new("t");
    let body = "x".repeat(50);
    store
        .put_many(
            &tenant,
            &[(ref_for(&body), body.clone())],
            &meta().with_ttl(1),
        )
        .unwrap();
    store.stored_bytes.store(10_000, Ordering::Relaxed);
    clock.set(200);
    assert_eq!(store.purge_expired(200).unwrap(), 1);
    assert_eq!(stored(&store), 0);
}

/// A file-backed store browses on its own read-only connection and sees
/// what the writer committed.
#[test]
fn a_file_store_browses_committed_rows_on_a_second_connection() {
    let dir = TempDir::new().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    assert!(store.browse_conn.is_some());
    let tenant = Tenant::new("t");
    let body = "needle in a haystack".to_string();
    store
        .put_many(&tenant, &[(ref_for(&body), body.clone())], &meta())
        .unwrap();
    let page = store.browse(&tenant, &BrowseQuery::default()).unwrap();
    assert_eq!(page.total, 1);
    let found = store
        .browse(
            &tenant,
            &BrowseQuery {
                search: Some("NEEDLE".into()),
                ..BrowseQuery::default()
            },
        )
        .unwrap();
    assert_eq!(found.total, 1);
    assert!(store.ping().is_ok());
}

#[test]
fn migrations_are_listed_in_strictly_increasing_numeric_order() {
    // The array's order *is* the apply order; an out-of-order entry would
    // reintroduce the lexical-sort bug this list exists to prevent.
    for pair in MIGRATIONS.windows(2) {
        assert!(pair[0].0 < pair[1].0, "migrations out of order");
    }
    assert_eq!(MIGRATIONS[0].0, 1, "versions start at 1");
}

#[test]
fn opening_a_database_records_the_schema_version() {
    let dir = TempDir::new().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    let conn = store.conn.lock();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version as u32, MIGRATIONS.last().unwrap().0);
}

/// Forty fragments of a few kilobytes each, and their handles.
fn filled(store: &SqliteRefStore, tag: &str) -> Vec<RefId> {
    (0..40)
        .map(|index| {
            let text = format!("{tag} fragment {index} {}", "x".repeat(4_000));
            let id = ref_for(&text);
            store
                .put_many(&Tenant::anonymous(), &[(id, text)], &meta())
                .unwrap();
            id
        })
        .collect()
}

#[test]
fn a_database_file_is_described_checked_and_checkpointed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("refs.db");
    let store = SqliteRefStore::open(&path).unwrap();
    let ids = filled(&store, "a");
    let described = facts(&path).unwrap();
    assert_eq!(described.schema_version, latest_version());
    assert!(described.wal);
    assert!(described.page_size >= 512 && described.page_count > 0);
    assert_eq!(integrity_check(&path).unwrap(), Vec::<String>::new());

    let log = dir.path().join("refs.db-wal");
    assert!(
        std::fs::metadata(&log).unwrap().len() > 0,
        "writes are in the log"
    );
    let done = checkpoint(&path).unwrap();
    assert!(done.complete);
    assert_eq!(
        std::fs::metadata(&log).unwrap().len(),
        0,
        "and now in the file"
    );
    assert!(
        store.get(&Tenant::anonymous(), &ids[0], false).is_ok(),
        "the store carries on"
    );
    // Again, with nothing in the log, is nothing to do.
    assert!(checkpoint(&path).unwrap().complete);

    // Deleted rows leave free pages: what a vacuum would reclaim.
    RefBrowse::remove(&store, &Tenant::anonymous(), &ids).unwrap();
    checkpoint(&path).unwrap();
    let after = facts(&path).unwrap();
    assert!(after.free_pages > 0, "{after:?}");
    assert_eq!(
        after.reclaimable_bytes(),
        after.free_pages * after.page_size
    );

    // The breakdown names the table and its index, and accounts for
    // every page of the file.
    let breakdown = space(&path).unwrap();
    assert!(
        breakdown
            .iter()
            .any(|s| s.name == "refs" && s.kind == "table")
    );
    assert!(
        breakdown
            .iter()
            .any(|s| s.name == "refs_expiry" && s.kind == "index" && s.table == "refs")
    );

    // A vacuum hands the free pages back, with the store still open.
    let vacuumed = vacuum(&path).unwrap();
    assert!(vacuumed.folded);
    assert!(vacuumed.bytes_after < vacuumed.bytes_before, "{vacuumed:?}");
    assert_eq!(facts(&path).unwrap().free_pages, 0);
    assert_eq!(integrity_check(&path).unwrap(), Vec::<String>::new());
    let ids = filled(&store, "b");
    assert!(
        store.get(&Tenant::anonymous(), &ids[0], false).is_ok(),
        "the store carries on after a vacuum"
    );
    assert!(optimize(&path).unwrap() > 0, "the planner has figures now");
    drop(store);

    // A file that is not a database is an error, not a clean bill.
    let junk = dir.path().join("junk.db");
    std::fs::write(&junk, vec![7u8; 8_192]).unwrap();
    assert!(facts(&junk).is_err());
    assert!(integrity_check(&junk).is_err());
    assert!(facts(&dir.path().join("missing.db")).is_err());
}

/// A new store hands freed pages back by itself; one from before is
/// converted by its next vacuum and does from then on.
#[test]
fn freed_pages_go_back_to_the_disk_without_a_full_vacuum() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("refs.db");
    let store = SqliteRefStore::open(&path).unwrap();
    assert_eq!(
        facts(&path).unwrap().auto_vacuum,
        2,
        "incremental from birth"
    );
    assert_eq!(store.reclaim().unwrap(), 0, "nothing free yet");
    let ids = filled(&store, "a");
    RefBrowse::remove(&store, &Tenant::anonymous(), &ids).unwrap();
    checkpoint(&path).unwrap();
    let free = facts(&path).unwrap().reclaimable_bytes();
    assert!(free > 0);
    let reclaimed = store.reclaim().unwrap();
    assert_eq!(reclaimed, free, "every free page, under the per-call bound");
    checkpoint(&path).unwrap();
    assert_eq!(facts(&path).unwrap().free_pages, 0);
    assert_eq!(integrity_check(&path).unwrap(), Vec::<String>::new());
    drop(store);

    // A file written before this, with auto-vacuum off.
    let old = dir.path().join("old.db");
    {
        let conn = Connection::open(&old).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE t (x BLOB);
                 INSERT INTO t SELECT randomblob(4000) FROM generate_series(1, 50);
                 DELETE FROM t;",
        )
        .or_else(|_| {
            // generate_series is an extension; a recursive CTE is not.
            conn.execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
                     INSERT INTO t SELECT randomblob(4000) FROM n; DELETE FROM t;",
            )
        })
        .unwrap();
    }
    assert_eq!(facts(&old).unwrap().auto_vacuum, 0);
    assert!(vacuum(&old).is_ok());
    assert_eq!(
        facts(&old).unwrap().auto_vacuum,
        0,
        "a plain vacuum keeps the mode"
    );
    let converted = vacuum_incremental(&old).unwrap();
    assert!(converted.folded);
    assert_eq!(facts(&old).unwrap().auto_vacuum, 2, "converted");
}

/// One burst must not leave a log its size on disk for good.
#[test]
fn the_write_ahead_log_is_cut_back_after_a_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    let limit: i64 = store
        .conn
        .lock()
        .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
        .unwrap();
    assert_eq!(limit as u64, JOURNAL_SIZE_LIMIT);
}

#[test]
fn a_database_someone_has_open_is_in_use_and_is_left_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("refs.db");
    assert!(!in_use(&path), "nothing there");
    let store = SqliteRefStore::open(&path).unwrap();
    filled(&store, "c");
    assert!(in_use(&path), "held by an idle connection");
    assert!(in_use(&path), "and asking changed nothing");
    assert!(facts(&path).unwrap().wal);
    drop(store);
    assert!(!in_use(&path), "closed");
    assert!(
        facts(&path).unwrap().wal,
        "left in the mode it was found in"
    );
    let reopened = SqliteRefStore::open(&path).unwrap();
    assert_eq!(reopened.stats().unwrap().live_refs, 40);
    drop(reopened);

    let junk = dir.path().join("junk.db");
    std::fs::write(&junk, vec![7u8; 8_192]).unwrap();
    assert!(!in_use(&junk));
}

/// A page of the file overwritten is found.
#[test]
fn a_damaged_database_fails_its_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("refs.db");
    let store = SqliteRefStore::open(&path).unwrap();
    filled(&store, "b");
    drop(store);
    assert!(checkpoint(&path).unwrap().complete);
    let mut bytes = std::fs::read(&path).unwrap();
    let page = facts(&path).unwrap().page_size as usize;
    assert!(bytes.len() > page * 4);
    for byte in &mut bytes[page * 2..page * 3] {
        *byte = 0xAB;
    }
    std::fs::write(&path, bytes).unwrap();
    let found = integrity_check(&path);
    assert!(
        found.as_ref().map_or(true, |problems| !problems.is_empty()),
        "a clean bill for a damaged file: {found:?}"
    );
}

/// Several processes creating one store at the same moment all get it.
#[test]
fn openers_racing_to_create_one_store_all_succeed() {
    for _ in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refs.db");
        let start = std::sync::Barrier::new(4);
        let opened: Vec<Result<(), String>> = std::thread::scope(|scope| {
            let openers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        SqliteRefStore::open(&path)
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    })
                })
                .collect();
            openers.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(opened.iter().all(Result::is_ok), "{opened:?}");
    }
}

#[test]
fn opening_an_existing_database_twice_does_not_re_run_migrations() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("refs.db");
    let tenant = Tenant::new("acme");
    let id = ref_for("payload");
    {
        let store = SqliteRefStore::open(&path).unwrap();
        store
            .put_many(&tenant, &[(id, "payload".to_owned())], &meta())
            .unwrap();
    }
    let reopened = SqliteRefStore::open(&path).unwrap();
    assert_eq!(
        reopened.get(&tenant, &id, true).unwrap().fragment(),
        Some("payload"),
        "a second open must not drop the table it finds"
    );
}

#[test]
fn a_file_backed_store_keeps_its_entries_across_a_reopen() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("refs.db");
    let tenant = Tenant::new("acme");
    let id = ref_for("durable fragment");
    let clock = ManualClock::at(1_000);
    {
        let store = SqliteRefStore::open_with(
            &path,
            SqliteOptions {
                clock: clock.clock(),
                ..SqliteOptions::default()
            },
        )
        .unwrap();
        store
            .put_many(&tenant, &[(id, "durable fragment".to_owned())], &meta())
            .unwrap();
    }
    clock.advance(60);
    let store = SqliteRefStore::open_with(
        &path,
        SqliteOptions {
            clock: clock.clock(),
            ..SqliteOptions::default()
        },
    )
    .unwrap();
    let hit = store.get(&tenant, &id, true).unwrap();
    assert_eq!(hit.fragment(), Some("durable fragment"));
    match hit {
        Lookup::Hit(record) => assert_eq!(record.created_at, 1_000, "created_at survives"),
        other => panic!("expected a hit, got {other:?}"),
    }
}

#[test]
fn a_second_connection_to_the_same_file_sees_committed_rows() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("refs.db");
    let writer = SqliteRefStore::open(&path).unwrap();
    let reader = SqliteRefStore::open(&path).unwrap();
    let tenant = Tenant::new("acme");
    let id = ref_for("shared");

    assert_eq!(reader.get(&tenant, &id, false).unwrap(), Lookup::Miss);
    writer
        .put_many(&tenant, &[(id, "shared".to_owned())], &meta())
        .unwrap();
    // WAL is what makes this read cheap as well as correct: it does not
    // wait on the writer's connection.
    assert_eq!(
        reader.get(&tenant, &id, false).unwrap().fragment(),
        Some("shared")
    );
    assert_eq!(reader.stats().unwrap().live_refs, 1);
}

#[test]
fn the_database_is_opened_in_write_ahead_logging_mode() {
    let dir = TempDir::new().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    let conn = store.conn.lock();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn a_fragment_that_is_not_utf8_is_reported_rather_than_returned() {
    let dir = TempDir::new().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    let tenant = Tenant::new("acme");
    let id = ref_for("whatever");
    {
        let conn = store.conn.lock();
        conn.query_row(
            SQL_UPSERT,
            params![
                tenant.as_str(),
                id.body(),
                vec![0xff_u8, 0xfe],
                2_i64,
                "log",
                None::<String>,
                0_i64,
                i64::MAX / 2,
                i64::MAX / 4,
                i64::MAX / 4,
            ],
            |_| Ok(()),
        )
        .unwrap();
    }
    let err = store.get(&tenant, &id, false).unwrap_err();
    assert!(matches!(err, StoreError::CorruptRow { .. }));
    // and the diagnostic carries no payload bytes
    assert!(!format!("{err}").contains('\u{fffd}'));
}

#[test]
fn batched_requests_keep_order_lifetimes_and_tenant_boundaries() {
    let clock = ManualClock::at(100);
    let store = SqliteRefStore::open_in_memory(SqliteOptions {
        clock: clock.clock(),
        ..Default::default()
    })
    .unwrap();
    let a = Tenant::new("a");
    let b = Tenant::new("b");
    let mut refs: Vec<_> = (0..135)
        .map(|i| {
            let text = format!("fragment {i}");
            (ref_for(&text), text)
        })
        .collect();
    let meta = meta().with_ttl(10).with_request_id("sample");
    store.put_many(&a, &refs[1..3], &meta).unwrap();
    clock.advance(4);
    refs.insert(5, refs[1].clone());
    let created = store.put_many_created(&a, &refs, &meta).unwrap().unwrap();
    assert_eq!(created.len(), refs.len());
    for (i, &at) in created.iter().enumerate() {
        assert_eq!(at, if [1, 2, 5].contains(&i) { 100 } else { 104 });
    }
    assert_eq!(
        stored(&store),
        refs.iter().map(|(_, s)| s.len() as u64).sum::<u64>() - refs[1].1.len() as u64
    );
    assert_eq!(store.first_unretained(&a, &refs).unwrap(), None);
    assert_eq!(store.first_unretained(&b, &refs).unwrap(), Some(refs[0].0));
    let ids: Vec<_> = refs.iter().map(|r| r.0).collect();
    assert_eq!(store.touch_many(&b, &ids).unwrap(), 0);
    clock.advance(10);
    assert_eq!(store.touch_many(&a, &ids[..130]).unwrap(), 130);
    clock.advance(1);
    assert_eq!(store.first_unretained(&a, &refs).unwrap(), Some(ids[130]));
    assert_eq!(store.touch_many(&a, &ids).unwrap(), 130);
    refs[68].1.push('!');
    refs[69].1.push('!');
    assert_eq!(store.first_unretained(&a, &refs).unwrap(), Some(ids[68]));
}

#[test]
fn a_sixty_fragment_request_uses_bounded_sql_statements() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::sync::Arc;
    let store = SqliteRefStore::open_in_memory(SqliteOptions::default()).unwrap();
    let tenant = Tenant::anonymous();
    let refs: Vec<_> = (0..60)
        .map(|i| {
            let text = format!("fragment {i}");
            (ref_for(&text), text)
        })
        .collect();
    let ids: Vec<_> = refs.iter().map(|r| r.0).collect();
    let count = Arc::new(AtomicU64::new(0));
    let seen = count.clone();
    store
        .conn
        .lock()
        .trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |_: TraceEvent<'_>| {
                seen.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .unwrap();
    store.put_many(&tenant, &refs, &meta()).unwrap();
    assert_eq!(store.first_unretained(&tenant, &refs).unwrap(), None);
    assert_eq!(store.touch_many(&tenant, &ids).unwrap(), 60);
    let total = count.load(Ordering::Relaxed);
    assert!(
        total <= 10,
        "{total} statements including transaction boundaries"
    );
}
