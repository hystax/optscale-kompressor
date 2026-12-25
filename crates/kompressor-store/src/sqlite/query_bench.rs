//! Repeatable query benchmarks for `refs.db` (docs/FUNCTIONAL_REVIEW.md,
//! Tier 2.3, 2.5 and 3.4). The `stats.db` counterpart, and the method, are in
//! `kompressor-stats/src/query_bench.rs`.
//!
//! ```text
//! cargo test --release -p kompressor-store --lib query_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each line reports SQLite VM steps (every instruction, through a progress
//! callback), peak resident memory (Linux, reset per call), wall-clock p50/p95
//! over fresh copies of the fixture, and a digest of the result to compare
//! before comparing cost. Set `KOMPRESSOR_BENCH_ANALYZE=1` to run `ANALYZE`
//! on each fixture first.

use super::*;
use crate::RefStore;
use crate::browse::RefBrowse;
use crate::browse::{BrowseOrder, BrowseQuery};
use crate::clock::ManualClock;
use crate::types::{Lookup, PutMeta, Tenant};
use kompressor_engine::refs::RefId;
use kompressor_engine::refs::ref_for;
use rusqlite::{Connection, params};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64 as Counter, Ordering};
use std::time::Instant;

const NOW: u64 = 1_000_000;

fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn peak_kib() -> i64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(-1)
}

fn digest(value: &str) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

