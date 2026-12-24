use super::*;
use serde_json::json;

fn frame(event: Option<&str>, data: &Value) -> SseFrame {
    let event = event
        .map(|name| format!("event: {name}\n"))
        .unwrap_or_default();
    SseFrame::synthetic(Bytes::from(format!("{event}data: {data}\n\n")))
}

fn rewritten(family: ApiFamily, event: Option<&str>, data: Value, hidden: Value) -> SseFrame {
    let out = rewrite_usage(family, &frame(event, &data), &hidden).expect("a usage frame");
    assert!(out.ends_with(b"\n\n"), "still one whole frame");
    SseFrame::synthetic(out)
}

#[test]
fn hidden_rounds_are_added_to_a_chat_usage_chunk() {
    let out = rewritten(
        ApiFamily::OpenAiChat,
        None,
        json!({"id": "c", "choices": [], "usage": {
            "prompt_tokens": 1200, "prompt_tokens_details": {"cached_tokens": 10}}}),
        json!({"prompt_tokens": 1000, "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 5}}),
    );
    assert_eq!(out.event(), None);
    assert_eq!(
        out.json().unwrap(),
        json!({"id": "c", "choices": [], "usage": {
            "prompt_tokens": 2200, "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 15}}})
    );
}

#[test]
fn hidden_rounds_are_added_to_a_completed_response() {
    let out = rewritten(
        ApiFamily::OpenAiResponses,
        Some("response.completed"),
        json!({"type": "response.completed", "response": {
            "id": "r", "usage": {"input_tokens": 7, "output_tokens": 3}}}),
        json!({"input_tokens": 5, "output_tokens": 2}),
    );
    assert_eq!(out.event(), Some("response.completed"));
    assert_eq!(
        out.json().unwrap()["response"],
        json!({"id": "r", "usage": {"input_tokens": 12, "output_tokens": 5}})
    );
}

#[test]
fn hidden_rounds_are_added_to_both_anthropic_frames_and_the_event_is_kept() {
    let start = rewritten(
        ApiFamily::AnthropicMessages,
        Some("message_start"),
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 9}}}),
        json!({"input_tokens": 1}),
    );
    assert_eq!(start.event(), Some("message_start"));
    assert_eq!(
        start.json().unwrap()["message"]["usage"]["input_tokens"],
        10
    );

    let delta = rewritten(
        ApiFamily::AnthropicMessages,
        Some("message_delta"),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 30}}),
        json!({"output_tokens": 20}),
    );
    assert_eq!(delta.event(), Some("message_delta"));
    let value = delta.json().unwrap();
    assert_eq!(value["usage"]["output_tokens"], 50);
    assert_eq!(value["delta"]["stop_reason"], "end_turn");
}

#[test]
fn a_frame_with_no_usage_is_left_for_the_relay_to_send_as_it_is() {
    let hidden = json!({"output_tokens": 1});
    for (family, data) in [
        (
            ApiFamily::OpenAiChat,
            json!({"choices": [{"delta": {}}], "usage": null}),
        ),
        (
            ApiFamily::OpenAiResponses,
            json!({"type": "response.created", "response": {"usage": null}}),
        ),
        (
            ApiFamily::AnthropicMessages,
            json!({"type": "content_block_delta", "usage": {"output_tokens": 1}}),
        ),
    ] {
        assert_eq!(rewrite_usage(family, &frame(None, &data), &hidden), None);
    }
}
