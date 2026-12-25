//! Repeatable query benchmarks for `stats.db` (docs/FUNCTIONAL_REVIEW.md,
//! Tier 2 and Tier 3.4).
//!
//! Ignored by default: they build tens of thousands of rows. Run them alone,
//! single-threaded, because the peak-memory reading is process-wide:
//!
//! ```text
//! cargo test --release -p kompressor-stats --lib query_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each line reports SQLite VM steps (every instruction, through a progress
//! callback), the peak resident memory, wall-clock p50/p95 over several
//! runs without the callback, and a digest of the result. Compare digests
//! before comparing cost: a faster variant that changes the digest changed the
//! answer. Every fixture is generated here, in a temporary directory; nothing
//! reads a real database.
//!
//! Set `KOMPRESSOR_BENCH_KEEP=<dir>` to keep each fixture as
//! `<dir>/fixture-N.db`, in build order, for the `sqlite3` shell.
//!
//! Set `KOMPRESSOR_BENCH_ANALYZE=1` to run `ANALYZE` on every fixture first, so
//! plans can be compared with and without planner statistics.

use crate::context::RunContext;
use crate::history::HistoryFilter;
use crate::{
    Event, OptimizationEvent, ProxyRequestEvent, RetrievalEvent, StatsConfig, StatsReader,
    StatsWriter, Surface,
};
use kompressor_engine::types::Mode;
use rusqlite::{Connection, params};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub(crate) const DAY: i64 = 86_400_000;
/// A UTC midnight.
pub(crate) const T0: i64 = 1_700_006_400_000;

/// Cost of one call, measured as described in the module documentation.
#[derive(Debug)]
pub(crate) struct Sample {
    pub vm_steps: u64,
    pub peak_kib: i64,
    pub p50_us: u128,
    pub p95_us: u128,
    pub digest: u64,
}

pub(crate) fn digest(value: &impl serde::Serialize) -> u64 {
    let mut h = DefaultHasher::new();
    serde_json::to_string(value).unwrap().hash(&mut h);
    h.finish()
}

/// Reset the process's peak resident set (Linux: `clear_refs` mode 5). The
/// crate forbids `unsafe`, so SQLite's own allocator statistics are out of
/// reach; peak RSS covers SQLite and the Rust side that decodes its rows.
fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

/// Peak resident set since [`reset_peak`], in KiB, or -1 where unavailable.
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

