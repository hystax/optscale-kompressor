//! What every dashboard report asks of `stats.db`: how many statements it
//! issues, the SQLite VM steps they take, and how long it is over all.
//!
//! ```text
//! cargo test --release -p kompressor-stats --lib report_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The fixture is generated. Set `KOMPRESSOR_BENCH_DB=<copy of a stats.db>` to
//! measure real rows instead; the file is opened read-only and the windows end
//! at its newest proxy row. Set `KOMPRESSOR_BENCH_SQL=1` to list each report's
//! statements with their run counts and time, and `KOMPRESSOR_BENCH_WINDOW=7d`
//! to measure one window of the three.
//!
//! As in `query_bench`, compare digests before comparing cost: a report whose
//! digest changed gives a different answer. Digests are taken over numbers rounded
//! to nine significant digits, so summing in another order is not a difference.

use crate::context::{PrefixObservation, ProxyTiming, RunContext};
use crate::dashboards::{StoredRef, TrendBucket};
use crate::health::Runtime;
use crate::history::HistoryFilter;
use crate::quality::QualityRuntime;
use crate::query_bench::{DAY, Fixture, T0, header, opt, proxy, retrieval};
use crate::{Event, StatsError, StatsReader, StatsWriter};
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RUNS: usize = 7;

/// A report slower than this is timed once and its VM steps are not counted:
/// the point is made.
const TOO_SLOW: Duration = Duration::from_secs(2);

