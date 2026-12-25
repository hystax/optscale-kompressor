//! Keeping an Anthropic conversation's cache warm while the client runs a tool.
//!
//! What these pin down is what the provider sees and what the bill records:
//! pings go out only after a `tool_use` stop, at the configured interval, as
//! the same request with `max_tokens` of 0; they stop when the client comes
//! back, when the cap is reached, and when a ping finds the cache gone; and
//! each one is filed as its own `keep_warm` row.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, Request, ResponseTemplate};

use support::{Harness, anthropic_body, first_handle, log_payload, proxy_rows};

const INTERVAL: Duration = Duration::from_millis(150);

/// A request the proxy sent on its own. No client request here asks for so
/// little.
fn is_ping(body: &Value) -> bool {
    body["max_tokens"]
        .as_u64()
        .is_some_and(|tokens| tokens <= 1)
}

/// [`is_ping`] as a matcher.
fn is_a_ping(request: &Request) -> bool {
    serde_json::from_slice(&request.body).is_ok_and(|body| is_ping(&body))
}

fn budgets(pings: &[Value]) -> Vec<u64> {
    pings
        .iter()
        .map(|ping| ping["max_tokens"].as_u64().unwrap())
        .collect()
}

async fn keeping_warm(max_pings: u32) -> Harness {
    Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.cache_keep_warm_max_pings = max_pings;
    })
    .await
}

fn conversation(turns: usize) -> Value {
    let mut messages = vec![json!({"role": "user", "content": "Build the project."})];
    for turn in 0..turns {
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": format!("toolu_{turn}"), "name": "bash",
             "input": {"command": "make"}}
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": format!("toolu_{turn}"), "content": "ok"}
        ]}));
    }
    json!({
        "model": "claude-opus-5-5",
        "max_tokens": 32000,
        "thinking": {"type": "adaptive"},
        "system": [{"type": "text", "text": "You are an agent.",
                    "cache_control": {"type": "ephemeral"}}],
        "messages": messages,
    })
}

fn answer(stop_reason: &str) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "content": [{"type": "tool_use", "id": "toolu_x", "name": "bash", "input": {"command": "make"}}],
        "stop_reason": stop_reason,
        "usage": {"input_tokens": 3, "cache_read_input_tokens": 4000,
                  "cache_creation_input_tokens": 200, "output_tokens": 40}
    })
}

/// The upstream: pings are answered as a cache read, everything else with
/// `stop_reason`.
async fn answering(harness: &Harness, stop_reason: &str, ping_reads: u32) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(is_a_ping)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_ping", "type": "message", "role": "assistant",
            "content": [], "stop_reason": "max_tokens",
            "usage": {"input_tokens": 3, "cache_read_input_tokens": ping_reads,
                      "cache_creation_input_tokens": 0, "output_tokens": 0}
        })))
        .with_priority(1)
        .mount(&harness.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer(stop_reason)))
        .with_priority(2)
        .mount(&harness.server)
        .await;
}

async fn pings(harness: &Harness) -> Vec<Value> {
    harness
        .upstream_json()
        .await
        .into_iter()
        .filter(is_ping)
        .collect()
}

#[tokio::test]
async fn a_tool_use_stop_is_kept_warm_until_the_cap_with_the_request_the_provider_cached() {
    let harness = keeping_warm(3).await;
    answering(&harness, "tool_use", 4000).await;
    let body = conversation(1);
    harness.post("/v1/messages", &body).await;

    tokio::time::sleep(INTERVAL * 6).await;
    let sent = harness.upstream_json().await;
    let pings = pings(&harness).await;
    assert_eq!(pings.len(), 3, "stops at the cap");
    for ping in &pings {
        let mut expected = sent[0].clone();
        expected["max_tokens"] = json!(0);
        expected["stream"] = json!(false);
        assert_eq!(
            ping, &expected,
            "the request the provider cached, made cheap"
        );
    }
    assert_eq!(
        harness.state.keepwarm().armed(),
        0,
        "a timer that ran out is gone"
    );

    let rows = proxy_rows(&harness.events);
    let warm: Vec<_> = rows.iter().filter(|row| row.keep_warm).collect();
    assert_eq!(warm.len(), 3, "every ping is in the bill");
    let client = rows
        .iter()
        .find(|row| !row.keep_warm)
        .expect("the client's row");
    for (n, row) in warm.iter().enumerate() {
        assert_eq!(
            row.request_id,
            format!("{}.keepwarm{}", client.request_id, n + 1)
        );
        assert_eq!(
            row.conversation, client.conversation,
            "filed to its conversation"
        );
        assert_eq!(row.cache_read_tokens, Some(4000));
        assert_eq!(row.completion_tokens, Some(0));
        assert_eq!(row.status, Some(200));
    }
}

