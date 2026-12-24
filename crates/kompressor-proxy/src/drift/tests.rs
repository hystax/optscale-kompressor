use super::hash::size_of;
use super::volatile::scan_volatile;
use super::*;
use http::HeaderMap;
use kompressor_stats::context::Volatile;
use serde_json::Value;
use serde_json::json;

fn anthropic(body: &Value) -> Segments {
    Segments::of(body, ApiFamily::AnthropicMessages, &HeaderMap::new(), None)
}

fn turn(messages: Value) -> Value {
    json!({
        "model": "claude-opus-5-5",
        "system": [{"type": "text", "text": "You are an agent."}],
        "tools": [
            {"name": "Read", "description": "Read a file", "input_schema": {"type": "object"}},
            {"name": "Bash", "description": "Run a command", "input_schema": {"type": "object"}}
        ],
        "messages": messages
    })
}

fn observe(tracker: &DriftTracker, incoming: &Value, outgoing: &Value) -> Compared {
    tracker.observe(7, &anthropic(incoming), &anthropic(outgoing), 0)
}

#[test]
fn the_first_request_of_a_conversation_is_compared_with_nothing() {
    let tracker = DriftTracker::default();
    let body = turn(json!([{"role": "user", "content": "hello"}]));
    let seen = observe(&tracker, &body, &body);
    assert!(!seen.compared);
    assert_eq!((seen.drift_in, seen.drift_out), (0, 0));
    assert_eq!(tracker.tracked(), 1);
}

#[test]
fn an_appended_turn_is_not_drift() {
    let tracker = DriftTracker::default();
    let one = turn(json!([{"role": "user", "content": "hello"}]));
    let two = turn(json!([
        {"role": "user", "content": "hello"},
        {"role": "assistant", "content": "hi"},
        {"role": "user", "content": "go on"}
    ]));
    observe(&tracker, &one, &one);
    let seen = observe(&tracker, &two, &two);
    assert!(seen.compared);
    assert_eq!((seen.drift_in, seen.drift_out), (0, 0));
    assert_eq!(seen.previous_one_hour, Some(false));
}

/// The client changing a tool is the client's drift; the same change made
/// between the two sides of the proxy is ours. Both directions, so neither
/// can pass by reporting everything or nothing.
#[test]
fn a_changed_tool_is_put_down_to_whoever_changed_it() {
    let one = turn(json!([{"role": "user", "content": "hello"}]));
    let mut two = one.clone();
    two["tools"][0]["description"] = json!("Read a file from disk");

    let tracker = DriftTracker::default();
    observe(&tracker, &one, &one);
    let by_client = observe(&tracker, &two, &two);
    assert_eq!(by_client.drift_in, DRIFT_TOOL_DEFS);
    assert_eq!(by_client.drift_out, 0);

    let tracker = DriftTracker::default();
    observe(&tracker, &one, &one);
    let by_proxy = observe(&tracker, &one, &two);
    assert_eq!(by_proxy.drift_in, 0);
    assert_eq!(by_proxy.drift_out, DRIFT_TOOL_DEFS);
}

