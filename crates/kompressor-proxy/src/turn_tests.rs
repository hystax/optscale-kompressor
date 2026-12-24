use super::*;

/// Our call next to a client-side call that is not a `function_call` is
/// the client's turn, not a retrieve round.
#[test]
fn a_custom_tool_call_beside_ours_is_the_clients_turn() {
    let ours =
        json!({"type":"function_call","call_id":"c1","name":RETRIEVE_TOOL_NAME,"arguments":"{}"});
    for kind in [
        "custom_tool_call",
        "local_shell_call",
        "computer_call",
        "mcp_approval_request",
    ] {
        let response = json!({"output":[ours.clone(), {"type":kind,"call_id":"c2","name":"apply_patch","input":"*** Begin Patch"}]});
        assert_eq!(
            classify(ApiFamily::OpenAiResponses, &response),
            Turn::OtherTool,
            "{kind}"
        );
    }
    // Beside something the provider already ran, ours is still ours.
    for kind in ["web_search_call", "reasoning", "message", "mcp_call"] {
        let response = json!({"output":[{"type":kind,"id":"x"}, ours.clone()]});
        assert!(
            matches!(classify(ApiFamily::OpenAiResponses, &response), Turn::Retrieve(calls) if calls.len() == 1),
            "{kind}"
        );
    }
    assert!(is_client_side_call("custom_tool_call"));
    assert!(!is_client_side_call("function_call"));
    assert!(!is_client_side_call("function_call_output"));
}

fn chat_response(name: &str) -> Value {
    json!({
        "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_1", "type": "function",
             "function": {"name": name, "arguments": "{\"ref\":\"k_AbC123dEf456\"}"}}
        ]}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10}
    })
}

#[test]
fn a_retrieve_call_in_a_later_choice_is_not_mistaken_for_an_answer() {
    // Classification read `choices[0]` only. A response whose first choice
    // is an ordinary answer and whose second holds `optscale_kompressor_retrieve`
    // was therefore `Answered`, and went to the client unchanged — handing
    // over a call to a tool the client never offered and cannot answer.
    let response = json!({"choices": [
        {"message": {"content": "here you go"}, "finish_reason": "stop"},
        {"message": {"tool_calls": [
            {"id": "private", "function": {"name": RETRIEVE_TOOL_NAME}}
        ]}, "finish_reason": "tool_calls"}
    ]});
    assert_ne!(
        classify(ApiFamily::OpenAiChat, &response),
        Turn::Answered,
        "a private call anywhere in the response is not an answered turn"
    );

    // And the strip reaches it, so nothing leaks either way.
    let mut response = response;
    assert!(strip_retrieve_calls(ApiFamily::OpenAiChat, &mut response));
    assert!(!response.to_string().contains(RETRIEVE_TOOL_NAME));
    assert!(response.to_string().contains("here you go"));
}

#[test]
fn a_multi_choice_turn_is_handed_over_rather_than_retrieved_into() {
    // `n > 1` asks for several independent completions; a retrieve round
    // can only continue one. Answering into one of them silently picks a
    // branch for the caller, so the turn is handed over instead.
    let response = json!({"choices": [
        {"message": {"tool_calls": [
            {"id": "a", "function": {"name": RETRIEVE_TOOL_NAME}}
        ]}},
        {"message": {"tool_calls": [
            {"id": "b", "function": {"name": RETRIEVE_TOOL_NAME}}
        ]}}
    ]});
    assert_eq!(classify(ApiFamily::OpenAiChat, &response), Turn::OtherTool);

    // One choice is the ordinary case and still drives the retrieve loop.
    let single = json!({"choices": [
        {"message": {"tool_calls": [
            {"id": "a", "function": {"name": RETRIEVE_TOOL_NAME, "arguments": "{}"}}
        ]}}
    ]});
    assert!(matches!(
        classify(ApiFamily::OpenAiChat, &single),
        Turn::Retrieve(_)
    ));
}

#[test]
fn mixed_turn_scrubbing_preserves_foreign_calls_and_text_in_every_family() {
    for (family, mut response) in [
        (
            ApiFamily::OpenAiChat,
            json!({"choices": [{"message": {"content": "hello", "tool_calls": [
            {"id": "private", "function": {"name": RETRIEVE_TOOL_NAME}},
            {"id": "client", "function": {"name": "read_file"}}
        ]}, "finish_reason": "tool_calls"}]}),
        ),
        (
            ApiFamily::OpenAiResponses,
            json!({"output": [
                {"type": "message", "content": "hello"},
                {"type": "function_call", "call_id": "private", "name": RETRIEVE_TOOL_NAME},
                {"type": "function_call", "call_id": "client", "name": "read_file"}
            ]}),
        ),
        (
            ApiFamily::AnthropicMessages,
            json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "tool_use", "id": "private", "name": RETRIEVE_TOOL_NAME},
            {"type": "tool_use", "id": "client", "name": "read_file"}
        ], "stop_reason": "tool_use"}),
        ),
    ] {
        assert!(strip_retrieve_calls(family, &mut response));
        assert!(!response.to_string().contains(RETRIEVE_TOOL_NAME));
        assert!(response.to_string().contains("read_file"));
        assert!(response.to_string().contains("hello"));
        assert!(!strip_retrieve_calls(family, &mut response));
    }
}

