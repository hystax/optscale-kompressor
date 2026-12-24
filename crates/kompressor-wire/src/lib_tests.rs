use super::*;

#[test]
fn each_families_endpoint_is_recognised_under_any_mount_prefix() {
    assert_eq!(
        detect_family("/v1/chat/completions"),
        Some(ApiFamily::OpenAiChat)
    );
    assert_eq!(
        detect_family("/openai/v1/chat/completions"),
        Some(ApiFamily::OpenAiChat)
    );
    assert_eq!(
        detect_family("/v1/responses?stream=true"),
        Some(ApiFamily::OpenAiResponses)
    );
    assert_eq!(
        detect_family("/anthropic/v1/messages/"),
        Some(ApiFamily::AnthropicMessages)
    );
}

#[test]
fn the_codex_subscription_responses_paths_are_the_responses_family() {
    // A ChatGPT subscription moves Responses off /v1 entirely. These are
    // ordinary Responses bodies; failing to recognise them forwards a
    // full-size prompt and reports success, so each spelling is pinned.
    for path in [
        "/backend-api/codex/responses",
        "/backend-api/responses",
        "/v1/codex/responses",
        "/backend-api/codex/responses?stream=true",
    ] {
        assert_eq!(
            detect_family(path),
            Some(ApiFamily::OpenAiResponses),
            "{path} should be recognised as OpenAI Responses"
        );
    }
}

#[test]
fn the_rest_of_the_codex_backend_api_surface_is_not_a_family() {
    // Subscription-mode Codex polls rate limits, identity and JWT refresh
    // under the same prefix. Those carry no conversation, and claiming them
    // would hand a non-completion body to the compressor.
    for path in [
        "/backend-api/models",
        "/backend-api/codex/models",
        "/backend-api/accounts/check",
        "/backend-api/codex/responses/resp_123/cancel",
    ] {
        assert_eq!(detect_family(path), None, "{path} should not be a family");
    }
}

#[test]
fn a_neighbouring_endpoint_with_a_different_body_is_not_a_family() {
    // count_tokens takes a Messages-shaped body but is not a completion;
    // /v1/embeddings and /v1/models carry no conversation at all
    assert_eq!(detect_family("/v1/messages/count_tokens"), None);
    assert_eq!(detect_family("/v1/messages/batches"), None);
    assert_eq!(detect_family("/v1/embeddings"), None);
    assert_eq!(detect_family("/v1/models"), None);
    assert_eq!(detect_family("/v1/completions"), None);
}

#[test]
fn a_real_compression_pass_reaches_the_body_and_stops_at_the_pinned_prefix() {
    use kompressor_engine::EngineOptions;
    use kompressor_engine::messages::{RequestOptions, compress_messages};

    let log = (0..400)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker heartbeat seq={i}",
                i % 60
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut body = serde_json::json!({
      "model": "claude-sonnet-4-5",
      "messages": [
        {"role": "user", "content": [
          {"type": "tool_result", "tool_use_id": "t1",
           "cache_control": {"type": "ephemeral"}, "content": log}]},
        {"role": "assistant", "content": [{"type": "text", "text": log}]},
        {"role": "user", "content": [
          {"type": "tool_result", "tool_use_id": "t2", "content": log}]}
      ]
    });

    let walker = walker_for(ApiFamily::AnthropicMessages);
    let mut walk = walker.walk(&body).expect("known shape");
    assert_eq!(walk.frozen_message_count, 1);

    let options = EngineOptions::default();
    let mut refs = options.collector();
    let stats = compress_messages(
        &mut walk.messages,
        &options,
        &RequestOptions {
            frozen_message_count: walk.frozen_message_count,
            context: "",
            ..Default::default()
        },
        &mut refs,
    );
    assert!(
        stats.tokens_out < stats.tokens_in,
        "the engine did shrink it"
    );

    assert_eq!(walker.apply(&mut body, &walk), 1);
    assert_eq!(
        body["messages"][0]["content"][0]["content"], log,
        "frozen and pinned"
    );
    assert_eq!(body["messages"][1]["content"][0]["text"], log, "assistant");
    let compressed = body["messages"][2]["content"][0]["content"]
        .as_str()
        .expect("still a string");
    assert!(compressed.len() < log.len());
}

#[test]
fn apply_refuses_a_slot_whose_bytes_changed_since_the_walk() {
    // between walk and apply the body is ours alone, so this cannot happen
    // by accident — which is the reason to make it impossible rather than
    // to trust it: whatever produced the new bytes, we never inspected them
    let mut body = serde_json::json!({
      "model": "gpt-4o",
      "messages": [{"role": "user", "content": "the text the walk read"}]
    });
    let mut walk = openai_chat::OpenAiChatWalker
        .walk(&body)
        .expect("known shape");
    walk.messages[0].content = MessageContent::Text("compressed".into());
    body["messages"][0]["content"] = Value::String("something else entirely".into());
    assert_eq!(openai_chat::OpenAiChatWalker.apply(&mut body, &walk), 0);
    assert_eq!(body["messages"][0]["content"], "something else entirely");
}

#[test]
fn the_size_gate_counts_only_what_the_engine_may_touch() {
    let body = serde_json::json!({
      "model": "claude-sonnet-4-5",
      "messages": [{"role": "user", "content": [
        {"type": "text", "text": "0123456789"},
        {"type": "text", "text": "pinned", "cache_control": {"type": "ephemeral"}}
      ]}]
    });
    let walk = anthropic::AnthropicMessagesWalker
        .walk(&body)
        .expect("known shape");
    assert_eq!(
        walk.compressible_chars(),
        0,
        "the breakpoint is on the last block, so the whole message is inside \
             the cached prefix — including the unmarked block before it"
    );
    assert!(
        walk.is_empty(),
        "every origin is protected, so there is nothing to hand the engine"
    );
}

/// The reason the floor is per block and not per message.
///
/// A breakpoint on an early block leaves everything after it outside the
/// provider's cache, whatever message it shares. Claude Code's shape
/// exactly: it marks `block[0]` of its final message and puts the tool
/// output after it, which under a message-granular floor was withheld and
/// compressed nothing at all.
#[test]
fn blocks_after_the_breakpoint_are_still_on_offer() {
    let body = serde_json::json!({
      "model": "claude-sonnet-4-5",
      "messages": [{"role": "user", "content": [
        {"type": "text", "text": "cached context", "cache_control": {"type": "ephemeral"}},
        {"type": "tool_result", "tool_use_id": "t1", "content": "0123456789"}
      ]}]
    });
    let walk = anthropic::AnthropicMessagesWalker
        .walk(&body)
        .expect("known shape");
    assert_eq!(
        walk.compressible_chars(),
        10,
        "the tool result follows the breakpoint and is not cached"
    );
    assert_eq!(
        walk.frozen_message_count, 0,
        "and the floor stops before a message that still has something to give"
    );
}

#[test]
fn walker_for_returns_the_walker_that_speaks_that_family() {
    for family in [
        ApiFamily::OpenAiChat,
        ApiFamily::OpenAiResponses,
        ApiFamily::AnthropicMessages,
    ] {
        assert_eq!(walker_for(family).family(), family);
    }
}
