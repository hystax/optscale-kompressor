use super::*;
use kompressor_engine::messages::MessageContent;
use serde_json::json;

/// An agent turn with a cached system prompt and tool list, a thinking
/// block, a tool call and its result behind a cache breakpoint, and a
/// multimodal follow-up carrying a citation.
fn body() -> Value {
    serde_json::from_str(
        r#"{
              "model": "claude-sonnet-4-5",
              "max_tokens": 1e5,
              "system": [
                {"type": "text", "text": "You are a careful engineer.",
                 "cache_control": {"type": "ephemeral"}}
              ],
              "tools": [
                {"name": "read_file", "description": "Read a file from disk",
                 "input_schema": {"type": "object", "properties": {"file_path": {"type": "string"}}},
                 "cache_control": {"type": "ephemeral"}}
              ],
              "messages": [
                {"role": "user", "content": "Why does the build fail?"},
                {"role": "assistant", "content": [
                  {"type": "thinking", "thinking": "The signature says u32.",
                   "signature": "ErUBCkYIBRgCIkDq0J"},
                  {"type": "text", "text": "Let me read the file."},
                  {"type": "tool_use", "id": "toolu_01", "name": "read_file",
                   "input": {"file_path": "src/build.rs"}}
                ]},
                {"role": "user", "content": [
                  {"type": "tool_result", "tool_use_id": "toolu_01",
                   "cache_control": {"type": "ephemeral"},
                   "content": [
                     {"type": "text", "text": "error[E0308]: mismatched types\n  --> src/build.rs:14:9\n"}
                   ]}
                ]},
                {"role": "user", "content": [
                  {"type": "text", "text": "and here is the CI screenshot"},
                  {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                   "data": "iVBORw0KGgoAAAANSUhEUg=="}},
                  {"type": "document", "source": {"type": "text", "media_type": "text/plain",
                   "data": "the build spec"}},
                  {"type": "text", "text": "the panel quotes the same trace",
                   "citations": [{"type": "char_location", "cited_text": "mismatched types",
                                  "start_char_index": 0, "end_char_index": 16}]},
                  {"type": "tool_result", "tool_use_id": "toolu_gone", "content": "stdout: ok"}
                ]}
              ]
            }"#,
    )
    .expect("fixture parses")
}

#[test]
fn every_compressible_slot_is_found_with_the_role_the_wire_gave_it() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    let addresses: Vec<String> = walk.origins.iter().map(|o| o.path.to_string()).collect();
    assert_eq!(
        addresses,
        vec![
            "messages[0].content",
            "messages[1].content[1].text",
            "messages[2].content[0].content[0].text",
            "messages[3].content[0].text",
            "messages[3].content[3].text",
            "messages[3].content[4].content",
        ]
    );
    let roles: Vec<&str> = walk.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "user", "user"]);
    assert_eq!(walk.model.as_deref(), Some("claude-sonnet-4-5"));
}

#[test]
fn a_tool_result_is_reached_as_a_string_and_as_a_block_list() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    match &walk.messages[2].content {
        MessageContent::Blocks(slots) => {
            assert!(slots[0].text.starts_with("error[E0308]"))
        }
        other => panic!("{other:?}"),
    }
    match &walk.messages[3].content {
        MessageContent::Blocks(slots) => assert_eq!(slots[2].text, "stdout: ok"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_tool_result_flagged_is_error_reaches_the_engine_as_a_failure() {
    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_01", "name": "Edit",
                 "input": {"file_path": "src/a.rs"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_01", "is_error": true,
                 "content": "String to replace not found in file."}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_01",
                 "content": "The file has been updated."}
            ]}
        ]
    });
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert!(walk.messages[1].meta.tool_error);
    assert_eq!(walk.messages[1].meta.file_path.as_deref(), Some("src/a.rs"));
    assert!(!walk.messages[2].meta.tool_error);
}

#[test]
fn thinking_images_documents_and_tool_use_input_are_never_offered_for_compression() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    for origin in &walk.origins {
        assert!(
            !origin.original.contains("The signature says")
                && !origin.original.contains("iVBORw0")
                && !origin.original.contains("the build spec")
                && !origin.original.contains("src/build.rs\""),
            "{}",
            origin.path
        );
    }
    assert!(
        !walk
            .origins
            .iter()
            .any(|o| o.path.to_string().starts_with("messages[1].content[0]")
                || o.path.to_string().starts_with("messages[1].content[2]"))
    );
}

