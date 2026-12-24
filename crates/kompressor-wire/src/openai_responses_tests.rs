use super::*;
use kompressor_engine::messages::MessageContent;
use serde_json::json;

/// A Responses turn from an agent harness: instructions, a user message, a
/// reasoning item, a file-read call and its output, an assistant turn, and
/// a custom tool call whose output arrives as parts.
fn body() -> Value {
    serde_json::from_str(
        r#"{
              "model": "gpt-5",
              "instructions": "You are a careful engineer. Never guess.",
              "max_output_tokens": 1e5,
              "input": [
                {"type": "message", "role": "user", "content": [
                  {"type": "input_text", "text": "Why does the build fail?"}
                ]},
                {"type": "reasoning", "id": "rs_1", "summary": [],
                 "encrypted_content": "gAAAAABn0pQ-opaque-blob"},
                {"type": "function_call", "call_id": "call_a1", "name": "read_file",
                 "arguments": "{\"file_path\": \"src/build.rs\"}"},
                {"type": "function_call_output", "call_id": "call_a1",
                 "output": "error[E0308]: mismatched types\n  --> src/build.rs:14:9\n"},
                {"type": "message", "role": "assistant", "content": [
                  {"type": "output_text", "text": "The return type disagrees with the signature."}
                ]},
                {"type": "custom_tool_call", "call_id": "call_b2", "name": "run_tests",
                 "input": "cargo test -p build"},
                {"type": "custom_tool_call_output", "call_id": "call_b2", "output": [
                  {"type": "input_text", "text": "running 41 tests\ntest result: FAILED"}
                ]},
                {"type": "item_reference", "id": "msg_earlier"}
              ]
            }"#,
    )
    .expect("fixture parses")
}

#[test]
fn every_compressible_slot_is_found_with_the_role_the_wire_gave_it() {
    let walk = OpenAiResponsesWalker.walk(&body()).expect("known shape");
    let addresses: Vec<String> = walk.origins.iter().map(|o| o.path.to_string()).collect();
    assert_eq!(
        addresses,
        vec![
            "input[0].content[0].text",
            "input[3].output",
            "input[4].content[0].text",
            "input[6].output[0].text",
        ]
    );
    let roles: Vec<&str> = walk.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "tool", "assistant", "tool"]);
    assert_eq!(walk.model.as_deref(), Some("gpt-5"));
}

#[test]
fn a_function_call_output_is_reached() {
    let walk = OpenAiResponsesWalker.walk(&body()).expect("known shape");
    match &walk.messages[1].content {
        MessageContent::Text(text) => assert!(text.starts_with("error[E0308]")),
        other => panic!("tool output not offered: {other:?}"),
    }
}

#[test]
fn instructions_reasoning_and_call_arguments_are_never_offered_for_compression() {
    let walk = OpenAiResponsesWalker.walk(&body()).expect("known shape");
    for origin in &walk.origins {
        let address = origin.path.to_string();
        assert!(!address.starts_with("instructions"), "{address}");
        for item in ["input[1]", "input[2]", "input[5]", "input[7]"] {
            assert!(!address.starts_with(item), "{address}");
        }
    }
    assert!(
        !walk
            .origins
            .iter()
            .any(|o| o.original.contains("encrypted_content")
                || o.original.contains("cargo test -p build"))
    );
}

#[test]
fn images_and_files_in_a_user_turn_are_never_offered_for_compression() {
    let body = json!({
      "model": "gpt-5",
      "input": [{"type": "message", "role": "user", "content": [
        {"type": "input_text", "text": "what is in these"},
        {"type": "input_image", "image_url": "https://example/a.png"},
        {"type": "input_file", "file_id": "file-abc"}
      ]}]
    });
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.origins.len(), 1);
    assert_eq!(walk.origins[0].path.to_string(), "input[0].content[0].text");
}

