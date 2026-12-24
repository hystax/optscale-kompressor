//! What the core reports say about the rows they were given.

use std::collections::BTreeMap;

use crate::support::{DAY, DAY0, Harness, T0, optimization, proxy, retrieval, withheld};
use kompressor_engine::types::{Kind, Mode};
use kompressor_stats::*;

const HOUR: i64 = 3_600_000;

/// A rewrite the proxy threw away must stop counting as a saving — in the
/// views that answer "what did we save", while staying visible in the one
/// that answers "how often does this happen".
#[test]
fn a_discarded_rewrite_leaves_the_savings_views_but_not_the_outcome_view() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    let conn = schema::open_read_write(&path).unwrap();
    for (request, tokens_out) in [("kept", 50), ("thrown", 90)] {
        conn.execute(
            "INSERT INTO optimization_events (time_ms, tenant, request_id, surface, mode,
                    tokens_in, tokens_out, chars_in, chars_out, messages_total,
                    messages_compressed, messages_skipped, refs_emitted, ref_bytes_emitted,
                    content_types, protected_by_reason, engine_ms, outcome)
                 VALUES (1000, '', ?1, 'proxy', 'recoverable', 100, ?2, 400, 200, 1, 1, 0, 0, 0,
                    '{}', '{}', 1.0, 'compressed')",
            rusqlite::params![request, tokens_out],
        )
        .unwrap();
    }
    conn.execute(
        "UPDATE optimization_events SET outcome = 'discarded' WHERE request_id = 'thrown'",
        [],
    )
    .unwrap();

    let saved: i64 = conn
        .query_row("SELECT sum(saved_gross) FROM v_daily_savings", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(saved, 50, "only the rewrite that was actually sent counts");
    let economy: i64 = conn
        .query_row("SELECT count(*) FROM v_request_economy", [], |r| r.get(0))
        .unwrap();
    assert_eq!(economy, 1, "the discarded request has no economy to report");
    let outcomes: i64 = conn
        .query_row(
            "SELECT requests FROM v_outcomes WHERE outcome = 'discarded'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outcomes, 1, "but how often it happens stays visible");
}

#[test]
fn summary_reports_gross_retrieved_and_net() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 10_000, 2_000),
        retrieval(
            T0 + 10,
            "acme",
            Some("req-1"),
            "k_aaaaaaaaaaaa",
            true,
            1_500,
        ),
        retrieval(T0 + 20, "acme", Some("req-1"), "k_bbbbbbbbbbbb", true, 500),
    ]);

    let summary = harness.reader().summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.saved_gross, 8_000);
    assert_eq!(summary.retrieved_tokens, 2_000);
    assert_eq!(summary.saved_net, 6_000);
    assert_eq!(summary.retrievals, 2);
    assert_eq!(summary.retrieval_hits, 2);
    assert!((summary.hit_rate - 1.0).abs() < f64::EPSILON);
    assert_eq!(summary.by_mode.len(), 1);
    assert_eq!(summary.by_mode[0].mode, "recoverable");
    assert_eq!(summary.by_mode[0].saved_gross, 8_000);
    assert_eq!(summary.by_surface[0].surface, "proxy");
}

#[test]
fn net_goes_negative_when_retrieval_gives_back_more_than_compression_saved() {
    let harness = Harness::new();
    // the agent loop: one small saving, then the same fragment re-injected
    // round after round
    let mut events = vec![optimization(T0, "acme", "req-1", 8_000, 1_000)];
    for round in 0..10 {
        events.push(retrieval(
            T0 + round,
            "acme",
            Some("req-1"),
            "k_cccccccccccc",
            true,
            6_700,
        ));
    }
    harness.write(events);

    let summary = harness.reader().summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.saved_gross, 7_000);
    assert_eq!(summary.retrieved_tokens, 67_000);
    assert_eq!(summary.saved_net, -60_000);
    assert!(
        summary.saved_net < 0,
        "the reader must report a negative net"
    );
}

