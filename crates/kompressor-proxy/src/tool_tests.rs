use super::*;

#[test]
fn a_tool_choice_forbids_retrieval_only_when_it_rules_our_tool_out() {
    let forbids =
        |choice: Value, family| choice_forbids_retrieval(&json!({ "tool_choice": choice }), family);
    let chat = ApiFamily::OpenAiChat;
    let responses = ApiFamily::OpenAiResponses;
    let anthropic = ApiFamily::AnthropicMessages;

    assert!(!choice_forbids_retrieval(&json!({}), chat));
    assert!(forbids(json!("none"), chat));
    assert!(!forbids(json!("auto"), chat));
    assert!(!forbids(json!("required"), responses));
    assert!(forbids(json!({"type": "none"}), anthropic));
    assert!(!forbids(json!({"type": "any"}), anthropic));
    assert!(forbids(
        json!({"type": "tool", "name": "summarize"}),
        anthropic
    ));
    assert!(!forbids(
        json!({"type": "tool", "name": RETRIEVE_TOOL_NAME}),
        anthropic
    ));
    assert!(forbids(
        json!({"type": "function", "function": {"name": "summarize"}}),
        chat
    ));
    assert!(forbids(
        json!({"type": "function", "name": "summarize"}),
        responses
    ));
    assert!(forbids(json!({"type": "file_search"}), responses));
    assert!(forbids(
        json!({"type": "allowed_tools", "mode": "auto",
               "tools": [{"type": "function", "name": "summarize"}]}),
        responses
    ));
    assert!(!forbids(
        json!({"type": "allowed_tools", "mode": "auto",
               "tools": [{"type": "function", "name": RETRIEVE_TOOL_NAME}]}),
        responses
    ));
    assert!(!forbids(
        json!({"type": "allowed_tools", "allowed_tools": {"mode": "auto",
               "tools": [{"type": "function", "function": {"name": RETRIEVE_TOOL_NAME}}]}}),
        chat
    ));
}

#[test]
fn each_family_gets_its_own_tool_shape() {
    let chat = definition(ApiFamily::OpenAiChat);
    assert_eq!(chat["type"], "function");
    assert_eq!(chat["function"]["name"], RETRIEVE_TOOL_NAME);
    assert!(
        chat["function"]["parameters"]["properties"]["ref"]["pattern"]
            .as_str()
            .unwrap()
            .starts_with("^k_")
    );

    let responses = definition(ApiFamily::OpenAiResponses);
    assert_eq!(responses["type"], "function");
    assert_eq!(responses["name"], RETRIEVE_TOOL_NAME, "flat, not nested");
    assert!(responses.get("function").is_none());

    let anthropic = definition(ApiFamily::AnthropicMessages);
    assert_eq!(anthropic["name"], RETRIEVE_TOOL_NAME);
    assert!(anthropic["input_schema"]["properties"]["ref"].is_object());
    assert!(
        anthropic.get("cache_control").is_none(),
        "the injected tool must never become a cache breakpoint"
    );
}

#[test]
fn the_definition_is_byte_identical_every_time_it_is_built() {
    // a definition whose bytes moved between turns would push the whole
    // conversation out of the provider's cached prefix
    for family in [
        ApiFamily::OpenAiChat,
        ApiFamily::OpenAiResponses,
        ApiFamily::AnthropicMessages,
    ] {
        let first = serde_json::to_string(&definition(family)).unwrap();
        let second = serde_json::to_string(&definition(family)).unwrap();
        assert_eq!(first, second);
    }
}

#[test]
fn injection_appends_after_every_tool_the_client_sent() {
    let mut body = json!({
        "tools": [
            {"name": "read_file", "input_schema": {}, "cache_control": {"type": "ephemeral"}},
            {"name": "write_file", "input_schema": {}}
        ]
    });
    assert_eq!(
        inject(&mut body, ApiFamily::AnthropicMessages),
        Injection::Injected
    );
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[2]["name"], RETRIEVE_TOOL_NAME);
    assert_eq!(
        tools[0]["cache_control"]["type"], "ephemeral",
        "the client's breakpoint is untouched and still precedes ours"
    );
}

#[test]
fn a_request_with_no_tools_gets_a_tool_list() {
    let mut body = json!({"model": "gpt-5", "messages": []});
    assert_eq!(
        inject(&mut body, ApiFamily::OpenAiChat),
        Injection::Injected
    );
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);

    let mut nulled = json!({"tools": null});
    assert_eq!(
        inject(&mut nulled, ApiFamily::OpenAiChat),
        Injection::Injected
    );
    assert_eq!(nulled["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn a_client_running_its_own_retrieve_loop_is_left_alone() {
    let mut body = json!({
        "tools": [{"type": "function", "function": {"name": RETRIEVE_TOOL_NAME}}]
    });
    assert_eq!(
        inject(&mut body, ApiFamily::OpenAiChat),
        Injection::ClientOwnsTool
    );
    assert_eq!(
        body["tools"].as_array().unwrap().len(),
        1,
        "two tools with one name is a request no provider can answer sensibly"
    );
}

#[test]
fn a_tools_field_we_do_not_understand_is_not_guessed_at() {
    let mut body = json!({"tools": "auto"});
    assert_eq!(
        inject(&mut body, ApiFamily::OpenAiChat),
        Injection::Unsupported
    );
    assert_eq!(body["tools"], "auto");
}

#[test]
fn a_handle_is_recognised_wherever_it_sits_in_the_outgoing_bytes() {
    assert!(carries_handle(
        r#"{"content":"[... 9 log lines omitted [ref:k_AbC123dEf456]]"}"#
    ));
    assert!(!carries_handle(r#"{"content":"nothing elided here"}"#));
}

#[test]
fn arguments_arrive_as_a_string_or_an_object_and_never_as_a_guess() {
    assert_eq!(
        arguments_object(&json!("{\"ref\":\"k_AbC123dEf456\"}"))
            .unwrap()
            .get("ref")
            .unwrap(),
        "k_AbC123dEf456"
    );
    assert_eq!(
        arguments_object(&json!({"ref": "k_AbC123dEf456"}))
            .unwrap()
            .get("ref")
            .unwrap(),
        "k_AbC123dEf456"
    );
    assert!(arguments_object(&json!("{\"ref\": ")).is_none());
}