#[test]
fn an_input_given_as_a_plain_string_is_one_user_message() {
    let body = json!({"model": "gpt-5", "input": "summarise the failing test output"});
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.messages.len(), 1);
    assert_eq!(walk.messages[0].role, "user");
    assert_eq!(walk.origins[0].path.to_string(), "input");
    match &walk.messages[0].content {
        MessageContent::Text(text) => assert_eq!(text, "summarise the failing test output"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_bare_role_and_content_item_is_accepted_as_a_message() {
    let body = json!({"model": "gpt-5", "input": [{"role": "user", "content": "hello"}]});
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.origins[0].path.to_string(), "input[0].content");
    assert_eq!(walk.messages[0].role, "user");
}

#[test]
fn a_turn_under_a_previous_response_id_is_left_alone() {
    // A client may replay its own earlier turns alongside a previous
    // response id — forking does — and from here a replay and a new turn
    // look identical. Rewriting a replay would contradict the copy the
    // provider already holds.
    let body = json!({
      "model": "gpt-5",
      "previous_response_id": "resp_68a1f0",
      "input": [{"type": "message", "role": "user", "content": [
        {"type": "input_text", "text": "and now the other file"}
      ]}]
    });
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert!(walk.is_empty(), "nothing compressible");
    assert!(walk.origins.is_empty());
    assert_eq!(
        walk.messages.len(),
        1,
        "the turn still holds its position, as an opaque message"
    );
    assert_eq!(
        walk.model.as_deref(),
        Some("gpt-5"),
        "still worth accounting"
    );
}

#[test]
fn a_tool_output_under_a_previous_response_id_is_compressible() {
    // The narrowing that matters. The client produced this by running a
    // tool *after* the response being quoted, so it cannot be in that
    // history and cannot contradict it. Refusing it declined 607,193
    // characters on one captured codex session — 85.7% of request bytes.
    let body = json!({
      "model": "gpt-5",
      "previous_response_id": "resp_68a1f0",
      "input": [{
        "type": "custom_tool_call_output",
        "call_id": "call_a1",
        "output": [{"type": "input_text", "text": "line one\nline two\nline three\n"}]
      }]
    });
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert!(!walk.is_empty(), "a fresh tool output is ours to compress");
    assert_eq!(walk.origins.len(), 1);
    assert!(!walk.origins[0].protected);
    assert_eq!(walk.origins[0].path.to_string(), "input[0].output[0].text");
}

#[test]
fn a_bare_string_input_under_a_previous_response_id_is_left_alone() {
    // The string form is the whole user turn, so it follows the same rule
    // as a message rather than the tool-output one.
    let body = json!({
      "model": "gpt-5",
      "previous_response_id": "resp_68a1f0",
      "input": "and now the other file"
    });
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert!(walk.is_empty());
    assert!(walk.origins.is_empty());
}

#[test]
fn a_mixed_request_compresses_the_output_and_not_the_turn() {
    let body = json!({
      "model": "gpt-5",
      "previous_response_id": "resp_68a1f0",
      "input": [
        {"type": "message", "role": "user", "content": [
          {"type": "input_text", "text": "this turn may be a replay"}]},
        {"type": "function_call_output", "call_id": "call_a1",
         "output": "fresh output the provider has never seen"}
      ]
    });
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.origins.len(), 1, "only the tool output is offered");
    assert_eq!(walk.origins[0].path.to_string(), "input[1].output");
    assert_eq!(walk.messages.len(), 2, "both items keep their positions");
}

#[test]
fn an_explicitly_null_previous_response_id_is_not_a_server_side_history() {
    let body = json!({
      "model": "gpt-5",
      "previous_response_id": null,
      "input": "hello"
    });
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.messages.len(), 1);
}

#[test]
fn the_tool_name_and_file_path_come_from_the_matching_call() {
    let walk = OpenAiResponsesWalker.walk(&body()).expect("known shape");
    assert_eq!(
        walk.messages[1].meta.tool_name.as_deref(),
        Some("read_file")
    );
    assert_eq!(
        walk.messages[1].meta.file_path.as_deref(),
        Some("src/build.rs")
    );
    // a custom tool's input is not JSON, so there is no path to recover and
    // none is invented
    assert_eq!(
        walk.messages[3].meta.tool_name.as_deref(),
        Some("run_tests")
    );
    assert_eq!(walk.messages[3].meta.file_path, None);
}

#[test]
fn tool_metadata_is_none_when_the_call_is_not_in_this_request() {
    let body = json!({
      "model": "gpt-5",
      "input": [{"type": "function_call_output", "call_id": "call_gone", "output": "ok"}]
    });
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert_eq!(walk.messages[0].meta.tool_name, None);
    assert_eq!(walk.messages[0].meta.file_path, None);
}

#[test]
fn a_walk_and_an_apply_that_changes_nothing_leave_the_body_byte_identical() {
    let original = body();
    let mut body = original.clone();
    let walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    assert_eq!(OpenAiResponsesWalker.apply(&mut body, &walk), 0);
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        serde_json::to_string(&original).unwrap()
    );
}

#[test]
fn apply_rewrites_only_the_slots_the_engine_changed() {
    let mut body = body();
    let mut walk = OpenAiResponsesWalker.walk(&body).expect("known shape");
    walk.messages[1].content = MessageContent::Text("error[E0308] [... 1 line omitted]".into());
    assert_eq!(OpenAiResponsesWalker.apply(&mut body, &walk), 1);
    assert_eq!(
        body["input"][3]["output"],
        json!("error[E0308] [... 1 line omitted]")
    );
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        json!("Why does the build fail?")
    );
    assert_eq!(
        body["input"][6]["output"][0]["text"],
        json!("running 41 tests\ntest result: FAILED")
    );
    assert_eq!(
        body["instructions"],
        json!("You are a careful engineer. Never guess.")
    );
}

#[test]
fn an_unrecognised_body_shape_yields_none_rather_than_a_partial_walk() {
    assert!(
        OpenAiResponsesWalker
            .walk(&json!({"model": "gpt-5"}))
            .is_none()
    );
    assert!(OpenAiResponsesWalker.walk(&json!({"input": 42})).is_none());
    assert!(
        OpenAiResponsesWalker
            .walk(&json!({"input": ["a bare string item"]}))
            .is_none()
    );
    assert!(
        OpenAiResponsesWalker
            .walk(&json!({"input": [{"type": "message", "content": "no role"}]}))
            .is_none()
    );
}