#[test]
fn only_a_retrieval_that_found_its_fragment_is_a_debit() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 5_000, 1_000),
        retrieval(T0 + 1, "acme", Some("req-1"), "k_dddddddddddd", true, 300),
        // a miss returns nothing, so it costs nothing
        retrieval(T0 + 2, "acme", Some("req-1"), "k_eeeeeeeeeeee", false, 900),
    ]);

    let summary = harness.reader().summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.retrievals, 2);
    assert_eq!(summary.retrieval_hits, 1);
    assert_eq!(summary.retrieved_tokens, 300);
    assert_eq!(summary.saved_net, 4_000 - 300);

    let request = harness.reader().request("acme", "req-1").unwrap().unwrap();
    assert_eq!(request.retrieved_tokens, 300);
}

#[test]
fn the_hourly_histogram_buckets_by_hour_and_sums_to_the_summary() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0 - 2 * HOUR, "acme", "req-1", 4_000, 1_000),
        optimization(T0, "acme", "req-2", 6_000, 2_000),
        retrieval(T0, "acme", Some("req-2"), "k_ffffffffffff", true, 900),
    ]);
    let reader = harness.reader();

    let rows = reader.histogram("acme", 0, i64::MAX, Bucket::Hour).unwrap();
    assert_eq!(rows.len(), 2, "two distinct hours");
    assert_eq!(rows[1].bucket_ms - rows[0].bucket_ms, 2 * HOUR);
    assert_eq!(rows[0].bucket_ms % HOUR, 0, "buckets start on the hour");
    assert!(
        rows[0].label.ends_with(":00:00Z"),
        "label: {}",
        rows[0].label
    );
    assert_eq!(rows[1].retrieved_tokens, 900);
    assert_eq!(rows[1].saved_net, 4_000 - 900);

    let summary = reader.summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.requests).sum::<u64>(),
        summary.requests
    );
    assert_eq!(
        rows.iter().map(|r| r.saved_gross).sum::<i64>(),
        summary.saved_gross
    );
    assert_eq!(
        rows.iter().map(|r| r.retrieved_tokens).sum::<i64>(),
        summary.retrieved_tokens
    );
    assert_eq!(
        rows.iter().map(|r| r.saved_net).sum::<i64>(),
        summary.saved_net
    );
}

#[test]
fn the_daily_histogram_buckets_by_day_and_sums_to_the_summary() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 4_000, 1_000),
        optimization(T0 + DAY, "acme", "req-2", 9_000, 3_000),
        retrieval(
            T0 + DAY,
            "acme",
            Some("req-2"),
            "k_gggggggggggg",
            true,
            2_000,
        ),
    ]);
    let reader = harness.reader();

    let rows = reader.histogram("acme", 0, i64::MAX, Bucket::Day).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].label, DAY0);
    assert_eq!(rows[1].bucket_ms - rows[0].bucket_ms, DAY);
    assert_eq!(rows[0].bucket_ms % DAY, 0, "buckets start at UTC midnight");

    let summary = reader.summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.saved_gross).sum::<i64>(),
        summary.saved_gross
    );
    assert_eq!(
        rows.iter().map(|r| r.saved_net).sum::<i64>(),
        summary.saved_net
    );
}

#[test]
fn the_histogram_window_excludes_its_upper_bound() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 100, 10),
        optimization(T0 + DAY, "acme", "req-2", 100, 10),
    ]);
    let reader = harness.reader();

    let rows = reader.histogram("acme", T0, T0 + DAY, Bucket::Day).unwrap();
    assert_eq!(rows.len(), 1, "the row exactly at `to_ms` is outside");
    assert_eq!(reader.summary("acme", T0, T0 + DAY).unwrap().requests, 1);
}

#[test]
fn a_bucket_before_the_epoch_floors_downwards_rather_than_towards_zero() {
    let harness = Harness::new();
    // a container that started before NTP ran stamps events in 1970
    harness.write(vec![optimization(-1, "acme", "req-1", 100, 10)]);

    let rows = harness
        .reader()
        .histogram("acme", i64::MIN / 2, i64::MAX, Bucket::Hour)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].bucket_ms, -HOUR,
        "truncation towards zero would have filed this in the bucket after it"
    );
}

