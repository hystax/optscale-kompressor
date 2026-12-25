use super::*;
use crate::{
    Event, OptimizationEvent, ProxyRequestEvent, RetrievalEvent, StatsConfig, StatsHandle,
    StatsSink, Surface, spawn,
};
use kompressor_engine::types::{Kind, Mode};
use tempfile::TempDir;

const T0: i64 = 1_700_000_000_000;
const MIN: i64 = 60_000;

struct Db {
    dir: TempDir,
    sink: StatsSink,
    handle: Option<StatsHandle>,
}

impl Db {
    fn new() -> Db {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (sink, handle) =
            spawn(&StatsConfig::at(dir.path().join("stats.db"))).expect("the writer starts");
        Db {
            dir,
            sink,
            handle: Some(handle),
        }
    }

    fn write(&self, events: Vec<Event>) {
        for event in events {
            self.sink.send(event);
        }
        self.sink.flush().expect("the batch commits");
    }

    fn reader(&self) -> StatsReader {
        StatsReader::open(self.dir.path().join("stats.db")).expect("opens")
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.shutdown();
        }
    }
}

fn compression(time_ms: i64, tenant: &str, id: &str, tokens_in: u32, tokens_out: u32) -> Event {
    let mut event = OptimizationEvent::new(time_ms, tenant, id, Surface::Proxy, Mode::Recoverable);
    event.tokens_in = tokens_in;
    event.tokens_out = tokens_out;
    event.messages_total = 4;
    event.messages_compressed = 1;
    event.messages_skipped = 3;
    event.refs_emitted = 2;
    event.engine_ms = 3.0;
    event.provider = Some("opencode-zen".into());
    event.model = Some("glm-5.3".into());
    event.record_type(Kind::Log, 1);
    event.skipped_by_reason.insert("protected:frozen".into(), 2);
    event.skipped_by_reason.insert("opaque".into(), 1);
    Event::Optimization(event)
}

fn proxied(time_ms: i64, tenant: &str, id: &str, status: Option<u16>, total_ms: f64) -> Event {
    Event::ProxyRequest(ProxyRequestEvent {
        prefix: None,
        context: None,
        timing: None,
        time_ms,
        tenant: tenant.into(),
        request_id: id.into(),
        // Anthropic's shape: the cache read is reported beside the fresh
        // input, not inside it.
        api_family: "anthropic_messages".into(),
        model: Some("glm-5.3".into()),
        upstream: "https://opencode.ai".into(),
        status,
        stream: true,
        strip_usage: false,
        prompt_tokens: status.map(|_| 100),
        completion_tokens: status.map(|_| 10),
        cache_read_tokens: status.map(|_| 300),
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        shadow_prompt_tokens: None,
        conversation: None,
        retrieve_rounds: 1,
        retrieve_tokens_injected: 50,
        upstream_ms: Some(total_ms - 5.0),
        total_ms: Some(total_ms),
        error: status.is_none().then(|| "connect refused".to_string()),
        keep_warm: false,
    })
}

/// OpenAI's prompt count already contains its cached part, so a prompt of
/// 1,000 with 800 read from cache is 80% cached — not 800 / 1,800, which
/// is what adding the two (right for Anthropic) reported.
#[test]
fn the_cache_read_share_is_taken_per_api_family() {
    let db = Db::new();
    let openai = |id: &str, prompt: u32, read: u32| match proxied(T0, "", id, Some(200), 10.0) {
        Event::ProxyRequest(mut event) => {
            event.api_family = "openai_chat".into();
            event.prompt_tokens = Some(prompt);
            event.cache_read_tokens = Some(read);
            Event::ProxyRequest(event)
        }
        other => other,
    };
    db.write(vec![openai("o1", 1_000, 800)]);
    let share = |db: &Db| {
        db.reader()
            .live("", T0, T0 + 60 * MIN, 10)
            .unwrap()
            .upstream
            .cache_read_share
    };
    assert!((share(&db) - 0.8).abs() < 1e-9, "{}", share(&db));

    // Mixed with an Anthropic row (100 fresh + 300 read): 1,100 of 1,400.
    db.write(vec![proxied(T0 + 1, "", "a1", Some(200), 10.0)]);
    assert!(
        (share(&db) - 1_100.0 / 1_400.0).abs() < 1e-9,
        "{}",
        share(&db)
    );
}