#[tokio::test]
async fn pings_stop_short_of_the_cap_once_waits_that_long_have_stopped_being_answered() {
    use kompressor_proxy::keepwarm::WaitKind;
    let harness = keeping_warm(6).await;
    answering(&harness, "tool_use", 4000).await;
    // What this deployment has seen: waits that reach a ping are answered
    // behind the first or the second, or never.
    for _ in 0..40 {
        let keepwarm = harness.state.keepwarm();
        keepwarm.record_wait(WaitKind::Tool, INTERVAL, Some(INTERVAL + INTERVAL / 2));
        keepwarm.record_wait(WaitKind::Tool, INTERVAL, Some(INTERVAL * 2 + INTERVAL / 2));
        keepwarm.record_wait(WaitKind::Tool, INTERVAL, None);
    }
    harness.post("/v1/messages", &conversation(1)).await;

    tokio::time::sleep(INTERVAL * 8).await;
    assert_eq!(pings(&harness).await.len(), 2, "not the six the cap allows");
    assert_eq!(harness.state.keepwarm().learned_stops(), 1);
    assert_eq!(harness.state.keepwarm().armed(), 0, "and the timer is gone");
}

#[tokio::test]
async fn the_learned_stop_can_be_turned_off() {
    use kompressor_proxy::keepwarm::WaitKind;
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.cache_keep_warm_max_pings = 3;
        config.proxy.cache_keep_warm_learned_stop = false;
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    for _ in 0..40 {
        harness
            .state
            .keepwarm()
            .record_wait(WaitKind::Tool, INTERVAL, None);
    }
    harness.post("/v1/messages", &conversation(1)).await;

    tokio::time::sleep(INTERVAL * 6).await;
    assert_eq!(pings(&harness).await.len(), 3, "every ping the cap allows");
    assert_eq!(harness.state.keepwarm().learned_stops(), 0);
}

#[tokio::test]
async fn a_turn_that_ended_is_not_kept_warm() {
    let harness = keeping_warm(3).await;
    answering(&harness, "end_turn", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
    assert_eq!(harness.state.keepwarm().armed(), 0);
}

#[tokio::test]
async fn it_is_on_by_default() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm_interval = INTERVAL;
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL + INTERVAL / 2).await;
    assert_eq!(pings(&harness).await.len(), 1);
}

#[tokio::test]
async fn it_can_be_turned_off() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = false;
        config.proxy.cache_keep_warm_interval = INTERVAL;
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
}

/// What is kept warm at once is bounded, because each timer holds the request
/// it re-sends. A wait past the bound is left to lapse; one already being kept
/// warm goes on, and takes over its own slot when its conversation moves on.
#[tokio::test]
async fn no_more_conversations_are_kept_warm_at_once_than_the_deployment_allows() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        // Long enough that nothing ends on its own while this looks.
        config.proxy.cache_keep_warm_interval = Duration::from_secs(60);
        config.proxy.cache_keep_warm_max_pings = 3;
        config.proxy.cache_keep_warm_max_conversations = 1;
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    let another = |turns| {
        let mut body = conversation(turns);
        body["messages"][0]["content"] = json!("Deploy the project.");
        body
    };

    harness.post("/v1/messages", &conversation(1)).await;
    assert_eq!(harness.state.keepwarm().armed(), 1);
    assert_eq!(harness.state.keepwarm().refused(), 0);

    harness.post("/v1/messages", &another(1)).await;
    assert_eq!(
        (
            harness.state.keepwarm().armed(),
            harness.state.keepwarm().refused()
        ),
        (1, 1),
        "a second conversation is not armed past the limit"
    );

    // The first conversation's next turn replaces its own timer.
    harness.post("/v1/messages", &conversation(2)).await;
    assert_eq!(
        (
            harness.state.keepwarm().armed(),
            harness.state.keepwarm().refused()
        ),
        (1, 1),
        "a conversation already kept warm is never refused"
    );
}

/// And `0` is no limit at all.
#[tokio::test]
async fn the_limit_on_conversations_kept_warm_can_be_lifted() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = Duration::from_secs(60);
        config.proxy.cache_keep_warm_max_conversations = 0;
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    let mut other = conversation(1);
    other["messages"][0]["content"] = json!("Deploy the project.");

    harness.post("/v1/messages", &conversation(1)).await;
    harness.post("/v1/messages", &other).await;
    assert_eq!(harness.state.keepwarm().armed(), 2);
    assert_eq!(harness.state.keepwarm().refused(), 0);
}