fn percentile(mut v: Vec<u128>, p: f64) -> u128 {
    v.sort_unstable();
    v[((v.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(v.len() - 1)]
}

/// Measure `op` against a connection `open` returns. `open` runs before every
/// call, so a mutating operation can be handed a fresh copy each time.
pub(crate) fn measure<S, T: serde::Serialize>(
    runs: usize,
    mut open: impl FnMut() -> S,
    conn: impl Fn(&mut S) -> &mut Connection,
    mut op: impl FnMut(&mut S) -> T,
) -> Sample {
    let mut state = open();
    let steps = Arc::new(AtomicU64::new(0));
    let counter = steps.clone();
    conn(&mut state)
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    reset_peak();
    let result = op(&mut state);
    let peak = peak_kib();
    conn(&mut state)
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    let digest = digest(&result);
    drop(state);
    let mut times = Vec::new();
    for _ in 0..runs {
        let mut state = open();
        let started = Instant::now();
        let again = op(&mut state);
        times.push(started.elapsed().as_micros());
        assert_eq!(self::digest(&again), digest, "result changed between runs");
    }
    Sample {
        vm_steps: steps.load(Ordering::Relaxed),
        peak_kib: peak,
        p50_us: percentile(times.clone(), 0.5),
        p95_us: percentile(times, 0.95),
        digest,
    }
}

pub(crate) fn report(name: &str, s: &Sample) {
    println!(
        "BENCH {name:<44} vm_steps={:>12} peak_kib={:>7} p50_us={:>9} p95_us={:>9} digest={:016x}",
        s.vm_steps, s.peak_kib, s.p50_us, s.p95_us, s.digest
    );
}

pub(crate) fn header() {
    let version: String = Connection::open_in_memory()
        .unwrap()
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .unwrap();
    let analyze = std::env::var("KOMPRESSOR_BENCH_ANALYZE").is_ok_and(|v| v == "1");
    println!("BENCH sqlite={version} analyze={analyze}");
}

fn ctx(run: usize) -> RunContext {
    RunContext {
        build_version: "2.7.2".into(),
        config_fingerprint: "fingerprint".into(),
        experiment_id: Some("bench".into()),
        run_id: format!("run-{run}"),
        settings: serde_json::json!({"engine":{"mode":"recoverable"}}),
    }
}

pub(crate) fn opt(time: i64, tenant: &str, id: &str, provider: usize, run: usize) -> Event {
    let mut e = OptimizationEvent::new(time, tenant, id, Surface::Proxy, Mode::Recoverable);
    e.context = Some(ctx(run));
    e.model = Some(format!("model-{}", provider % 3));
    e.provider = Some(format!("provider-{provider}"));
    e.tokens_in = 1000;
    e.tokens_out = 400;
    e.outcome = Some(
        if provider == 4 {
            "discarded"
        } else {
            "compressed"
        }
        .into(),
    );
    e.engine_ms = 2.0;
    Event::Optimization(e)
}

pub(crate) fn proxy(time: i64, tenant: &str, id: &str, host: &str, conversation: &str) -> Event {
    Event::ProxyRequest(ProxyRequestEvent {
        prefix: None,
        context: None,
        timing: None,
        time_ms: time,
        tenant: tenant.into(),
        request_id: id.into(),
        api_family: "anthropic_messages".into(),
        model: Some("model-a".into()),
        upstream: host.into(),
        status: Some(200),
        stream: false,
        strip_usage: false,
        prompt_tokens: Some(100),
        completion_tokens: Some(10),
        cache_read_tokens: Some(1000),
        cache_write_tokens: Some(100),
        cache_write_1h_tokens: Some(0),
        shadow_prompt_tokens: None,
        conversation: Some(conversation.into()),
        retrieve_rounds: 1,
        retrieve_tokens_injected: 100,
        upstream_ms: Some(10.0),
        total_ms: Some(100.0),
        error: None,
        keep_warm: false,
    })
}

pub(crate) fn retrieval(time: i64, tenant: &str, id: &str, reference: &str) -> Event {
    Event::Retrieval(RetrievalEvent {
        context: None,
        time_ms: time,
        tenant: tenant.into(),
        request_id: Some(id.into()),
        surface: Surface::Proxy,
        reference: reference.into(),
        found: true,
        expired: false,
        ranged: false,
        fragment_bytes: 4000,
        fragment_chars: 4000,
        fragment_tokens: 1000,
        returned_chars: 2000,
        returned_tokens: 500,
        withheld: false,
        range_status: None,
    })
}

static KEPT: AtomicU64 = AtomicU64::new(0);

/// A database file built once and copied for every mutating run.
pub(crate) struct Fixture {
    _dir: tempfile::TempDir,
    pub base: PathBuf,
    runs: AtomicU64,
}

impl Fixture {
    pub(crate) fn build(fill: impl FnOnce(&mut StatsWriter)) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.db");
        {
            let mut writer = StatsWriter::open(&StatsConfig::at(&base)).unwrap();
            fill(&mut writer);
            if std::env::var("KOMPRESSOR_BENCH_ANALYZE").is_ok_and(|v| v == "1") {
                writer.connection().execute_batch("ANALYZE").unwrap();
            }
            writer
                .connection()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        }
        // Keep a copy for EXPLAIN QUERY PLAN in the sqlite3 shell.
        if let Ok(keep) = std::env::var("KOMPRESSOR_BENCH_KEEP") {
            let n = KEPT.fetch_add(1, Ordering::Relaxed);
            let _ = std::fs::copy(&base, Path::new(&keep).join(format!("fixture-{n}.db")));
        }
        Fixture {
            _dir: dir,
            base,
            runs: AtomicU64::new(0),
        }
    }

    /// A writable copy of the base file.
    pub(crate) fn copy(&self) -> StatsWriter {
        let n = self.runs.fetch_add(1, Ordering::Relaxed);
        let path = self.base.with_file_name(format!("run-{n}.db"));
        let _ = std::fs::remove_file(&path);
        std::fs::copy(&self.base, &path).unwrap();
        StatsWriter::open(&StatsConfig::at(&path)).unwrap()
    }

    pub(crate) fn reader(&self) -> StatsReader {
        StatsReader::open(&self.base).unwrap()
    }

    pub(crate) fn path(&self) -> &Path {
        &self.base
    }
}

/// Everything retention leaves behind, as one comparable value.
pub(crate) fn archive_state(conn: &Connection) -> Vec<String> {
    let mut out = Vec::new();
    for sql in [
        "SELECT day||tenant||mode||surface||requests||':'||tokens_in||':'||tokens_out||':'||retrievals||':'||retrieval_hits||':'||retrieved_tokens FROM daily_rollups ORDER BY 1",
        "SELECT day||tenant||requests||':'||prompt_tokens||':'||cache_read_tokens FROM daily_requests ORDER BY 1",
        "SELECT day||tenant||conversation FROM daily_conversations ORDER BY 1",
        "SELECT day_ms||tenant||dimension||metrics FROM daily_analysis ORDER BY 1",
        "SELECT count(*)||'' FROM daily_analysis_conversations",
        "SELECT (SELECT count(*) FROM optimization_events)||'/'||(SELECT count(*) FROM proxy_requests)||'/'||(SELECT count(*) FROM retrieval_events)||'/'||(SELECT count(*) FROM request_context)||'/'||(SELECT count(*) FROM request_context WHERE context IS NULL)",
    ] {
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        out.extend(rows.map(Result::unwrap));
    }
    out
}

const TENANTS: usize = 8;

/// `days` days of traffic for eight tenants: `per_day` compressions and
/// proxy rows and a quarter as many retrievals, per tenant per day.
fn traffic(writer: &mut StatsWriter, first_day: i64, days: i64, per_day: usize) {
    for day in first_day..first_day + days {
        let mut batch = Vec::new();
        for t in 0..TENANTS {
            let tenant = format!("tenant-{t}");
            for i in 0..per_day {
                let time = T0 + day * DAY + (i as i64 * DAY / per_day as i64);
                let id = format!("d{day}-r{i}");
                let conversation = format!("{:016x}", (day as usize * 31 + i / 10) as u64);
                batch.push(opt(time, &tenant, &id, i % 5, t));
                batch.push(proxy(
                    time,
                    &tenant,
                    &id,
                    &format!("https://h{}.invalid", i % 5),
                    &conversation,
                ));
                if i % 4 == 0 {
                    batch.push(retrieval(
                        time + 1,
                        &tenant,
                        &id,
                        &format!("k_{:012}", i % 7),
                    ));
                }
            }
        }
        writer.write_batch(&batch).unwrap();
    }
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_maintenance() {
    header();
    // Steady state: a month retained, one day just became eligible.
    let steady = Fixture::build(|w| traffic(w, 0, 31, 200));
    let s = measure(
        3,
        || steady.copy(),
        |w| w.connection_mut(),
        |w| {
            let counts = w.maintain(T0 + DAY).unwrap();
            (counts, archive_state(w.connection()))
        },
    );
    report("maintain steady (31d x 8t, 1d eligible)", &s);

    // A year of backlog after an upgrade, capped at 30 days per pass.
    let backlog = Fixture::build(|w| traffic(w, 0, 365, 20));
    let s = measure(
        3,
        || backlog.copy(),
        |w| w.connection_mut(),
        |w| {
            let counts = w.maintain_bounded(T0 + 365 * DAY, 30).unwrap();
            (counts, archive_state(w.connection()))
        },
    );
    report("maintain backlog (365d x 8t, cap 30)", &s);
    let s = measure(
        2,
        || backlog.copy(),
        |w| w.connection_mut(),
        |w| {
            let tx = w.connection_mut().transaction().unwrap();
            let counts = crate::retention::maintain_on(&tx, T0 + 365 * DAY, usize::MAX).unwrap();
            let state = archive_state(&tx);
            tx.commit().unwrap();
            (counts, state)
        },
    );
    report("maintain backlog unlimited (purge)", &s);
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_context_trim() {
    header();
    // 20,000 requests over 30 days, plus one request id reused on 60 days.
    let fixture = Fixture::build(|w| {
        traffic(w, 0, 30, 80);
        let mut batch = Vec::new();
        for day in 0..60 {
            let time = T0 + day * DAY + 7;
            batch.push(opt(time, "tenant-0", "long-lived", 1, 0));
            batch.push(proxy(
                time,
                "tenant-0",
                "long-lived",
                "https://h1.invalid",
                "feedfacefeedface",
            ));
        }
        w.write_batch(&batch).unwrap();
    });
    let s = measure(
        3,
        || fixture.copy(),
        |w| w.connection_mut(),
        |w| {
            let n = w.trim_contexts(T0 + 31 * DAY).unwrap();
            (n, archive_state(w.connection()))
        },
    );
    report("trim_contexts (19.2k ids, one across 60d)", &s);
}

/// The Q1 fixture from the review: 365 days x 8 tenants x 10 dimensions, with
/// 20 conversations per archived group.
fn history_fixture() -> Fixture {
    Fixture::build(|w| {
        let tx = w.connection_mut().transaction().unwrap();
        {
            let mut a = tx
                .prepare("INSERT INTO daily_analysis(day_ms,tenant,dimension,metrics) VALUES(?1,?2,?3,?4)")
                .unwrap();
            let mut c = tx
                .prepare("INSERT INTO daily_analysis_conversations(day_ms,tenant,dimension,conversation) VALUES(?1,?2,?3,?4)")
                .unwrap();
            for day in 0..365i64 {
                for t in 0..TENANTS {
                    for d in 0..10 {
                        let dim = crate::history::Dimension {
                            model: format!("model-{d}"),
                            mode: "recoverable".into(),
                            surface: "proxy".into(),
                            run_id: format!("run-{t}"),
                            ..Default::default()
                        };
                        let key = serde_json::to_string(&dim).unwrap();
                        let metrics =
                            format!(r#"{{"client_requests":{},"saved_gross":{}}}"#, d + 1, day);
                        a.execute(params![T0 + day * DAY, format!("tenant-{t}"), key, metrics])
                            .unwrap();
                        for k in 0..20 {
                            c.execute(params![
                                T0 + day * DAY,
                                format!("tenant-{t}"),
                                key,
                                format!("{:016x}", (day * 7 + k) as u64)
                            ])
                            .unwrap();
                        }
                    }
                }
            }
        }
        tx.commit().unwrap();
    })
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_history() {
    header();
    let fixture = history_fixture();
    let all = HistoryFilter::default();
    let one = HistoryFilter {
        model: Some("model-3".into()),
        ..Default::default()
    };
    for (name, from, to, filter) in [
        ("history 7d archived", T0 + 358 * DAY, T0 + 365 * DAY, &all),
        (
            "history 7d, 1ms early",
            T0 + 358 * DAY - 1,
            T0 + 365 * DAY,
            &all,
        ),
        ("history 90d archived", T0 + 275 * DAY, T0 + 365 * DAY, &all),
        (
            "history 90d, one model of ten",
            T0 + 275 * DAY,
            T0 + 365 * DAY,
            &one,
        ),
    ] {
        let s = measure(
            5,
            || fixture.reader(),
            |r| &mut r.conn,
            |r| r.history("tenant-4", from, to, filter).unwrap(),
        );
        report(name, &s);
    }
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_retrieval_analysis() {
    header();
    // 20,000 requests in one tenant's window, each compressed, proxied and
    // retrieved twice; a second tenant adds the same again outside the scope.
    let fixture = Fixture::build(|w| {
        for chunk in 0..20 {
            let mut batch = Vec::new();
            for t in ["tenant-a", "tenant-b"] {
                for i in 0..1000 {
                    let n = chunk * 1000 + i;
                    let time = T0 + n as i64 * 1000;
                    let id = format!("r{n}");
                    let conversation = format!("{:016x}", n / 25);
                    batch.push(opt(time, t, &id, n % 4, 0));
                    batch.push(proxy(time, t, &id, "https://h.invalid", &conversation));
                    batch.push(retrieval(time + 1, t, &id, &format!("k_{:012}", n % 50)));
                    batch.push(retrieval(time + 2, t, &id, &format!("k_{:012}", n % 50)));
                }
            }
            w.write_batch(&batch).unwrap();
        }
    });
    let s = measure(
        5,
        || fixture.reader(),
        |r| &mut r.conn,
        |r| r.retrieval_analysis("tenant-a", T0, T0 + DAY).unwrap(),
    );
    report("retrieval_analysis 20k requests", &s);
    let s = measure(
        5,
        || fixture.reader(),
        |r| &mut r.conn,
        |r| {
            r.retrieval_analysis("tenant-a", T0 + 2 * DAY, T0 + 3 * DAY)
                .unwrap()
        },
    );
    report("retrieval_analysis empty window", &s);
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_by_provider() {
    header();
    // Skewed tenants: "big" carries 45,000 events, "small" 5,000. One request
    // in five is retried (two proxy rows), hosts vary per provider.
    let fixture = Fixture::build(|w| {
        for chunk in 0..50 {
            let mut batch = Vec::new();
            for i in 0..1000 {
                let n = chunk * 1000 + i;
                let tenant = if n % 10 == 0 { "small" } else { "big" };
                let time = T0 + n as i64 * 1000;
                let id = format!("r{n}");
                batch.push(opt(time, tenant, &id, n % 5, 0));
                let host = format!("https://p{}-h{}.invalid", n % 5, n % 3);
                batch.push(proxy(time, tenant, &id, &host, "c"));
                if n % 5 == 0 {
                    batch.push(proxy(time + 500, tenant, &id, &host, "c"));
                }
            }
            w.write_batch(&batch).unwrap();
        }
    });
    for (name, tenant, from, to) in [
        ("by_provider big, full window", "big", T0, T0 + DAY),
        ("by_provider big, 1h window", "big", T0, T0 + 3_600_000),
        ("by_provider small, full window", "small", T0, T0 + DAY),
    ] {
        let s = measure(
            5,
            || fixture.reader(),
            |r| &mut r.conn,
            |r| r.by_provider(tenant, from, to).unwrap(),
        );
        report(name, &s);
    }
    let _ = fixture.path();
}

/// Only build the maintenance fixtures, for inspection in the `sqlite3` shell:
/// `KOMPRESSOR_BENCH_KEEP=<dir> cargo test ... query_bench::keep_fixtures -- --ignored`.
#[test]
#[ignore = "builds fixtures for KOMPRESSOR_BENCH_KEEP"]
fn keep_fixtures() {
    let _steady = Fixture::build(|w| traffic(w, 0, 31, 200));
    let _backlog = Fixture::build(|w| traffic(w, 0, 365, 20));
}

/// A selective purge of one tenant out of eight (6,200 compressions among
/// 49,600 proxy rows). Proxy rows go first, as in `purge::purge`; the
/// compressions are then deleted with the foreign key checked per row, as
/// before, or through the scoped `delete_compressions`, as now.
#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_selective_purge() {
    header();
    let fixture = Fixture::build(|w| traffic(w, 0, 31, 200));
    let remaining = |tx: &Connection| {
        ["optimization_events", "proxy_requests"].map(|table| {
            tx.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        })
    };
    let mut baseline = None;
    for scoped in [false, true] {
        let s = measure(
            3,
            || fixture.copy(),
            |w| w.connection_mut(),
            |w| {
                let tx = w.connection_mut().transaction().unwrap();
                let delete = |table: &str| -> Result<usize, crate::StatsError> {
                    Ok(tx.execute(&format!("DELETE FROM {table} WHERE tenant='tenant-3'"), [])?)
                };
                let proxies = delete("proxy_requests").unwrap();
                let compressions = if scoped {
                    crate::retention::delete_compressions(&tx, || delete("optimization_events"))
                } else {
                    delete("optimization_events")
                }
                .unwrap();
                let left = remaining(&tx);
                tx.commit().unwrap();
                (proxies, compressions, left)
            },
        );
        if let Some(expected) = baseline {
            assert_eq!(s.digest, expected, "scoped delete changed the result");
        } else {
            baseline = Some(s.digest);
        }
        let name = if scoped {
            "selective purge, scoped fk (1 of 8 tenants)"
        } else {
            "selective purge, fk per row (1 of 8 tenants)"
        };
        report(name, &s);
    }
}