#[test]
fn by_type_unfolds_the_json_content_type_map() {
    let harness = Harness::new();
    let mut first = OptimizationEvent::new(T0, "acme", "req-1", Surface::Api, Mode::Aggressive);
    first.record_type(Kind::Json, 2);
    first.record_type(Kind::Log, 1);
    let mut second =
        OptimizationEvent::new(T0 + 1, "acme", "req-2", Surface::Api, Mode::Aggressive);
    second.record_type(Kind::Json, 3);
    second.record_type(Kind::SourceCode, 1);
    harness.write(vec![first.into(), second.into()]);

    let types = harness.reader().by_type("acme", 0, i64::MAX).unwrap();
    let by_name: BTreeMap<&str, i64> = types
        .iter()
        .map(|t| (t.content_type.as_str(), t.messages))
        .collect();
    assert_eq!(by_name.get("json"), Some(&5));
    assert_eq!(by_name.get("log"), Some(&1));
    assert_eq!(by_name.get("source_code"), Some(&1));
    assert_eq!(types[0].content_type, "json", "busiest type first");
    assert!((types.iter().map(|t| t.share).sum::<f64>() - 1.0).abs() < 1e-9);
}

#[test]
fn retrievals_separates_misses_from_expiries_and_counts_ranged_reads() {
    let harness = Harness::new();
    let mut expired = match retrieval(T0, "acme", None, "k_hhhhhhhhhhhh", false, 0) {
        Event::Retrieval(e) => e,
        _ => unreachable!(),
    };
    expired.expired = true;
    let mut ranged = match retrieval(T0 + 1, "acme", None, "k_iiiiiiiiiiii", true, 120) {
        Event::Retrieval(e) => e,
        _ => unreachable!(),
    };
    ranged.ranged = true;
    harness.write(vec![
        Event::Retrieval(expired),
        Event::Retrieval(ranged),
        retrieval(T0 + 2, "acme", None, "k_iiiiiiiiiiii", true, 80),
        retrieval(T0 + 3, "acme", None, "k_jjjjjjjjjjjj", false, 0),
    ]);

    let report = harness.reader().retrievals("acme", 0, i64::MAX).unwrap();
    assert_eq!(report.retrievals, 4);
    assert_eq!(report.hits, 2);
    assert_eq!(report.misses, 2);
    assert_eq!(report.expiries, 1, "one miss was a fragment we let go");
    assert_eq!(report.ranged, 1);
    assert!((report.ranged_share - 0.25).abs() < 1e-9);
    assert!((report.hit_rate - 0.5).abs() < 1e-9);
    assert_eq!(report.retrieved_tokens, 200);
    assert_eq!(report.top_refs[0].reference, "k_iiiiiiiiiiii");
    assert_eq!(report.top_refs[0].retrievals, 2);
    assert_eq!(report.top_refs[0].returned_tokens, 200);
    assert_eq!(report.withheld, 0, "nothing was refused here");
}

