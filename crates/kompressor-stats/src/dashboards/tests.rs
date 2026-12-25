use super::engine::dominant_type;
use super::upstream::{UpstreamRow, bursts};
use super::*;

#[test]
fn the_calendar_round_trips_and_buckets_start_where_they_should() {
    for days in [-1_000, 0, 59, 60, 365, 11_016, 20_406, 20_771] {
        let (y, m, d) = civil_from_days(days);
        assert_eq!(days_from_civil(y, m, d), days);
    }
    assert_eq!(utc_date(0), "1970-01-01");
    // 2026-11-14 is a Saturday.
    let saturday = days_from_civil(2026, 11, 14) * DAY_MS + 5_000;
    assert_eq!(utc_date(TrendBucket::Week.start(saturday)), "2026-11-09");
    assert_eq!(utc_date(TrendBucket::Month.start(saturday)), "2026-11-01");
    assert_eq!(utc_date(TrendBucket::Day.start(saturday)), "2026-11-14");
    assert_eq!(
        utc_date(TrendBucket::Month.next(TrendBucket::Month.start(saturday))),
        "2026-12-01"
    );
    let december = days_from_civil(2026, 12, 3) * DAY_MS;
    assert_eq!(
        utc_date(TrendBucket::Month.next(december - 2 * DAY_MS)),
        "2027-01-01"
    );
    // Saturday the 14th to Monday the 23rd: three Monday-started weeks.
    let spans = TrendBucket::Week.spans(saturday, saturday + 9 * DAY_MS);
    assert_eq!(spans.len(), 3);
    assert_eq!(spans[0].0, TrendBucket::Week.start(saturday));
    assert_eq!(
        spans[2].1,
        saturday + 9 * DAY_MS,
        "the last span stops at `to`"
    );
    assert_eq!(TrendBucket::parse("month"), Some(TrendBucket::Month));
    assert_eq!(TrendBucket::parse("year"), None);
}

#[test]
fn the_dominant_type_is_the_one_with_most_messages() {
    assert_eq!(dominant_type(r#"{"json":3,"text":1}"#), "json");
    assert_eq!(dominant_type(r#"{"json":2,"log":2}"#), "json");
    assert_eq!(dominant_type("{}"), "none");
    assert_eq!(dominant_type("not json"), "none");
}

fn row(time_ms: i64, status: Option<i64>, upstream: &str) -> UpstreamRow {
    UpstreamRow {
        time_ms,
        request_id: format!("r{time_ms}"),
        upstream: upstream.into(),
        model: None,
        status,
        error: None,
        upstream_ms: None,
        total_ms: None,
        keep_warm: false,
        attempts: 1,
    }
}

#[test]
fn failures_close_together_make_a_burst_and_stragglers_do_not() {
    let rows = [
        row(0, Some(429), "a"),
        row(30_000, Some(429), "a"),
        row(80_000, None, "b"),
        row(500_000, Some(503), "a"),
        row(900_000, Some(503), "a"),
        row(910_000, Some(503), "a"),
    ];
    let refs: Vec<&UpstreamRow> = rows.iter().collect();
    let found = bursts(&refs);
    assert_eq!(found.len(), 1, "only the first three are a burst");
    assert_eq!(
        (found[0].from_ms, found[0].to_ms, found[0].failures),
        (0, 80_000, 3)
    );
    assert_eq!(found[0].statuses.get("429"), Some(&2));
    assert_eq!(found[0].statuses.get("none"), Some(&1));
    assert_eq!(found[0].upstreams, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn a_status_mix_counts_each_class_once() {
    let mut mix = StatusMix::default();
    for status in [Some(200), Some(429), Some(404), Some(502), None] {
        mix.add(&row(0, status, "a"));
    }
    let mut retried = row(0, Some(200), "a");
    retried.attempts = 2;
    retried.error = Some("stream cut".into());
    mix.add(&retried);
    assert_eq!(
        (
            mix.requests,
            mix.ok,
            mix.rate_limited,
            mix.client_error,
            mix.server_error,
            mix.no_status
        ),
        (6, 2, 1, 1, 1, 1)
    );
    assert_eq!((mix.failed, mix.retried), (5, 1));
}