#[test]
fn a_turn_of_only_our_calls_is_the_one_case_the_proxy_acts_on() {
    assert_eq!(
        classify(ApiFamily::OpenAiChat, &chat_response(RETRIEVE_TOOL_NAME)),
        Turn::Retrieve(vec![ModelToolCall {
            id: "call_1".into(),
            name: RETRIEVE_TOOL_NAME.into(),
            arguments: json!("{\"ref\":\"k_AbC123dEf456\"}"),
        }])
    );
    assert_eq!(
        classify(ApiFamily::OpenAiChat, &chat_response("read_file")),
        Turn::OtherTool
    );
    assert_eq!(
        classify(
            ApiFamily::OpenAiChat,
            &json!({"choices": [{"message": {"content": "done"}}]})
        ),
        Turn::Answered
    );
}

#[test]
fn a_turn_mixing_our_call_with_another_belongs_to_the_client_whole() {
    let mixed = json!({"choices": [{"message": {"tool_calls": [
        {"id": "a", "type": "function", "function": {"name": RETRIEVE_TOOL_NAME, "arguments": "{}"}},
        {"id": "b", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
    ]}}]});
    assert_eq!(classify(ApiFamily::OpenAiChat, &mixed), Turn::OtherTool);
}

#[test]
fn each_family_names_its_calls_where_its_own_wire_puts_them() {
    let responses = json!({"output": [
        {"type": "reasoning", "id": "rs_1"},
        {"type": "function_call", "id": "fc_1", "call_id": "call_9",
         "name": RETRIEVE_TOOL_NAME, "arguments": "{\"ref\":\"k_AbC123dEf456\"}"}
    ]});
    let calls = tool_calls(ApiFamily::OpenAiResponses, &responses);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].id, "call_9",
        "the call_id is what an output quotes"
    );

    let anthropic = json!({"content": [
        {"type": "text", "text": "let me look"},
        {"type": "tool_use", "id": "toolu_1", "name": RETRIEVE_TOOL_NAME,
         "input": {"ref": "k_AbC123dEf456"}}
    ]});
    let calls = tool_calls(ApiFamily::AnthropicMessages, &anthropic);
    assert_eq!(calls[0].id, "toolu_1");
    assert_eq!(calls[0].arguments["ref"], "k_AbC123dEf456");
}

#[test]
fn the_next_round_appends_the_turn_and_its_answers_without_touching_the_base_prompt() {
    let response = chat_response(RETRIEVE_TOOL_NAME);
    let calls = tool_calls(ApiFamily::OpenAiChat, &response);
    let mut request = json!({"model": "gpt-5", "messages": [{"role": "user", "content": "hi"}]});
    let results = vec![(calls[0].clone(), "{\"found\":true}".to_string())];
    assert!(append_round(
        ApiFamily::OpenAiChat,
        &mut request,
        &response,
        &results
    ));

    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["content"], "hi", "the base prompt is unchanged");
    assert_eq!(messages[1]["tool_calls"][0]["id"], "call_1");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_1");
}

#[test]
fn a_responses_input_sent_as_a_string_becomes_a_list_before_a_turn_is_appended() {
    let response = json!({"output": [
        {"type": "function_call", "call_id": "call_9", "name": RETRIEVE_TOOL_NAME, "arguments": "{}"}
    ]});
    let calls = tool_calls(ApiFamily::OpenAiResponses, &response);
    let mut request = json!({"model": "gpt-5", "input": "summarise the log"});
    assert!(append_round(
        ApiFamily::OpenAiResponses,
        &mut request,
        &response,
        &[(calls[0].clone(), "{}".to_string())]
    ));
    let input = request["input"].as_array().unwrap();
    assert_eq!(input[0]["content"], "summarise the log");
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["call_id"], "call_9");
}

#[test]
fn anthropic_results_arrive_together_in_one_user_turn() {
    let response = json!({"content": [
        {"type": "tool_use", "id": "toolu_1", "name": RETRIEVE_TOOL_NAME, "input": {}},
        {"type": "tool_use", "id": "toolu_2", "name": RETRIEVE_TOOL_NAME, "input": {}}
    ]});
    let calls = tool_calls(ApiFamily::AnthropicMessages, &response);
    let mut request = json!({"messages": [{"role": "user", "content": "hi"}]});
    let results = vec![
        (calls[0].clone(), "one".to_string()),
        (calls[1].clone(), "two".to_string()),
    ];
    assert!(append_round(
        ApiFamily::AnthropicMessages,
        &mut request,
        &response,
        &results
    ));
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"].as_array().unwrap().len(), 2);
    assert_eq!(messages[2]["content"][1]["tool_use_id"], "toolu_2");
}

#[test]
fn usage_is_summed_across_rounds_including_its_nested_details() {
    let mut acc = json!({"prompt_tokens": 100, "completion_tokens": 10,
                         "prompt_tokens_details": {"cached_tokens": 90}});
    add_usage(
        &mut acc,
        &json!({"prompt_tokens": 120, "completion_tokens": 30,
                "prompt_tokens_details": {"cached_tokens": 100}}),
    );
    assert_eq!(acc["prompt_tokens"], 220);
    assert_eq!(acc["completion_tokens"], 40);
    assert_eq!(acc["prompt_tokens_details"]["cached_tokens"], 190);

    let mut response = json!({"id": "resp", "usage": {"prompt_tokens": 5}});
    merge_usage(
        &mut response,
        &json!({"prompt_tokens": 7, "completion_tokens": 2}),
    );
    assert_eq!(response["usage"]["prompt_tokens"], 12);
    assert_eq!(response["usage"]["completion_tokens"], 2);
}

#[test]
fn a_response_with_no_usage_still_reports_what_the_earlier_rounds_cost() {
    let mut response = json!({"id": "resp"});
    merge_usage(&mut response, &json!({"input_tokens": 9}));
    assert_eq!(response["usage"]["input_tokens"], 9);

    let mut untouched = json!({"id": "resp"});
    merge_usage(&mut untouched, &json!({}));
    assert!(untouched.get("usage").is_none(), "nothing to report");
}
