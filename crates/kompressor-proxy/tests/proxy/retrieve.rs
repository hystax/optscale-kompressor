//! The retrieve tool: when it is offered, and what stands in for it.

use crate::support::{
    Harness, answered, answering, anthropic_body, chat_body, first_handle, log_payload,
    responses_body, without_our_tool,
};
use kompressor_core::config::RetrieveTool;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

#[tokio::test]
async fn the_retrieve_tool_is_offered_to_every_turn_of_a_recoverable_conversation() {
    // This used to assert the opposite — that a request carrying no handle got
    // no tool, on the reasoning that "a tool with nothing to fetch is prompt the
    // client pays for". True, and far cheaper than the alternative. A tools
    // block is part of the prompt the provider caches, so a tool that appears
    // partway through a conversation changes that prompt and the cache is lost
    // from the tools position on. Captured at the byte level on 2026-10-07: at a
    // turn where `cache_read` fell 11,648 -> 10,624 the conversation was
    // byte-identical and the agent's own tools block unchanged, while ours went
    // from 10,622 bytes without `optscale_kompressor_retrieve` to 13,207 with it.
    let harness = Harness::new().await;
    answering(&harness).await;

    harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;
    let with_handle = &harness.upstream_json().await[0];
    let tools = with_handle["tools"].as_array().expect("a tool list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["function"]["name"], "optscale_kompressor_retrieve");

    // A payload the engine has nothing to elide still gets the tool, because the
    // block has to be the same on every turn of the conversation.
    let prose = "The quick brown fox jumps over the lazy dog. ".repeat(200);
    harness
        .post("/v1/chat/completions", &chat_body(&prose))
        .await;
    let without = &harness.upstream_json().await[1];
    assert_eq!(
        without["tools"], with_handle["tools"],
        "the tools block must not depend on whether this particular turn \
         elided anything: that is what moves the prefix"
    );
}

#[tokio::test]
async fn the_tool_is_never_offered_when_the_operator_turned_it_off() {
    let harness = Harness::with(|config| config.proxy.retrieve_tool = RetrieveTool::Never).await;
    answering(&harness).await;

    harness
        .post("/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;
    let upstream = &harness.upstream_json().await[0];
    assert!(upstream.get("tools").is_none());
    assert!(
        upstream["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("ref:k_"),
        "the compression still happens; only the offer is withheld"
    );
}

#[tokio::test]
async fn a_client_running_its_own_retrieve_loop_is_left_to_run_it() {
    let harness = Harness::new().await;
    // the client declares the tool and expects to answer the call itself
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1",
            "choices": [{"message": {"role": "assistant", "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "optscale_kompressor_retrieve", "arguments": "{\"ref\":\"k_AAAAAAAAAAAA\"}"}}
            ]}, "finish_reason": "tool_calls"}]
        })))
        .mount(&harness.server)
        .await;

    let mut body = chat_body(&log_payload(400));
    body["tools"] = json!([{
        "type": "function",
        "function": {"name": "optscale_kompressor_retrieve", "description": "mine", "parameters": {}}
    }]);
    let reply = harness.post("/v1/chat/completions", &body).await;

    let upstream = &harness.upstream_json().await[0];
    assert_eq!(
        upstream["tools"].as_array().unwrap().len(),
        1,
        "two tools with one name is a request no provider can answer sensibly"
    );
    assert_eq!(upstream["tools"][0]["function"]["description"], "mine");
    assert_eq!(
        reply.json()["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "optscale_kompressor_retrieve",
        "the call belongs to the client that declared the tool"
    );
    assert_eq!(harness.upstream_bodies().await.len(), 1, "no loop ran here");
}

