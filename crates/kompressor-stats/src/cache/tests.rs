use super::report::CacheReport;
use super::walk::{Row, build};
use super::*;

const T0: i64 = 1_700_000_000_000;
const MIN: i64 = 60_000;

fn row(time_ms: i64, conversation: &str, read: i64, write: i64) -> Row {
    Row {
        time_ms,
        request_id: format!("r{time_ms}"),
        api_family: "anthropic_messages".into(),
        model: Some("claude-opus-5-5".into()),
        status: Some(200),
        prompt: Some(10),
        completion: Some(50),
        read: Some(read),
        write: Some(write),
        write_1h: Some(0),
        conversation: Some(conversation.into()),
        keep_warm: false,
        duration_ms: 1_000.0,
        error: None,
        messages: None,
    }
}

fn ping(time_ms: i64, conversation: &str, read: i64) -> Row {
    Row {
        keep_warm: true,
        completion: Some(1),
        prompt: Some(1),
        ..row(time_ms, conversation, read, 0)
    }
}

fn report(rows: &[Row], detail: Option<&str>) -> CacheReport {
    build("", T0, T0 + 600 * MIN, rows, false, 50, detail)
}

fn kinds(report: &CacheReport) -> Vec<TurnKind> {
    report
        .turns
        .as_ref()
        .expect("detail asked for")
        .iter()
        .map(|t| t.kind)
        .collect()
}

#[test]
fn a_conversation_that_reads_its_prefix_back_loses_nothing() {
    let rows = [
        row(T0, "c", 0, 20_000),
        row(T0 + MIN, "c", 20_000, 2_000),
        row(T0 + 2 * MIN, "c", 22_000, 1_500),
    ];
    let report = report(&rows, Some("c"));
    assert_eq!(
        kinds(&report),
        [TurnKind::First, TurnKind::Hit, TurnKind::Hit]
    );
    assert_eq!(report.losses.events, 0);
    assert_eq!(report.totals.read, 42_000);
    assert_eq!(report.totals.write_5m, 23_500);
    assert_eq!(report.totals.uncached, 30);
    assert_eq!(report.totals.input, 65_530);
    // Opus 5.5 reads at a twentieth.
    let cost = 30.0 + 42_000.0 * 0.05 + 23_500.0 * 1.25;
    assert!((report.totals.cost - cost).abs() < 1e-6);
    assert!(report.totals.saved_share > 0.0);
}

#[test]
fn a_miss_after_an_idle_gap_is_expiry_and_one_without_is_a_prefix_change() {
    let rows = [
        row(T0, "c", 0, 20_000),
        // Back after nine minutes: the five-minute entry has lapsed.
        row(T0 + 10 * MIN, "c", 0, 21_000),
        // Back after a minute, yet only half read back.
        row(T0 + 12 * MIN, "c", 10_000, 12_000),
    ];
    let report = report(&rows, Some("c"));
    assert_eq!(
        kinds(&report),
        [TurnKind::First, TurnKind::Miss, TurnKind::Partial]
    );
    let turns = report.turns.as_ref().unwrap();
    assert_eq!(turns[1].cause, Some(Cause::TtlExpiry));
    assert_eq!(turns[1].lost_tokens, 20_000);
    assert_eq!(turns[2].cause, Some(Cause::PrefixChange));
    assert_eq!(turns[2].lost_tokens, 11_000);
    assert_eq!(report.losses.ttl_expiry_tokens, 20_000);
    assert_eq!(report.losses.prefix_change_tokens, 11_000);
    assert_eq!(report.conversations[0].losses.events, 2);
    // Each lost token was written at 1.25 instead of read at 0.05.
    assert!((report.losses.cost - 31_000.0 * 1.2).abs() < 1e-6);
}

#[test]
fn a_small_shortfall_is_not_a_loss() {
    let rows = [row(T0, "c", 0, 20_000), row(T0 + MIN, "c", 19_500, 900)];
    let report = report(&rows, Some("c"));
    assert_eq!(kinds(&report), [TurnKind::First, TurnKind::Hit]);
    assert_eq!(report.losses.events, 0);
}