#[test]
fn a_reorder_an_addition_and_a_redefinition_are_told_apart() {
    let one = anthropic(&turn(json!([])));
    let mut reordered = turn(json!([]));
    reordered["tools"].as_array_mut().unwrap().reverse();
    let mut grown = turn(json!([]));
    grown["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "Grep", "description": "Search", "input_schema": {}}));
    let mut schema_keys = turn(json!([]));
    schema_keys["tools"][0]["input_schema"] = json!({"properties": {}, "type": "object"});

    assert_eq!(
        changed(&one.hashes, &anthropic(&reordered).hashes).0,
        DRIFT_TOOL_ORDER
    );
    assert_eq!(
        changed(&one.hashes, &anthropic(&grown).hashes).0,
        DRIFT_TOOL_SET
    );
    assert_eq!(
        changed(&one.hashes, &anthropic(&schema_keys).hashes).0,
        DRIFT_TOOL_DEFS
    );
}

/// The injected retrieve tool appearing mid-conversation is the break
/// DESIGN §20 item 8 took a byte diff to find.
#[test]
fn a_tool_the_proxy_adds_mid_conversation_is_its_own_drift() {
    let tracker = DriftTracker::default();
    let one = turn(json!([{"role": "user", "content": "hello"}]));
    let mut with_tool = one.clone();
    with_tool["tools"].as_array_mut().unwrap().push(
        json!({"name": "optscale_kompressor_retrieve", "description": "Fetch", "input_schema": {}}),
    );
    observe(&tracker, &one, &one);
    let seen = observe(&tracker, &one, &with_tool);
    assert_eq!(seen.drift_in, 0);
    assert_eq!(seen.drift_out, DRIFT_TOOL_SET);
}

#[test]
fn a_moved_cache_marker_is_not_a_rewritten_message() {
    let tracker = DriftTracker::default();
    let one = turn(json!([
        {"role": "user", "content": [
            {"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}
        ]}
    ]));
    // The marker has moved on and the lone block has become a string.
    let two = turn(json!([
        {"role": "user", "content": "hello"},
        {"role": "assistant", "content": "hi"},
        {"role": "user", "content": [
            {"type": "text", "text": "next", "cache_control": {"type": "ephemeral"}}
        ]}
    ]));
    observe(&tracker, &one, &one);
    let seen = observe(&tracker, &two, &two);
    assert!(seen.compared);
    assert_eq!(seen.drift_in, 0, "nothing the provider renders has changed");
}

#[test]
fn a_marker_inside_a_tool_call_is_the_agents_own_data() {
    let call = |ttl: &str| {
        turn(json!([
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Write",
                 "input": {"cache_control": {"ttl": ttl}}}
            ]}
        ]))
    };
    let tracker = DriftTracker::default();
    observe(&tracker, &call("5m"), &call("5m"));
    let seen = observe(&tracker, &call("1h"), &call("1h"));
    assert_eq!(seen.drift_in, DRIFT_HISTORY);
    assert_eq!(seen.history_in_at, Some(0));
    // And it is not read as a request for one-hour entries.
    assert!(!anthropic(&call("1h")).one_hour);
}

#[test]
fn rewritten_history_is_located_and_attributed() {
    let one = turn(json!([
        {"role": "user", "content": "a"},
        {"role": "assistant", "content": "b"},
        {"role": "user", "content": "c"}
    ]));
    let mut grown = one.clone();
    grown["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": "d"}));
    let mut client_rewrote = grown.clone();
    client_rewrote["messages"][2]["content"] = json!("C");
    let mut proxy_rewrote = grown.clone();
    proxy_rewrote["messages"][1]["content"] = json!("[elided]");

    let tracker = DriftTracker::default();
    observe(&tracker, &one, &one);
    let seen = observe(&tracker, &client_rewrote, &client_rewrote);
    assert_eq!((seen.drift_in, seen.drift_out), (DRIFT_HISTORY, 0));
    assert_eq!(seen.history_in_at, Some(2));

    let tracker = DriftTracker::default();
    observe(&tracker, &one, &one);
    let seen = observe(&tracker, &grown, &proxy_rewrote);
    assert_eq!((seen.drift_in, seen.drift_out), (0, DRIFT_HISTORY));
    assert_eq!(seen.history_out_at, Some(1));

    // Both changed it: ours only where we changed it earlier.
    let tracker = DriftTracker::default();
    observe(&tracker, &one, &one);
    let mut both = client_rewrote.clone();
    both["messages"][1]["content"] = json!("[elided]");
    let seen = observe(&tracker, &client_rewrote, &both);
    assert_eq!(seen.drift_in, DRIFT_HISTORY);
    assert_eq!(seen.drift_out, DRIFT_HISTORY);
    assert_eq!(
        (seen.history_in_at, seen.history_out_at),
        (Some(2), Some(1))
    );
}