fn digest(value: &impl serde::Serialize) -> u64 {
    fn round(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Number(n) if !(n.is_i64() || n.is_u64()) => {
                *value = format!("{:.8e}", n.as_f64().unwrap()).into();
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(round),
            serde_json::Value::Object(map) => map.values_mut().for_each(round),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(value).unwrap();
    round(&mut value);
    crate::query_bench::digest(&value)
}

type Report = Box<dyn Fn(&StatsReader) -> Result<u64, StatsError>>;

/// `days` days for one tenant, shaped like an agent's traffic: conversations
/// of 25 turns, a run context of a few kilobytes shared by a run, timing and
/// prefix observations on every row, a ping every tenth row.
fn agent_traffic(writer: &mut StatsWriter, days: i64, per_day: usize) {
    let settings = serde_json::json!({
        "engine": {"mode": "recoverable", "notes": "x".repeat(2_000)},
        "proxy": {"compress": true},
    });
    for day in 0..days {
        let mut batch = Vec::new();
        for i in 0..per_day {
            let time = T0 + day * DAY + i as i64 * DAY / per_day as i64;
            let id = format!("d{day}-r{i}");
            let conversation = format!("{:016x}", (day as usize * 1_000 + i / 25) as u64);
            let context = RunContext {
                build_version: format!("2.{}.0", day / 7),
                config_fingerprint: "fingerprint".into(),
                experiment_id: None,
                run_id: format!("run-{day}"),
                settings: settings.clone(),
            };
            let ping = i % 10 == 9;
            if !ping {
                let Event::Optimization(mut e) = opt(time, "t", &id, i % 5, 0) else {
                    unreachable!()
                };
                e.context = Some(context.clone());
                e.messages_total = (i % 25) as u32 * 2 + 1;
                e.messages_compressed = 1;
                e.content_types = [("json".to_string(), 2), ("log".to_string(), 1)].into();
                e.skipped_by_reason = [("frozen".to_string(), 5), ("opaque".to_string(), 1)].into();
                e.skipped_tokens_by_reason = [("frozen".to_string(), 900)].into();
                batch.push(Event::Optimization(e));
            }
            let Event::ProxyRequest(mut p) =
                proxy(time + 5, "t", &id, "https://h.invalid", &conversation)
            else {
                unreachable!()
            };
            p.context = Some(context);
            p.keep_warm = ping;
            p.status = Some(if i % 97 == 0 { 503 } else { 200 });
            // Every 40th turn finds its prefix gone.
            p.cache_read_tokens = Some(if i % 40 == 0 { 0 } else { 40_000 });
            p.cache_write_tokens = Some(3_000);
            p.upstream_ms = Some(10.0 + (i % 50) as f64);
            p.total_ms = Some(100.0 + (i % 333) as f64);
            let mut timing = ProxyTiming::default();
            timing.record_attempt(10.0, 12.0, Some(200), false);
            p.timing = Some(timing);
            p.prefix = Some(PrefixObservation {
                compared: i % 25 != 0,
                drift_in: u8::from(i % 40 == 0),
                body_bytes: 200_000,
                tools_bytes: 40_000,
                tools_count: 30,
                messages_bytes: 150_000,
                messages_count: (i % 25) as u32 * 2 + 1,
                text_bytes: 90_000,
                ..Default::default()
            });
            batch.push(Event::ProxyRequest(p));
            if i % 8 == 0 {
                batch.push(retrieval(time + 6, "t", &id, &format!("k_{:012}", i % 60)));
            }
        }
        writer.write_batch(&batch).unwrap();
    }
}

/// The database measured, its tenant and its newest moment.
struct Subject {
    _fixture: Option<Fixture>,
    path: PathBuf,
    tenant: String,
    now: i64,
}

fn subject() -> Subject {
    if let Some(path) = std::env::var_os("KOMPRESSOR_BENCH_DB").map(PathBuf::from) {
        let reader = StatsReader::open(&path).unwrap();
        let (tenant, now) = reader
            .conn
            .query_row(
                "SELECT tenant, MAX(time_ms) FROM proxy_requests
                 GROUP BY tenant ORDER BY COUNT(*) DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        return Subject {
            _fixture: None,
            path,
            tenant,
            now,
        };
    }
    // Sixty days, the older thirty of them archived.
    let fixture = Fixture::build(|w| {
        agent_traffic(w, 60, 700);
        w.maintain(T0 + 30 * DAY).unwrap();
    });
    Subject {
        path: fixture.path().to_path_buf(),
        _fixture: Some(fixture),
        tenant: "t".into(),
        now: T0 + 60 * DAY - 1,
    }
}

/// Every dashboard and `kompressor stats` report over `[from, to)`.
fn reports(tenant: &str, from: i64, to: i64) -> Vec<(&'static str, Report)> {
    let store: Arc<Vec<StoredRef>> = Arc::new(Vec::new());
    macro_rules! report {
        ($name:literal, |$r:ident, $t:ident| $call:expr) => {{
            let tenant = tenant.to_string();
            let run: Report = Box::new(move |$r: &StatsReader| {
                let $t = tenant.as_str();
                Ok(digest(&$call?))
            });
            ($name, run)
        }};
    }
    let runtime = Runtime {
        now_ms: to,
        stats_dropped: 0,
        inflight_limit: 8,
        inflight_free: 8,
        store_max_bytes: 1 << 30,
        backup: Default::default(),
    };
    let quality = QualityRuntime {
        now_ms: to,
        stats_dropped: 0,
        retention_days: 90,
    };
    let census = store.clone();
    vec![
        report!("live", |r, t| r.live(t, from, to, 25)),
        report!("health", |r, t| r
            .health(t, from, to, &census, false, &runtime)),
        report!("trends", |r, t| r.trends(t, from, to, TrendBucket::Day)),
        report!("compare", |r, t| r.compare_history(
            t,
            (from, to),
            (from - (to - from), from),
            &HistoryFilter::default()
        )),
        report!("cache", |r, t| r.cache(t, from, to, 50, None)),
        report!("cache-loss", |r, t| r.compression_cache(t, from, to, 50)),
        report!("keepwarm", |r, t| r.keep_warm(t, from, to, 50)),
        report!("prefix", |r, t| r.prefix(t, from, to)),
        report!("advisor", |r, t| r.advisor(t, from, to)),
        report!("analysis", |r, t| r.analysis(t, from, to, None)),
        report!("analysis+conversation", |r, t| {
            let busiest: String = r.conn.query_row(
                "SELECT conversation FROM proxy_requests
                 WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3 AND conversation IS NOT NULL
                 GROUP BY 1 ORDER BY COUNT(*) DESC, 1 LIMIT 1",
                (t, from, to),
                |row| row.get(0),
            )?;
            r.analysis(t, from, to, Some(&busiest))
        }),
        report!("retrievals", |r, t| r.retrieval_analysis(t, from, to)),
        report!("latency", |r, t| r.latency_analysis(t, from, to)),
        report!("upstream", |r, t| r.upstream_health(t, from, to)),
        report!("traffic", |r, t| r.traffic(t, from, to)),
        report!("engine", |r, t| r.engine(t, from, to)),
        report!("yield", |r, t| r
            .compression_yield(t, from, to, &store, false)),
        report!("quality", |r, t| r.quality(t, from, to, &quality)),
        report!("models", |r, t| r.models(t, from, to)),
        report!("activity", |r, t| r.activity(t, from, to)),
        report!("cohorts", |r, t| r.cohorts(t, from, to)),
        report!("context-growth", |r, t| r.context_growth(t, from, to)),
        report!("missed-savings", |r, t| r.missed_savings(t, from, to)),
        report!("tool-overhead", |r, t| r.tool_overhead(t, from, to)),
        report!("summary", |r, t| r.summary(t, from, to)),
        report!("skips", |r, t| r.skips(t, from, to)),
    ]
}

/// Statements a run of `report` issues: text, times run, time spent.
fn statements(reader: &mut StatsReader, report: &Report) -> Vec<(String, u64, Duration)> {
    let seen: Arc<Mutex<HashMap<String, (u64, Duration)>>> = Arc::default();
    let sink = seen.clone();
    reader
        .conn
        .trace_v2(
            TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(move |event: TraceEvent<'_>| {
                if let TraceEvent::Profile(stmt, took) = event {
                    let mut seen = sink.lock().unwrap();
                    let slot = seen.entry(stmt.sql().into_owned()).or_default();
                    slot.0 += 1;
                    slot.1 += took;
                }
            }),
        )
        .unwrap();
    report(reader).unwrap();
    reader
        .conn
        .trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    let mut out: Vec<_> = seen
        .lock()
        .unwrap()
        .drain()
        .filter(|(sql, _)| !matches!(sql.as_str(), "BEGIN DEFERRED" | "COMMIT" | "ROLLBACK"))
        .map(|(sql, (runs, took))| (sql, runs, took))
        .collect();
    out.sort_by_key(|(_, _, took)| std::cmp::Reverse(*took));
    out
}

fn vm_steps(reader: &mut StatsReader, report: &Report) -> u64 {
    let steps = Arc::new(AtomicU64::new(0));
    let counter = steps.clone();
    reader
        .conn
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    report(reader).unwrap();
    reader
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    steps.load(Ordering::Relaxed)
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_reports() {
    header();
    let subject = subject();
    let list_sql = std::env::var("KOMPRESSOR_BENCH_SQL").is_ok_and(|v| v == "1");
    let only = std::env::var("KOMPRESSOR_BENCH_WINDOW").ok();
    for (label, span) in [("24h", DAY), ("7d", 7 * DAY), ("30d", 30 * DAY)] {
        if only.as_deref().is_some_and(|only| only != label) {
            continue;
        }
        for (name, report) in reports(&subject.tenant, subject.now + 1 - span, subject.now + 1) {
            // One reader for the lot, as the server's pool keeps one.
            let mut reader = StatsReader::open(&subject.path).unwrap();
            let started = Instant::now();
            let expected = report(&reader).unwrap();
            let first = started.elapsed();
            if first > TOO_SLOW {
                println!(
                    "REPORT {label:<4} {name:<22} stmts=    - vm_steps=          - p50_us={0:>8} min_us={0:>8} digest={expected:016x}",
                    first.as_micros()
                );
                continue;
            }
            let mut times: Vec<u128> = (0..RUNS)
                .map(|_| {
                    let started = Instant::now();
                    let got = report(&reader).unwrap();
                    let took = started.elapsed().as_micros();
                    assert_eq!(got, expected, "{name}: result changed between runs");
                    took
                })
                .collect();
            times.sort_unstable();
            let issued = statements(&mut reader, &report);
            let steps = vm_steps(&mut reader, &report);
            println!(
                "REPORT {label:<4} {name:<22} stmts={:>5} vm_steps={steps:>11} p50_us={:>8} min_us={:>8} digest={expected:016x}",
                issued.iter().map(|(_, runs, _)| runs).sum::<u64>(),
                times[RUNS / 2],
                times[0],
            );
            if list_sql {
                for (sql, runs, took) in issued.iter().take(8) {
                    let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                    let sql: String = sql.chars().take(150).collect();
                    println!("    {runs:>5}x {:>8}us  {sql}", took.as_micros());
                }
            }
        }
    }
}

/// What filing events costs: a batch is what the writer commits every 100 ms.
#[test]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
fn bench_write() {
    header();
    let mut times = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        drop(Fixture::build(|w| agent_traffic(w, 20, 700)));
        times.push(started.elapsed().as_micros());
    }
    times.sort_unstable();
    println!("WRITE 14000 requests in 20 batches: p50_us={}", times[2]);
}

/// `days` days of [`agent_traffic`], none of it archived.
fn small(days: i64, per_day: usize) -> Fixture {
    Fixture::build(|w| agent_traffic(w, days, per_day))
}

/// The statements each report issues must not grow with what it covers: that
/// is a query in a loop. `compare` is left out because archived days are read
/// one key at a time on purpose (see `history_spans`).
#[test]
fn no_report_issues_a_statement_per_row_or_per_period() {
    let (short, long) = (small(2, 50), small(6, 100));
    let counts = |fixture: &Fixture, days: i64| -> Vec<(&'static str, u64)> {
        reports("t", T0, T0 + days * DAY)
            .iter()
            .map(|(name, report)| {
                let issued = statements(&mut fixture.reader(), report);
                (*name, issued.iter().map(|(_, runs, _)| runs).sum())
            })
            .collect()
    };
    assert_eq!(counts(&short, 2), counts(&long, 6));
}

/// Four times the traffic is about four times the work, on a database without
/// planner statistics, which every installation is until it is optimized. A
/// lookup planned onto the (tenant, time) index makes it sixteen.
#[test]
fn no_report_rereads_the_window_for_every_row() {
    let (one, four) = (small(1, 200), small(1, 800));
    let list = reports("t", T0, T0 + DAY);
    for (name, report) in &list {
        let small = vm_steps(&mut one.reader(), report);
        let large = vm_steps(&mut four.reader(), report);
        assert!(
            large < small * 7,
            "{name}: {small} steps for 200 requests, {large} for 800"
        );
    }
}

/// A trend read in one pass says what a query per period said, over raw days,
/// archived days and the day that is still running.
#[test]
fn a_trend_is_the_history_of_each_of_its_periods() {
    let fixture = Fixture::build(|w| {
        agent_traffic(w, 12, 60);
        w.maintain(T0 + 5 * DAY).unwrap();
    });
    let reader = fixture.reader();
    let end = T0 + 11 * DAY + DAY / 2;
    let filter = HistoryFilter::default();
    for bucket in [TrendBucket::Day, TrendBucket::Week, TrendBucket::Month] {
        let trend = reader.trends("t", T0, end, bucket).unwrap();
        assert!(trend.points.len() > usize::from(bucket != TrendBucket::Month));
        for point in trend.points.iter().chain([&trend.totals]) {
            let alone = reader
                .history("t", point.from_ms, point.to_ms, &filter)
                .unwrap();
            assert_eq!(digest(&point.metrics), digest(&alone.metrics));
            assert_eq!(point.conversations, alone.conversations);
            assert_eq!(
                point.archived_partial_days_omitted,
                alone.archived_partial_days_omitted
            );
        }
        let requests: u64 = trend.points.iter().map(|p| p.metrics.client_requests).sum();
        assert_eq!(requests, trend.totals.metrics.client_requests);
        assert!(requests > 0);
    }
}

/// The live snapshot fills its panels from one pass; each must agree with the
/// report that answers the same question alone.
#[test]
fn the_live_panels_agree_with_the_reports_they_summarise() {
    let fixture = Fixture::build(|w| {
        agent_traffic(w, 1, 120);
        // A retry on a second host, another tenant reusing an id, a request
        // compressed for two providers, and work from another surface.
        let mut other = opt(T0 + 9, "t", "api-only", 2, 0);
        if let Event::Optimization(e) = &mut other {
            e.surface = crate::Surface::Api;
        }
        w.write_batch(&[
            proxy(T0 + 50, "t", "d0-r1", "https://second.invalid", "c"),
            proxy(T0 + 51, "other", "d0-r1", "https://not-ours.invalid", "c"),
            opt(T0 + 52, "t", "d0-r1", 3, 0),
            other,
        ])
        .unwrap();
    });
    let reader = fixture.reader();
    let (from, to) = (T0, T0 + DAY);
    let live = reader.live("t", from, to, 200).unwrap();
    let summary = reader.summary("t", from, to).unwrap();
    assert_eq!(
        digest(&live.by_provider),
        digest(&reader.by_provider("t", from, to).unwrap())
    );
    assert!(live.by_provider.iter().any(|p| p.hosts.len() == 2));
    assert_eq!(
        digest(&live.by_type),
        digest(&reader.by_type("t", from, to).unwrap())
    );
    assert_eq!(live.totals.compressions, summary.requests);
    assert_eq!(live.totals.saved_net, summary.saved_net);
    assert_eq!(live.totals.messages_total, summary.messages_total);
    let skips = reader.skips("t", from, to).unwrap();
    for reason in &live.skipped_by_reason {
        let same = skips.reasons.iter().find(|r| r.reason == reason.reason);
        assert_eq!(same.map(|r| r.messages), Some(reason.messages));
    }
    assert_eq!(live.skipped_by_reason.len(), skips.reasons.len());
    assert!(live.recent.iter().any(|r| r.surface == "api"));
    // The request with two compressions is listed with the sum of both.
    let twice = live.recent.iter().find(|r| r.request_id == "d0-r1");
    assert_eq!(twice.map(|r| r.tokens_in), Some(2_000));
}