#[test]
fn pings_bridge_a_long_gap_and_are_counted_apart_from_the_agent() {
    let rows = [
        row(T0, "c", 0, 20_000),
        ping(T0 + 4 * MIN + 30_000, "c", 20_000),
        ping(T0 + 9 * MIN, "c", 20_000),
        row(T0 + 12 * MIN, "c", 20_000, 500),
    ];
    let report = report(&rows, Some("c"));
    assert_eq!(
        kinds(&report),
        [TurnKind::First, TurnKind::Hit, TurnKind::Hit, TurnKind::Hit]
    );
    assert_eq!(report.keep_warm.pings, 2);
    assert_eq!(report.keep_warm.warm, 2);
    assert_eq!(report.keep_warm.bridged, 1);
    assert_eq!(report.keep_warm.conversations, 1);
    assert_eq!(report.clients.requests, 2);
    assert_eq!(report.pings.requests, 2);
    // The agent paused about eleven minutes, pings or not.
    let bucket = report.gaps.iter().find(|b| b.label == "10-30m").unwrap();
    assert_eq!((bucket.turns, bucket.hits, bucket.with_pings), (1, 1, 1));
    assert_eq!(report.conversations[0].longest_gap_ms, 12 * MIN - MIN / 60);
    let ping_cost = 2.0 * (1.0 + 20_000.0 * 0.05);
    assert!((report.keep_warm.cost - ping_cost).abs() < 1e-6);
}

#[test]
fn a_cold_ping_takes_the_loss_and_the_next_turn_reads_what_it_wrote() {
    let rows = [
        row(T0, "c", 0, 20_000),
        Row {
            write: Some(20_000),
            ..ping(T0 + 7 * MIN, "c", 0)
        },
        row(T0 + 8 * MIN, "c", 20_000, 300),
    ];
    let report = report(&rows, Some("c"));
    assert_eq!(
        kinds(&report),
        [TurnKind::First, TurnKind::Miss, TurnKind::Hit]
    );
    assert_eq!(report.keep_warm.cold, 1);
    assert_eq!(report.losses.ttl_expiry_events, 1);
    // The turn after read its prefix, but only because the cold ping had
    // paid to write it again: the pause was not bridged.
    assert_eq!(report.keep_warm.bridged, 0);
    assert_eq!(report.keep_warm.not_bridged, 1);
}

#[test]
fn one_hour_entries_stretch_the_lifetime_a_gap_is_measured_against() {
    let mut first = row(T0, "c", 0, 20_000);
    first.write_1h = Some(20_000);
    let rows = [first, row(T0 + 20 * MIN, "c", 5_000, 15_000)];
    let report = report(&rows, Some("c"));
    let turns = report.turns.as_ref().unwrap();
    assert_eq!(turns[1].cause, Some(Cause::PrefixChange));
    assert!(report.conversations[0].long_ttl);
    assert_eq!(report.totals.write_1h, 20_000);
}

#[test]
fn a_branch_is_compared_with_nothing_and_leaves_the_main_line_alone() {
    let mut main = row(T0, "c", 0, 30_000);
    main.messages = Some(40);
    let mut side = row(T0 + MIN, "c", 8_000, 1_000);
    side.messages = Some(12);
    let mut next = row(T0 + 2 * MIN, "c", 30_000, 2_000);
    next.messages = Some(42);
    let report = report(&[main, side, next], Some("c"));
    assert_eq!(
        kinds(&report),
        [TurnKind::First, TurnKind::Branch, TurnKind::Hit]
    );
    assert_eq!(report.losses.events, 0);
    assert_eq!(report.conversations[0].branches, 1);
}

#[test]
fn openai_prompts_include_their_cached_part_and_cost_nothing_to_write() {
    let openai = |time_ms, prompt, read| Row {
        api_family: "openai_responses".into(),
        model: Some("gpt-5.5".into()),
        prompt: Some(prompt),
        read: Some(read),
        write: None,
        write_1h: None,
        ..row(time_ms, "o", 0, 0)
    };
    let rows = [openai(T0, 10_000, 0), openai(T0 + MIN, 12_000, 9_984)];
    let report = report(&rows, Some("o"));
    assert_eq!(kinds(&report), [TurnKind::First, TurnKind::Hit]);
    assert_eq!(report.totals.input, 22_000);
    assert_eq!(report.totals.uncached, 12_016);
    assert_eq!(report.totals.read, 9_984);
    assert!((report.totals.cost - (12_016.0 + 998.4)).abs() < 1e-6);
}

fn openai_row(time_ms: i64, prompt: i64, read: i64) -> Row {
    Row {
        api_family: "openai_responses".into(),
        model: Some("gpt-5.5".into()),
        prompt: Some(prompt),
        read: Some(read),
        write: None,
        write_1h: None,
        ..row(time_ms, "o", 0, 0)
    }
}