/// A rewrite the proxy threw away never reached the provider. It is still
/// a run — it counts, and so does what it was shown — but it saved
/// nothing, on the live page as in the views.
#[test]
fn a_discarded_rewrite_saves_nothing_on_the_live_page() {
    let db = Db::new();
    db.write(vec![
        compression(T0, "", "kept", 1_000, 400),
        compression(T0 + 1, "", "thrown", 1_000, 100),
        Event::Discarded {
            tenant: "".into(),
            request_id: "thrown".into(),
        },
    ]);
    let live = db.reader().live("", T0, T0 + 60 * MIN, 10).unwrap();
    assert_eq!(live.totals.compressions, 2);
    assert_eq!(
        (live.totals.tokens_in, live.totals.saved_gross),
        (2_000, 600)
    );
    assert_eq!(
        live.timeline.iter().map(|p| p.saved_gross).sum::<i64>(),
        600
    );
    assert_eq!(live.by_model.iter().map(|m| m.saved).sum::<i64>(), 600);
}

fn fetched(time_ms: i64, tenant: &str, id: &str, tokens: u32) -> Event {
    Event::Retrieval(RetrievalEvent {
        context: None,
        time_ms,
        tenant: tenant.into(),
        request_id: Some(id.into()),
        surface: Surface::Proxy,
        reference: "k_abc".into(),
        found: true,
        expired: false,
        ranged: false,
        fragment_bytes: u64::from(tokens) * 4,
        fragment_chars: u64::from(tokens) * 4,
        fragment_tokens: tokens,
        returned_chars: u64::from(tokens) * 4,
        returned_tokens: tokens,
        withheld: false,
        range_status: None,
    })
}

#[test]
fn the_timeline_has_about_sixty_points_and_whole_minutes_once_wide() {
    assert_eq!(bucket_for(60 * MIN), MIN, "an hour is one point a minute");
    assert_eq!(bucket_for(24 * 60 * MIN), 24 * MIN);
    assert_eq!(
        bucket_for(5 * MIN),
        5_000,
        "under a minute stays in seconds"
    );
    assert_eq!(bucket_for(10_000), 1_000, "never narrower than a second");
}

#[test]
fn a_snapshot_joins_compressions_proxy_rows_and_retrievals() {
    let db = Db::new();
    db.write(vec![
        compression(T0, "", "r1", 1_000, 200),
        proxied(T0, "", "r1", Some(200), 100.0),
        compression(T0 + MIN, "", "r2", 500, 500),
        proxied(T0 + MIN, "", "r2", Some(502), 300.0),
        proxied(T0 + 2 * MIN, "", "r3", None, 50.0),
        fetched(T0 + MIN, "", "r2", 40),
    ]);
    let live = db.reader().live("", T0, T0 + 60 * MIN, 10).unwrap();

    let t = &live.totals;
    assert_eq!(t.compressions, 2);
    assert_eq!(
        t.proxy_requests, 3,
        "a passthrough is a request with no compression"
    );
    assert_eq!(
        (t.tokens_in, t.tokens_out, t.saved_gross),
        (1_500, 700, 800)
    );
    assert_eq!(t.retrieved_tokens, 40);
    assert_eq!(t.saved_net, 760);
    assert_eq!(t.refs_emitted, 4);
    assert!((t.ratio - 800.0 / 1_500.0).abs() < 1e-9);
    assert!((t.engine_ms_avg - 3.0).abs() < 1e-9);

    let u = &live.upstream;
    assert_eq!(
        (u.requests, u.status_2xx, u.status_5xx, u.no_status),
        (3, 1, 1, 1)
    );
    assert_eq!(u.errors, 1);
    assert_eq!(
        u.with_usage, 2,
        "a request that never got an answer reported no usage"
    );
    assert_eq!((u.prompt_tokens, u.cache_read_tokens), (200, 600));
    assert!((u.cache_read_share - 600.0 / 800.0).abs() < 1e-9);
    assert_eq!(u.total_ms.samples, 3);
    assert_eq!(u.total_ms.p50, Some(100.0));
    assert_eq!(u.total_ms.max, Some(300.0));

    assert_eq!(live.by_model[0].model, "glm-5.3");
    assert_eq!(live.by_type[0].content_type, "log");
    assert_eq!(live.skipped_by_reason[0].reason, "protected:frozen");
    assert_eq!(live.skipped_by_reason[0].messages, 4);
    assert_eq!(live.retrievals.hits, 1);
}

