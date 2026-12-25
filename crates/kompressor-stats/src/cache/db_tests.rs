use crate::{Event, ProxyRequestEvent, StatsConfig, StatsReader, spawn};

const T0: i64 = 1_700_000_000_000;
const MIN: i64 = 60_000;

fn event(time_ms: i64, tenant: &str, read: u32, write: u32, keep_warm: bool) -> Event {
    Event::ProxyRequest(ProxyRequestEvent {
        prefix: None,
        context: None,
        timing: None,
        time_ms,
        tenant: tenant.into(),
        request_id: format!("r{time_ms}{keep_warm}"),
        api_family: "anthropic_messages".into(),
        model: Some("claude-sonnet-5-5".into()),
        upstream: "https://api.anthropic.com".into(),
        status: Some(200),
        stream: !keep_warm,
        strip_usage: false,
        prompt_tokens: Some(5),
        completion_tokens: Some(if keep_warm { 1 } else { 40 }),
        cache_read_tokens: Some(read),
        cache_write_tokens: Some(write),
        cache_write_1h_tokens: Some(0),
        shadow_prompt_tokens: None,
        conversation: Some("00000000000000aa".into()),
        retrieve_rounds: 0,
        retrieve_tokens_injected: 0,
        upstream_ms: Some(900.0),
        total_ms: (!keep_warm).then_some(1_000.0),
        error: None,
        keep_warm,
    })
}

#[test]
fn the_report_reads_the_real_schema_one_tenant_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    let (sink, handle) = spawn(&StatsConfig::at(&path)).unwrap();
    for e in [
        event(T0, "acme", 0, 30_000, false),
        event(T0 + 4 * MIN, "acme", 30_000, 0, true),
        event(T0 + 6 * MIN, "acme", 30_000, 1_000, false),
        event(T0 + 20 * MIN, "acme", 0, 31_000, false),
        event(T0 + MIN, "other", 0, 99_000, false),
    ] {
        sink.send(e);
    }
    sink.flush().unwrap();
    let reader = StatsReader::open(&path).unwrap();
    let report = reader
        .cache("acme", T0, T0 + 60 * MIN, 10, Some("00000000000000aa"))
        .unwrap();
    assert_eq!(report.rows, 4);
    assert!(!report.truncated);
    assert_eq!(report.keep_warm.pings, 1);
    assert_eq!(report.keep_warm.warm, 1);
    assert_eq!(report.losses.ttl_expiry_events, 1);
    assert_eq!(report.losses.ttl_expiry_tokens, 31_000);
    assert_eq!(report.turns.as_ref().unwrap().len(), 4);
    assert_eq!(report.conversations.len(), 1);
    assert_eq!(report.timeline.iter().map(|p| p.pings).sum::<u64>(), 1);
    drop(reader);
    handle.shutdown().unwrap();
}