#[test]
fn a_branch_is_neither_compared_nor_remembered() {
    let tracker = DriftTracker::default();
    let long = turn(json!([
        {"role": "user", "content": "a"},
        {"role": "assistant", "content": "b"},
        {"role": "user", "content": "c"}
    ]));
    let side = turn(json!([{"role": "user", "content": "summarise"}]));
    let mut longer = long.clone();
    longer["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": "d"}));

    observe(&tracker, &long, &long);
    assert!(!observe(&tracker, &side, &side).compared);
    let seen = observe(&tracker, &longer, &longer);
    assert!(seen.compared);
    assert_eq!(seen.drift_in, 0, "the main line is compared with itself");
}

#[test]
fn deferred_tools_are_counted_and_not_compared() {
    let one = turn(json!([]));
    let mut loaded = one.clone();
    loaded["tools"].as_array_mut().unwrap().push(
        json!({"name": "mcp__x__y", "description": "Later", "input_schema": {}, "defer_loading": true}),
    );
    let (before, after) = (anthropic(&one), anthropic(&loaded));
    assert_eq!(changed(&before.hashes, &after.hashes).0, 0);
    assert_eq!((after.tools_count, after.tools_deferred), (2, 1));
    assert_eq!(after.tools_bytes, before.tools_bytes);
}

#[test]
fn beta_tokens_are_compared_as_a_set() {
    let headers = |value: &'static str| {
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-beta", http::HeaderValue::from_static(value));
        headers
    };
    let body = turn(json!([]));
    let of = |value| Segments::of(&body, ApiFamily::AnthropicMessages, &headers(value), None);
    assert_eq!(
        changed(&of("a-1, b-2").hashes, &of("B-2,a-1").hashes).0,
        0,
        "order and case are not a change"
    );
    assert_eq!(
        changed(&of("a-1, b-2").hashes, &of("a-1").hashes).0,
        DRIFT_BETA
    );
}

/// A developer message the client appends on a later turn is a turn. It
/// must not read as the opening instructions having changed.
#[test]
fn an_instruction_item_that_arrives_later_is_an_appended_turn() {
    let chat = |late: bool| {
        let mut messages = vec![
            json!({"role": "system", "content": "be brief"}),
            json!({"role": "user", "content": "hello"}),
        ];
        if late {
            messages.push(json!({"role": "assistant", "content": "hi"}));
            messages.push(json!({"role": "developer", "content": "the user is on mobile"}));
        }
        json!({"model": "gpt-5.5", "messages": messages})
    };
    let of = |body: &Value| Segments::of(body, ApiFamily::OpenAiChat, &HeaderMap::new(), None);
    let (one, two) = (of(&chat(false)), of(&chat(true)));
    assert_eq!(changed(&one.hashes, &two.hashes).0, 0);
    assert_eq!(two.hashes.messages_count, 3, "counted where it sits");
}

/// A client drift the proxy undid is recorded as repaired: the client did
/// change it, and the provider never saw it change.
#[test]
fn a_change_that_never_reached_upstream_is_repaired_not_drift_out() {
    let tracker = DriftTracker::default();
    let one = turn(json!([{"role": "user", "content": "hello"}]));
    let mut reordered = one.clone();
    reordered["tools"].as_array_mut().unwrap().reverse();
    observe(&tracker, &one, &one);
    // The client reordered; what went upstream is the first order.
    let seen = observe(&tracker, &reordered, &one);
    assert_eq!(seen.drift_in, DRIFT_TOOL_ORDER);
    assert_eq!(seen.repaired, DRIFT_TOOL_ORDER);
    assert_eq!(seen.drift_out, 0);
    // Forwarded as sent, it is plain client drift.
    let tracker = DriftTracker::default();
    observe(&tracker, &one, &one);
    let seen = observe(&tracker, &reordered, &reordered);
    assert_eq!((seen.drift_in, seen.repaired), (DRIFT_TOOL_ORDER, 0));
}

#[test]
fn a_schema_property_named_like_the_marker_is_compared() {
    let tool = |kind: &str| {
        let mut body = turn(json!([]));
        body["tools"][0]["input_schema"] =
            json!({"type": "object", "properties": {"cache_control": {"type": kind}}});
        anthropic(&body)
    };
    assert_eq!(
        changed(&tool("string").hashes, &tool("integer").hashes).0,
        DRIFT_TOOL_DEFS
    );
}