#[test]
fn recent_lists_newest_first_with_what_was_compressed_for_each() {
    let db = Db::new();
    let mut api =
        OptimizationEvent::new(T0 + 3 * MIN, "", "api-1", Surface::Api, Mode::Recoverable);
    api.tokens_in = 50;
    api.tokens_out = 10;
    db.write(vec![
        compression(T0, "", "r1", 1_000, 200),
        proxied(T0, "", "r1", Some(200), 100.0),
        proxied(T0 + MIN, "", "r2", Some(200), 90.0),
        Event::Optimization(api),
    ]);
    let live = db.reader().live("", T0, T0 + 60 * MIN, 10).unwrap();
    let ids: Vec<&str> = live.recent.iter().map(|r| r.request_id.as_str()).collect();
    assert_eq!(ids, ["api-1", "r2", "r1"]);
    assert_eq!(live.recent[0].surface, "api");
    assert_eq!(
        live.recent[2].saved, 800,
        "the proxy row carries its compression"
    );
    assert_eq!(live.recent[1].saved, 0, "and a passthrough shows none");
    assert_eq!(live.recent[2].status, Some(200));

    let two = db.reader().live("", T0, T0 + 60 * MIN, 2).unwrap();
    assert_eq!(two.recent.len(), 2, "the limit holds across both sources");
}

#[test]
fn rates_count_only_the_trailing_window() {
    let db = Db::new();
    let now = T0 + 30 * MIN;
    db.write(vec![
        proxied(now - 30_000, "", "a", Some(200), 10.0),
        compression(now - 30_000, "", "a", 600, 0),
        proxied(now - 4 * MIN, "", "b", Some(200), 10.0),
        proxied(now - 20 * MIN, "", "c", Some(200), 10.0),
    ]);
    let live = db.reader().live("", T0, now, 0).unwrap();
    let by: std::collections::BTreeMap<&str, &RateWindow> =
        live.rates.iter().map(|r| (r.window.as_str(), r)).collect();
    assert_eq!(by["1m"].proxy_requests, 1);
    assert_eq!(by["5m"].proxy_requests, 2);
    assert_eq!(by["15m"].proxy_requests, 2, "twenty minutes ago is outside");
    assert!((by["1m"].requests_per_min - 1.0).abs() < 1e-9);
    assert!((by["1m"].saved_per_min - 600.0).abs() < 1e-9);
    assert!(live.recent.is_empty(), "a zero limit asks for no rows");
}

#[test]
fn the_timeline_is_aligned_to_the_window_and_counts_both_kinds() {
    let db = Db::new();
    db.write(vec![
        compression(T0 + 10_000, "", "a", 100, 50),
        proxied(T0 + 10_000, "", "a", Some(200), 1.0),
        proxied(T0 + 2 * MIN + 1, "", "b", Some(200), 1.0),
    ]);
    let live = db.reader().live("", T0, T0 + 60 * MIN, 0).unwrap();
    assert_eq!(live.bucket_ms, MIN);
    let points: Vec<(i64, u64, u64)> = live
        .timeline
        .iter()
        .map(|p| (p.bucket_ms - T0, p.compressions, p.proxy_requests))
        .collect();
    assert_eq!(points, [(0, 1, 1), (2 * MIN, 0, 1)]);
    assert_eq!(live.timeline[0].saved_gross, 50);
}

#[test]
fn another_tenants_traffic_is_not_in_the_snapshot() {
    let db = Db::new();
    db.write(vec![
        compression(T0, "team-a", "a", 100, 10),
        proxied(T0, "team-a", "a", Some(200), 5.0),
        compression(T0, "team-b", "b", 900, 10),
        proxied(T0, "team-b", "b", Some(500), 5.0),
    ]);
    let live = db.reader().live("team-a", T0, T0 + MIN, 10).unwrap();
    assert_eq!(live.totals.tokens_in, 100);
    assert_eq!(live.upstream.status_5xx, 0);
    assert_eq!(live.recent.len(), 1);
}

#[test]
fn percentiles_take_the_nearest_rank_the_sql_offsets_did() {
    let p = percentiles((1..=100).rev().map(f64::from).collect());
    assert_eq!(p.samples, 100);
    assert_eq!(
        (p.p50, p.p95, p.p99, p.max),
        (Some(50.0), Some(95.0), Some(99.0), Some(100.0))
    );
    let one = percentiles(vec![7.0]);
    assert_eq!((one.p50, one.max), (Some(7.0), Some(7.0)));
    assert_eq!(percentiles(Vec::new()).samples, 0);
}

#[test]
fn an_empty_window_is_zeros_not_an_error() {
    let db = Db::new();
    let live = db.reader().live("", T0, T0 + MIN, 10).unwrap();
    assert_eq!(live.totals.compressions, 0);
    assert_eq!(live.upstream.total_ms.samples, 0);
    assert_eq!(live.upstream.total_ms.p95, None);
    assert!(live.timeline.is_empty() && live.recent.is_empty());
}