/// The report that sent me looking for this printed `hits 7 (100.0%), 0
/// missed` for a connection the budget had turned away eleven times. Every
/// rate is computed over the asks that reached the store, so a refusal must
/// not enter one -- and must still be counted, or the budget is the one
/// setting with no evidence of it binding.
#[test]
fn a_withheld_ask_is_counted_without_entering_any_rate() {
    let harness = Harness::new();
    harness.write(vec![
        retrieval(T0, "acme", Some("req-1"), "k_mmmmmmmmmmmm", true, 100),
        withheld(T0 + 1, "acme", Some("req-1"), "k_nnnnnnnnnnnn"),
        withheld(T0 + 2, "acme", Some("req-1"), "k_nnnnnnnnnnnn"),
        withheld(T0 + 3, "acme", Some("req-1"), "k_oooooooooooo"),
    ]);

    let report = harness.reader().retrievals("acme", 0, i64::MAX).unwrap();
    assert_eq!(report.retrievals, 1, "three asks never reached the store");
    assert_eq!(report.hits, 1);
    assert_eq!(
        report.misses, 0,
        "a refusal is not the store failing to answer"
    );
    assert_eq!(report.expiries, 0);
    assert!(
        (report.hit_rate - 1.0).abs() < 1e-9,
        "the one ask that was served did hit, and the rate says so"
    );
    assert_eq!(report.withheld, 3, "and the refusals are still counted");

    // Per handle, so an operator can see which fragments the budget keeps
    // turning away. `k_nnnn` was never served and would otherwise not
    // appear at all.
    let refused: Vec<_> = report
        .top_refs
        .iter()
        .filter(|r| r.withheld > 0)
        .map(|r| (r.reference.as_str(), r.retrievals, r.withheld))
        .collect();
    assert_eq!(
        refused,
        vec![("k_nnnnnnnnnnnn", 0, 2), ("k_oooooooooooo", 0, 1)],
        "a handle only ever refused is still listed, with no asks against it"
    );
}

/// Retrieval feeds the net saving, and a refusal returned nothing. If it
/// ever reached that arithmetic it would debit the saving by content the
/// model never received.
#[test]
fn a_withheld_ask_debits_nothing() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 10_000, 2_000),
        withheld(T0 + 1, "acme", Some("req-1"), "k_pppppppppppp"),
    ]);
    let summary = harness.reader().summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.saved_gross, 8_000);
    assert_eq!(summary.retrieved_tokens, 0);
    assert_eq!(
        summary.saved_net, 8_000,
        "nothing came back, so nothing is owed"
    );
}

/// The reader opens read-only and never migrates, so it meets databases
/// the writer has not upgraded yet — which is every installation between
/// an upgrade and the next server restart. Selecting `withheld`
/// unconditionally made every retrieval query fail with `no such column`
/// on a v9 database. Measured on a real one before this test existed.
#[test]
fn retrievals_still_read_on_a_database_that_predates_the_withheld_column() {
    let dir = tempfile::tempdir().unwrap();
    let config = StatsConfig::at(dir.path().join("stats.db"));
    {
        let mut writer = StatsWriter::open(&config).unwrap();
        writer
            .write_batch(&[
                retrieval(T0, "acme", Some("req-1"), "k_qqqqqqqqqqqq", true, 100),
                retrieval(T0 + 1, "acme", Some("req-1"), "k_rrrrrrrrrrrr", false, 0),
            ])
            .unwrap();
        // Back to the shape a v9 database has. The view goes first: it
        // reads the column.
        writer
            .connection()
            .execute_batch(
                "DROP VIEW IF EXISTS v_retrieval_hit_rate;
                     ALTER TABLE retrieval_events DROP COLUMN withheld;
                     PRAGMA user_version = 9;",
            )
            .unwrap();
    }

    let reader = StatsReader::open(&config.path).unwrap();
    let report = reader.retrievals("acme", 0, i64::MAX).unwrap();
    assert_eq!(report.retrievals, 2, "the old rows still count");
    assert_eq!(report.hits, 1);
    assert_eq!(report.misses, 1);
    assert!((report.hit_rate - 0.5).abs() < 1e-9);
    assert_eq!(
        report.withheld, 0,
        "a database that could not record a refusal reports none, which is true"
    );
    assert_eq!(report.top_refs.len(), 2);
}

