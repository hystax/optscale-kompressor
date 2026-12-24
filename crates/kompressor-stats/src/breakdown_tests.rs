use super::*;
use crate::schema;
use tempfile::TempDir;

/// A database migrated to this line's schema, with rows written as plain
/// SQL against the v12 columns every line shares.
fn db() -> (TempDir, rusqlite::Connection, std::path::PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stats.db");
    let conn = schema::open_read_write(&path).unwrap();
    (dir, conn, path)
}

#[allow(clippy::too_many_arguments)]
fn proxy(
    conn: &rusqlite::Connection,
    time: i64,
    id: &str,
    family: &str,
    model: &str,
    conversation: Option<&str>,
    usage: (i64, i64, i64, Option<i64>, i64),
    keep_warm: bool,
) {
    let (prompt, read, write, write_1h, completion) = usage;
    conn.execute(
        "INSERT INTO proxy_requests (time_ms, tenant, request_id, api_family, model, upstream,
               status, stream, prompt_tokens, completion_tokens, cache_read_tokens,
               cache_write_tokens, cache_write_1h_tokens, retrieve_rounds, conversation, keep_warm)
             VALUES (?1, '', ?2, ?3, ?4, 'u', 200, 1, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?11)",
        params![
            time,
            id,
            family,
            model,
            prompt,
            completion,
            read,
            write,
            write_1h,
            conversation,
            keep_warm as i64
        ],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn compression(
    conn: &rusqlite::Connection,
    time: i64,
    id: &str,
    tin: i64,
    tout: i64,
    skips: &str,
    skip_tokens: &str,
    outcome: Option<&str>,
) {
    conn.execute(
        "INSERT INTO optimization_events (time_ms, tenant, request_id, surface, mode, tokens_in,
               tokens_out, chars_in, chars_out, messages_total, messages_compressed, messages_skipped,
               refs_emitted, ref_bytes_emitted, content_types, protected_by_reason, engine_ms,
               outcome, skipped_by_reason, frozen_messages, skipped_tokens_by_reason)
             VALUES (?1, '', ?2, 'proxy', 'recoverable', ?3, ?4, 0, 0, 10, 2, 8, 0, 0, '{}', '{}', 1.0,
               ?5, ?6, 3, ?7)",
        params![time, id, tin, tout, outcome, skips, skip_tokens],
    )
    .unwrap();
}

fn retrieval(conn: &rusqlite::Connection, time: i64, id: &str, tokens: i64, withheld: bool) {
    conn.execute(
        "INSERT INTO retrieval_events (time_ms, tenant, request_id, surface, ref, found,
               fragment_bytes, fragment_chars, fragment_tokens, returned_chars, returned_tokens, withheld)
             VALUES (?1, '', ?2, 'proxy', 'k_x', 1, 0, 0, 0, 0, ?3, ?4)",
        params![time, id, tokens, withheld as i64],
    )
    .unwrap();
}

#[test]
fn cache_billing_normalises_each_family_and_prices_pings_apart() {
    let (_dir, conn, path) = db();
    let opus = "claude-opus-5-5";
    // Anthropic: 100 fresh, 1,000 read, 200 written of which 50 for an hour.
    proxy(
        &conn,
        1,
        "a",
        "anthropic_messages",
        opus,
        Some("c1"),
        (100, 1_000, 200, Some(50), 7),
        false,
    );
    // A ping that read the prefix back.
    proxy(
        &conn,
        2,
        "p",
        "anthropic_messages",
        opus,
        Some("c1"),
        (0, 1_200, 0, None, 1),
        true,
    );
    // OpenAI: the prompt of 1,000 already holds its 800 cached tokens.
    proxy(
        &conn,
        3,
        "b",
        "openai_responses",
        "gpt-5.5",
        Some("c2"),
        (1_000, 800, 0, None, 5),
        false,
    );
    drop(conn);

    let report = StatsReader::open(&path)
        .unwrap()
        .cache_billing("", 0, 10)
        .unwrap();
    let anthropic = report.models.iter().find(|m| m.model == opus).unwrap();
    assert_eq!((anthropic.client_requests, anthropic.pings), (1, 1));
    let c = &anthropic.clients;
    assert_eq!(
        (c.uncached, c.read, c.write_5m, c.write_1h, c.input),
        (100, 1_000, 150, 50, 1_300)
    );
    assert!((c.cost - (100.0 + 50.0 + 187.5 + 100.0)).abs() < 1e-9);
    assert!((anthropic.ping_usage.cost - 60.0).abs() < 1e-9);

    let openai = report.models.iter().find(|m| m.model == "gpt-5.5").unwrap();
    assert_eq!(
        (
            openai.clients.uncached,
            openai.clients.read,
            openai.clients.input
        ),
        (200, 800, 1_000)
    );
    assert!((openai.clients.cost - 280.0).abs() < 1e-9);

    assert_eq!(report.pings.read, 1_200);
    assert_eq!(report.total.input, 1_300 + 1_200 + 1_000);
    assert!(report.total.saved_share > 0.0);
    // Costliest model first.
    assert_eq!(report.models[0].model, opus);
}