#[tokio::test]
async fn a_streamed_round_counts_each_input_token_once() {
    // Anthropic reports the full input side twice — once in `message_start`,
    // once again in `message_delta` — and both frames describe the one call.
    // The relay folded them with the same summing helper it uses *across*
    // retrieve rounds, where summing is right, and so doubled every input
    // counter for the life of the column.
    //
    // Measured on a Harbor run: the proxy filed 1,978,478 cache-read tokens
    // where the client reading the same responses saw 989,239 — a ratio of
    // exactly 2.0000 — while output tokens were correct, because
    // `output_tokens` is a placeholder in `message_start`. Halving the input
    // side reproduced the provider's bill to the cent.
    //
    // Driven through the relay rather than by calling the fold directly: a
    // test that folds two frames itself passes whichever helper the relay
    // actually reaches for, which is the bug this is about.
    let harness = Harness::new().await;
    let sse = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":8,"cache_read_input_tokens":41116,"cache_creation_input_tokens":3600,"output_tokens":1}}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":8,"cache_read_input_tokens":41116,"cache_creation_input_tokens":3600,"output_tokens":214}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n",
    );
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&harness.server)
        .await;

    let mut body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 64,
        "stream": true,
        "messages": [{"role": "user", "content": log_payload(400)}]
    });
    body["stream"] = json!(true);
    harness.post("/v1/messages", &body).await;

    let rows: Vec<_> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::ProxyRequest(e) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(rows.len(), 1, "one request, one row");
    let row = &rows[0];
    assert_eq!(
        row.cache_read_tokens,
        Some(41116),
        "the two frames report one cache read, not two"
    );
    assert_eq!(row.prompt_tokens, Some(8), "one prompt, counted once");
    assert_eq!(
        row.cache_write_tokens,
        Some(3600),
        "one cache write, counted once"
    );
    assert_eq!(
        row.completion_tokens,
        Some(214),
        "and the output figure, not the placeholder `message_start` carries"
    );
}

#[tokio::test]
async fn the_turn_that_mints_the_first_handle_leaves_the_tools_block_alone() {
    // The regression test for a cache break this proxy used to cause, kept in
    // the shape that first measured it. Everything below describes what went
    // wrong; the assertion at the end now holds it fixed.
    //
    // The cache break measured on both `first_seen` runs, isolated.
    //
    // Run A: turn five compressed a message with no handle and the cache held;
    // turn six minted the first handle and turn five's 4,324 written tokens
    // were gone. Run B: turn four minted the first handle and `cache_read`
    // went 16,101 -> **0** — the whole prefix, lost in one turn, accounting
    // for every one of that run's 19,705 excess writes.
    //
    // `retrieve_tool = "auto"` injects the tool only once the body carries a
    // handle. `tools` sits in front of `messages`, so on Anthropic — where the
    // client's breakpoints are on messages — adding an entry there moves bytes
    // that precede every cached segment.
    //
    // Built on the fixture that is known to compress, because an earlier
    // attempt at this test minted nothing, recorded no optimization events at
    // all, and therefore demonstrated nothing.
    let harness = Harness::with(|config| {
        config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
    })
    .await;
    answering(&harness).await;

    let body = |messages: &Vec<Value>| {
        json!({
            "model": "claude-sonnet-4-5", "max_tokens": 1024,
            "tools": [{"name": "read_file", "description": "Read a file",
                       "input_schema": {"type": "object"}}],
            "messages": messages
        })
    };
    let mut messages = vec![json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_0",
         "cache_control": {"type": "ephemeral"}, "content": log_payload(400)}
    ]})];
    harness.post("/v1/messages", &body(&messages)).await;

    messages[0]["content"][0]
        .as_object_mut()
        .expect("a tool_result block")
        .remove("cache_control");
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": log_payload(400)},
    ]}));
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_2",
         "cache_control": {"type": "ephemeral"}, "content": "the newest turn"}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    let minted: Vec<u32> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::Optimization(o) => Some(o.refs_emitted),
            _ => None,
        })
        .collect();
    assert!(
        minted.iter().any(|refs| *refs > 0),
        "the fixture has to actually mint a handle or this tests nothing: {minted:?}"
    );

    let seen = harness.upstream_json().await;
    let names = |turn: usize| {
        seen[turn]["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    // Was `assert_ne!`, recording the break as it behaved; the comment said
    // "if this ever comes back equal, the injection stopped perturbing the
    // prefix and the break described above is gone". It has, and it is.
    assert_eq!(
        names(0),
        names(1),
        "the tools array the provider cached on turn one must be the one it is \
         sent on the turn a handle first appears"
    );
}

#[tokio::test]
async fn a_turn_that_compresses_nothing_still_carries_the_same_tools() {
    // `tools` precedes `messages`, so an entry that comes and goes moves bytes
    // ahead of every cached message. Injection ran only at the end of
    // `rewrite`, past seven `return Prepared::passthrough` sites, so a
    // turn that declined or was discarded sent the client's own bytes with no
    // tool in them.
    //
    // Measured with `retrieve_tool = "always"`: the tool first appeared on
    // turn seven, because turn three was `no_compressible_content` and turns
    // four to six were discards. The array flipped mid-conversation, which is
    // the one thing this setting exists to prevent.
    //
    // Turn one is far below `min_tokens` and declines; turn two compresses.
    // Both must present the same tools.
    let harness = Harness::with(|config| {
        config.proxy.retrieve_tool = kompressor_core::config::RetrieveTool::Always;
        config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
    })
    .await;
    answering(&harness).await;

    let body = |content: &str| {
        json!({
            "model": "claude-sonnet-4-5", "max_tokens": 1024,
            "tools": [{"name": "read_file", "description": "Read a file",
                       "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0", "content": content}
            ]}]
        })
    };
    harness.post("/v1/messages", &body("tiny")).await;
    harness.post("/v1/messages", &body(&log_payload(400))).await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 2, "both turns reached the provider");
    let tools = |turn: usize| {
        seen[turn]["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    assert!(
        tools(0)
            .iter()
            .any(|name| name == "optscale_kompressor_retrieve"),
        "the declining turn must carry the tool too, or the array is unstable: {:?}",
        tools(0)
    );
    assert_eq!(
        tools(0),
        tools(1),
        "a turn that compressed nothing and one that compressed must present \
         the same tools"
    );
}