#[test]
fn chat_instructions_are_the_system_segment_and_not_history() {
    let chat = |system: &str| {
        json!({"model": "gpt-5.5", "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "<think>plan it</think>done",
             "reasoning_content": "abcd"}
        ]})
    };
    let of = |body: &Value| Segments::of(body, ApiFamily::OpenAiChat, &HeaderMap::new(), None);
    let (one, two) = (of(&chat("be brief")), of(&chat("be thorough")));
    assert_eq!(changed(&one.hashes, &two.hashes).0, DRIFT_SYSTEM);
    assert_eq!(one.hashes.messages_count, 2);
    assert_eq!(one.reasoning_bytes, 4 + "plan it".len() as u64);
    assert!(one.system_bytes > 0 && one.messages_bytes > 0);
}

#[test]
fn responses_input_and_instructions_are_read() {
    let body = json!({"model": "gpt-5.5", "instructions": "be brief", "input": [
        {"role": "developer", "content": "house rules"},
        {"type": "reasoning", "id": "rs_1", "summary": []},
        {"role": "user", "content": "hello"}
    ], "tools": [{"type": "function", "name": "shell", "description": "run"}]});
    let seen = Segments::of(&body, ApiFamily::OpenAiResponses, &HeaderMap::new(), None);
    assert_eq!(seen.hashes.messages_count, 2);
    assert_eq!(seen.tools_count, 1);
    assert!(seen.reasoning_bytes > 0);
    let text = json!({"model": "gpt-5.5", "input": "hello"});
    let seen = Segments::of(&text, ApiFamily::OpenAiResponses, &HeaderMap::new(), None);
    assert_eq!(seen.hashes.messages_count, 1);
}

#[test]
fn one_hour_markers_are_found_where_the_api_reads_them() {
    let mut body = turn(json!([
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "text", "text": "x", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ]}
        ]}
    ]));
    assert!(anthropic(&body).one_hour);
    body["messages"][0]["content"][0]["content"][0]["cache_control"]["ttl"] = json!("5m");
    assert!(!anthropic(&body).one_hour);
}

#[test]
fn volatile_values_are_counted_by_shape() {
    let mut seen = Volatile::default();
    scan_volatile(
        b"Today is 2026-11-20. Started 2026-11-20T10:15:00Z, session \
              3f2b8c1e-9d4a-4b7c-8e21-0a1b2c3d4e5f, token \
              eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJlLWJ5dGVz",
        &mut seen,
    );
    assert_eq!(
        (seen.dates, seen.timestamps, seen.uuids, seen.jwts),
        (1, 1, 1, 1)
    );

    // Shapes that only resemble them.
    let mut none = Volatile::default();
    scan_volatile(
        b"build 1234-56-78, tool_search_tool_regex_20251119, v2026-13-01, \
              claude-opus-4-5-20251101, range 10-20-30, eyJ.short.x, \
              deadbeef-dead-beef-dead-beefdeadbeefX",
        &mut none,
    );
    assert!(!none.any(), "{none:?}");
}

/// The provider caches what was sent, so the opening is sized from the
/// outgoing body: a tool the proxy added is in it, a deferred one is not.
#[test]
fn the_opening_is_sized_from_what_went_upstream() {
    let incoming = turn(json!([{"role": "user", "content": "hello"}]));
    let mut outgoing = incoming.clone();
    let added = json!({
        "name": "optscale_kompressor_retrieve",
        "description": "fetch back elided content ".repeat(40),
        "input_schema": {"type": "object"}
    });
    let deferred = json!({"name": "Later", "description": "x".repeat(900), "defer_loading": true});
    if let Some(tools) = outgoing["tools"].as_array_mut() {
        tools.push(added.clone());
        tools.push(deferred);
    }
    let (client, sent) = (anthropic(&incoming), anthropic(&outgoing));
    let seen = observation(
        ApiFamily::AnthropicMessages,
        &client,
        &sent,
        Compared::default(),
        5,
        None,
    );
    let arrived = seen.system_bytes + seen.tools_bytes;
    assert!(arrived > 0);
    assert_eq!(
        u64::from(seen.opening_bytes),
        u64::from(arrived) + size_of(&added)
    );
    let unchanged = observation(
        ApiFamily::AnthropicMessages,
        &client,
        &client,
        Compared::default(),
        5,
        None,
    );
    assert_eq!(unchanged.opening_bytes, arrived);
}

