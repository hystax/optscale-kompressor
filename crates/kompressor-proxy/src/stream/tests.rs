use super::turn::Signal;
use super::usage::{frame_stop_reason, frame_usage, is_usage_only_chunk, rewrite_usage};
use super::*;
use crate::tool::RETRIEVE_TOOL_NAME;
use crate::turn;
use serde_json::json;

fn frame(data: &str) -> SseFrame {
    SseFrame::synthetic(Bytes::from(format!("data: {data}\n\n")))
}

fn observe(family: ApiFamily, frames: &[&str]) -> (StreamTurn, Vec<Signal>) {
    let mut turn = StreamTurn::new(family);
    let signals = frames.iter().map(|f| turn.observe(&frame(f)).0).collect();
    (turn, signals)
}

#[test]
fn the_stop_reason_is_read_from_an_anthropic_message_delta_only() {
    let delta = frame(r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#);
    assert_eq!(
        frame_stop_reason(ApiFamily::AnthropicMessages, &delta).as_deref(),
        Some("tool_use")
    );
    let start = frame(r#"{"type":"message_start","message":{"stop_reason":null}}"#);
    assert_eq!(
        frame_stop_reason(ApiFamily::AnthropicMessages, &start),
        None
    );
    // The same shape on another family is not read: keep-warm is
    // Anthropic's alone.
    assert_eq!(frame_stop_reason(ApiFamily::OpenAiChat, &delta), None);
}

/// The assistant turn replayed into a retrieve round is the turn the model
/// produced: its signed thinking block first, then the call. The streamed
/// path used to rebuild it from the calls alone.
#[test]
fn a_streamed_anthropic_turn_is_replayed_with_its_thinking_block() {
    let (turn, _) = observe(
        ApiFamily::AnthropicMessages,
        &[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"let me "}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"look"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"OPAQUE"}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_1","name":"optscale_kompressor_retrieve","input":{}}}"#,
            r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"ref\":"}}"#,
            r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"\"k_AbC123dEf456\"}"}}"#,
            r#"{"type":"content_block_stop","index":3}"#,
        ],
    );
    assert_eq!(
        turn.as_response(),
        json!({"content": [
            {"type": "thinking", "thinking": "let me look", "signature": "SIG"},
            {"type": "redacted_thinking", "data": "OPAQUE"},
            // the empty text block is left out: upstream refuses one
            {"type": "tool_use", "id": "toolu_1", "name": "optscale_kompressor_retrieve",
             "input": {"ref": "k_AbC123dEf456"}},
        ]})
    );
}

/// Text the model wrote before the call is part of the turn too, and a
/// turn of calls alone is replayed as it always was.
#[test]
fn a_streamed_anthropic_turn_keeps_its_text_and_its_block_order() {
    let (turn, _) = observe(
        ApiFamily::AnthropicMessages,
        &[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Checking "}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"the log."}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"a","name":"optscale_kompressor_retrieve","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"ref\":\"k_AbC123dEf456\"}"}}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"b","name":"optscale_kompressor_retrieve","input":{}}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"ref\":\"k_ZyX987wVu654\"}"}}"#,
        ],
    );
    let response = turn.as_response();
    let content = response["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    assert_eq!(
        content[0],
        json!({"type": "text", "text": "Checking the log."})
    );
    assert_eq!(
        (&content[1]["id"], &content[2]["id"]),
        (&json!("a"), &json!("b"))
    );
    assert_eq!(content[2]["input"], json!({"ref": "k_ZyX987wVu654"}));
}

#[test]
fn an_empty_name_on_a_continuation_delta_does_not_unname_the_call() {
    let (turn, _) = observe(
        ApiFamily::OpenAiChat,
        &[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"optscale_kompressor_retrieve","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"","arguments":"{\"ref\":\"k_AbC123dEf456\"}"}}]}}]}"#,
        ],
    );
    let calls = turn.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, RETRIEVE_TOOL_NAME);
    assert!(turn.is_ours(0));

    // And a client's call stays a foreign call.
    let (turn, _) = observe(
        ApiFamily::OpenAiChat,
        &[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"Bash","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"","arguments":"{}"}}]}}]}"#,
        ],
    );
    assert!(turn.has_foreign_call());
}