#[tokio::test]
async fn the_clients_next_request_stops_the_pings() {
    let harness = keeping_warm(20).await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL + INTERVAL / 2).await;
    assert_eq!(pings(&harness).await.len(), 1, "one interval, one ping");

    // The client comes back with the tool result; this answer ends the turn,
    // so nothing is armed again.
    harness.server.reset().await;
    answering(&harness, "end_turn", 4000).await;
    harness.post("/v1/messages", &conversation(2)).await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(
        pings(&harness).await.is_empty(),
        "no ping after the client's request"
    );
    assert_eq!(harness.state.keepwarm().armed(), 0);
}

#[tokio::test]
async fn a_ping_that_finds_the_cache_gone_is_the_last() {
    let harness = keeping_warm(5).await;
    answering(&harness, "tool_use", 0).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL * 4).await;
    assert_eq!(
        pings(&harness).await.len(),
        1,
        "a ping that read nothing wrote the prefix; another would write it again"
    );
}

#[tokio::test]
async fn a_one_hour_request_is_not_kept_warm() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.cache_ttl = kompressor_core::config::CacheTtl::OneHour;
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
}

/// The same when it is the client that asked for the hour. Only requests this
/// proxy had upgraded itself were skipped, so a client writing `"ttl": "1h"`
/// on its own markers was pinged every interval to refresh entries that had
/// most of an hour left.
#[tokio::test]
async fn a_request_the_client_marked_for_an_hour_is_not_kept_warm() {
    let harness = keeping_warm(3).await;
    answering(&harness, "tool_use", 4000).await;
    let mut body = conversation(1);
    fn to_an_hour(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(marker) = object.get_mut("cache_control") {
                    *marker = json!({"type": "ephemeral", "ttl": "1h"});
                }
                object.values_mut().for_each(to_an_hour);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(to_an_hour),
            _ => {}
        }
    }
    to_an_hour(&mut body);
    assert!(body.to_string().contains("\"1h\""), "the fixture is marked");
    harness.post("/v1/messages", &body).await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
    assert_eq!(harness.state.keepwarm().armed(), 0);
}

#[tokio::test]
async fn a_request_with_no_cache_marker_is_not_kept_warm() {
    // Nothing was written to the cache, so a ping would only read the whole
    // prompt again at full price.
    let harness = keeping_warm(3).await;
    answering(&harness, "tool_use", 0).await;
    let mut body = conversation(1);
    body["system"][0]
        .as_object_mut()
        .unwrap()
        .remove("cache_control");
    harness.post("/v1/messages", &body).await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
    assert_eq!(harness.state.keepwarm().armed(), 0);
}

#[tokio::test]
async fn it_can_be_turned_on_for_anthropic_alone() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = false;
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.providers.insert(
            "anthropic".into(),
            kompressor_core::config::ProviderOverrides {
                cache_keep_warm: Some(true),
                ..Default::default()
            },
        );
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL + INTERVAL / 2).await;
    assert_eq!(pings(&harness).await.len(), 1);
}

#[tokio::test]
async fn a_streamed_tool_use_stop_is_kept_warm() {
    let harness = keeping_warm(1).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(is_a_ping)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message", "content": [], "stop_reason": "max_tokens",
            "usage": {"input_tokens": 3, "cache_read_input_tokens": 4000, "output_tokens": 0}
        })))
        .with_priority(1)
        .mount(&harness.server)
        .await;
    let stream = [
        r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"cache_read_input_tokens":4000,"cache_creation_input_tokens":200,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_x","name":"bash","input":{}}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"make\"}"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":40}}"#,
        r#"{"type":"message_stop"}"#,
    ]
    .iter()
    .map(|data| {
        let event = serde_json::from_str::<Value>(data).unwrap()["type"]
            .as_str()
            .unwrap()
            .to_string();
        format!("event: {event}\ndata: {data}\n\n")
    })
    .collect::<String>();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
        .with_priority(2)
        .mount(&harness.server)
        .await;
    let mut body = conversation(1);
    body["stream"] = json!(true);
    let reply = harness.post("/v1/messages", &body).await;
    assert!(reply.text().contains("tool_use"));
    tokio::time::sleep(INTERVAL * 3).await;
    let pings = pings(&harness).await;
    assert_eq!(pings.len(), 1);
    assert_eq!(pings[0]["stream"], false);
    assert_eq!(pings[0]["max_tokens"], 0);
}