#[test]
fn system_and_tools_are_never_offered_for_compression() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    assert!(
        walk.origins
            .iter()
            .all(|o| o.path.to_string().starts_with("messages["))
    );
}

#[test]
fn a_block_carrying_a_pinning_marker_comes_back_as_a_protected_slot() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    let protected: Vec<String> = walk
        .origins
        .iter()
        .filter(|o| o.protected)
        .map(|o| o.path.to_string())
        .collect();
    assert_eq!(
        protected,
        vec![
            "messages[2].content[0].content[0].text",
            "messages[3].content[3].text"
        ],
        "cache_control on the enclosing block, and citations on the text block"
    );
    match &walk.messages[3].content {
        MessageContent::Blocks(slots) => {
            assert!(slots[1].protected, "the cited block");
            assert!(
                !slots[0].protected,
                "the rest of the message still compresses"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_pin_says_whether_it_outlives_the_cache_it_names() {
    // Two markers pin a block and only one of them is about the cache, so
    // the walker has to record *why*: the engine cannot tell them apart
    // afterwards, and lifting both on a cold prefix would misalign every
    // citation offset.
    //
    // Two blocks because a lone one comes back as `Text`, which has
    // nowhere to carry a protection.
    let protection = |block: serde_json::Value| {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "first"},
            block
        ]}]});
        match AnthropicMessagesWalker
            .walk(&body)
            .expect("a walk")
            .messages
            .remove(0)
            .content
        {
            kompressor_engine::messages::MessageContent::Blocks(mut slots) => {
                slots.remove(1).protection
            }
            _ => panic!("blocks in, blocks out"),
        }
    };

    assert_eq!(
        protection(json!({"type": "text", "text": "x", "citations": [{"type": "char_location"}]})),
        Protection::Always,
        "citation offsets point into these exact bytes, whatever a cache is doing"
    );
    assert_eq!(
        protection(json!({
            "type": "text", "text": "x",
            "cache_control": {"type": "ephemeral"}
        })),
        Protection::WhileCached,
        "a breakpoint is load-bearing only while the cache it names exists"
    );
}

#[test]
fn a_signature_is_protected_by_never_being_walked() {
    // `signature` in practice only ever arrives on a `thinking` block, and
    // `text_slots` builds slots for `text` and `tool_result` alone — so the
    // bytes a signature was computed over are never offered to the engine
    // at all. Asserted rather than assumed: `protection_of` reads the field
    // and would answer `Always`, but that answer is unreachable today, and
    // a future block type carrying both a signature and walkable text is
    // exactly the case where this would be the only thing standing between
    // a cold prefix and an invalidated signature.
    let body = json!({"messages": [{"role": "assistant", "content": [
        {"type": "text", "text": "first"},
        {"type": "thinking", "thinking": "reasoning", "signature": "sig"}
    ]}]});
    match AnthropicMessagesWalker
        .walk(&body)
        .expect("a walk")
        .messages
        .remove(0)
        .content
    {
        kompressor_engine::messages::MessageContent::Blocks(slots) => assert_eq!(
            slots.len(),
            1,
            "the thinking block must not become a rewritable slot"
        ),
        other => panic!("expected blocks, got {other:?}"),
    }
}

#[test]
fn a_signature_bearing_block_is_protected() {
    let body = json!({
      "model": "claude-sonnet-4-5",
      "messages": [{"role": "user", "content": [
        {"type": "text", "text": "replayed with its signature", "signature": "ErUBCkYIBRgC"}
      ]}]
    });
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert!(walk.origins[0].protected);
    assert!(walk.is_empty(), "nothing here is compressible");
}

#[test]
fn a_null_citations_field_is_not_a_marker() {
    // the API's own response blocks carry `"citations": null`, and clients
    // replay them verbatim
    let body = json!({
      "model": "claude-sonnet-4-5",
      "messages": [{"role": "user", "content": [
        {"type": "text", "text": "replayed verbatim", "citations": null}
      ]}]
    });
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert!(!walk.origins[0].protected);
}