/// Codex's `apply_patch` is a `custom_tool_call`, not a `function_call`.
/// Unseen, a turn pairing it with our call looked retrieve-only.
#[test]
fn a_responses_call_that_is_not_a_function_call_is_still_the_clients() {
    for kind in [
        "custom_tool_call",
        "local_shell_call",
        "computer_call",
        "mcp_approval_request",
    ] {
        let added = format!(
            r#"{{"type":"response.output_item.added","output_index":1,"item":{{"type":"{kind}","id":"x_1","call_id":"c2","name":"apply_patch"}}}}"#
        );
        let (turn, signals) = observe(
            ApiFamily::OpenAiResponses,
            &[
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"optscale_kompressor_retrieve","arguments":""}}"#,
                &added,
            ],
        );
        assert_eq!(
            signals,
            vec![Signal::RetrieveCall, Signal::OtherCall],
            "{kind}"
        );
        assert!(turn.has_foreign_call(), "{kind}");
        assert!(turn.is_ours(0) && !turn.is_ours(1), "{kind}");
    }
    // What the provider runs itself is nobody's turn.
    for kind in [
        "web_search_call",
        "file_search_call",
        "code_interpreter_call",
        "image_generation_call",
        "mcp_call",
        "reasoning",
        "message",
    ] {
        let added = format!(
            r#"{{"type":"response.output_item.added","output_index":0,"item":{{"type":"{kind}","id":"x_1"}}}}"#
        );
        let (turn, signals) = observe(ApiFamily::OpenAiResponses, &[&added]);
        assert_eq!(signals, vec![Signal::None], "{kind}");
        assert!(!turn.has_foreign_call(), "{kind}");
    }
}

#[test]
fn a_chat_tool_call_is_recognised_from_its_first_frame_and_assembled_from_the_rest() {
    let (turn, signals) = observe(
        ApiFamily::OpenAiChat,
        &[
            r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"optscale_kompressor_retrieve","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"ref\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"k_AbC123dEf456\"}"}}]}}]}"#,
        ],
    );
    assert_eq!(signals[0], Signal::None, "an empty delta is not content");
    assert_eq!(signals[1], Signal::RetrieveCall);
    let calls = turn.calls();
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(calls[0].arguments, json!("{\"ref\":\"k_AbC123dEf456\"}"));
}

#[test]
fn a_call_to_another_tool_is_named_in_its_first_frame_too() {
    let (_, signals) = observe(
        ApiFamily::OpenAiChat,
        &[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":""}}]}}]}"#,
        ],
    );
    assert_eq!(signals[0], Signal::OtherCall);
}

/// The rule that decides whether one sentence throws away the turn.
///
/// Extracted as a pure predicate because the relay around it needs a
/// socket, and this is the whole of the decision that broke the retrieve
/// loop against `gpt-5.5`.
fn content_gives_up(intercept: bool, content_bytes: usize, grace: usize) -> bool {
    if !intercept {
        return true;
    }
    content_bytes > grace
}

#[test]
fn a_sentence_before_a_retrieve_call_no_longer_throws_the_turn_away() {
    // The measured failure: gpt-5.5 says "I'll look at the omitted
    // section", then calls optscale_kompressor_retrieve thirteen times. Under the
    // old rule that sentence meant "not our turn", the relay went
    // passthrough, and all thirteen reached a client that answered
    // `unsupported call`. Nothing was fetched back.
    assert!(
        !content_gives_up(true, 34, 8192),
        "one sentence must not end the turn"
    );
    // Still bounded: a turn that keeps generating is let go rather than
    // held forever.
    assert!(content_gives_up(true, 8193, 8192));
}

#[test]
fn a_turn_that_could_not_retrieve_pays_nothing_for_the_wait() {
    // No tool injected means no retrieve call can arrive, so there is
    // nothing to wait for and holding a word of it would be latency
    // bought for nothing.
    assert!(content_gives_up(false, 1, 8192));
    assert!(content_gives_up(false, 0, 8192));
}

#[test]
fn a_zero_grace_restores_the_old_behaviour() {
    // The escape hatch, for a deployment that would rather stream than
    // retrieve. `0` gives up at the first byte, which is what this did
    // before the bound existed.
    assert!(content_gives_up(true, 1, 0));
}