#[tokio::test]
async fn a_prompt_too_short_to_cache_or_a_failed_answer_is_not_kept_warm() {
    // Too short: under the smallest prompt the provider caches.
    let short = keeping_warm(3).await;
    let mut tiny = answer("tool_use");
    tiny["usage"] = json!({"input_tokens": 300, "cache_read_input_tokens": 0,
                           "cache_creation_input_tokens": 0, "output_tokens": 5});
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tiny))
        .mount(&short.server)
        .await;
    short.post("/v1/messages", &conversation(1)).await;

    // Failed: the provider's error is relayed and nothing is armed.
    let failed = keeping_warm(3).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(529).set_body_json(json!({
            "type": "error", "error": {"type": "overloaded_error", "message": "busy"},
            "stop_reason": "tool_use"
        })))
        .mount(&failed.server)
        .await;
    failed.post("/v1/messages", &conversation(1)).await;

    tokio::time::sleep(INTERVAL * 3).await;
    for harness in [&short, &failed] {
        assert!(pings(harness).await.is_empty());
        assert_eq!(harness.state.keepwarm().armed(), 0);
    }
}

#[tokio::test]
async fn a_conversation_has_one_timer_and_it_pings_the_latest_request() {
    let harness = keeping_warm(20).await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    harness.post("/v1/messages", &conversation(2)).await;
    assert_eq!(
        harness.state.keepwarm().armed(),
        1,
        "the second replaced the first"
    );

    tokio::time::sleep(INTERVAL + INTERVAL / 2).await;
    let pings = pings(&harness).await;
    assert_eq!(pings.len(), 1, "one timer, one ping per interval");
    assert_eq!(
        pings[0]["messages"].as_array().map(Vec::len),
        Some(5),
        "the ping is the request the provider cached last"
    );
}

#[tokio::test]
async fn another_conversation_that_opens_the_same_way_gets_a_timer_of_its_own() {
    // Two attempts at one task open with the same message. The second
    // attempt's first request replays only the start of the first's history,
    // so it is filed as a conversation of its own: it must neither cancel the
    // first attempt's pings nor replace them, and is kept warm itself.
    let harness = keeping_warm(20).await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(0)).await;
    harness.post("/v1/messages", &conversation(3)).await;
    harness.post("/v1/messages", &conversation(0)).await;
    assert_eq!(harness.state.keepwarm().armed(), 2);

    tokio::time::sleep(INTERVAL * 2 + INTERVAL / 2).await;
    let mut pinged: Vec<_> = pings(&harness)
        .await
        .iter()
        .map(|ping| ping["messages"].as_array().map_or(0, Vec::len))
        .collect();
    pinged.sort_unstable();
    pinged.dedup();
    assert_eq!(
        pinged,
        [1, 7],
        "each attempt is pinged with its own request: {pinged:?}"
    );

    // The first attempt coming back replaces only its own timer: what is
    // pinged for it from then on is its new request.
    let before = pings(&harness).await.len();
    harness.post("/v1/messages", &conversation(4)).await;
    assert_eq!(harness.state.keepwarm().armed(), 2);
    tokio::time::sleep(INTERVAL * 2 + INTERVAL / 2).await;
    let mut after: Vec<_> = pings(&harness).await[before..]
        .iter()
        .map(|ping| ping["messages"].as_array().map_or(0, Vec::len))
        .collect();
    after.sort_unstable();
    after.dedup();
    assert_eq!(
        after,
        [1, 9],
        "the first attempt's latest request: {after:?}"
    );
}

/// A conversation whose agent put a job in the background, and — when
/// `reported` — has since been told it finished.
fn with_background_task(reported: bool) -> Value {
    let mut body = conversation(1);
    let messages = body["messages"].as_array_mut().unwrap();
    messages.push(json!({"role": "assistant", "content": [
        {"type": "tool_use", "id": "toolu_bg", "name": "bash",
         "input": {"command": "make train", "run_in_background": true}}
    ]}));
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_bg",
         "content": "Command running in background with ID: b2s048qdc. You will be notified when it completes."}
    ]}));
    if reported {
        messages.push(json!({"role": "user", "content": [{"type": "text", "text":
            "[SYSTEM NOTIFICATION - NOT USER INPUT]\n<task-notification>\n<task-id>b2s048qdc</task-id>\n<status>completed</status>"}]}));
    }
    body
}

async fn keeping_background_warm(background_pings: u32) -> Harness {
    Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.cache_keep_warm_max_pings = 5;
        config.proxy.cache_keep_warm_background_pings = background_pings;
    })
    .await
}

