//! The context-growth, missed-savings and tool-overhead reports, against a
//! real, migrated database.

use rusqlite::{Connection, params};
use tempfile::TempDir;

use super::growth::{SIZE_BANDS, TURN_BANDS};
use super::missed::{Skipped, skip_group};
use super::tools::TOOL_BANDS;
use super::*;
use crate::StatsReader;
use crate::context::PrefixObservation;
use crate::schema;
use std::collections::BTreeMap;

const HOUR: i64 = 3_600_000;
const OPUS: &str = "claude-opus-5-5";

struct Db {
    dir: TempDir,
    conn: Connection,
}

impl Db {
    fn new() -> Db {
        let dir = TempDir::new().unwrap();
        let conn = schema::open_read_write(&dir.path().join("stats.db")).unwrap();
        Db { dir, conn }
    }

    fn reader(&self) -> StatsReader {
        StatsReader::open(self.dir.path().join("stats.db")).unwrap()
    }

    /// An Anthropic turn: `(fresh, read, written)`.
    fn turn(&self, time: i64, conversation: Option<&str>, usage: (i64, i64, i64)) -> String {
        let id = format!("r{time}");
        self.conn
            .execute(
                "INSERT INTO proxy_requests (time_ms, tenant, request_id, api_family, model,
                   upstream, status, stream, prompt_tokens, completion_tokens, cache_read_tokens,
                   cache_write_tokens, conversation, upstream_ms, retrieve_rounds,
                   retrieve_tokens_injected)
                 VALUES (?1, '', ?2, 'anthropic_messages', ?3, 'u', 200, 1, ?4, 1, ?5, ?6, ?7,
                   40.0, 0, 0)",
                params![time, id, OPUS, usage.0, usage.1, usage.2, conversation],
            )
            .unwrap();
        id
    }

    fn set(&self, id: &str, column: &str, value: impl rusqlite::ToSql) {
        self.conn
            .execute(
                &format!("UPDATE proxy_requests SET {column} = ?1 WHERE request_id = ?2"),
                params![value, id],
            )
            .unwrap();
    }

    fn observe(&self, id: &str, seen: &PrefixObservation) {
        self.set(id, "prefix_json", serde_json::to_string(seen).unwrap());
    }

    /// An engine run of 1,000 tokens in, with its skips: `(reason, tokens)`.
    fn run(&self, time: i64, id: &str, out: i64, outcome: &str, skips: Option<&[(&str, i64)]>) {
        let map = |of: &dyn Fn(i64) -> i64| {
            skips.map(|skips| {
                let map: BTreeMap<&str, i64> = skips.iter().map(|(r, t)| (*r, of(*t))).collect();
                serde_json::to_string(&map).unwrap()
            })
        };
        self.conn
            .execute(
                "INSERT INTO optimization_events (time_ms, tenant, request_id, surface, mode,
                   tokens_in, tokens_out, chars_in, chars_out, messages_total, messages_compressed,
                   messages_skipped, refs_emitted, ref_bytes_emitted, content_types,
                   protected_by_reason, engine_ms, outcome, skipped_by_reason,
                   skipped_tokens_by_reason)
                 VALUES (?1, '', ?2, 'proxy', 'recoverable', 1000, ?3, 0, 0, 4, 1, 2, 0, 0, '{}',
                   '{}', 1.0, ?4, ?5, ?6)",
                params![time, id, out, outcome, map(&|_| 1), map(&|t| t)],
            )
            .unwrap();
    }

    fn build(&self, id: &str, version: &str) {
        self.conn
            .execute(
                "INSERT INTO request_context (tenant, request_id, time_ms, context)
                 VALUES ('', ?1, 0, ?2)",
                params![
                    id,
                    format!(r#"{{"build_version":"{version}","settings":{{}}}}"#)
                ],
            )
            .unwrap();
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

// ------------------------------------------------------------------- rules

#[test]
fn bands_are_half_open_and_the_last_is_unbounded() {
    assert_eq!(band(SIZE_BANDS, 0), 0);
    assert_eq!(band(SIZE_BANDS, 49_999), 0);
    assert_eq!(band(SIZE_BANDS, 50_000), 1);
    assert_eq!(band(SIZE_BANDS, 600_000), 5);
    assert_eq!(band(TURN_BANDS, 5), 1);
    assert_eq!(band(TURN_BANDS, 6), 2);
    assert_eq!(band(TOOL_BANDS, 0), 0);
    assert_eq!(band(TOOL_BANDS, i64::MAX), TOOL_BANDS.len() - 1);
}

#[test]
fn a_quantile_is_a_value_that_occurred() {
    assert_eq!(quantile(&mut [], 0.5), None);
    assert_eq!(quantile(&mut [7], 0.9), Some(7));
    assert_eq!(quantile(&mut [4, 1, 3, 2], 0.5), Some(2));
    assert_eq!(quantile(&mut [4, 1, 3, 2], 0.9), Some(4));
}

#[test]
fn a_timeline_fills_its_gaps_and_nothing_outside_them() {
    let mut timeline: Timeline<u32> = Timeline::new(0, 60 * HOUR);
    assert_eq!(timeline.bucket_ms, HOUR);
    *timeline.at(2 * HOUR + 5) += 1;
    *timeline.at(4 * HOUR) += 1;
    assert_eq!(
        timeline.finish(),
        [(2 * HOUR, 1), (3 * HOUR, 0), (4 * HOUR, 1)]
    );
}

#[test]
fn every_skip_reason_the_engine_writes_has_a_kind() {
    for (reason, group) in [
        ("protected:frozen", "frozen"),
        ("protected:role:system", "protected"),
        ("protected:flagged", "protected"),
        ("declined:text", "declined"),
        ("below_min_chars", "small"),
        ("below_min_saving", "small"),
        ("retrieved_before", "kept"),
        ("read_again", "kept"),
        ("opaque", "other"),
        ("a reason of a later build", "other"),
    ] {
        assert_eq!(skip_group(reason), group, "{reason}");
    }
}

// ----------------------------------------------------------- context growth

#[test]
fn context_is_followed_through_a_conversation() {
    let db = Db::new();
    db.turn(HOUR, Some("a"), (1_000, 0, 99_000));
    db.turn(2 * HOUR, Some("a"), (1_000, 99_000, 50_000));
    db.turn(3 * HOUR, Some("a"), (0, 300_000, 0));
    // Compacted: under half of a large turn.
    db.turn(4 * HOUR, Some("a"), (0, 40_000, 0));
    // Under half again, but of a small one.
    db.turn(5 * HOUR, Some("a"), (0, 10_000, 0));
    db.turn(3 * HOUR + 1, Some("b"), (20_000, 0, 0));
    db.turn(3 * HOUR + 2, None, (5_000, 0, 0));
    let report = db.reader().context_growth("", 0, 60 * HOUR).unwrap();

    assert_eq!((report.turns, report.conversations), (7, 2));
    assert_eq!(report.without_conversation, 1);
    assert_eq!(report.large_conversations, 1);
    assert_eq!(report.largest_context, Some(300_000));
    assert_eq!(report.median_context, Some(40_000));
    // 100,000 tokens past the line, all of them read at a twentieth.
    assert_eq!(report.beyond, 100_000);
    assert!(close(report.beyond_cost, 5_000.0));

    let a = report.top.iter().find(|c| c.conversation == "a").unwrap();
    assert_eq!(
        (a.first_context, a.peak_context, a.last_context, a.shrinks),
        (100_000, 300_000, 10_000, 1)
    );
    // Changes: +50k, +150k, -260k, -30k.
    assert_eq!(a.median_growth, Some(-30_000));
    assert_eq!(report.top[0].conversation, "a", "costliest first");

    let peak = |size: &str| report.by_peak.iter().find(|b| b.size == size).unwrap();
    assert_eq!(
        (peak("200–400K").conversations, peak("200–400K").turns),
        (1, 5)
    );
    assert_eq!(peak("under 50K").conversations, 1);
    assert_eq!(report.by_size.iter().map(|b| b.turns).sum::<u64>(), 7);
    assert_eq!(report.by_size[0].median_upstream_ms, Some(40));

    assert_eq!(
        report.growth[0].samples, 2,
        "both conversations' first turn"
    );
    assert_eq!(report.growth[1].samples, 4);
    let at_three = report
        .timeline
        .iter()
        .find(|p| p.bucket_ms == 3 * HOUR)
        .unwrap();
    assert_eq!((at_three.turns, at_three.beyond), (3, 100_000));
    assert_eq!(at_three.within, 225_000);
    assert_eq!(at_three.median_context, Some(20_000));
}

/// Usage is summed over a request's retrieval rounds: three calls of 150K are
/// not one context of 450K.
#[test]
fn retrieval_rounds_do_not_enlarge_a_context() {
    let db = Db::new();
    let id = db.turn(HOUR, Some("a"), (0, 450_000, 0));
    db.set(&id, "retrieve_rounds", 2);
    let report = db.reader().context_growth("", 0, 60 * HOUR).unwrap();
    assert_eq!(report.largest_context, Some(150_000));
    assert_eq!((report.beyond, report.large_conversations), (0, 0));
    assert_eq!(report.billed.input, 450_000, "all of it was billed");
}

#[test]
fn only_measured_client_turns_are_contexts() {
    let db = Db::new();
    db.turn(HOUR, Some("a"), (100, 0, 0));
    let ping = db.turn(HOUR + 1, Some("a"), (0, 900_000, 0));
    db.set(&ping, "keep_warm", 1);
    let failed = db.turn(HOUR + 2, Some("a"), (0, 0, 0));
    for column in ["prompt_tokens", "cache_read_tokens", "cache_write_tokens"] {
        db.set(&failed, column, None::<i64>);
    }
    let passthrough = db.turn(HOUR + 3, None, (0, 0, 0));
    db.set(&passthrough, "api_family", "passthrough");
    let upgrade = db.turn(HOUR + 4, None, (0, 0, 0));
    db.set(&upgrade, "status", 101);
    // Outside the window, which is half open.
    db.turn(60 * HOUR, Some("a"), (900_000, 0, 0));
    let report = db.reader().context_growth("", 0, 60 * HOUR).unwrap();
    assert_eq!((report.turns, report.unmeasured), (1, 1));
    assert_eq!(report.largest_context, Some(100));
    let other = db.reader().context_growth("other", 0, 60 * HOUR).unwrap();
    assert_eq!((other.turns, other.unmeasured), (0, 0));
    assert!(other.timeline.is_empty() && other.top.is_empty());
}

/// An OpenAI prompt already holds its cached part.
#[test]
fn a_row_is_billed_as_the_grouped_reports_bill_it() {
    let db = Db::new();
    let id = db.turn(HOUR, Some("a"), (30_000, 20_000, 0));
    db.set(&id, "api_family", "openai_chat");
    let id = db.turn(HOUR + 1, Some("b"), (500, 7_000, 3_000));
    db.set(&id, "cache_write_1h_tokens", 1_000);
    let report = db.reader().context_growth("", 0, 60 * HOUR).unwrap();
    let billing = db.reader().cache_billing("", 0, 60 * HOUR).unwrap();
    assert_eq!(report.billed.input, 30_000 + 10_500);
    assert_eq!(
        serde_json::to_value(&report.billed).unwrap(),
        serde_json::to_value(&billing.total).unwrap()
    );
}

// ----------------------------------------------------------- missed savings

#[test]
fn skips_are_followed_by_reason_time_and_build() {
    let db = Db::new();
    // The same 300-token message declined on two turns of one conversation,
    // then frozen on the third.
    let one = db.turn(HOUR, Some("a"), (1, 0, 0));
    let two = db.turn(2 * HOUR, Some("a"), (1, 0, 0));
    let three = db.turn(40 * HOUR, Some("a"), (1, 0, 0));
    db.run(
        HOUR,
        &one,
        900,
        "compressed",
        Some(&[("declined:text", 300), ("opaque", 0)]),
    );
    db.run(
        2 * HOUR,
        &two,
        900,
        "compressed",
        Some(&[("declined:text", 300)]),
    );
    db.run(
        40 * HOUR,
        &three,
        1_000,
        "prefix_frozen",
        Some(&[("protected:frozen", 300)]),
    );
    // No proxy row, so no conversation; and a rewrite that was thrown away.
    db.run(
        41 * HOUR,
        "api",
        500,
        "discarded",
        Some(&[("below_min_chars", 100)]),
    );
    db.run(42 * HOUR, "old", 500, "compressed", None);
    db.build(&one, "1.0.0");
    db.build(&two, "1.0.0");
    db.build(&three, "2.0.0");
    let report = db.reader().missed_savings("", 0, 60 * HOUR).unwrap();

    assert_eq!((report.runs, report.unrecorded), (4, 1));
    assert_eq!((report.tokens_in, report.saved), (4_000, 200));
    assert_eq!(
        report.skipped,
        Skipped {
            frozen: 300,
            declined: 600,
            small: 100,
            ..Skipped::default()
        }
    );
    assert_eq!((report.reachable, report.reachable_distinct), (700, 400));
    let text = report
        .reasons
        .iter()
        .find(|r| r.reason == "declined:text")
        .unwrap();
    assert_eq!(
        (text.messages, text.tokens, text.distinct_tokens),
        (2, 600, 300)
    );
    assert_eq!(text.first_half_share, Some(0.3));
    assert_eq!(text.second_half_share, Some(0.0));
    let opaque = report
        .reasons
        .iter()
        .find(|r| r.reason == "opaque")
        .unwrap();
    assert_eq!((opaque.messages, opaque.tokens), (1, 0));

    let builds: Vec<(&str, u64)> = report
        .builds
        .iter()
        .map(|b| (b.build_version.as_str(), b.runs))
        .collect();
    assert_eq!(builds, [("1.0.0", 2), ("2.0.0", 1), ("", 1)]);
    assert_eq!(report.builds[0].reachable_share, Some(0.3));
    assert_eq!(report.timeline.iter().map(|p| p.runs).sum::<u64>(), 4);
    assert_eq!(report.timeline[0].skipped.declined, 300);

    // The totals are `stats skips`'s.
    let skips = db.reader().skips("", 0, 60 * HOUR).unwrap();
    for reason in &report.reasons {
        let same = skips.reasons.iter().find(|s| s.reason == reason.reason);
        assert_eq!(
            same.map(|s| (s.messages, s.tokens)),
            Some((reason.messages, reason.tokens)),
            "{}",
            reason.reason
        );
    }
}

// ------------------------------------------------------------ tool overhead

fn observed(tools: u32, tools_bytes: u32) -> PrefixObservation {
    PrefixObservation {
        body_bytes: 100_000,
        tools_bytes,
        tools_count: tools,
        system_bytes: 10_000,
        messages_bytes: 60_000,
        ..PrefixObservation::default()
    }
}

#[test]
fn tool_definitions_are_weighed_and_priced() {
    let db = Db::new();
    // A cold turn writes the definitions, a warm one reads them.
    let cold = db.turn(HOUR, Some("a"), (0, 0, 50_000));
    db.observe(&cold, &observed(20, 20_000));
    let warm = db.turn(2 * HOUR, Some("a"), (0, 49_000, 1_000));
    db.observe(&warm, &observed(60, 20_000));
    db.turn(3 * HOUR, Some("a"), (10, 0, 0));
    let report = db.reader().tool_overhead("", 0, 60 * HOUR).unwrap();

    assert!(report.available);
    assert_eq!((report.requests, report.total.requests), (3, 2));
    assert_eq!(report.total.tools_share, Some(0.2));
    assert_eq!(report.total.tools_per_request, Some(40.0));
    assert_eq!(report.total.estimated_tokens, 20_000);
    // 10,000 written at 1.25 and 10,000 read at 0.05.
    assert!(close(report.total.estimated_cost, 12_500.0 + 500.0));
    assert_eq!(report.input, 100_000, "the unobserved turn is in no share");
    let band = |tools: &str| report.by_count.iter().find(|b| b.tools == tools).unwrap();
    assert_eq!(band("10–24").load.requests, 1);
    assert_eq!(band("50–99").load.requests, 1);
    // As the page receives it: a flattened field must not replace the name.
    let json = serde_json::to_value(&report).unwrap();
    for (band, (label, _)) in json["by_count"].as_array().unwrap().iter().zip(TOOL_BANDS) {
        assert_eq!(band["tools"], *label);
    }
    let a = &report.top[0];
    assert_eq!(
        (a.fewest_tools, a.most_tools, a.last_ms),
        (20, 60, 2 * HOUR)
    );
    assert_eq!(report.timeline.len(), 2);
    assert_eq!(report.by_model[0].model, OPUS);
}

#[test]
fn compacted_definitions_are_weighed_as_sent() {
    let db = Db::new();
    let id = db.turn(HOUR, Some("a"), (90_000, 0, 0));
    db.observe(
        &id,
        &PrefixObservation {
            tools_compacted_bytes: 10_000,
            tool_search: true,
            ..observed(20, 19_000)
        },
    );
    let broken = db.turn(2 * HOUR, Some("a"), (1, 0, 0));
    db.set(&broken, "prefix_json", "not json");
    let report = db.reader().tool_overhead("", 0, 60 * HOUR).unwrap();
    assert_eq!((report.requests, report.total.requests), (2, 1));
    assert_eq!(
        (report.total.body_bytes, report.total.tools_bytes),
        (90_000, 9_000)
    );
    assert_eq!(report.total.compacted_bytes, 10_000);
    assert_eq!(report.total.estimated_tokens, 9_000);
    assert_eq!(report.by_model[0].deferring_requests, 1);
}