/// `by_provider` used to join `proxy_requests` on the request id alone.
/// Two proxy rows under one id (a retry, a client that reuses its
/// `x-request-id`) then counted the compression twice, and a row of the
/// same id under another tenant put that tenant's upstream in this one's
/// report.
#[test]
fn provider_coverage_counts_each_compression_once_and_names_only_its_own_hosts() {
    let harness = Harness::new();
    let other_host = match proxy(T0, "globex", "req-1") {
        Event::ProxyRequest(mut event) => {
            event.upstream = "https://globex.invalid".to_string();
            Event::ProxyRequest(event)
        }
        other => other,
    };
    harness.write(vec![
        optimization(T0, "acme", "req-1", 1_000, 400),
        proxy(T0, "acme", "req-1"),
        proxy(T0 + 1, "acme", "req-1"),
        other_host,
    ]);
    let rows = harness.reader().by_provider("acme", 0, i64::MAX).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].requests, 1,
        "one compression, however many proxy rows"
    );
    assert_eq!(
        (rows[0].tokens_in, rows[0].tokens_out, rows[0].saved),
        (1_000, 400, 600)
    );
    assert_eq!(rows[0].hosts, vec!["https://upstream.invalid".to_string()]);

    // A compression with no proxy row at all still has its line.
    harness.write(vec![optimization(T0, "solo", "s-1", 50, 40)]);
    let solo = harness.reader().by_provider("solo", 0, i64::MAX).unwrap();
    assert_eq!((solo[0].requests, solo[0].saved), (1, 10));
    assert!(solo[0].hosts.is_empty());
}

#[test]
fn provider_hosts_observe_the_window_and_preserve_commas() {
    let harness = Harness::new();
    let Event::ProxyRequest(mut inside) = proxy(T0, "acme", "same") else {
        unreachable!()
    };
    inside.upstream = "https://upstream.invalid/a,b".into();
    harness.write(vec![
        optimization(T0, "acme", "same", 100, 40),
        Event::ProxyRequest(inside),
        proxy(T0 + 1, "acme", "same"),
    ]);
    let rows = harness.reader().by_provider("acme", T0, T0 + 1).unwrap();
    assert_eq!(rows[0].hosts, ["https://upstream.invalid/a,b"]);
}

/// Design §9.4: a discarded row "still claimed the shrink" until
/// `Event::Discarded` amends it, and the savings views leave it out. The
/// reader behind `/v1/stats/summary`, the histogram, the MCP stats tool
/// and the line `kompressor wrap` prints on exit summed it regardless.
#[test]
fn a_discarded_rewrite_is_a_request_that_saved_nothing() {
    let mut harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "kept", 1_000, 400),
        optimization(T0, "acme", "thrown", 1_000, 100),
        proxy(T0, "acme", "kept"),
        proxy(T0, "acme", "thrown"),
        Event::Discarded {
            tenant: "acme".into(),
            request_id: "thrown".into(),
        },
    ]);
    let reader = harness.reader();
    let summary = reader.summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.requests, 2, "it is still a run");
    assert_eq!(summary.saved_gross, 600);
    assert_eq!(summary.saved_net, 600);
    assert_eq!(
        summary.by_mode.iter().map(|m| m.saved_gross).sum::<i64>(),
        600
    );

    let histogram = reader.histogram("acme", 0, i64::MAX, Bucket::Day).unwrap();
    assert_eq!(histogram.iter().map(|r| r.requests).sum::<u64>(), 2);
    assert_eq!(histogram.iter().map(|r| r.saved_gross).sum::<i64>(), 600);

    assert_eq!(reader.session_since(0).unwrap().saved_gross, 600);
    assert_eq!(
        reader.by_provider("acme", 0, i64::MAX).unwrap()[0].saved,
        600
    );
    let one = reader
        .request("acme", "thrown")
        .unwrap()
        .expect("the request");
    assert_eq!(one.saved_gross, 0);
    drop(reader);
    harness.shutdown();
}

#[test]
fn a_replayed_fragment_is_charged_to_the_saving_and_is_not_a_retrieval() {
    let mut harness = Harness::new();
    let replayed = |tenant: &str, tokens| Event::Replayed {
        tenant: tenant.into(),
        request_id: "turn".into(),
        tokens,
        chars: u64::from(tokens) * 4,
    };
    harness.write(vec![
        optimization(T0, "acme", "turn", 1_000, 400),
        optimization(T0, "globex", "turn", 1_000, 400),
        replayed("acme", 250),
        // A reused request id amends the newest row only.
        optimization(T0 + 1, "acme", "turn", 1_000, 400),
        replayed("acme", 700),
        replayed("nobody", 9_999),
    ]);
    let reader = harness.reader();
    let summary = reader.summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(summary.saved_net, 600 - 250 + 600 - 700);
    assert_eq!(summary.retrieved_tokens, 0, "nothing was fetched");
    assert_eq!(summary.requests, 2);
    assert_eq!(
        reader.summary("globex", 0, i64::MAX).unwrap().saved_net,
        600
    );
    drop(reader);
    harness.shutdown();
}