#[tokio::test]
async fn an_end_turn_with_a_background_task_running_is_kept_warm_under_its_own_cap() {
    let harness = keeping_background_warm(2).await;
    answering(&harness, "end_turn", 4000).await;
    harness
        .post("/v1/messages", &with_background_task(false))
        .await;
    tokio::time::sleep(INTERVAL * 5).await;
    assert_eq!(
        pings(&harness).await.len(),
        2,
        "the background cap, not the tool_use one"
    );
    assert_eq!(harness.state.keepwarm().armed(), 0);
}

#[tokio::test]
async fn an_end_turn_waiting_only_on_a_watch_stops_at_its_expiry() {
    // A watch says how long it lives. If the agent ended its turn with nothing
    // but a watch running and has not come back by the time the watch must
    // have expired, it is not coming back: the pings stop there, not at the
    // background cap.
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.cache_keep_warm_max_pings = 20;
        config.proxy.cache_keep_warm_background_pings = 20;
    })
    .await;
    answering(&harness, "end_turn", 4000).await;
    let mut body = conversation(1);
    let messages = body["messages"].as_array_mut().unwrap();
    messages.push(json!({"role": "assistant", "content": [
        {"type": "tool_use", "id": "toolu_m", "name": "Monitor",
         "input": {"command": "tail -f train.log", "timeout_ms": 1000}}
    ]}));
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_m",
         "content": "Monitor started (task bwatch01, expires in 1s unless the source ends first). You will be notified on each event."}
    ]}));
    harness.post("/v1/messages", &body).await;

    tokio::time::sleep(INTERVAL * 14).await;
    assert_eq!(
        pings(&harness).await.len(),
        7,
        "one second at 150 ms is seven pings, not the background cap of 20"
    );
    assert_eq!(harness.state.keepwarm().armed(), 0);
}

#[tokio::test]
async fn an_end_turn_after_the_task_was_reported_is_not_kept_warm() {
    let harness = keeping_background_warm(2).await;
    answering(&harness, "end_turn", 4000).await;
    harness
        .post("/v1/messages", &with_background_task(true))
        .await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
}

#[tokio::test]
async fn background_waits_can_be_left_out() {
    let harness = keeping_background_warm(0).await;
    answering(&harness, "end_turn", 4000).await;
    harness
        .post("/v1/messages", &with_background_task(false))
        .await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
}

#[tokio::test]
async fn a_tool_use_stop_keeps_its_own_cap_with_a_background_task_running() {
    let harness = keeping_background_warm(1).await;
    answering(&harness, "tool_use", 4000).await;
    harness
        .post("/v1/messages", &with_background_task(false))
        .await;
    tokio::time::sleep(INTERVAL * 7).await;
    assert_eq!(
        pings(&harness).await.len(),
        5,
        "tool_use waits are not shortened"
    );
}

#[tokio::test]
async fn the_background_cap_never_exceeds_the_overall_one() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.cache_keep_warm_max_pings = 1;
        config.proxy.cache_keep_warm_background_pings = 4;
    })
    .await;
    answering(&harness, "end_turn", 4000).await;
    harness
        .post("/v1/messages", &with_background_task(false))
        .await;
    tokio::time::sleep(INTERVAL * 6).await;
    assert_eq!(pings(&harness).await.len(), 1);
}

#[tokio::test]
async fn the_clients_next_request_ends_a_background_wait_too() {
    let harness = keeping_background_warm(10).await;
    answering(&harness, "end_turn", 4000).await;
    harness
        .post("/v1/messages", &with_background_task(false))
        .await;
    tokio::time::sleep(INTERVAL + INTERVAL / 2).await;
    assert_eq!(pings(&harness).await.len(), 1);

    // The notification arrives: the task is reported, and this turn ends.
    harness.server.reset().await;
    answering(&harness, "end_turn", 4000).await;
    harness
        .post("/v1/messages", &with_background_task(true))
        .await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
    assert_eq!(harness.state.keepwarm().armed(), 0);
}

#[tokio::test]
async fn a_short_prompt_is_not_kept_warm_for_a_background_task_either() {
    let harness = keeping_background_warm(2).await;
    let mut tiny = answer("end_turn");
    tiny["usage"] = json!({"input_tokens": 300, "output_tokens": 5});
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tiny))
        .mount(&harness.server)
        .await;
    harness
        .post("/v1/messages", &with_background_task(false))
        .await;
    tokio::time::sleep(INTERVAL * 3).await;
    assert!(pings(&harness).await.is_empty());
}

