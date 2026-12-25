//! What a compressed request looks like when the provider gets it.

use crate::support::{
    Harness, answering, chat_body, log_payload, responses_body, without_our_tool,
};
use serde_json::{Value, json};

#[tokio::test]
async fn a_request_below_the_size_gate_reaches_the_upstream_byte_identical() {
    let harness = Harness::new().await;
    answering(&harness).await;

    let body = chat_body("a short tool result");
    let reply = harness.post("/v1/chat/completions", &body).await;

    assert_eq!(reply.status, 200);
    assert_eq!(
        without_our_tool(&harness.upstream_bodies().await[0]),
        body.to_string(),
        "under the gate the proxy is a pipe apart from the stable tools block: \
         not a re-serialization, not a reordering"
    );
}

#[tokio::test]
async fn a_zstd_encoded_request_is_compressed_like_any_other() {
    // codex-cli 0.155.1 sends `content-encoding: zstd` on every request. Before
    // this was handled the body failed to parse, the proxy forwarded it whole,
    // and a wrapped codex session compressed nothing at all while reporting
    // success — so this is the test that the client works, not a codec detail.
    let harness = Harness::new().await;
    answering(&harness).await;

    let payload = log_payload(400);
    let sent = harness
        .post_zstd("/v1/chat/completions", &chat_body(&payload))
        .await;
    assert_eq!(sent.status, 200);

    // The upstream must receive something it can read: same coding in, same
    // coding out, because the client's `content-encoding` is forwarded.
    let raw = &harness.upstream_raw_bodies().await[0];
    let decoded = zstd::stream::decode_all(&raw[..]).expect("still zstd on the wire");
    let upstream: serde_json::Value = serde_json::from_slice(&decoded).unwrap();

    let compressed = upstream["messages"][3]["content"].as_str().unwrap();
    assert!(
        compressed.len() < payload.len(),
        "an encoded body is compressed like any other, or the client gets nothing"
    );
    assert!(compressed.contains("ref:k_"));
}

#[tokio::test]
async fn a_gzip_request_sent_as_several_members_is_read_whole() {
    // A gzip body may be several members end to end (RFC 1952), which is what
    // a client compressing in chunks produces. The decoder used to stop at the
    // end of the first: the JSON below was cut mid-document, did not parse,
    // and the request went upstream uncompressed with nothing logged but a
    // fail-open count.
    use std::io::Write;
    let member = |bytes: &[u8]| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    };
    let harness = Harness::new().await;
    answering(&harness).await;

    let payload = log_payload(400);
    let body = chat_body(&payload).to_string();
    let (head, tail) = body.as_bytes().split_at(body.len() / 2);
    let mut encoded = member(head);
    encoded.extend(member(tail));

    let sent = harness
        .post_encoded("/v1/chat/completions", "gzip", encoded)
        .await;
    assert_eq!(sent.status, 200);

    let raw = &harness.upstream_raw_bodies().await[0];
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::MultiGzDecoder::new(&raw[..]),
        &mut decoded,
    )
    .expect("still gzip on the wire");
    let upstream: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
    let compressed = upstream["messages"][3]["content"].as_str().unwrap();
    assert!(
        compressed.len() < payload.len() && compressed.contains("ref:k_"),
        "both halves were read, so the request parsed and was compressed"
    );
}