#[test]
fn every_query_isolates_tenants() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 10_000, 2_000),
        retrieval(T0, "acme", Some("req-1"), "k_kkkkkkkkkkkk", true, 100),
        proxy(T0, "acme", "req-1"),
        optimization(T0, "globex", "req-1", 500, 400),
        retrieval(T0, "globex", Some("req-1"), "k_llllllllllll", true, 7_000),
        proxy(T0, "globex", "req-1"),
    ]);
    let reader = harness.reader();

    let acme = reader.summary("acme", 0, i64::MAX).unwrap();
    assert_eq!(acme.requests, 1);
    assert_eq!(acme.saved_gross, 8_000);
    assert_eq!(acme.retrieved_tokens, 100);

    let globex = reader.summary("globex", 0, i64::MAX).unwrap();
    assert_eq!(globex.saved_gross, 100);
    assert_eq!(globex.saved_net, 100 - 7_000);

    assert_eq!(
        reader
            .histogram("acme", 0, i64::MAX, Bucket::Day)
            .unwrap()
            .iter()
            .map(|r| r.saved_gross)
            .sum::<i64>(),
        8_000
    );
    assert_eq!(
        reader.by_type("globex", 0, i64::MAX).unwrap()[0].messages,
        1
    );
    assert_eq!(reader.retrievals("acme", 0, i64::MAX).unwrap().hits, 1);
    assert_eq!(
        reader.retrievals("acme", 0, i64::MAX).unwrap().top_refs[0].reference,
        "k_kkkkkkkkkkkk"
    );

    // the same request id under two tenants must not blend
    let acme_request = reader.request("acme", "req-1").unwrap().unwrap();
    assert_eq!(acme_request.saved_gross, 8_000);
    assert_eq!(acme_request.retrieved_tokens, 100);
    assert!(reader.request("initech", "req-1").unwrap().is_none());
}

#[test]
fn request_joins_optimization_retrieval_and_proxy_rows_on_request_id() {
    let harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "req-1", 12_000, 4_000),
        // the agent loop compresses the same request again next round
        optimization(T0 + 50, "acme", "req-1", 13_000, 5_000),
        retrieval(
            T0 + 60,
            "acme",
            Some("req-1"),
            "k_mmmmmmmmmmmm",
            true,
            2_500,
        ),
        retrieval(T0 + 61, "acme", Some("req-1"), "k_nnnnnnnnnnnn", false, 0),
        retrieval(
            T0 + 62,
            "acme",
            Some("req-2"),
            "k_oooooooooooo",
            true,
            9_999,
        ),
        proxy(T0, "acme", "req-1"),
    ]);

    let request = harness.reader().request("acme", "req-1").unwrap().unwrap();
    assert_eq!(request.compressions, 2);
    assert_eq!(request.saved_gross, 8_000 + 8_000);
    assert_eq!(
        request.retrieved_tokens, 2_500,
        "req-2's retrieval is not ours"
    );
    assert_eq!(request.saved_net, 13_500);
    assert_eq!(request.retrievals, 2);
    assert_eq!(request.retrieval_hits, 1);
    assert_eq!(request.mode.as_deref(), Some("recoverable"));
    assert_eq!(request.surface.as_deref(), Some("proxy"));
    assert_eq!(request.time_ms, T0);

    let proxy_row = request.proxy.expect("the proxy row joined");
    assert_eq!(proxy_row.api_family, "anthropic");
    assert_eq!(proxy_row.prompt_tokens, Some(4_200));
    assert_eq!(proxy_row.cache_read_tokens, Some(3_000));
    assert_eq!(proxy_row.retrieve_rounds, 2);
    assert!(proxy_row.stream);
    assert_eq!(proxy_row.status, Some(200));
}