#[test]
fn volatile_values_are_reported_only_where_they_are_news() {
    let mut body = turn(json!([{"role": "user", "content": "2026-11-20"}]));
    body["system"][0]["text"] = json!("Today's date is 2026-11-20.");
    let mut segments = anthropic(&body);
    assert!(!segments.volatile.any(), "reducing a body does not scan it");
    segments.scan_volatile(&body, ApiFamily::AnthropicMessages);
    let first = observation(
        ApiFamily::AnthropicMessages,
        &segments,
        &segments,
        Compared::default(),
        10,
        None,
    );
    assert_eq!(
        first.volatile.map(|v| v.dates),
        Some(1),
        "the message is not scanned"
    );
    let settled = Compared {
        compared: true,
        previous_one_hour: Some(true),
        ..Compared::default()
    };
    let later = observation(
        ApiFamily::AnthropicMessages,
        &segments,
        &segments,
        settled,
        10,
        Some(Idle {
            idle_ms: 42,
            was_warm: true,
            continues: true,
            opened_with: Some(18_300),
        }),
    );
    assert_eq!(later.volatile, None);
    assert_eq!(
        (later.idle_ms, later.was_warm, later.lifetime_s),
        (Some(42), true, Some(3_600))
    );
    assert_eq!((first.continues, later.continues), (None, Some(true)));
    assert_eq!((first.shared_read, later.shared_read), (0, 18_300));
    assert_eq!(first.lifetime_s, None, "no earlier request to have asked");
}

/// The scan is paid for only on a request whose result would be
/// reported: one with nothing before it, a branch, or one whose
/// instructions or tools moved.
#[test]
fn the_volatile_scan_is_asked_for_only_where_it_is_news() {
    let tracker = DriftTracker::default();
    let one = turn(json!([{"role": "user", "content": "hello"}]));
    let two = turn(json!([
        {"role": "user", "content": "hello"},
        {"role": "assistant", "content": "hi"},
        {"role": "user", "content": "again"}
    ]));
    assert!(tracker.opening_is_news(7, &anthropic(&one)), "never seen");
    observe(&tracker, &one, &one);
    assert!(
        !tracker.opening_is_news(7, &anthropic(&two)),
        "an appended turn"
    );
    observe(&tracker, &two, &two);
    assert!(!tracker.opening_is_news(7, &anthropic(&two)));
    assert!(tracker.opening_is_news(7, &anthropic(&one)), "a branch");
    let mut retooled = two.clone();
    retooled["tools"][0]["description"] = json!("Read a file at 2026-11-20T10:00:00Z");
    assert!(tracker.opening_is_news(7, &anthropic(&retooled)));
    let mut reworded = two.clone();
    reworded["system"][0]["text"] = json!("You are another agent.");
    assert!(tracker.opening_is_news(7, &anthropic(&reworded)));
    // Whatever asks, the answer agrees with what the comparison reports.
    for body in [&two, &retooled, &reworded] {
        let tracker = DriftTracker::default();
        observe(&tracker, &two, &two);
        let news = tracker.opening_is_news(7, &anthropic(body));
        let seen = observe(&tracker, body, body);
        let reported =
            seen.drift_in & (DRIFT_SYSTEM | DRIFT_TOOL_DEFS | DRIFT_TOOL_ORDER | DRIFT_TOOL_SET);
        assert_eq!(news, reported != 0);
    }
}