#[tokio::test]
async fn a_streamed_end_turn_with_a_background_task_running_is_kept_warm() {
    let harness = keeping_background_warm(1).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(is_a_ping)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message", "content": [], "stop_reason": "max_tokens",
            "usage": {"input_tokens": 3, "cache_read_input_tokens": 4000, "output_tokens": 0}
        })))
        .with_priority(1)
        .mount(&harness.server)
        .await;
    let stream = [
        r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"cache_read_input_tokens":4000,"cache_creation_input_tokens":200,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Waiting on the build."}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":6}}"#,
        r#"{"type":"message_stop"}"#,
    ]
    .iter()
    .map(|data| {
        let event = serde_json::from_str::<Value>(data).unwrap()["type"]
            .as_str()
            .unwrap()
            .to_string();
        format!("event: {event}\ndata: {data}\n\n")
    })
    .collect::<String>();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
        .with_priority(2)
        .mount(&harness.server)
        .await;
    let mut body = with_background_task(false);
    body["stream"] = json!(true);
    let reply = harness.post("/v1/messages", &body).await;
    assert!(reply.text().contains("Waiting on the build."));
    tokio::time::sleep(INTERVAL * 3).await;
    assert_eq!(pings(&harness).await.len(), 1);
}

/// Tier 3.2: a ping whose reply cannot be read whole is filed as an error
/// and ends the keep-warm, instead of passing as a ping that read no cache.
#[tokio::test]
async fn a_ping_reply_that_cannot_be_read_is_recorded_as_a_failure() {
    let harness = keeping_warm(3).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(is_a_ping)
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(vec![b' '; 2 * 1024 * 1024], "application/json"),
        )
        .with_priority(1)
        .mount(&harness.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer("tool_use")))
        .with_priority(2)
        .mount(&harness.server)
        .await;
    harness.post("/v1/messages", &conversation(1)).await;

    tokio::time::sleep(INTERVAL * 6).await;
    assert_eq!(
        pings(&harness).await.len(),
        1,
        "the unreadable ping is the last"
    );
    let rows = proxy_rows(&harness.events);
    let warm: Vec<_> = rows.iter().filter(|row| row.keep_warm).collect();
    assert_eq!(warm.len(), 1);
    assert!(
        warm[0].error.as_deref().is_some_and(
            |e| e.contains("fixed 1 MiB ping limit") && !e.contains("proxy.max_body_bytes")
        ),
        "{:?}",
        warm[0].error
    );
    assert_eq!(warm[0].cache_read_tokens, None, "no usage invented");
}

#[tokio::test]
async fn a_ping_the_edge_refused_on_a_stale_connection_goes_again_on_a_new_one() {
    // A client that can be replaced at once, rather than ten seconds after it
    // was built: see `kompressor_proxy::client`.
    let client = kompressor_proxy::UpstreamClient::rebuilding_with_floor(
        || reqwest::Client::builder().build(),
        None,
        Duration::ZERO,
    )
    .unwrap();
    let harness = Harness::with_client(
        |config| {
            config.proxy.cache_keep_warm = true;
            config.proxy.cache_keep_warm_interval = INTERVAL;
            config.proxy.cache_keep_warm_max_pings = 3;
        },
        client,
    )
    .await;
    // The first ping lands on a connection the VPN left behind.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(is_a_ping)
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {"type": "forbidden", "message": "Request not allowed"}
        })))
        .up_to_n_times(1)
        // Same priority as the ping answer, mounted first, so it is tried first.
        .with_priority(1)
        .mount(&harness.server)
        .await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;

    tokio::time::sleep(INTERVAL * 6).await;
    assert_eq!(
        pings(&harness).await.len(),
        4,
        "the refused ping went again, and keep-warm went on to its cap"
    );
    let rows = proxy_rows(&harness.events);
    let warm: Vec<_> = rows.iter().filter(|row| row.keep_warm).collect();
    assert_eq!(
        warm.len(),
        3,
        "one row per ping: the retry's answer is the ping's"
    );
    assert!(warm.iter().all(|row| row.status == Some(200)));
}