#[test]
fn request_reports_a_proxied_request_that_was_never_compressed() {
    let harness = Harness::new();
    harness.write(vec![proxy(T0, "acme", "req-9")]);

    let request = harness.reader().request("acme", "req-9").unwrap().unwrap();
    assert_eq!(request.compressions, 0);
    assert_eq!(request.saved_gross, 0);
    assert!(request.mode.is_none());
    assert!(request.proxy.is_some());
    assert!(
        harness
            .reader()
            .request("acme", "nothing")
            .unwrap()
            .is_none(),
        "an id no table has ever seen is None, not a zero row"
    );
}

#[test]
fn protected_ref_events_record_the_handles_and_their_count() {
    let harness = Harness::new();
    harness.write(vec![Event::ProtectedRefs(ProtectedRefEvent {
        time_ms: T0,
        tenant: "acme".to_string(),
        request_id: Some("req-1".to_string()),
        refs: vec!["k_pppppppppppp".to_string(), "k_qqqqqqqqqqqq".to_string()],
        reasons: vec!["frozen".to_string(), "role:assistant".to_string()],
        messages: 2,
        touched: 2,
    })]);

    let conn = schema::open_read_only(&harness.path()).unwrap();
    let (refs, total, reasons): (String, i64, String) = conn
        .query_row(
            "SELECT refs, refs_total, reasons FROM protected_ref_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        total, 2,
        "refs_total is derived from the array, not trusted"
    );
    assert!(refs.contains("k_pppppppppppp"));
    assert!(reasons.contains("role:assistant"));
}

#[test]
fn store_returns_the_latest_sample() {
    let harness = Harness::new();
    harness.write(vec![
        Event::StoreSample {
            time_ms: T0,
            live_refs: 10,
            live_bytes: 1_000,
        },
        Event::StoreSample {
            time_ms: T0 + 60_000,
            live_refs: 12,
            live_bytes: 2_048,
        },
    ]);

    let sample = harness.reader().store("acme").unwrap().expect("a sample");
    assert_eq!(sample.time_ms, T0 + 60_000);
    assert_eq!(sample.live_refs, 12);
    assert_eq!(sample.live_bytes, 2_048);
}

/// The three states a wrapped session can end in. Only one of them is a
/// fault, and it is the one that otherwise looks exactly like success.
#[test]
fn a_session_tells_no_traffic_apart_from_nothing_compressible() {
    let harness = Harness::new();

    // 1. Nothing routed through the proxy at all.
    let nothing = harness.reader().session_since(0).unwrap();
    assert_eq!(nothing.proxy_requests, 0, "the agent never reached us");
    assert_eq!(nothing.messages_compressed, 0);

    // 2. Requests arrived and every message was withheld.
    let mut frozen = OptimizationEvent::new(T0, "acme", "req-1", Surface::Proxy, Mode::Recoverable);
    frozen.tokens_in = 500;
    frozen.tokens_out = 500;
    frozen.messages_total = 4;
    frozen.messages_compressed = 0;
    frozen.messages_skipped = 4;
    harness.write(vec![
        proxy(T0, "acme", "req-1"),
        Event::Optimization(frozen),
    ]);

    let pinned = harness.reader().session_since(0).unwrap();
    assert_eq!(pinned.proxy_requests, 1, "traffic did arrive");
    assert_eq!(pinned.messages_compressed, 0, "and none of it was eligible");
    assert_eq!(pinned.saved_gross, 0);

    // 3. A session that actually worked, with retrieval charged against it.
    harness.write(vec![
        proxy(T0 + 1, "acme", "req-2"),
        optimization(T0 + 1, "acme", "req-2", 1_000, 400),
        retrieval(T0 + 1, "acme", Some("req-2"), "k_AbC123dEf456", true, 50),
    ]);
    let working = harness.reader().session_since(0).unwrap();
    assert_eq!(working.proxy_requests, 2);
    assert_eq!(working.messages_compressed, 1);
    assert_eq!(working.saved_gross, 600);
    assert_eq!(working.retrieved_tokens, 50);
    assert_eq!(working.saved_net(), 550, "retrieval is charged back");
}