fn percentile(mut v: Vec<u128>, p: f64) -> u128 {
    v.sort_unstable();
    v[((v.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(v.len() - 1)]
}

struct Fixture {
    _dir: tempfile::TempDir,
    base: PathBuf,
    runs: Counter,
}

impl Fixture {
    /// `rows` refs over two tenants, each with a `size`-byte fragment, keyed
    /// in handle order; `expired(i)` says which have run out at [`NOW`].
    fn build(rows: usize, size: usize, expired: impl Fn(usize) -> bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.db");
        {
            let store = SqliteRefStore::open(&base).unwrap();
            let mut conn = store.conn.lock();
            let tx = conn.transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO refs (tenant, ref, fragment, bytes, kind, request_id,
                            created_at, last_accessed, ttl_seconds, max_lifetime)
                         VALUES (?1, ?2, ?3, ?4, 'log', ?5, ?6, ?6, 3600, 86400)",
                    )
                    .unwrap();
                let mut ids: Vec<(String, usize)> = (0..rows)
                    .map(|i| (ref_for(&format!("payload {i}")).body().to_owned(), i))
                    .collect();
                ids.sort();
                for (rank, (id, i)) in ids.iter().enumerate() {
                    let word = if *i % 20 == 0 { "needle" } else { "hay" };
                    let mut text = format!("line {i} {word} ");
                    while text.len() < size {
                        text.push_str("lorem ipsum dolor sit amet ");
                    }
                    text.truncate(size);
                    let at = if expired(rank) {
                        NOW - 7200
                    } else {
                        NOW - 60 - (*i as u64 % 1000)
                    };
                    insert
                        .execute(params![
                            if *i % 2 == 0 { "a" } else { "b" },
                            id,
                            text.as_bytes(),
                            size as i64,
                            format!("req-{}", i / 10),
                            at as i64
                        ])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
            if std::env::var("KOMPRESSOR_BENCH_ANALYZE").is_ok_and(|v| v == "1") {
                conn.execute_batch("ANALYZE").unwrap();
            }
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        }
        Fixture {
            _dir: dir,
            base,
            runs: Counter::new(0),
        }
    }

    fn open(&self, copy: bool) -> SqliteRefStore {
        let path = if copy {
            let n = self.runs.fetch_add(1, Ordering::Relaxed);
            let path = self.base.with_file_name(format!("run-{n}.db"));
            std::fs::copy(&self.base, &path).unwrap();
            path
        } else {
            self.base.clone()
        };
        SqliteRefStore::open_with(
            path,
            SqliteOptions {
                clock: ManualClock::at(NOW).clock(),
                max_bytes: None,
            },
        )
        .unwrap()
    }
}

/// Measure `op` on the main connection and on the browse connection, so the
/// count holds whichever one the operation reads.
fn measure(fixture: &Fixture, copy: bool, runs: usize, op: impl Fn(&SqliteRefStore) -> String) {
    let store = fixture.open(copy);
    let steps = Arc::new(Counter::new(0));
    for conn in std::iter::once(&store.conn).chain(store.browse_conn.as_ref()) {
        let counter = steps.clone();
        conn.lock()
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
    }
    reset_peak();
    let result = op(&store);
    let peak = peak_kib();
    drop(store);
    let mut times = Vec::new();
    for _ in 0..runs {
        let store = fixture.open(copy);
        let started = Instant::now();
        let again = op(&store);
        times.push(started.elapsed().as_micros());
        assert_eq!(again, result, "result changed between runs");
    }
    let name = result.split('|').next().unwrap_or("").to_owned();
    println!(
        "BENCH {name:<44} vm_steps={:>12} peak_kib={peak:>7} p50_us={:>9} p95_us={:>9} digest={:016x}",
        steps.load(Ordering::Relaxed),
        percentile(times.clone(), 0.5),
        percentile(times, 0.95),
        digest(&result)
    );
}

fn header() {
    let version: String = Connection::open_in_memory()
        .unwrap()
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .unwrap();
    let analyze = std::env::var("KOMPRESSOR_BENCH_ANALYZE").is_ok_and(|v| v == "1");
    println!("BENCH sqlite={version} analyze={analyze}");
}

fn purged(name: &str, store: &SqliteRefStore) -> String {
    let removed = store.purge_expired(NOW).unwrap();
    let conn = store.conn.lock();
    let (left, bytes): (i64, i64) = conn
        .query_row(
            "SELECT count(*), coalesce(sum(bytes),0) FROM refs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    format!("{name}|{removed}|{left}|{bytes}")
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_purge() {
    header();
    // 200,000 rows; the last quarter in key order has expired, so every
    // 5,000-row batch has 150,000 live rows in front of it.
    let tail = Fixture::build(200_000, 200, |rank| rank >= 150_000);
    measure(&tail, true, 3, |s| {
        purged("purge 200k, 50k expired at key end", s)
    });
    // The same count, interleaved: one row in four.
    let spread = Fixture::build(200_000, 200, |rank| rank % 4 == 3);
    measure(&spread, true, 3, |s| {
        purged("purge 200k, 50k expired interleaved", s)
    });
    // Steady state: nothing to do.
    let none = Fixture::build(200_000, 200, |_| false);
    measure(&none, true, 3, |s| purged("purge 200k, none expired", s));
}

fn browsed(name: &str, store: &SqliteRefStore, query: &BrowseQuery) -> String {
    let page = store.browse(&Tenant::new("a"), query).unwrap();
    let mut out = format!("{name}|{}|{:?}", page.total, page.kinds);
    for e in &page.entries {
        out.push_str(&format!(
            "|{}:{}:{}:{}",
            e.id.body(),
            e.preview_start,
            e.truncated,
            e.preview
        ));
    }
    out
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_browse() {
    header();
    // 50,000 refs of 2 KiB over two tenants; one in twenty holds "needle".
    let fixture = Fixture::build(50_000, 2048, |rank| rank % 10 == 9);
    let page = |order, offset, search: Option<&str>| BrowseQuery {
        search: search.map(str::to_owned),
        order,
        offset,
        limit: 50,
        ..BrowseQuery::default()
    };
    for (name, query) in [
        (
            "browse newest, first page",
            page(BrowseOrder::Newest, 0, None),
        ),
        (
            "browse newest, offset 20000",
            page(BrowseOrder::Newest, 20_000, None),
        ),
        (
            "browse largest, first page",
            page(BrowseOrder::Largest, 0, None),
        ),
        (
            "browse search, first page",
            page(BrowseOrder::Newest, 0, Some("needle")),
        ),
        (
            "browse search, offset 1000",
            page(BrowseOrder::Newest, 1_000, Some("needle")),
        ),
        (
            "browse search, no match",
            page(BrowseOrder::Newest, 0, Some("absent")),
        ),
    ] {
        measure(&fixture, false, 5, |s| browsed(name, s, &query));
    }
}

/// What a request pays to check that what it elided can be fetched back: 60
/// fragments of 8 KiB, one lookup each as before and in one batch as now.
#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_retained() {
    header();
    let fixture = Fixture::build(2_000, 200, |_| false);
    let store = fixture.open(true);
    let tenant = Tenant::new("a");
    let refs: Vec<(RefId, String)> = (0..60)
        .map(|i| {
            let fragment = format!("{i} {}", "lorem ipsum ".repeat(680));
            (ref_for(&fragment), fragment)
        })
        .collect();
    let meta = PutMeta::new(kompressor_engine::types::Kind::Log);
    store.put_many(&tenant, &refs, &meta).unwrap();
    let each = || {
        for (id, fragment) in &refs {
            let Lookup::Hit(record) = store.verify(&tenant, id).unwrap() else {
                panic!("{id} is gone");
            };
            assert_eq!(record.fragment.len(), fragment.len());
        }
    };
    let batch = || assert_eq!(store.first_unretained(&tenant, &refs).unwrap(), None);
    for (name, run) in [("one by one", &each as &dyn Fn()), ("batch", &batch)] {
        let mut times: Vec<u128> = (0..200)
            .map(|_| {
                let started = Instant::now();
                run();
                started.elapsed().as_micros()
            })
            .collect();
        times.sort_unstable();
        println!(
            "BENCH retained 60 x 8 KiB, {name:<12} p50_us={}",
            times[100]
        );
    }
}

/// Count traced statements separately so tracing doesn't inflate the timings.
#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture --test-threads=1"]
fn bench_request() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteRefStore::open(dir.path().join("refs.db")).unwrap();
    let tenant = Tenant::new("a");
    let meta = PutMeta::new(kompressor_engine::types::Kind::Log);
    for (n, size) in [(1, 8192), (60, 256), (60, 8192), (256, 1024)] {
        let refs: Vec<_> = (0..n)
            .map(|i| {
                let text = format!("{i:08}{}", "x".repeat(size - 8));
                (ref_for(&text), text)
            })
            .collect();
        let ids: Vec<_> = refs.iter().map(|r| r.0).collect();
        let put = || store.put_many(&tenant, &refs, &meta).unwrap();
        let verify = || assert_eq!(store.first_unretained(&tenant, &refs).unwrap(), None);
        let touch = || assert_eq!(store.touch_many(&tenant, &ids).unwrap(), n);
        for (name, run) in [
            ("put", &put as &dyn Fn()),
            ("verify", &verify),
            ("touch", &touch),
        ] {
            run();
            let count = Arc::new(Counter::new(0));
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
            run();
            store
                .conn
                .lock()
                .trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
                .unwrap();
            let times: Vec<_> = (0..101)
                .map(|_| {
                    let t = Instant::now();
                    run();
                    t.elapsed().as_nanos()
                })
                .collect();
            println!(
                "BENCH {n}x{size} {name} statements={} p50_ns={} p95_ns={}",
                count.load(Ordering::Relaxed),
                percentile(times.clone(), 0.50),
                percentile(times, 0.95)
            );
        }
    }
}
