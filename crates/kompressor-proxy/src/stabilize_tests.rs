use super::*;
use serde_json::json;

fn tools(names: &[&str]) -> Vec<Value> {
    names
        .iter()
        .map(|name| json!({"name": name, "description": "d", "input_schema": {}}))
        .collect()
}

fn names(tools: &[Value]) -> Vec<&str> {
    tools.iter().map(tool_name).collect()
}

#[test]
fn the_first_request_pins_the_order_and_is_left_alone() {
    let pins = Stabilizer::default();
    assert_eq!(pins.pin_tools(1, &["Read", "Bash", "Grep"]), None);
    assert_eq!(
        pins.pin_tools(1, &["Read", "Bash", "Grep"]),
        None,
        "same order"
    );
    assert_eq!(
        pins.pin_tools(1, &["Grep", "Read", "Bash"]),
        Some(vec![
            "Read".to_string(),
            "Bash".to_string(),
            "Grep".to_string()
        ])
    );
    // Another conversation has its own first request.
    assert_eq!(pins.pin_tools(2, &["Grep", "Read", "Bash"]), None);
}

#[test]
fn a_new_tool_goes_after_the_pinned_ones_wherever_the_client_put_it() {
    let pins = Stabilizer::default();
    pins.pin_tools(1, &["Read", "Bash"]);
    let pinned = pins.pin_tools(1, &["Edit", "Read", "Bash"]).unwrap();
    assert_eq!(pinned, ["Read", "Bash", "Edit"]);
    let mut list = tools(&["Edit", "Read", "Bash"]);
    assert!(reorder(&mut list, &pinned));
    assert_eq!(names(&list), ["Read", "Bash", "Edit"]);
    // And it is pinned there from now on.
    assert_eq!(pins.pin_tools(1, &["Read", "Bash", "Edit"]), None);
    // A tool the client stops sending leaves no hole to trip over.
    assert_eq!(pins.pin_tools(1, &["Read", "Edit"]), None);
}

#[test]
fn names_that_cannot_be_told_apart_pin_nothing() {
    let pins = Stabilizer::default();
    assert_eq!(pins.pin_tools(1, &["Read", "Read"]), None);
    assert_eq!(pins.pin_tools(1, &["Read", ""]), None);
    assert_eq!(pins.pin_tools(1, &[]), None);
    assert_eq!(pins.tracked(), 0, "and nothing was remembered");
}

#[test]
fn the_retrieve_tool_is_not_pinned_and_stays_last() {
    let pins = Stabilizer::default();
    assert_eq!(
        pins.pin_tools(1, &["Read", "Bash", RETRIEVE_TOOL_NAME]),
        None
    );
    // Absent on a later request: not a reorder.
    assert_eq!(pins.pin_tools(1, &["Read", "Bash"]), None);
    let pinned = pins
        .pin_tools(1, &["Bash", "Read", RETRIEVE_TOOL_NAME])
        .unwrap();
    let mut list = tools(&["Bash", RETRIEVE_TOOL_NAME, "Read"]);
    assert!(reorder(&mut list, &pinned));
    assert_eq!(names(&list), ["Read", "Bash", RETRIEVE_TOOL_NAME]);
}

#[test]
fn a_reorder_keeps_every_definition_whole() {
    let mut list = vec![
        json!({"type": "function", "function": {"name": "b", "parameters": {"z": 1, "a": 2}}}),
        json!({"type": "function", "function": {"name": "a", "parameters": {}}}),
    ];
    let before = list.clone();
    assert!(reorder(&mut list, &["a".to_string(), "b".to_string()]));
    assert_eq!(list, vec![before[1].clone(), before[0].clone()]);
    assert_eq!(
        serde_json::to_string(&list[1]).unwrap(),
        serde_json::to_string(&before[0]).unwrap(),
        "key order inside a definition is the client's"
    );
    // Idempotent: its own output is already in order.
    assert!(!reorder(&mut list, &["a".to_string(), "b".to_string()]));
}

#[test]
fn a_tool_is_not_moved_across_a_cache_breakpoint() {
    let pinned = ["Read".to_string(), "Bash".to_string(), "Grep".to_string()];
    // The marker is on the last tool and covers all three either way.
    let mut covered = tools(&["Bash", "Read", "Grep"]);
    covered[2]["cache_control"] = json!({"type": "ephemeral"});
    assert!(reorder(&mut covered, &pinned));
    assert_eq!(names(&covered), ["Read", "Bash", "Grep"]);
    assert!(marked(&covered[2]));

    // The marker covers Grep alone; pinning would put two tools under it.
    let mut split = tools(&["Grep", "Read", "Bash"]);
    split[0]["cache_control"] = json!({"type": "ephemeral"});
    let before = split.clone();
    assert!(!reorder(&mut split, &pinned));
    assert_eq!(split, before, "left exactly as the client sent it");
}

fn betas(lines: &[&'static str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for line in lines {
        headers.append(BETA, HeaderValue::from_static(line));
    }
    headers
}

fn sent(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all(BETA)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect()
}

#[test]
fn a_dropped_beta_token_is_put_back_and_none_is_invented() {
    let pins = Stabilizer::default();
    let mut first = betas(&["tools-2024, context-1m"]);
    assert!(
        !pins.keep_betas(1, &mut first),
        "the first request is left alone"
    );
    assert_eq!(sent(&first), ["tools-2024, context-1m"]);

    let mut fewer = betas(&["context-1m"]);
    assert!(pins.keep_betas(1, &mut fewer));
    assert_eq!(
        sent(&fewer),
        ["tools-2024,context-1m"],
        "in first-seen order"
    );

    let mut none = HeaderMap::new();
    assert!(pins.keep_betas(1, &mut none));
    assert_eq!(sent(&none), ["tools-2024,context-1m"]);

    // Another conversation never sent them.
    let mut other = betas(&["context-1m"]);
    assert!(!pins.keep_betas(2, &mut other));
    assert_eq!(sent(&other), ["context-1m"]);
}

#[test]
fn a_header_line_that_is_not_text_is_never_rewritten() {
    let pins = Stabilizer::default();
    pins.keep_betas(1, &mut betas(&["tools-2024,context-1m"]));
    let mut odd = betas(&["context-1m"]);
    odd.append(BETA, HeaderValue::from_bytes(b"caf\xe9").unwrap());
    assert!(!pins.keep_betas(1, &mut odd));
    assert_eq!(
        odd.get_all(BETA).iter().count(),
        2,
        "both lines still there"
    );
}

#[test]
fn the_same_tokens_in_another_spelling_are_not_rewritten() {
    let pins = Stabilizer::default();
    pins.keep_betas(1, &mut betas(&["tools-2024,context-1m"]));
    // Two lines, another order, another case: the same set.
    let mut same = betas(&["Context-1M", "tools-2024"]);
    assert!(!pins.keep_betas(1, &mut same));
    assert_eq!(sent(&same), ["Context-1M", "tools-2024"], "byte for byte");
    // A token added later joins the union and is kept from then on.
    let mut more = betas(&["tools-2024,context-1m,files-api"]);
    assert!(!pins.keep_betas(1, &mut more));
    let mut back = betas(&["tools-2024"]);
    assert!(pins.keep_betas(1, &mut back));
    assert_eq!(sent(&back), ["tools-2024,context-1m,files-api"]);
}

#[test]
fn the_table_stays_bounded() {
    let pins = Stabilizer::default();
    for conversation in 0..(REMEMBER as u64 + 16) {
        pins.pin_tools(conversation, &["Read"]);
    }
    assert_eq!(pins.tracked(), REMEMBER);
}