#[test]
fn a_prompt_the_client_compacted_is_not_a_lost_prefix() {
    // Codex compacts: 60K of history becomes a 20K summary, and the
    // provider reads back all it can of the shorter prompt.
    let rows = [
        openai_row(T0, 60_000, 0),
        openai_row(T0 + MIN, 20_000, 19_968),
        openai_row(T0 + 2 * MIN, 24_000, 19_968),
    ];
    let report = report(&rows, Some("o"));
    assert_eq!(
        kinds(&report),
        [TurnKind::First, TurnKind::Hit, TurnKind::Hit]
    );
    assert_eq!(report.turns.as_ref().unwrap()[1].expected, Some(20_000));
    assert_eq!(report.losses.events, 0);

    // The same on Anthropic: the expectation is the prompt it now sends.
    let mut shorter = row(T0 + MIN, "c", 10_000, 0);
    shorter.prompt = Some(500);
    let rows = [row(T0, "c", 0, 30_000), shorter];
    let report = super::tests::report(&rows, Some("c"));
    assert_eq!(kinds(&report), [TurnKind::First, TurnKind::Hit]);
    assert_eq!(report.turns.as_ref().unwrap()[1].expected, Some(10_500));
}

#[test]
fn a_compacted_prompt_still_loses_what_it_carries_and_does_not_read() {
    let rows = [
        openai_row(T0, 60_000, 0),
        openai_row(T0 + MIN, 20_000, 4_096),
    ];
    let report = report(&rows, Some("o"));
    assert_eq!(kinds(&report), [TurnKind::First, TurnKind::Partial]);
    assert_eq!(report.losses.prefix_change_tokens, 15_904);
}

#[test]
fn openai_reads_up_to_one_cache_interval_short_with_nothing_lost() {
    let short = |read| {
        let rows = [
            openai_row(T0, 30_000, 0),
            openai_row(T0 + MIN, 32_000, read),
        ];
        kinds(&report(&rows, Some("o")))[1]
    };
    // gpt-5.5 caches at 2,048-token intervals.
    assert_eq!(short(28_672), TurnKind::Hit);
    assert_eq!(short(27_000), TurnKind::Partial);
    assert_eq!(min_loss_tokens("openai_chat"), 2_048);
    assert_eq!(min_loss_tokens("anthropic_messages"), 1_024);
}

#[test]
fn rows_without_usage_or_a_conversation_count_only_where_they_can() {
    let mut failed = row(T0 + MIN, "c", 0, 0);
    failed.prompt = None;
    failed.read = None;
    failed.write = None;
    failed.status = Some(529);
    let mut loose = row(T0 + 2 * MIN, "", 0, 500);
    loose.conversation = None;
    let rows = [
        row(T0, "c", 0, 20_000),
        failed,
        loose,
        row(T0 + 3 * MIN, "c", 20_000, 0),
    ];
    let report = report(&rows, Some("c"));
    assert_eq!(
        kinds(&report),
        [TurnKind::First, TurnKind::NoUsage, TurnKind::Hit]
    );
    assert_eq!(report.totals.requests, 4);
    assert_eq!(report.totals.with_usage, 3);
    assert_eq!(report.unattributed.requests, 1);
    assert_eq!(report.conversations_total, 1);
}

#[test]
fn conversations_list_the_costliest_losses_first_and_obey_the_limit() {
    let rows = [
        row(T0, "a", 0, 5_000),
        row(T0, "b", 0, 50_000),
        row(T0 + 10 * MIN, "a", 0, 5_000),
        row(T0 + 10 * MIN, "b", 0, 50_000),
        row(T0 + 10 * MIN, "c", 0, 1_000),
    ];
    let full = build("", T0, T0 + 60 * MIN, &rows, false, 50, None);
    let order: Vec<&str> = full
        .conversations
        .iter()
        .map(|c| c.conversation.as_str())
        .collect();
    assert_eq!(order, ["b", "a", "c"]);
    assert!(full.turns.is_none());
    let short = build("", T0, T0 + 60 * MIN, &rows, false, 1, None);
    assert_eq!(short.conversations.len(), 1);
    assert_eq!(short.conversations_total, 3);
}

#[test]
fn rates_follow_the_proxy_price_table() {
    let opus = rates("anthropic_messages", Some("anthropic/claude-opus-5-5"));
    assert_eq!(opus.read, 0.05);
    assert_eq!(
        rates("anthropic_messages", Some("claude-fable-5-1")).read,
        0.025
    );
    assert_eq!(
        rates("anthropic_messages", Some("claude-haiku-5-5")).read,
        0.1
    );
    assert_eq!(rates("anthropic_messages", None).write_1h, 2.0);
    assert_eq!(rates("openai_chat", Some("gpt-5.5")).read, 0.1);
}