/// Replayed retrieve exchanges make the body sent longer than the client's own
/// conversation. Counted by that body, the client's next request looked like a
/// shorter, unrelated one, and the pings went on after the conversation ended.
#[tokio::test]
async fn a_conversation_with_replayed_retrieves_still_stops_its_own_pings() {
    const ROUNDS: usize = 2;
    let interval = Duration::from_millis(400);
    let harness = Harness::with(|config| {
        config.proxy.retrieve_replay = true;
        config.proxy.cache_keep_warm = true;
        config.proxy.cache_keep_warm_interval = interval;
        config.proxy.cache_keep_warm_max_pings = 3;
    })
    .await;
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let text = String::from_utf8_lossy(&request.body).into_owned();
            let body: Value = serde_json::from_str(&text).unwrap();
            let reply = |content: Value, stop: &str| {
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "m", "type": "message", "role": "assistant",
                    "content": [content], "stop_reason": stop,
                    "usage": {"input_tokens": 3, "cache_read_input_tokens": 4000,
                              "cache_creation_input_tokens": 200, "output_tokens": 4}
                }))
            };
            let call = |id: &str, name: &str, input: Value| {
                reply(
                    json!({"type": "tool_use", "id": id, "name": name, "input": input}),
                    "tool_use",
                )
            };
            if body["max_tokens"] == 1 || text.contains("LAST") {
                return reply(json!({"type": "text", "text": "done"}), "end_turn");
            }
            if text.contains("toolu_b0") {
                return call("toolu_b1", "bash", json!({}));
            }
            let answered = (0..ROUNDS)
                .filter(|n| text.contains(&format!("\"tool_use_id\":\"toolu_r{n}\"")))
                .count();
            if answered == ROUNDS {
                return call("toolu_b0", "bash", json!({}));
            }
            let handle = first_handle(&body["messages"].to_string()).expect("a handle");
            call(
                &format!("toolu_r{answered}"),
                "optscale_kompressor_retrieve",
                json!({ "ref": handle }),
            )
        })
        .mount(&harness.server)
        .await;

    let mut body = anthropic_body(&log_payload(400));
    body["max_tokens"] = json!(32000);
    body["system"] = json!([{"type": "text", "text": "You are an agent.",
                             "cache_control": {"type": "ephemeral"}}]);
    harness.post("/v1/messages", &body).await;
    for (id, result) in [("toolu_b0", "ok"), ("toolu_b1", "LAST")] {
        let messages = body["messages"].as_array_mut().unwrap();
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": "bash", "input": {}}]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": result}]}));
        harness.post("/v1/messages", &body).await;
    }
    let longest = harness
        .upstream_json()
        .await
        .iter()
        .map(|sent| sent["messages"].as_array().unwrap().len())
        .max();
    assert!(
        longest > body["messages"].as_array().map(Vec::len),
        "the exchanges were replayed, or this shows nothing"
    );
    assert_eq!(harness.state.keepwarm().armed(), 0, "the turn is over");
}

#[tokio::test]
async fn a_ping_asks_for_no_output_and_its_empty_reply_keeps_the_cache_warm() {
    let harness = keeping_warm(2).await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;

    tokio::time::sleep(INTERVAL * 5).await;
    assert_eq!(
        budgets(&pings(&harness).await),
        [0, 0],
        "the first reply, empty, kept the timer going"
    );
    let rows = proxy_rows(&harness.events);
    let warm: Vec<_> = rows.iter().filter(|row| row.keep_warm).collect();
    assert_eq!(warm.len(), 2);
    for row in warm {
        assert_eq!(row.completion_tokens, Some(0));
        assert_eq!(row.cache_read_tokens, Some(4000));
        assert_eq!(row.error, None);
    }
}

#[tokio::test]
async fn a_request_the_provider_refuses_at_zero_is_pinged_for_one_token() {
    for (field, value) in [
        ("tool_choice", json!({"type": "any"})),
        ("tool_choice", json!({"type": "tool", "name": "bash"})),
        (
            "output_config",
            json!({"format": {"type": "json_schema", "schema": {"type": "object"}}}),
        ),
    ] {
        let harness = keeping_warm(2).await;
        answering(&harness, "tool_use", 4000).await;
        let mut body = conversation(1);
        body[field] = value;
        harness.post("/v1/messages", &body).await;
        tokio::time::sleep(INTERVAL * 5).await;
        assert_eq!(budgets(&pings(&harness).await), [1, 1], "{field}");
    }
}

/// An upstream that answers a ping for zero tokens with `status`.
async fn refusing_zero(harness: &Harness, status: u16) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_partial_json(json!({"max_tokens": 0})))
        .respond_with(ResponseTemplate::new(status).set_body_json(json!({
            "type": "error",
            "error": {"type": "invalid_request_error",
                      "message": "max_tokens: must be greater than or equal to 1"}
        })))
        .with_priority(1)
        .mount(&harness.server)
        .await;
}

