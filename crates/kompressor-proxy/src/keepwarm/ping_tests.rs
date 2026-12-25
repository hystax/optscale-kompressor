use super::*;

fn sent() -> Value {
    json!({
        "model": "claude-opus-5-5",
        "max_tokens": 128000,
        "stream": true,
        "thinking": {"type": "adaptive"},
        "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
        "messages": [{"role": "user", "content": "hi"}],
    })
}

fn ping_for(body: &Value) -> Option<Ping> {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_ENCODING,
        HeaderValue::from_static("zstd"),
    );
    headers.insert(
        http::header::CONTENT_LENGTH,
        HeaderValue::from_static("999"),
    );
    headers.insert("x-api-key", HeaderValue::from_static("sk-test"));
    Ping::for_request(
        body,
        None,
        7,
        true,
        PingContext {
            url: "http://up/v1/messages",
            upstream_headers: &headers,
            request_id: "req",
            tenant: "t",
            upstream: "up",
        },
    )
}

#[test]
fn a_ping_changes_only_what_the_cache_key_ignores() {
    let ping = ping_for(&sent()).expect("a ping");
    let body: Value = serde_json::from_slice(&ping.body).unwrap();
    assert_eq!(body["max_tokens"], 0, "a ping asks for no output");
    assert_eq!(body["stream"], false);
    let mut expected = sent();
    expected["max_tokens"] = json!(0);
    expected["stream"] = json!(false);
    assert_eq!(body, expected, "everything that shapes the prompt is kept");
}

#[test]
fn a_ping_goes_out_plain_with_the_credentials_it_was_given() {
    let ping = ping_for(&sent()).expect("a ping");
    assert!(ping.headers.get(http::header::CONTENT_ENCODING).is_none());
    assert!(ping.headers.get(http::header::CONTENT_LENGTH).is_none());
    assert_eq!(ping.headers["x-api-key"], "sk-test");
}

#[test]
fn budgeted_thinking_has_no_cheap_ping() {
    let mut body = sent();
    body["thinking"] = json!({"type": "enabled", "budget_tokens": 4096});
    assert!(ping_for(&body).is_none());
}

/// One case per row of the table in docs/DESIGN.md §12.10.
#[test]
fn a_ping_asks_for_one_token_only_where_zero_is_refused() {
    use PingBudget::{One, Zero};
    let with = |key: &str, value: Value| {
        let mut body = sent();
        body[key] = value;
        body
    };
    for (case, body, expected) in [
        ("adaptive thinking", sent(), Some(Zero)),
        (
            "a thinking budget",
            with(
                "thinking",
                json!({"type": "enabled", "budget_tokens": 4096}),
            ),
            None,
        ),
        (
            "thinking enabled, no budget given",
            with("thinking", json!({"type": "enabled"})),
            None,
        ),
        (
            "thinking disabled",
            with("thinking", json!({"type": "disabled"})),
            Some(Zero),
        ),
        (
            "structured output",
            with("output_config", json!({"format": {"type": "json_schema"}})),
            Some(One),
        ),
        (
            "structured output, as the beta spelled it",
            with("output_format", json!({"type": "json_schema"})),
            Some(One),
        ),
        (
            "an effort is not a format",
            with("output_config", json!({"effort": "high"})),
            Some(Zero),
        ),
        (
            "a null format is none",
            with("output_config", json!({"format": null})),
            Some(Zero),
        ),
        (
            "one forced tool",
            with("tool_choice", json!({"type": "tool", "name": "bash"})),
            Some(One),
        ),
        (
            "any forced tool",
            with("tool_choice", json!({"type": "any"})),
            Some(One),
        ),
        (
            "tools left to the model",
            with("tool_choice", json!({"type": "auto"})),
            Some(Zero),
        ),
        (
            "no tools",
            with("tool_choice", json!({"type": "none"})),
            Some(Zero),
        ),
        ("compaction", with("compaction", json!({})), Some(One)),
    ] {
        assert_eq!(ping_budget(&body, true), expected, "{case}");
        // Turned off, or refused by this upstream: one token wherever there
        // is a ping at all.
        assert_eq!(
            ping_budget(&body, false),
            expected.map(|_| One),
            "{case}, zero ruled out"
        );
    }
}

#[test]
fn the_fallback_body_differs_only_in_max_tokens() {
    let mut body = sent();
    // Numbers keep their spelling and keys their order through the rebuild.
    body["temperature"] = serde_json::from_str("1.0").unwrap();
    let mut ping = ping_for(&body).expect("a ping");
    let zero = String::from_utf8(ping.body.to_vec()).unwrap();
    ping.fall_back_to_one();
    assert_eq!(ping.budget, PingBudget::One);
    let one = String::from_utf8(ping.body.to_vec()).unwrap();
    assert_eq!(
        one,
        zero.replace(r#""max_tokens":0"#, r#""max_tokens":1"#),
        "byte for byte"
    );
    ping.fall_back_to_one();
    assert_eq!(ping.body, one, "falling back twice changes nothing");
}