/// Instructions on every family, and descriptions of rendered tools only.
#[test]
fn the_volatile_scan_reads_instructions_and_rendered_tool_descriptions() {
    let scanned = |body: &Value, family| {
        let mut segments = Segments::of(body, family, &HeaderMap::new(), None);
        segments.scan_volatile(body, family);
        segments.volatile
    };
    let anthropic = json!({
        "system": "Session 123e4567-e89b-12d3-a456-426614174000.",
        "tools": [
            {"name": "a", "description": "Built 2026-11-20.", "input_schema": {}},
            {"name": "b", "description": "Built 2026-11-19.", "input_schema": {},
             "defer_loading": true}
        ],
        "messages": [{"role": "user", "content": "2026-11-18"}]
    });
    let found = scanned(&anthropic, ApiFamily::AnthropicMessages);
    assert_eq!(
        (found.uuids, found.dates),
        (1, 1),
        "not the deferred tool, not the message"
    );
    let chat = json!({"messages": [
        {"role": "system", "content": "Today is 2026-11-20."},
        {"role": "user", "content": "2026-11-18"},
        {"role": "system", "content": "Later: 2026-11-17."}
    ], "tools": [{"type": "function",
                  "function": {"name": "f", "description": "Since 2026-11-16."}}]});
    assert_eq!(scanned(&chat, ApiFamily::OpenAiChat).dates, 2);
    let responses = json!({"instructions": "Today is 2026-11-20.", "input": "2026-11-18"});
    assert_eq!(scanned(&responses, ApiFamily::OpenAiResponses).dates, 1);
}

/// A request that went out as it arrived after all is remembered so.
#[test]
fn a_body_sent_as_received_is_what_the_next_request_is_compared_with() {
    let tracker = DriftTracker::default();
    let one = turn(json!([{"role": "user", "content": "hello"}]));
    let rewritten = turn(json!([{"role": "user", "content": "h…"}]));
    let two = turn(json!([
        {"role": "user", "content": "hello"},
        {"role": "assistant", "content": "hi"}
    ]));
    let segments = |body| anthropic(body);
    // Believed sent rewritten, the next request reads as the proxy
    // putting a message back.
    tracker.observe(7, &segments(&one), &segments(&rewritten), 1);
    assert_eq!(observe(&tracker, &two, &two).drift_out, DRIFT_HISTORY);

    let tracker = DriftTracker::default();
    tracker.observe(7, &segments(&one), &segments(&rewritten), 1);
    tracker.sent_as_received(7, 2);
    tracker.sent_as_received(8, 1);
    assert_eq!(
        tracker.entries.lock().unwrap()[&7].outgoing,
        segments(&rewritten).hashes,
        "another request's correction, and another conversation's, change nothing"
    );
    tracker.sent_as_received(7, 1);
    assert_eq!(observe(&tracker, &two, &two).drift_out, 0);
}

/// What observing a request costs, measured on the committed Claude Code
/// capture: reducing it to segments as every request is, against doing
/// that with the whole-body count and the volatile scan this used to make
/// on each one. Prints; asserts nothing. Run with
/// `cargo test --release -p kompressor-proxy --lib observing_a_request -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn observing_a_request_costs_this_much() {
    use std::io::Read;
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/claude-capture.jsonl.gz"
    );
    let mut text = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap())
        .read_to_string(&mut text)
        .unwrap();
    let bodies: Vec<(usize, Value)> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|record| {
            let raw = record["body"].as_str()?;
            Some((raw.len(), serde_json::from_str(raw).ok()?))
        })
        .collect();
    let family = ApiFamily::AnthropicMessages;
    let headers = HeaderMap::new();
    let rounds = 20;
    let per_request =
        |took: std::time::Duration| took.as_secs_f64() * 1e6 / (rounds * bodies.len()) as f64;
    let began = Instant::now();
    for _ in 0..rounds {
        for (_, body) in &bodies {
            let mut segments = Segments::of(body, family, &headers, None);
            segments.scan_volatile(body, family);
            std::hint::black_box(segments);
        }
    }
    let before = per_request(began.elapsed());
    let began = Instant::now();
    for _ in 0..rounds {
        for (len, body) in &bodies {
            std::hint::black_box(Segments::sized(body, *len as u64, family, &headers, None));
        }
    }
    let after = per_request(began.elapsed());
    let bytes = bodies.iter().map(|(len, _)| len).sum::<usize>() / bodies.len();
    eprintln!(
        "{} requests averaging {bytes} bytes: {before:.0} µs each counted and scanned, \
             {after:.0} µs each as observed now ({:.0}% less)",
        bodies.len(),
        (1.0 - after / before) * 100.0
    );
}