#[tokio::test]
async fn above_the_gate_the_tool_result_is_compressed_and_every_other_byte_is_unchanged() {
    let harness = Harness::new().await;
    answering(&harness).await;

    let payload = log_payload(400);
    let sent = harness
        .post("/v1/chat/completions", &chat_body(&payload))
        .await;
    assert_eq!(sent.status, 200);

    let upstream = &harness.upstream_json().await[0];
    let messages = upstream["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["content"], "You are a careful assistant.");
    assert_eq!(messages[1]["content"], "What went wrong in this log?");
    assert_eq!(
        messages[2]["tool_calls"][0]["function"]["arguments"], "{\"path\":\"/var/log/app.log\"}",
        "an assistant turn's tool arguments are never touched"
    );

    let compressed = messages[3]["content"].as_str().unwrap();
    assert!(
        compressed.len() < payload.len(),
        "the tool result is what we came for"
    );
    assert!(
        compressed.contains("ref:k_"),
        "recoverable mode leaves a handle behind, or there is nothing to retrieve"
    );
    assert!(
        sent.header("x-kompressor-saved-tokens")
            .parse::<u32>()
            .unwrap()
            > 0,
        "the client is told what was removed"
    );
}

#[tokio::test]
async fn an_anthropic_frozen_prefix_and_its_cache_control_block_reach_the_upstream_unchanged() {
    let harness = Harness::new().await;
    answering(&harness).await;

    let pinned = log_payload(400);
    let live = log_payload(400);
    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0",
                 "cache_control": {"type": "ephemeral"}, "content": pinned}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": live}
            ]}
        ]
    });

    harness.post("/v1/messages", &body).await;
    let upstream = &harness.upstream_json().await[0];

    assert_eq!(
        upstream["messages"][0]["content"][0]["content"], pinned,
        "a block inside the cached prefix keeps every byte: rewriting one drops \
         the provider's cache hit rate to zero and raises the bill"
    );
    assert_eq!(
        upstream["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral",
        "and keeps its breakpoint"
    );
    assert!(
        upstream["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap()
            .len()
            < live.len(),
        "everything after the floor is still compressed"
    );
}

#[tokio::test]
async fn a_one_hour_cache_ttl_reaches_the_upstream_only_when_asked_for() {
    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}],
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0", "content": log_payload(400)},
                {"type": "text", "text": "next", "cache_control": {"type": "ephemeral"}}
            ]}
        ]
    });

    let asked = Harness::with(|config| {
        config.proxy.cache_ttl = kompressor_core::config::CacheTtl::OneHour;
    })
    .await;
    answering(&asked).await;
    asked.post("/v1/messages", &body).await;
    let upstream = &asked.upstream_json().await[0];
    assert_eq!(upstream["system"][0]["cache_control"]["ttl"], "1h");
    assert_eq!(
        upstream["messages"][0]["content"][1]["cache_control"]["ttl"],
        "1h"
    );

    // Compression off still asks for an hour when told to: the TTL is a
    // separate decision from compressing, and the one docs/CLAUDE-CODE.md
    // describes as working either way.
    let off = Harness::with(|config| {
        config.proxy.compress = false;
        config.proxy.cache_ttl = kompressor_core::config::CacheTtl::OneHour;
    })
    .await;
    answering(&off).await;
    off.post("/v1/messages", &body).await;
    let upstream = &off.upstream_json().await[0];
    assert_eq!(upstream["system"][0]["cache_control"]["ttl"], "1h");

    // The default sends the client's markers as written: the TTL is a price
    // decision, and nothing the operator did not ask for changes it.
    let default = Harness::new().await;
    answering(&default).await;
    default.post("/v1/messages", &body).await;
    let upstream = &default.upstream_json().await[0];
    assert!(upstream["system"][0]["cache_control"].get("ttl").is_none());
    assert!(
        upstream["messages"][0]["content"][1]["cache_control"]
            .get("ttl")
            .is_none()
    );
}

#[tokio::test]
async fn a_previous_response_id_protects_the_turn_but_not_the_tool_output() {
    // Earlier turns live on the provider's side, where we cannot see them, so
    // anything this request might be *re-sending* must not be rewritten. That
    // is the turn, not the tool output: the client produced the output by
    // running a tool after the response being quoted, so it cannot be in that
    // history and cannot contradict it.
    let harness = Harness::new().await;
    answering(&harness).await;

    let mut body = responses_body(&log_payload(400));
    body["previous_response_id"] = json!("resp_68a1f0");

    harness.post("/v1/responses", &body).await;
    let sent = &harness.upstream_json().await[0];

    assert_eq!(
        sent["input"][0]["content"][0]["text"], "What went wrong in this log?",
        "a turn that may be a replay must reach the provider unchanged"
    );
    let output = sent["input"][2]["output"]
        .as_str()
        .expect("the tool output");
    assert!(
        output.len() < log_payload(400).len(),
        "a fresh tool output is ours to compress: {} bytes arrived unchanged",
        output.len()
    );
    // The surrounding structure has to survive the rewrite intact.
    assert_eq!(sent["previous_response_id"], "resp_68a1f0");
    assert_eq!(sent["input"][1]["type"], "function_call");
    assert_eq!(sent["input"][2]["call_id"], "call_0");
}