#[test]
fn text_is_content_on_every_family_and_thinking_deliberately_is_not() {
    let (_, chat) = observe(
        ApiFamily::OpenAiChat,
        &[r#"{"choices":[{"delta":{"content":"He"}}]}"#],
    );
    assert_eq!(chat[0], Signal::Content(2), "the two bytes of \"He\"");

    let (_, responses) = observe(
        ApiFamily::OpenAiResponses,
        &[r#"{"type":"response.output_text.delta","delta":"He"}"#],
    );
    assert_eq!(responses[0], Signal::Content(2));

    let (_, anthropic) = observe(
        ApiFamily::AnthropicMessages,
        &[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ],
    );
    assert_eq!(
        anthropic[..2],
        [Signal::None, Signal::Reasoning(2)],
        "a thinking block must not end the buffering window, or a thinking \
             model's retrieve call could never be intercepted"
    );
    // A text block opening carries no text yet, so it contributes nothing
    // to the grace -- the deltas that follow do.
    assert_eq!(anthropic[2], Signal::Content(0));
}

#[test]
fn a_call_outranks_the_text_beside_it_and_the_text_still_counts_alone() {
    let (_, chat) = observe(
        ApiFamily::OpenAiChat,
        &[
            r#"{"choices":[{"delta":{"content":"x","tool_calls":[{"index":0,"id":"a","function":{"name":"optscale_kompressor_retrieve"}}]}}]}"#,
            r#"{"choices":[{"delta":{"content":"y","tool_calls":[{"index":1,"id":"b","function":{"name":"bash"}}]}}]}"#,
            r#"{"choices":[{"delta":{"content":"zz","tool_calls":[{"index":1,"function":{"arguments":"{}"}}]}}]}"#,
        ],
    );
    assert_eq!(
        chat,
        [Signal::RetrieveCall, Signal::OtherCall, Signal::Content(2)]
    );
}

#[test]
fn reasoning_is_charged_its_text_on_every_family() {
    let (_, chat) = observe(
        ApiFamily::OpenAiChat,
        &[
            // OpenRouter / OpenCode Go: the token twice, charged once.
            r#"{"choices":[{"delta":{"content":"","reasoning":"abc","reasoning_details":[{"type":"reasoning.text","text":"abc"}]}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"hmm"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"abc","tool_calls":[]}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"xyzw"}]}}]}"#,
            r#"{"choices":[{"delta":{"role":"assistant"}}]}"#,
        ],
    );
    assert_eq!(
        chat,
        [
            Signal::Reasoning(3),
            Signal::Reasoning(3),
            Signal::Reasoning(3),
            Signal::Reasoning(4),
            Signal::None
        ]
    );

    let (_, responses) = observe(
        ApiFamily::OpenAiResponses,
        &[r#"{"type":"response.reasoning_summary_text.delta","delta":"hm"}"#],
    );
    assert_eq!(responses[0], Signal::Reasoning(2));
}

#[test]
fn a_frame_with_a_call_is_a_call_even_if_it_also_reasons() {
    let (_, chat) = observe(
        ApiFamily::OpenAiChat,
        &[
            r#"{"choices":[{"delta":{"reasoning":"x","tool_calls":[{"index":0,"id":"c","function":{"name":"optscale_kompressor_retrieve","arguments":""}}]}}]}"#,
        ],
    );
    assert_eq!(chat[0], Signal::RetrieveCall);
}

#[test]
fn an_anthropic_tool_use_turn_is_reassembled_into_a_request_shaped_turn() {
    let (turn, signals) = observe(
        ApiFamily::AnthropicMessages,
        &[
            r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"optscale_kompressor_retrieve","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"ref\":\"k_AbC123dEf456\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
        ],
    );
    assert_eq!(signals[1], Signal::RetrieveCall);
    let response = turn.as_response();
    assert_eq!(response["content"][0]["type"], "tool_use");
    assert_eq!(response["content"][0]["input"]["ref"], "k_AbC123dEf456");
    assert_eq!(turn.calls()[0].arguments["ref"], "k_AbC123dEf456");
}

#[test]
fn a_responses_turn_keeps_its_completed_items_verbatim() {
    let (turn, signals) = observe(
        ApiFamily::OpenAiResponses,
        &[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_9","name":"optscale_kompressor_retrieve","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"ref\":\"k_AbC123dEf456\"}"}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"ref\":\"k_AbC123dEf456\"}"}"#,
        ],
    );
    assert_eq!(signals[2], Signal::RetrieveCall);
    assert_eq!(turn.calls()[0].id, "call_9");
    let response = turn.as_response();
    assert_eq!(
        response["output"][0]["type"], "reasoning",
        "reasoning the model already did is carried into the next round"
    );
}

#[test]
fn the_older_wire_shape_still_reports_its_input_side() {
    // `message_delta` used to carry `output_tokens` alone — every other
    // fixture in this crate is still that shape. A fold that let the later
    // frame stand would erase the input counters it omits.
    let start = r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":900}}}"#;
    let delta = r#"{"type":"message_delta","usage":{"output_tokens":5}}"#;

    let mut usage = json!({});
    for raw in [start, delta] {
        let carried = frame_usage(ApiFamily::AnthropicMessages, &frame(raw))
            .expect("both frames carry usage");
        turn::max_usage(&mut usage, &carried);
    }

    assert_eq!(usage["input_tokens"], 12);
    assert_eq!(usage["cache_read_input_tokens"], 900);
    assert_eq!(usage["output_tokens"], 5);
}

#[test]
fn separate_rounds_still_sum() {
    // The distinction the fix turns on. Two frames in one round are two
    // reports of one call; two rounds are two calls, and a retrieve round
    // the client never sees is still a prompt the operator paid for.
    let round = json!({"input_tokens": 8, "cache_read_input_tokens": 41116});
    let mut total = json!({});
    turn::add_usage(&mut total, &round);
    turn::add_usage(&mut total, &round);
    assert_eq!(total["cache_read_input_tokens"], 82232);
    assert_eq!(total["input_tokens"], 16);
}

#[test]
fn usage_is_read_from_the_frame_each_family_puts_it_in() {
    assert_eq!(
        frame_usage(
            ApiFamily::OpenAiChat,
            &frame(r#"{"choices":[],"usage":{"prompt_tokens":7}}"#)
        )
        .unwrap()["prompt_tokens"],
        7
    );
    assert_eq!(
        frame_usage(
            ApiFamily::AnthropicMessages,
            &frame(r#"{"type":"message_delta","usage":{"output_tokens":3}}"#)
        )
        .unwrap()["output_tokens"],
        3
    );
    assert_eq!(
        frame_usage(
            ApiFamily::OpenAiResponses,
            &frame(r#"{"type":"response.completed","response":{"usage":{"input_tokens":5}}}"#)
        )
        .unwrap()["input_tokens"],
        5
    );
    assert!(
        frame_usage(
            ApiFamily::OpenAiChat,
            &frame(r#"{"choices":[{"delta":{}}]}"#)
        )
        .is_none()
    );
}

#[test]
fn only_the_usage_frame_is_re_encoded_and_it_keeps_its_event_name() {
    let hidden = json!({"output_tokens": 40});
    let rewritten = rewrite_usage(
        ApiFamily::AnthropicMessages,
        &SseFrame::synthetic(Bytes::from(
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":2}}\n\n",
        )),
        &hidden,
    )
    .expect("a usage frame");
    let text = String::from_utf8(rewritten.to_vec()).unwrap();
    assert!(text.starts_with("event: message_delta\n"));
    assert!(text.contains("\"output_tokens\":42"));

    assert!(
        rewrite_usage(
            ApiFamily::AnthropicMessages,
            &frame(r#"{"type":"content_block_delta"}"#),
            &hidden
        )
        .is_none(),
        "a frame with no usage is relayed as the bytes it arrived as"
    );
}

#[test]
fn the_extra_usage_chunk_is_recognised_only_where_it_exists() {
    assert!(is_usage_only_chunk(
        ApiFamily::OpenAiChat,
        &frame(r#"{"choices":[],"usage":{"prompt_tokens":7}}"#)
    ));
    assert!(!is_usage_only_chunk(
        ApiFamily::OpenAiChat,
        &frame(r#"{"choices":[{"delta":{"content":"hi"}}],"usage":null}"#)
    ));
    assert!(!is_usage_only_chunk(
        ApiFamily::AnthropicMessages,
        &frame(r#"{"type":"message_delta","usage":{"output_tokens":3}}"#)
    ));
}
