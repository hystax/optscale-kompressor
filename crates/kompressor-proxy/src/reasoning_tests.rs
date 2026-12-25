use super::*;
use serde_json::json;

fn thinking(tag: &str) -> String {
    format!("{tag}: ").repeat(1) + &"weighing the options carefully. ".repeat(20)
}

fn assistant(reasoning: &str, calls: bool) -> Value {
    let mut message = json!({"role": "assistant", "content": "ok",
                             "reasoning_content": reasoning});
    if calls {
        message["tool_calls"] = json!([{"id": "c", "type": "function",
            "function": {"name": "read", "arguments": "{}"}}]);
    }
    message
}

fn tool() -> Value {
    json!({"role": "tool", "tool_call_id": "c", "content": "result"})
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

fn reasoning_of(body: &Value, index: usize) -> &str {
    body["messages"][index]["reasoning_content"]
        .as_str()
        .unwrap()
}

fn elide(body: &mut Value) -> (Elided, RefCollector) {
    let mut refs = RefCollector::new(1 << 20);
    let elided = elide_past_turns(body, &mut refs);
    (elided, refs)
}

#[test]
fn a_turn_in_progress_keeps_every_bit_of_its_reasoning() {
    let mut body = json!({"messages": [
        user("fix it"),
        assistant(&thinking("a"), true), tool(),
        assistant(&thinking("b"), true), tool(),
    ]});
    let before = body.clone();
    let (elided, refs) = elide(&mut body);
    assert_eq!(elided, Elided::default());
    assert_eq!(body, before, "nothing precedes the last user message");
    assert!(refs.is_empty());
}

#[test]
fn once_the_user_speaks_again_the_finished_turn_loses_its_reasoning() {
    let mut body = json!({"messages": [
        json!({"role": "system", "content": "be careful"}),
        user("fix it"),
        assistant(&thinking("a"), true), tool(),
        assistant(&thinking("b"), false),
        user("now the tests"),
        assistant(&thinking("c"), true), tool(),
    ]});
    let (elided, refs) = elide(&mut body);
    assert_eq!(elided.messages, 2);
    for index in [2, 4] {
        let marker = reasoning_of(&body, index);
        assert!(
            marker.starts_with("[reasoning from an earlier turn omitted [ref:k_"),
            "{marker}"
        );
    }
    assert_eq!(
        reasoning_of(&body, 6),
        thinking("c"),
        "the turn in progress is whole"
    );
    assert_eq!(
        body["messages"][2]["content"], "ok",
        "the answer is not reasoning"
    );
    assert!(body["messages"][2]["tool_calls"].is_array());
    // Each elided text is retrievable, to the byte.
    let stashed: Vec<&str> = refs.pairs().iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(stashed, [thinking("a"), thinking("b")]);
    assert_eq!(
        elided.bytes,
        2 * thinking("a").len() - reasoning_of(&body, 2).len() - reasoning_of(&body, 4).len()
    );
}

/// What a message is elided to does not depend on what follows it, so a
/// turn finished long ago reads the same on every later request.
#[test]
fn an_elided_turn_reads_the_same_however_far_the_conversation_goes() {
    let opening = [user("fix it"), assistant(&thinking("a"), false)];
    let mut short = json!({"messages": [opening[0], opening[1], user("next")]});
    let mut long = json!({"messages": [
        opening[0], opening[1], user("next"),
        assistant(&thinking("b"), true), tool(),
        assistant(&thinking("c"), false),
        user("and again"),
    ]});
    elide(&mut short);
    elide(&mut long);
    assert_eq!(short["messages"][1], long["messages"][1]);
    // And doing it twice changes nothing more.
    let once = long.clone();
    let (again, _) = elide(&mut long);
    assert_eq!(again, Elided::default());
    assert_eq!(long, once);
}

#[test]
fn inline_think_spans_are_elided_and_the_answer_around_them_is_kept() {
    let inner = thinking("plan");
    let mut body = json!({"messages": [
        user("fix it"),
        {"role": "assistant",
         "content": format!("<think>{inner}</think>Done: see the diff.<think>short</think>")},
        user("thanks"),
    ]});
    let (elided, refs) = elide(&mut body);
    let content = body["messages"][1]["content"].as_str().unwrap();
    assert!(content.starts_with("<think>[reasoning from an earlier turn omitted [ref:k_"));
    assert!(content.ends_with("</think>Done: see the diff.<think>short</think>"));
    assert_eq!(elided.messages, 1);
    assert_eq!(refs.pairs()[0].1, inner);

    // A span that never closes is not a span.
    let mut open = json!({"messages": [
        user("fix it"),
        {"role": "assistant", "content": format!("<think>{inner}")},
        user("thanks"),
    ]});
    let before = open.clone();
    elide(&mut open);
    assert_eq!(open, before);
}

#[test]
fn short_reasoning_and_other_roles_are_left_alone() {
    let mut body = json!({"messages": [
        user(&format!("<think>{}</think>", thinking("mine"))),
        {"role": "tool", "tool_call_id": "c", "content": "x",
         "reasoning_content": thinking("not an assistant")},
        assistant("brief", false),
        {"role": "assistant", "content": null, "reasoning_content": null},
        user("go on"),
    ]});
    let before = body.clone();
    assert_eq!(elide(&mut body).0, Elided::default());
    assert_eq!(body, before);
    // Not a conversation at all.
    assert_eq!(elide(&mut json!({"input": "hi"})).0, Elided::default());
    assert_eq!(
        elide(&mut json!({"messages": [assistant(&thinking("a"), false)]}))
            .0
            .messages,
        0
    );
}

#[test]
fn without_retention_the_marker_carries_no_handle() {
    let mut body = json!({"messages": [
        user("fix it"), assistant(&thinking("a"), false), user("next"),
    ]});
    let mut refs = RefCollector::disabled();
    assert_eq!(elide_past_turns(&mut body, &mut refs).messages, 1);
    assert_eq!(
        reasoning_of(&body, 1),
        "[reasoning from an earlier turn omitted]"
    );
}

#[test]
fn reasoning_too_large_to_retain_is_kept_whole() {
    let mut body = json!({"messages": [
        user("fix it"), assistant(&thinking("a"), false), user("next"),
    ]});
    let mut refs = RefCollector::new(64);
    assert_eq!(elide_past_turns(&mut body, &mut refs).messages, 0);
    assert_eq!(reasoning_of(&body, 1), thinking("a"));
}

#[test]
fn a_model_is_listed_whole_or_by_prefix() {
    let models = vec!["deepseek-reasoner".to_string(), "kimi-k2*".to_string()];
    assert!(listed(&models, "deepseek-reasoner"));
    assert!(listed(&models, "kimi-k2-thinking"));
    assert!(!listed(&models, "deepseek-reasoner-v2"));
    assert!(!listed(&models, "kimi-k1"));
    assert!(!listed(&[], "deepseek-reasoner"));
}