#[tokio::test]
async fn a_refused_zero_ping_goes_again_for_one_token_at_once() {
    let harness = keeping_warm(3).await;
    refusing_zero(&harness, 400).await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;

    // Inside the first slot: the second ping is not due yet.
    tokio::time::sleep(INTERVAL + INTERVAL / 2).await;
    assert_eq!(budgets(&pings(&harness).await), [0, 1]);

    tokio::time::sleep(INTERVAL * 4).await;
    assert_eq!(
        budgets(&pings(&harness).await),
        [0, 1, 1, 1],
        "and zero is not tried again in this wait"
    );
    let rows = proxy_rows(&harness.events);
    let warm: Vec<_> = rows.iter().filter(|row| row.keep_warm).collect();
    assert_eq!(warm.len(), 3, "one row a slot; the refusal is not one");
    assert!(warm.iter().all(|row| row.status == Some(200)
        && row.error.is_none()
        && row.cache_read_tokens.unwrap() > 0));

    // The client comes back to a cache that is still warm.
    harness.post("/v1/messages", &conversation(2)).await;
    let rows = proxy_rows(&harness.events);
    let client = rows.iter().rfind(|row| !row.keep_warm).unwrap();
    assert!(client.cache_read_tokens.unwrap() > 0);
}

#[tokio::test]
async fn after_a_refusal_other_conversations_on_that_upstream_start_at_one() {
    let harness = keeping_warm(1).await;
    refusing_zero(&harness, 400).await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL * 2).await;
    assert_eq!(budgets(&pings(&harness).await), [0, 1]);

    let mut other = conversation(1);
    other["messages"][0]["content"] = json!("Run the linter.");
    harness.post("/v1/messages", &other).await;
    tokio::time::sleep(INTERVAL * 2).await;
    assert_eq!(budgets(&pings(&harness).await), [0, 1, 1]);
}

/// The fallback is for a refused budget, not for a ping that failed.
#[tokio::test]
async fn a_ping_refused_for_another_reason_still_ends_the_wait() {
    for status in [401, 429, 529] {
        let harness = keeping_warm(3).await;
        refusing_zero(&harness, status).await;
        answering(&harness, "tool_use", 4000).await;
        harness.post("/v1/messages", &conversation(1)).await;
        tokio::time::sleep(INTERVAL * 5).await;
        assert_eq!(budgets(&pings(&harness).await), [0], "{status}");
        let rows = proxy_rows(&harness.events);
        let warm: Vec<_> = rows.iter().filter(|row| row.keep_warm).collect();
        assert_eq!(warm.len(), 1);
        assert_eq!(warm[0].status, Some(status));
    }
}

/// A failed retry cannot establish whether the upstream accepts zero.
#[tokio::test]
async fn a_ping_refused_at_both_budgets_says_nothing_about_the_upstream() {
    for status in [400, 429, 503] {
        let harness = keeping_warm(1).await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(body_partial_json(json!({"max_tokens": 0})))
            .respond_with(ResponseTemplate::new(400))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&harness.server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(body_partial_json(json!({"max_tokens": 1})))
            .respond_with(ResponseTemplate::new(status))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&harness.server)
            .await;
        answering(&harness, "tool_use", 4000).await;
        harness.post("/v1/messages", &conversation(1)).await;
        tokio::time::sleep(INTERVAL * 3).await;
        assert_eq!(budgets(&pings(&harness).await), [0, 1]);

        let mut other = conversation(1);
        other["messages"][0]["content"] = json!("Run the linter.");
        harness.post("/v1/messages", &other).await;
        tokio::time::sleep(INTERVAL * 3).await;
        assert_eq!(budgets(&pings(&harness).await), [0, 1, 0], "{status}");
    }
}

/// Off, a ping is what it was before zero-token pings existed.
#[tokio::test]
async fn zero_token_pings_can_be_turned_off() {
    let harness = Harness::with(|config| {
        config.proxy.cache_keep_warm_interval = INTERVAL;
        config.proxy.cache_keep_warm_max_pings = 2;
        config.proxy.cache_keep_warm_zero_tokens = false;
    })
    .await;
    answering(&harness, "tool_use", 4000).await;
    harness.post("/v1/messages", &conversation(1)).await;
    tokio::time::sleep(INTERVAL * 5).await;
    let sent = harness.upstream_json().await;
    let pings = pings(&harness).await;
    assert_eq!(pings.len(), 2);
    for ping in &pings {
        let mut expected = sent[0].clone();
        expected["max_tokens"] = json!(1);
        expected["stream"] = json!(false);
        assert_eq!(ping, &expected);
    }
}