#[test]
fn apply_never_rewrites_a_protected_slot() {
    let mut body = body();
    let mut walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    // something upstream mangled protected slots; write-back must refuse
    if let MessageContent::Blocks(slots) = &mut walk.messages[2].content {
        slots[0].text = "[... elided]".into();
    }
    if let MessageContent::Blocks(slots) = &mut walk.messages[3].content {
        slots[1].text = "[... elided]".into();
    }
    assert_eq!(AnthropicMessagesWalker.apply(&mut body, &walk), 0);
    assert_eq!(
        body["messages"][2]["content"][0]["content"][0]["text"],
        json!("error[E0308]: mismatched types\n  --> src/build.rs:14:9\n")
    );
    assert_eq!(
        body["messages"][3]["content"][3]["text"],
        json!("the panel quotes the same trace")
    );
}

#[test]
fn the_frozen_floor_is_the_index_after_the_last_marked_message() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    assert_eq!(walk.frozen_message_count, 3);
}

#[test]
fn markers_in_system_and_tools_do_not_move_the_frozen_floor() {
    let mut body = body();
    // strip the only marker inside `messages`; the ones on system and tools
    // stay exactly where they were
    body["messages"][2]["content"][0]
        .as_object_mut()
        .unwrap()
        .remove("cache_control");
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.frozen_message_count, 0);
    assert!(body["system"][0]["cache_control"].is_object());
    assert!(body["tools"][0]["cache_control"].is_object());
}

#[test]
fn a_conversation_with_no_markers_has_no_frozen_floor() {
    let body = json!({
      "model": "claude-sonnet-4-5",
      "messages": [{"role": "user", "content": "hello"}]
    });
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.frozen_message_count, 0);
}

#[test]
fn a_marker_nested_in_a_tool_result_still_freezes_its_message() {
    let body = json!({
      "model": "claude-sonnet-4-5",
      "messages": [
        {"role": "user", "content": [
          {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
            {"type": "text", "text": "output", "cache_control": {"type": "ephemeral"}}
          ]}
        ]},
        {"role": "user", "content": "and now?"}
      ]
    });
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.frozen_message_count, 1);
    assert!(walk.origins[0].protected);
}

#[test]
fn the_tool_name_and_file_path_come_from_the_matching_tool_use() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    assert_eq!(
        walk.messages[2].meta.tool_name.as_deref(),
        Some("read_file")
    );
    assert_eq!(
        walk.messages[2].meta.file_path.as_deref(),
        Some("src/build.rs")
    );
}

#[test]
fn tool_metadata_is_none_when_the_call_is_not_in_this_request() {
    let walk = AnthropicMessagesWalker.walk(&body()).expect("known shape");
    assert_eq!(walk.messages[3].meta.tool_name, None);
    assert_eq!(walk.messages[3].meta.file_path, None);
}

#[test]
fn batched_results_from_different_calls_leave_the_metadata_unset() {
    let body = json!({
      "model": "claude-sonnet-4-5",
      "messages": [
        {"role": "assistant", "content": [
          {"type": "tool_use", "id": "t1", "name": "read_file", "input": {"file_path": "a.rs"}},
          {"type": "tool_use", "id": "t2", "name": "run_tests", "input": {}}
        ]},
        {"role": "user", "content": [
          {"type": "tool_result", "tool_use_id": "t1", "content": "fn main() {}"},
          {"type": "tool_result", "tool_use_id": "t2", "content": "41 passed"}
        ]}
      ]
    });
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.messages[1].meta.tool_name, None);
    assert_eq!(walk.messages[1].meta.file_path, None);
}

#[test]
fn a_walk_and_an_apply_that_changes_nothing_leave_the_body_byte_identical() {
    let original = body();
    let mut body = original.clone();
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    assert_eq!(AnthropicMessagesWalker.apply(&mut body, &walk), 0);
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        serde_json::to_string(&original).unwrap()
    );
}