/// A tracker that cannot be read asks for no scan and corrects nothing.
#[test]
fn a_poisoned_tracker_asks_for_no_scan() {
    let tracker = std::sync::Arc::new(DriftTracker::default());
    let one = turn(json!([{"role": "user", "content": "hello"}]));
    observe(&tracker, &one, &one);
    let poisoner = tracker.clone();
    let _ = std::thread::spawn(move || {
        let _held = poisoner.entries.lock().unwrap();
        panic!("poison the tracker");
    })
    .join();
    assert!(!tracker.opening_is_news(7, &anthropic(&one)));
    assert!(!tracker.opening_is_news(8, &anthropic(&one)));
    tracker.sent_as_received(7, 0);
    assert_eq!(observe(&tracker, &one, &one), Compared::default());
}

/// The fingerprint the body capture records is the hash drift compares:
/// the same for the same set however it is spelt, different for another.
#[test]
fn the_beta_fingerprint_is_of_the_set() {
    let with = |value: &'static str| {
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-beta", http::HeaderValue::from_static(value));
        beta_fingerprint(&headers)
    };
    assert_eq!(with("a-2025, b-2025"), with("B-2025,a-2025,a-2025"));
    assert_ne!(with("a-2025"), with("a-2025,b-2025"));
    assert_eq!(
        beta_fingerprint(&HeaderMap::new()),
        anthropic(&turn(json!([]))).hashes.beta
    );
}

#[test]
fn a_native_tool_search_entry_is_noticed() {
    let mut body = turn(json!([]));
    assert!(!anthropic(&body).tool_search);
    body["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "tool_search_tool_regex_20251119", "name": "tool_search_tool_regex"}));
    let seen = anthropic(&body);
    assert!(seen.tool_search);
    assert_eq!(
        (seen.tools_count, seen.tools_deferred),
        (3, 0),
        "and it is rendered"
    );
    let openai = json!({"input": "go", "tools": [
        {"type": "function", "name": "shell", "parameters": {}},
        {"type": "tool_search"}
    ]});
    assert!(Segments::of(&openai, ApiFamily::OpenAiResponses, &HeaderMap::new(), None).tool_search);
    // A tool the client merely named that way is a function like any other.
    let named = json!({"tools": [{"name": "tool_search", "input_schema": {}}], "messages": []});
    assert!(!anthropic(&named).tool_search);
}

#[test]
fn history_past_the_kept_hashes_is_still_compared() {
    let messages = |changed: &str, extra: usize| {
        let mut all: Vec<Value> = (0..MESSAGES_KEPT + 3)
            .map(|index| json!({"role": "user", "content": format!("m{index}")}))
            .collect();
        all.push(json!({"role": "user", "content": changed}));
        all.extend((0..extra).map(|index| json!({"role": "user", "content": format!("n{index}")})));
        turn(Value::Array(all))
    };
    let count = MESSAGES_KEPT + 4;
    let at = |body: &Value| {
        Segments::of(
            body,
            ApiFamily::AnthropicMessages,
            &HeaderMap::new(),
            Some(count),
        )
    };
    let one = at(&messages("x", 0));
    assert_eq!(one.hashes.messages.len(), MESSAGES_KEPT);
    // Grown by two turns, and unchanged up to where the last one ended.
    assert_eq!(changed(&one.hashes, &at(&messages("x", 2)).hashes).0, 0);
    // Grown, and changed past the kept hashes.
    assert_eq!(
        changed(&one.hashes, &at(&messages("y", 2)).hashes),
        (DRIFT_HISTORY, Some(MESSAGES_KEPT as u32))
    );
}

#[test]
fn the_table_stays_bounded() {
    let tracker = DriftTracker::default();
    let segments = anthropic(&turn(json!([])));
    for conversation in 0..(REMEMBER as u64 + 16) {
        tracker.observe(conversation, &segments, &segments, 0);
    }
    assert_eq!(tracker.tracked(), REMEMBER);
}