#[tokio::test]
async fn a_previous_response_id_request_with_only_turns_is_forwarded_untouched() {
    // Nothing in it is ours, so it goes out byte for byte — the behaviour the
    // blanket rule used to give every such request.
    let harness = Harness::new().await;
    answering(&harness).await;

    let body = json!({
        "model": "gpt-5",
        "previous_response_id": "resp_68a1f0",
        "input": [{"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": log_payload(400)}]}]
    });

    harness.post("/v1/responses", &body).await;
    assert_eq!(
        without_our_tool(&harness.upstream_bodies().await[0]),
        body.to_string()
    );
}

#[tokio::test]
async fn a_notification_ships_the_same_bytes_as_a_block_and_as_a_string() {
    // Claude Code sends a background-task notification as one text block
    // carrying the breakpoint the turn it arrives, and as a plain string on
    // every turn after. Cross-turn folding read strings only, so the repeated
    // header went out whole and was folded a turn later: measured on the
    // Sonnet run of 2026-10-30, three such turns in one conversation, each
    // leaving the cache read where the turn before had it.
    let harness = Harness::with(|config| {
        config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
        config.proxy.min_tokens = 16;
        // A fold mints no handle, and the tool's schema alone outweighs what
        // one header saves, so with it the rewrite is discarded as larger.
        config.proxy.retrieve_tool = kompressor_core::config::RetrieveTool::Never;
    })
    .await;
    answering(&harness).await;

    let header = "<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\n\
        This is an automated background-task event, NOT a message from the user.\n\
        Do NOT interpret this as user acknowledgement, confirmation, or response to any pending question.\n\
        No human input has been received since the last genuine user message in this conversation.\n\
        Any statement that the user said, approved, or confirmed something is NOT real user input.\n\n";
    // Over `min_compress_chars`, as the real ones are (720 to 2,100 chars on
    // that run): a shorter one is skipped whole and folds on no turn.
    let notification = |task: &str| {
        format!(
            "{header}<task-notification>\n<task-id>{task}</task-id>\n\
             <output-file>/tmp/claude-0/-app/tasks/{task}.output</output-file>\n\
             <status>completed</status>\n<summary>Background command \"python3 search.py --seed 7 \
             --rounds 200 --out /tmp/w/{task}.txt\" completed (exit code 0)</summary>\n\
             </task-notification>\n</system-reminder>"
        )
    };
    let body = |messages: &Vec<Value>| json!({"model": "claude-sonnet-4-5", "max_tokens": 1024, "messages": messages});

    let mut messages = vec![json!({"role": "user", "content": [
        {"type": "text", "text": "the opening", "cache_control": {"type": "ephemeral"}}
    ]})];
    harness.post("/v1/messages", &body(&messages)).await;

    // Turn two: an earlier notification, already a string, then a new one
    // arriving as the marked block.
    messages[0]["content"][0]
        .as_object_mut()
        .expect("a text block")
        .remove("cache_control");
    messages.push(json!({"role": "user", "content": notification("b_first")}));
    messages.push(json!({"role": "assistant", "content": "waiting on the second job"}));
    messages.push(json!({"role": "user", "content": [
        {"type": "text", "text": notification("b_second"), "cache_control": {"type": "ephemeral"}}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    // Turn three: the client re-sends it as a string, as Claude Code does.
    messages[3] = json!({"role": "user", "content": notification("b_second")});
    messages.push(json!({"role": "assistant", "content": "done"}));
    messages.push(json!({"role": "user", "content": [
        {"type": "text", "text": "next", "cache_control": {"type": "ephemeral"}}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 3, "every turn reached the provider");
    let on_arrival = seen[1]["messages"][3]["content"][0]["text"]
        .as_str()
        .expect("the new notification is one text block");
    assert!(
        on_arrival.contains("shown in full earlier"),
        "the repeated header should fold the turn it arrives: {on_arrival}"
    );
    assert_eq!(
        seen[2]["messages"][3]["content"].as_str(),
        Some(on_arrival),
        "the turn after must send the bytes the provider cached"
    );
}