/// A turn that asks about elided content gets the content, not the marker.
///
/// This is the recovery path for transports with no retrieve loop. Over HTTP a
/// model that meets a marker it needs calls `optscale_kompressor_retrieve`; over a
/// relayed websocket the tool is deliberately not injected, so a marker the
/// model cannot resolve is content it has simply lost. Deciding on the way in
/// that a fragment is wanted is the only way back.
#[tokio::test]
async fn a_turn_that_asks_about_elided_content_is_sent_the_content() {
    let harness = Harness::new().await;
    Mock::given(any())
        .respond_with(answered())
        .mount(&harness.server)
        .await;

    // Turn one: the log is elided behind a handle.
    let payload = log_payload(400);
    let body = chat_body(&payload);
    assert_eq!(
        harness.post("/v1/chat/completions", &body).await.status,
        200
    );
    let first = harness.upstream_json().await;
    let out = first[0].to_string();
    let handle = first_handle(&out).expect("turn one elided the log");
    let lines = |body: &str| body.matches("heartbeat seq=").count();
    let elided = lines(&out);
    assert!(
        elided < 100,
        "turn one must really have elided it ({elided} of 400)"
    );

    // Turn two: the same conversation, and a question made of words that are in
    // the fragment. Nothing was ever retrieved — there is no retrieve loop on
    // the transport this exists for.
    // The model could not fetch it, so it said so and named the handle. That
    // reply is in the client's history, which is how the marker comes back —
    // the client's own tool output is stored uncompressed, so a marker in a
    // request means the *model* wrote it.
    let mut asking = body.clone();
    let turns = asking["messages"].as_array_mut().unwrap();
    turns.push(json!({
        "role": "assistant",
        "content": format!("Part of that log was omitted (ref:{handle}); I could not read it.")
    }));
    turns.push(json!({
        "role": "user",
        "content": "which worker logged the heartbeat, and what was the latency?"
    }));
    assert_eq!(
        harness.post("/v1/chat/completions", &asking).await.status,
        200
    );

    let rounds = harness.upstream_json().await;
    let second = rounds[first.len()].to_string();
    // The handle still appears once: the assistant's own reply names it, and
    // that message is never compressed. What must be gone is the *marker* the
    // compressor would have minted, so the count is the assertion, not absence.
    assert_eq!(
        second.matches(&handle).count(),
        1,
        "only the assistant's echo should name this handle, not a fresh marker"
    );
    assert!(
        lines(&second) > elided * 2,
        "the log ships whole instead (turn one carried {} lines, turn two {})",
        elided,
        lines(&second)
    );
}