#[test]
fn key_order_and_numeric_literals_survive_the_round_trip() {
    let source = r#"{"model":"claude-sonnet-4-5","max_tokens":64000,"temperature":0.0,"top_k":250,"top_p":0.9999999999999999,"messages":[{"role":"user","content":[{"type":"text","text":"hello","cache_control":null}]}],"metadata":{"user_id":"u_1"}}"#;
    let mut body: Value = serde_json::from_str(source).expect("fixture parses");
    let mut walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    if let MessageContent::Blocks(slots) = &mut walk.messages[0].content {
        slots[0].text = "hi".into();
    }
    assert_eq!(AnthropicMessagesWalker.apply(&mut body, &walk), 1);
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        source.replace("\"hello\"", "\"hi\""),
        "key order, the null marker field and every literal are as they arrived"
    );
}

#[test]
fn apply_rewrites_only_the_slots_the_engine_changed() {
    let mut body = body();
    let mut walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    if let MessageContent::Blocks(slots) = &mut walk.messages[3].content {
        slots[2].text = "stdout: [... 1 line omitted]".into();
    }
    assert_eq!(AnthropicMessagesWalker.apply(&mut body, &walk), 1);
    assert_eq!(
        body["messages"][3]["content"][4]["content"],
        json!("stdout: [... 1 line omitted]")
    );
    assert_eq!(
        body["messages"][0]["content"],
        json!("Why does the build fail?")
    );
    assert_eq!(
        body["messages"][3]["content"][0]["text"],
        json!("and here is the CI screenshot")
    );
    assert!(
        body["messages"][3]["content"][4]["content"].is_string(),
        "a string tool_result stays a string"
    );
}

#[test]
fn an_unrecognised_body_shape_yields_none_rather_than_a_partial_walk() {
    assert!(
        AnthropicMessagesWalker
            .walk(&json!({"model": "claude-sonnet-4-5", "system": "hi"}))
            .is_none()
    );
    assert!(
        AnthropicMessagesWalker
            .walk(&json!({"messages": {"role": "user"}}))
            .is_none()
    );
    assert!(
        AnthropicMessagesWalker
            .walk(&json!({"messages": [{"role": "user"}]}))
            .is_none()
    );
    assert!(
        AnthropicMessagesWalker
            .walk(&json!({"messages": [{"role": "user", "content": 7}]}))
            .is_none()
    );
    assert!(
        AnthropicMessagesWalker
            .walk(&json!({"messages": [{"role": "user", "content": ["bare string block"]}]}))
            .is_none()
    );
}

/// The engine prices a promotion against the provider's 20-block cache
/// lookback, which it can only do if the walk counts blocks and says where
/// the breakpoints are.
#[test]
fn every_message_reports_its_blocks_and_whether_it_carries_a_breakpoint() {
    let body = json!({"messages": [
        {"role": "user", "content": "plain"},
        {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "plan", "signature": "sig"},
            {"type": "text", "text": "calling"},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1",
             "content": [{"type": "text", "text": "a.rs", "cache_control": {"type": "ephemeral"}}]}
        ]}
    ]});
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    let seen: Vec<_> = walk
        .messages
        .iter()
        .map(|m| (m.meta.cache_blocks, m.meta.cache_breakpoint))
        .collect();
    assert_eq!(
        seen,
        vec![(Some(1), false), (Some(2), false), (Some(1), true)]
    );
}

/// Promotion pricing needs what the provider bills, and on agent traffic
/// most of that is not text.
#[test]
fn billed_content_outside_text_slots_is_counted_and_thinking_is_not() {
    let body = json!({"messages": [
        {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "a long plan ".repeat(200), "signature": "sig"},
        ]},
        {"role": "assistant", "content": [
            {"type": "text", "text": "running it"},
            {"type": "tool_use", "id": "t1", "name": "Bash",
             "input": {"command": "make -C build all 2>&1 | tail -n 200 ".repeat(20)}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "text", "text": "ok"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0".repeat(5000)}}
            ]}
        ]}
    ]});
    let walk = AnthropicMessagesWalker.walk(&body).expect("known shape");
    let unseen: Vec<u32> = walk.messages.iter().map(|m| m.meta.unseen_tokens).collect();
    assert_eq!(
        unseen[0], 0,
        "earlier turns' thinking is not billed as input"
    );
    assert!(unseen[1] > 100, "the tool call's input is: {}", unseen[1]);
    assert_eq!(
        unseen[2], 1_600,
        "an image is an allowance, not its base64 length"
    );
}
