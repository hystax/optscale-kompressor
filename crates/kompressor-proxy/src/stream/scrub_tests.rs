use super::ours::{ChatFilter, OurCalls, filter_our_chat_calls, scrub};
use super::*;
use crate::sse::SseDecoder;

fn frame_of(raw: &str) -> SseFrame {
    let mut decoder = SseDecoder::new();
    decoder.push(raw.as_bytes());
    decoder.next_frame().expect("one frame")
}

/// The Responses terminal frame repeats the whole output list, so dropping
/// the call's own frames is not enough: it would still arrive here.
#[test]
fn the_responses_terminal_frame_loses_our_call_from_its_output_list() {
    let raw = concat!(
        r#"data: {"type":"response.completed","response":{"status":"completed","output":["#,
        r#"{"type":"function_call","name":"optscale_kompressor_retrieve","call_id":"call_a"},"#,
        r#"{"type":"function_call","name":"read_file","call_id":"call_b"}]}}"#,
        "\n\n"
    );
    let out = scrub(ApiFamily::OpenAiResponses, &frame_of(raw), true).expect("rewritten");
    let text = String::from_utf8(out.to_vec()).unwrap();
    assert!(!text.contains("optscale_kompressor_retrieve"), "{text}");
    assert!(text.contains("read_file"), "{text}");
    assert!(
        text.contains(r#""status":"completed""#),
        "the turn did complete"
    );
}

#[test]
fn a_terminal_frame_that_never_named_our_call_is_left_exactly_as_it_arrived() {
    let raw = concat!(
        r#"data: {"type":"response.completed","response":{"output":["#,
        r#"{"type":"function_call","name":"read_file","call_id":"call_b"}]}}"#,
        "\n\n"
    );
    assert!(scrub(ApiFamily::OpenAiResponses, &frame_of(raw), true).is_none());
}

/// With no other call left, a turn that still says it ended in a tool call
/// leaves the client waiting for a result it will never be asked for. On
/// Anthropic that is a hang, not a hiccup.
#[test]
fn anthropic_stops_claiming_tool_use_when_ours_was_the_only_call() {
    let raw = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n";
    let out = scrub(ApiFamily::AnthropicMessages, &frame_of(raw), false).expect("rewritten");
    let text = String::from_utf8(out.to_vec()).unwrap();
    assert!(text.contains("end_turn"), "{text}");
    assert!(!text.contains("tool_use"), "{text}");
    assert!(
        text.starts_with("event: message_delta\n"),
        "anthropic dispatches on the event line, so it has to survive: {text}"
    );
}

#[test]
fn anthropic_keeps_tool_use_while_the_client_still_has_a_call_to_answer() {
    let raw = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n";
    assert!(scrub(ApiFamily::AnthropicMessages, &frame_of(raw), true).is_none());
}

#[test]
fn chat_stops_claiming_tool_calls_when_ours_was_the_only_one() {
    let raw = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";
    let mut calls = OurCalls::default();
    calls.chat_removed.insert(0);
    let ChatFilter::Rewritten(out) = filter_our_chat_calls(&frame_of(raw), &mut calls) else {
        panic!("expected rewritten finish reason")
    };
    let text = String::from_utf8(out.to_vec()).unwrap();
    assert!(text.contains(r#""finish_reason":"stop""#), "{text}");
    assert!(
        !text.starts_with("event:"),
        "the OpenAI families send no event line and this must not invent one: {text}"
    );
}

#[test]
fn chat_keeps_tool_calls_while_another_call_remains() {
    let raw = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";
    let mut calls = OurCalls::default();
    calls.chat_removed.insert(0);
    calls.chat_kept.insert(0);
    assert!(matches!(
        filter_our_chat_calls(&frame_of(raw), &mut calls),
        ChatFilter::Untouched
    ));
}

#[test]
fn a_frame_that_is_not_json_is_never_rewritten() {
    for family in [
        ApiFamily::OpenAiChat,
        ApiFamily::OpenAiResponses,
        ApiFamily::AnthropicMessages,
    ] {
        assert!(scrub(family, &frame_of("data: [DONE]\n\n"), false).is_none());
    }
}