/// The control. A turn about something else leaves the compression alone.
///
/// Without it the test above would pass for a proxy that simply stopped
/// eliding once a conversation had two turns.
#[tokio::test]
async fn a_turn_about_something_else_leaves_the_elision_alone() {
    let harness = Harness::new().await;
    Mock::given(any())
        .respond_with(answered())
        .mount(&harness.server)
        .await;

    let payload = log_payload(400);
    let body = chat_body(&payload);
    assert_eq!(
        harness.post("/v1/chat/completions", &body).await.status,
        200
    );
    let first = harness.upstream_json().await;

    let handle = first_handle(&first[0].to_string()).expect("turn one elided the log");
    let mut asking = body.clone();
    let turns = asking["messages"].as_array_mut().unwrap();
    // Same shape as the test above — the marker is present — so the only thing
    // that differs is whether the question is about it.
    turns.push(json!({
        "role": "assistant",
        "content": format!("Part of that log was omitted (ref:{handle}).")
    }));
    turns.push(json!({
        "role": "user",
        "content": "unrelated question about Glasgow weather forecasts"
    }));
    assert_eq!(
        harness.post("/v1/chat/completions", &asking).await.status,
        200
    );

    let rounds = harness.upstream_json().await;
    let second = rounds[first.len()].to_string();
    assert_eq!(
        second.matches(&handle).count(),
        2,
        "the assistant's echo plus a fresh marker: this turn is not about the fragment"
    );
    assert!(
        second.matches("heartbeat seq=").count() < 100,
        "and so does not ship the log whole"
    );
}

/// A recoverable elision is only recoverable if the model may call the tool.
/// `tool_choice` can forbid that — `"none"`, or a different tool forced — and
/// a request that cannot fetch anything back is forwarded whole rather than
/// answered from a marker the model is not allowed to resolve.
#[tokio::test]
async fn a_tool_choice_that_forbids_retrieval_leaves_the_content_whole() {
    let harness = Harness::new().await;
    answering(&harness).await;
    let payload = log_payload(400);

    let mut chat_none = chat_body(&payload);
    chat_none["tool_choice"] = json!("none");
    let mut chat_forced = chat_body(&payload);
    chat_forced["tools"] = json!([{"type": "function",
        "function": {"name": "summarize", "parameters": {"type": "object"}}}]);
    chat_forced["tool_choice"] = json!({"type": "function", "function": {"name": "summarize"}});
    harness.post("/v1/chat/completions", &chat_none).await;
    harness.post("/v1/chat/completions", &chat_forced).await;

    let mut anthropic_none = anthropic_body(&payload);
    anthropic_none["tool_choice"] = json!({"type": "none"});
    let mut anthropic_forced = anthropic_body(&payload);
    anthropic_forced["tool_choice"] = json!({"type": "tool", "name": "summarize"});
    harness.post("/v1/messages", &anthropic_none).await;
    harness.post("/v1/messages", &anthropic_forced).await;

    let mut responses_none = responses_body(&payload);
    responses_none["tool_choice"] = json!("none");
    harness.post("/v1/responses", &responses_none).await;

    let sent = harness.upstream_json().await;
    assert_eq!(sent[0]["messages"][3]["content"], payload, "chat, none");
    assert_eq!(sent[1]["messages"][3]["content"], payload, "chat, forced");
    assert_eq!(
        sent[2]["messages"][2]["content"][0]["content"], payload,
        "anthropic, none"
    );
    assert_eq!(
        sent[3]["messages"][2]["content"][0]["content"], payload,
        "anthropic, forced"
    );
    assert_eq!(sent[4]["input"][2]["output"], payload, "responses, none");
    for body in &sent {
        assert!(!without_our_tool(&body.to_string()).contains("ref:k_"));
    }
}

/// The choices that leave the retrieve tool callable are compressed as before.
#[tokio::test]
async fn a_tool_choice_that_allows_retrieval_is_compressed() {
    let harness = Harness::new().await;
    answering(&harness).await;
    let payload = log_payload(400);
    for choice in [
        json!("auto"),
        json!("required"),
        json!({"type": "function", "function": {"name": "optscale_kompressor_retrieve"}}),
    ] {
        let mut body = chat_body(&payload);
        body["tool_choice"] = choice;
        harness.post("/v1/chat/completions", &body).await;
    }
    let mut anthropic_any = anthropic_body(&payload);
    anthropic_any["tool_choice"] = json!({"type": "any"});
    harness.post("/v1/messages", &anthropic_any).await;

    for body in harness.upstream_json().await {
        assert!(
            without_our_tool(&body.to_string()).contains("ref:k_"),
            "{}",
            body["tool_choice"]
        );
    }
}
