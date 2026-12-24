use super::*;
use serde_json::json;

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
}

fn exchange(id: &str) -> Vec<Value> {
    vec![
        json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": crate::tool::RETRIEVE_TOOL_NAME,
             "input": {"ref": "k_abcdefabcdef"}}]}),
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": "the fragment"}]}),
    ]
}

fn body(messages: Vec<Value>) -> Value {
    json!({
        "model": "claude-opus-5-5",
        "tools": [{"name": crate::tool::RETRIEVE_TOOL_NAME, "input_schema": {}}],
        "messages": messages,
    })
}

fn record(ledger: &ReplayLedger, conversation: u64, sent: &[Value], id: &str) {
    let anchor = anchor_for(conversation, sent).expect("ends on the user");
    ledger.record(anchor, exchange(id));
}

#[test]
fn an_exchange_goes_back_in_front_of_the_answer_it_produced() {
    let ledger = ReplayLedger::default();
    let turn_one = vec![user("read the file")];
    record(&ledger, 7, &turn_one, "toolu_1");

    let turn_two = vec![user("read the file"), assistant("done"), user("next")];
    let plan = ledger.plan(7, &turn_two);
    assert_eq!(plan.len(), 1);
    let mut sent = body(turn_two.clone());
    assert_eq!(splice(&mut sent, ApiFamily::AnthropicMessages, 3, &plan), 2);
    let messages = sent["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0], turn_two[0]);
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[3], turn_two[1]);
    assert_eq!(messages[4], turn_two[2]);
}

#[test]
fn the_splice_is_the_same_on_every_later_turn() {
    let ledger = ReplayLedger::default();
    record(&ledger, 7, &[user("a")], "toolu_1");
    let three = vec![user("a"), assistant("b"), user("c")];
    let five = vec![
        user("a"),
        assistant("b"),
        user("c"),
        assistant("d"),
        user("e"),
    ];
    let mut first = body(three.clone());
    let mut second = body(five.clone());
    splice(
        &mut first,
        ApiFamily::AnthropicMessages,
        3,
        &ledger.plan(7, &three),
    );
    splice(
        &mut second,
        ApiFamily::AnthropicMessages,
        5,
        &ledger.plan(7, &five),
    );
    let first = first["messages"].as_array().unwrap();
    let second = second["messages"].as_array().unwrap();
    assert_eq!(
        &second[..first.len()],
        &first[..],
        "a later turn extends the earlier one"
    );
}

#[test]
fn several_exchanges_land_at_their_own_places() {
    let ledger = ReplayLedger::default();
    record(&ledger, 7, &[user("a")], "toolu_1");
    record(
        &ledger,
        7,
        &[user("a"), assistant("b"), user("c")],
        "toolu_2",
    );
    let now = vec![
        user("a"),
        assistant("b"),
        user("c"),
        assistant("d"),
        user("e"),
    ];
    let plan = ledger.plan(7, &now);
    let mut sent = body(now);
    assert_eq!(splice(&mut sent, ApiFamily::AnthropicMessages, 5, &plan), 4);
    let roles: Vec<&str> = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        [
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant",
            "user"
        ]
    );
    assert_eq!(sent["messages"][1]["content"][0]["id"], "toolu_1");
    assert_eq!(sent["messages"][5]["content"][0]["id"], "toolu_2");
}

#[test]
fn a_rewritten_anchor_or_a_missing_answer_gets_nothing() {
    let ledger = ReplayLedger::default();
    record(&ledger, 7, &[user("a")], "toolu_1");
    assert!(ledger.plan(7, &[user("a")]).is_empty(), "no answer yet");
    assert!(
        ledger
            .plan(7, &[user("edited"), assistant("b"), user("c")])
            .is_empty(),
        "the message it followed changed"
    );
    assert!(
        ledger.plan(8, &[user("a"), assistant("b")]).is_empty(),
        "another conversation"
    );
}

#[test]
fn a_moved_cache_marker_is_not_a_changed_anchor() {
    let ledger = ReplayLedger::default();
    let marked = json!({"role": "user", "content": [
        {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}}]});
    record(&ledger, 7, &[marked], "toolu_1");
    let unmarked = json!({"role": "user", "content": [{"type": "text", "text": "a"}]});
    assert_eq!(ledger.plan(7, &[unmarked, assistant("b")]).len(), 1);
}

#[test]
fn a_body_reshaped_some_other_way_or_without_the_tool_is_left_alone() {
    let ledger = ReplayLedger::default();
    record(&ledger, 7, &[user("a")], "toolu_1");
    let now = vec![user("a"), assistant("b"), user("c")];
    let plan = ledger.plan(7, &now);

    let mut short = body(now[..2].to_vec());
    assert_eq!(
        splice(&mut short, ApiFamily::AnthropicMessages, 3, &plan),
        0
    );

    let mut toolless = body(now.clone());
    toolless.as_object_mut().unwrap().remove("tools");
    assert_eq!(
        splice(&mut toolless, ApiFamily::AnthropicMessages, 3, &plan),
        0
    );
    assert_eq!(toolless["messages"].as_array().unwrap().len(), 3);

    let mut chat = body(now);
    assert_eq!(splice(&mut chat, ApiFamily::OpenAiChat, 3, &plan), 0);
}