#[test]
fn skips_rank_reasons_by_tokens_and_list_outcomes() {
    let (_dir, conn, path) = db();
    compression(
        &conn,
        1,
        "a",
        100,
        60,
        r#"{"declined:text":4,"opaque":3}"#,
        r#"{"declined:text":900,"opaque":0}"#,
        Some("compressed"),
    );
    compression(
        &conn,
        2,
        "b",
        50,
        50,
        r#"{"below_min_chars":9}"#,
        r#"{"below_min_chars":100}"#,
        Some("discarded"),
    );
    drop(conn);

    let report = StatsReader::open(&path).unwrap().skips("", 0, 10).unwrap();
    assert_eq!(report.compressions, 2);
    assert_eq!(report.frozen_messages, 6);
    assert_eq!(report.skipped_tokens, 1_000);
    let names: Vec<_> = report.reasons.iter().map(|r| r.reason.as_str()).collect();
    assert_eq!(names, ["declined:text", "below_min_chars", "opaque"]);
    assert!((report.reasons[0].token_share - 0.9).abs() < 1e-9);
    assert_eq!(report.reasons[2].messages, 3);
    let outcomes: Vec<_> = report
        .outcomes
        .iter()
        .map(|o| (o.outcome.as_str(), o.saved))
        .collect();
    assert!(outcomes.contains(&("compressed", 40)) && outcomes.contains(&("discarded", 0)));
}

#[test]
fn conversations_join_credits_and_debits_once_per_request() {
    let (_dir, conn, path) = db();
    let opus = "claude-opus-5-5";
    proxy(
        &conn,
        1,
        "a",
        "anthropic_messages",
        opus,
        Some("c1"),
        (1_000, 0, 1_000, None, 1),
        false,
    );
    proxy(
        &conn,
        5,
        "b",
        "anthropic_messages",
        opus,
        Some("c1"),
        (10, 1_000, 10, None, 1),
        false,
    );
    proxy(
        &conn,
        6,
        "p",
        "anthropic_messages",
        opus,
        Some("c1"),
        (0, 1_010, 0, None, 1),
        true,
    );
    proxy(
        &conn,
        2,
        "z",
        "anthropic_messages",
        opus,
        Some("c2"),
        (50, 0, 0, None, 1),
        false,
    );
    proxy(
        &conn,
        3,
        "n",
        "anthropic_messages",
        opus,
        None,
        (999, 0, 0, None, 1),
        false,
    );
    compression(&conn, 1, "a", 500, 200, "{}", "{}", None);
    compression(&conn, 5, "b", 500, 200, "{}", "{}", None);
    retrieval(&conn, 5, "b", 40, false);
    retrieval(&conn, 5, "b", 999, true);
    drop(conn);

    let reader = StatsReader::open(&path).unwrap();
    let report = reader
        .conversations("", 0, 10, ConversationOrder::Cost, 10)
        .unwrap();
    assert_eq!(report.total, 2, "a row with no conversation is not listed");
    let c1 = &report.conversations[0];
    assert_eq!(c1.conversation, "c1");
    assert_eq!((c1.client_turns, c1.pings, c1.retrieve_rounds), (2, 1, 2));
    assert_eq!(
        (c1.saved_gross, c1.retrieved_tokens, c1.saved_net),
        (600, 40, 560)
    );
    assert_eq!((c1.first_ms, c1.last_ms), (1, 6));
    assert_eq!(c1.models, [opus]);

    let recent = reader
        .conversations("", 0, 10, ConversationOrder::Turns, 1)
        .unwrap();
    assert_eq!((recent.total, recent.conversations.len()), (2, 1));
    assert_eq!(recent.conversations[0].conversation, "c1");
}