/// The window is what makes it *this* session's work. A previous run's
/// rows must not be reported as the current one's, or the check that is
/// supposed to catch a silent wrap would be permanently satisfied by
/// history.
#[test]
fn an_earlier_sessions_rows_are_not_counted_as_this_ones() {
    let harness = Harness::new();
    harness.write(vec![
        proxy(T0, "acme", "old"),
        optimization(T0, "acme", "old", 900, 100),
    ]);

    let ours = harness.reader().session_since(T0 + 1).unwrap();
    assert_eq!(ours.proxy_requests, 0, "that was a previous session");
    assert_eq!(ours.saved_gross, 0);

    let everything = harness.reader().session_since(0).unwrap();
    assert_eq!(everything.proxy_requests, 1, "and it is still on record");
}

/// The debit is charged to the mode of the request it was fetched during,
/// and a retrieval belonging to no compressed request is in no mode row.
#[test]
fn the_retrieval_debit_is_attributed_to_the_mode_it_was_fetched_in() {
    let harness = Harness::new();
    // A second mode, so "recoverable gets everything" cannot pass by
    // accident on a single-mode fixture.
    let mut aggressive =
        OptimizationEvent::new(T0, "acme", "req-agg", Surface::Proxy, Mode::Aggressive);
    aggressive.tokens_in = 2_000;
    aggressive.tokens_out = 500;
    harness.write(vec![
        optimization(T0, "acme", "req-rec", 10_000, 2_000),
        Event::Optimization(aggressive),
        retrieval(T0 + 1, "acme", Some("req-rec"), "k_aaaaaaaaaaaa", true, 400),
        retrieval(T0 + 2, "acme", Some("req-agg"), "k_bbbbbbbbbbbb", true, 30),
        // Fetched during a request nothing compressed: no mode owns it.
        retrieval(T0 + 3, "acme", Some("req-none"), "k_cccccccccccc", true, 7),
        // A miss is charged to nobody at all.
        retrieval(T0 + 4, "acme", Some("req-rec"), "k_dddddddddddd", false, 99),
    ]);

    let summary = harness.reader().summary("acme", 0, i64::MAX).unwrap();
    let mode = |name: &str| {
        summary
            .by_mode
            .iter()
            .find(|m| m.mode == name)
            .unwrap_or_else(|| panic!("no {name} row"))
            .clone()
    };

    let rec = mode("recoverable");
    assert_eq!(rec.saved_gross, 8_000);
    assert_eq!(rec.retrieved_tokens, 400, "the miss must not be charged");
    assert_eq!(rec.saved_net(), 7_600);

    let agg = mode("aggressive");
    assert_eq!(agg.saved_gross, 1_500);
    assert_eq!(agg.retrieved_tokens, 30);
    assert_eq!(agg.saved_net(), 1_470);

    // The window total counts the orphan; the per-mode rows cannot, and the
    // report says so rather than letting the column quietly not add up.
    assert_eq!(summary.retrieved_tokens, 437);
    let attributed: i64 = summary.by_mode.iter().map(|m| m.retrieved_tokens).sum();
    assert_eq!(
        summary.retrieved_tokens - attributed,
        7,
        "the unattributable retrieval is missing from the rows, by design"
    );
}

/// A miss puts nothing back, so it must not be charged against the saving.
#[test]
fn only_retrievals_that_found_something_are_charged_back() {
    let harness = Harness::new();
    harness.write(vec![
        proxy(T0, "acme", "req-1"),
        optimization(T0, "acme", "req-1", 1_000, 400),
        retrieval(T0, "acme", Some("req-1"), "k_AbC123dEf456", false, 99),
    ]);
    let outcome = harness.reader().session_since(0).unwrap();
    assert_eq!(outcome.retrieved_tokens, 0, "a miss re-injects nothing");
    assert_eq!(outcome.saved_net(), outcome.saved_gross);
}