#[test]
fn a_request_that_ends_on_the_assistant_files_nothing() {
    assert!(anchor_for(7, &[user("a"), assistant("prefill")]).is_none());
    assert!(anchor_for(7, &[]).is_none());
}

#[test]
fn a_retried_turn_keeps_its_latest_exchange() {
    let ledger = ReplayLedger::default();
    record(&ledger, 7, &[user("a")], "toolu_1");
    record(&ledger, 7, &[user("a")], "toolu_2");
    let now = vec![user("a"), assistant("b")];
    let mut sent = body(now.clone());
    assert_eq!(
        splice(
            &mut sent,
            ApiFamily::AnthropicMessages,
            2,
            &ledger.plan(7, &now)
        ),
        2
    );
    assert_eq!(sent["messages"][1]["content"][0]["id"], "toolu_2");
}

#[test]
fn a_conversation_at_its_allowance_keeps_its_prefix_and_records_no_more() {
    let ledger = ReplayLedger::default();
    let mut history = vec![user("0")];
    for turn in 0..EXCHANGES_PER_CONVERSATION + 5 {
        record(&ledger, 7, &history, &format!("toolu_{turn}"));
        history.push(assistant("x"));
        history.push(user(&format!("{}", turn + 1)));
    }
    let plan = ledger.plan(7, &history);
    assert_eq!(plan.len(), EXCHANGES_PER_CONVERSATION);
    assert_eq!(
        plan.entries[0].1[0]["content"][0]["id"], "toolu_0",
        "the first is still where the provider cached it"
    );
    assert_eq!(
        plan.entries.last().unwrap().1[0]["content"][0]["id"],
        format!("toolu_{}", EXCHANGES_PER_CONVERSATION - 1),
        "what came past the allowance was not recorded"
    );
}

#[test]
fn an_exchange_past_the_byte_allowance_displaces_nothing() {
    let ledger = ReplayLedger::default();
    let big = |id: &str| {
        let mut messages = exchange(id);
        messages[1]["content"][0]["content"] = json!("x".repeat(BYTES_PER_CONVERSATION * 2 / 3));
        messages
    };
    let mut history = vec![user("0")];
    ledger.record(anchor_for(7, &history).unwrap(), big("toolu_0"));
    history.extend([assistant("x"), user("1")]);
    ledger.record(anchor_for(7, &history).unwrap(), big("toolu_1"));
    history.extend([assistant("x"), user("2")]);
    // One that still fits goes after what is there, so the prefix holds.
    record(&ledger, 7, &history, "toolu_2");
    history.extend([assistant("x"), user("3")]);
    let ids: Vec<_> = ledger
        .plan(7, &history)
        .entries
        .iter()
        .map(|(_, messages)| messages[0]["content"][0]["id"].clone())
        .collect();
    assert_eq!(ids, ["toolu_0", "toolu_2"]);
}

#[test]
fn a_plan_is_sized_by_the_text_it_adds_and_not_by_signatures() {
    let ledger = ReplayLedger::default();
    let mut messages = exchange("toolu_1");
    messages[0]["content"].as_array_mut().unwrap().insert(
        0,
        json!({"type": "thinking", "thinking": "hm", "signature": "s".repeat(4_000)}),
    );
    messages[1]["content"][0]["content"] = json!([{"type": "text", "text": "the fragment"}]);
    ledger.record(anchor_for(7, &[user("a")]).unwrap(), messages);
    let size = ledger.plan(7, &[user("a"), assistant("b")]).size();
    let input = r#"{"ref":"k_abcdefabcdef"}"#;
    assert_eq!(
        size.chars as usize,
        "hm".len() + input.len() + "the fragment".len()
    );
    assert_eq!(
        size.tokens,
        ["hm", input, "the fragment"]
            .iter()
            .map(|text| kompressor_engine::estimate_tokens(text, ""))
            .sum::<u32>()
    );
}

#[test]
fn conversations_are_bounded() {
    let ledger = ReplayLedger::default();
    for conversation in 0..(CONVERSATIONS as u64 + 10) {
        record(&ledger, conversation, &[user("a")], "toolu_1");
    }
    assert_eq!(ledger.tracked(), CONVERSATIONS);
}

#[test]
fn what_the_loop_appended_is_everything_past_the_base() {
    let sent = body(vec![user("a"), assistant("b"), user("c")]);
    assert_eq!(appended(Some(&sent), 1).unwrap().len(), 2);
    assert!(appended(Some(&sent), 3).is_none());
    assert!(appended(None, 0).is_none());
    assert_eq!(message_count(Some(&sent)), 3);
}
