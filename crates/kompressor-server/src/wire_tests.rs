use super::*;

fn parse(json: &str) -> Conversation {
    let messages: Vec<Value> = serde_json::from_str(json).unwrap();
    Conversation::parse(messages).unwrap()
}

#[test]
fn the_responses_spellings_of_a_text_block_are_read_too() {
    // `input_text` and `output_text` are what the Responses family calls a
    // text block, and they are what codex sends for a tool result. The
    // proxy's own walker has always read them; this surface did not, so an
    // MCP or API caller posting that shape got HTTP 200 and
    // `tokens_in: 0` — accepted and silently ignored, with nothing to say
    // it had happened.
    //
    // Measured against a live proxy before this arm existed: the same
    // 43,159-byte payload compressed 15,147 tokens to 1,138 over 26
    // handles as `{"type":"text"}`, and compressed nothing at all as
    // `{"type":"input_text"}`.
    for spelling in ["text", "input_text", "output_text"] {
        let conversation = parse(&format!(
            r#"[{{"role":"tool","content":[{{"type":"{spelling}","text":"the payload"}}]}}]"#
        ));
        let seen: Vec<String> = conversation
            .messages
            .iter()
            .map(|m| m.content.joined_text())
            .collect();
        assert_eq!(
            seen,
            vec!["the payload".to_string()],
            "a {spelling} block has to reach the engine"
        );
    }
}

#[test]
fn a_string_content_becomes_text_and_comes_back_as_a_string() {
    let mut conversation = parse(r#"[{"role":"user","content":"hello"}]"#);
    assert!(matches!(
        conversation.messages_mut()[0].content,
        MessageContent::Text(_)
    ));
    let back = conversation.into_json();
    assert_eq!(back[0]["content"], Value::String("hello".into()));
}

#[test]
fn unknown_message_fields_survive_the_round_trip() {
    let original = r#"[{"role":"tool","content":"x","tool_call_id":"call_1","name":"Bash","extra":{"nested":[1,2]}}]"#;
    let conversation = parse(original);
    let back = conversation.into_json();
    assert_eq!(back[0]["tool_call_id"], "call_1");
    assert_eq!(back[0]["extra"]["nested"][1], 2);
}

#[test]
fn a_null_or_absent_content_is_opaque_rather_than_an_error() {
    let conversation = parse(r#"[{"role":"assistant","content":null},{"role":"assistant"}]"#);
    assert!(conversation.messages[0].content.is_opaque());
    assert!(conversation.messages[1].content.is_opaque());
    let back = conversation.into_json();
    assert_eq!(back[0]["content"], Value::Null);
    assert!(back[1].get("content").is_none(), "nothing is invented");
}

#[test]
fn text_blocks_become_one_slot_each_and_write_back_in_place() {
    let mut conversation = parse(
        r#"[{"role":"user","content":[{"type":"text","text":"first"},{"type":"image","source":{}},{"type":"text","text":"second"}]}]"#,
    );
    let MessageContent::Blocks(slots) = &mut conversation.messages_mut()[0].content else {
        panic!("blocks");
    };
    assert_eq!(slots.len(), 2, "the image is not a slot");
    slots[1].text = "SECOND".to_string();

    let back = conversation.into_json();
    assert_eq!(back[0]["content"][0]["text"], "first");
    assert_eq!(back[0]["content"][1]["type"], "image", "untouched");
    assert_eq!(back[0]["content"][2]["text"], "SECOND");
}

#[test]
fn a_cache_breakpoint_block_arrives_protected() {
    // rewriting it would move the prompt-cache boundary, which costs more
    // than the compression saves
    let conversation = parse(
        r#"[{"role":"user","content":[{"type":"text","text":"pinned","cache_control":{"type":"ephemeral"}},{"type":"text","text":"free"}]}]"#,
    );
    let MessageContent::Blocks(slots) = &conversation.messages[0].content else {
        panic!("blocks");
    };
    assert!(slots[0].protected);
    assert!(!slots[1].protected);
}

#[test]
fn a_signed_block_is_protected_too() {
    // the provider verifies the signature against these exact bytes, so a
    // rewritten block is rejected outright rather than merely uncached
    let conversation = parse(
        r#"[{"role":"assistant","content":[{"type":"text","text":"reasoned","signature":"abc"}]}]"#,
    );
    let MessageContent::Blocks(slots) = &conversation.messages[0].content else {
        panic!("blocks");
    };
    assert!(slots[0].protected);
}

#[test]
fn a_tool_result_is_read_as_a_string_body_or_as_nested_blocks() {
    let mut conversation = parse(
        r#"[{"role":"user","content":[
                 {"type":"tool_result","tool_use_id":"t1","content":"plain body"},
                 {"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"nested body"}]}
               ]}]"#,
    );
    let MessageContent::Blocks(slots) = &mut conversation.messages_mut()[0].content else {
        panic!("blocks");
    };
    assert_eq!(slots.len(), 2);
    slots[0].text = "A".to_string();
    slots[1].text = "B".to_string();

    let back = conversation.into_json();
    assert_eq!(back[0]["content"][0]["content"], "A");
    assert_eq!(back[0]["content"][0]["tool_use_id"], "t1");
    assert_eq!(back[0]["content"][1]["content"][0]["text"], "B");
}

#[test]
fn a_content_array_with_nothing_readable_is_opaque() {
    let conversation = parse(r#"[{"role":"user","content":[{"type":"image","source":{}}]}]"#);
    assert!(conversation.messages[0].content.is_opaque());
}

#[test]
fn a_message_that_is_not_an_object_or_has_no_role_is_refused() {
    assert!(Conversation::parse(vec![Value::String("hi".into())]).is_err());
    assert!(Conversation::parse(vec![serde_json::json!({"content": "hi"})]).is_err());
}

#[test]
fn the_tool_name_is_only_read_from_name_on_a_tool_turn() {
    let conversation = parse(
        r#"[{"role":"user","content":"x","name":"vlad"},{"role":"tool","content":"x","name":"Read","file_path":"/tmp/a"}]"#,
    );
    assert_eq!(conversation.messages[0].meta.tool_name, None);
    assert_eq!(
        conversation.messages[1].meta.tool_name.as_deref(),
        Some("Read")
    );
    assert_eq!(
        conversation.messages[1].meta.file_path.as_deref(),
        Some("/tmp/a")
    );
}

#[test]
fn a_tool_failure_is_read_under_either_spelling() {
    let conversation = parse(
        r#"[{"role":"tool","content":"x","name":"Edit","tool_error":true},
                {"role":"tool","content":"x","name":"Edit","is_error":true},
                {"role":"tool","content":"x","name":"Edit"}]"#,
    );
    assert!(conversation.messages[0].meta.tool_error);
    assert!(conversation.messages[1].meta.tool_error);
    assert!(!conversation.messages[2].meta.tool_error);
}
