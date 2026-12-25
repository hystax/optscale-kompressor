//! Usage and stop reasons in the frames that carry them.

use bytes::Bytes;
use kompressor_wire::ApiFamily;
use serde_json::Value;

use super::turn_chat::ChatCompletion;
use crate::sse::SseFrame;
use crate::turn;

/// Track protocol completion independently of socket EOF and relay state.
pub(super) fn observe_terminal(
    family: ApiFamily,
    frame: &SseFrame,
    terminal: &mut Option<bool>,
    chat: &mut ChatCompletion,
) {
    if frame.is_done() {
        if family == ApiFamily::OpenAiChat && *terminal != Some(false) {
            *terminal = Some(true);
        }
        return;
    }
    // Most frames are content deltas that can be neither. Skipping their parse
    // keeps this check off the per-token path; a delta whose text happens to
    // say "error" or "stop" is simply parsed and found to be a delta.
    let data = frame.data();
    if family != ApiFamily::OpenAiChat
        && frame.event() != Some("error")
        && !data.contains("error")
        && !data.contains("stop")
        && !data.contains("response.")
        && !data.contains("finish_reason")
    {
        return;
    }
    let value = frame.json();
    let kind = value
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
        .or_else(|| frame.event())
        .unwrap_or_default();
    let failed = kind == "error"
        || kind == "response.failed"
        || value
            .as_ref()
            .is_some_and(|v| v.get("error").is_some_and(|e| !e.is_null()));
    if failed {
        *terminal = Some(false);
    } else if *terminal != Some(false) {
        let complete = match family {
            ApiFamily::AnthropicMessages => kind == "message_stop",
            ApiFamily::OpenAiResponses => {
                matches!(kind, "response.completed" | "response.incomplete")
            }
            // Some providers omit [DONE]. In that case every observed
            // choice must have ended, including choices first seen after
            // another choice already finished.
            ApiFamily::OpenAiChat => {
                if let Some(choices) = value.as_ref().and_then(|v| v["choices"].as_array()) {
                    for choice in choices {
                        let index = choice["index"].as_u64().unwrap_or(0);
                        if !choice["finish_reason"].is_null() {
                            chat.finished.insert(index);
                            chat.open.remove(&index);
                        } else if !chat.finished.contains(&index) {
                            chat.open.insert(index);
                        }
                    }
                    if !chat.open.is_empty() {
                        *terminal = None;
                    }
                }
                !chat.finished.is_empty() && chat.open.is_empty()
            }
        };
        if complete {
            *terminal = Some(true);
        }
    }
}

/// Where a family's frame keeps its usage numbers, if this frame has any.
fn usage_pointer(family: ApiFamily, value: &Value) -> Option<&'static str> {
    let kind = value.get("type").and_then(Value::as_str);
    match family {
        ApiFamily::OpenAiChat => value
            .get("usage")
            .filter(|usage| usage.is_object())
            .map(|_| "/usage"),
        ApiFamily::OpenAiResponses => value
            .pointer("/response/usage")
            .filter(|usage| usage.is_object())
            .map(|_| "/response/usage"),
        ApiFamily::AnthropicMessages => match kind {
            Some("message_start") => value
                .pointer("/message/usage")
                .filter(|usage| usage.is_object())
                .map(|_| "/message/usage"),
            Some("message_delta") => value
                .get("usage")
                .filter(|usage| usage.is_object())
                .map(|_| "/usage"),
            _ => None,
        },
    }
}

/// The usage a frame reports, for the request's own accounting.
pub(super) fn frame_usage(family: ApiFamily, frame: &SseFrame) -> Option<Value> {
    let value = frame.json()?;
    let pointer = usage_pointer(family, &value)?;
    value.pointer(pointer).cloned()
}

/// The stop reason an Anthropic `message_delta` carries, as the provider sent
/// it. Read before any rewrite this relay makes to the frame it forwards.
pub(super) fn frame_stop_reason(family: ApiFamily, frame: &SseFrame) -> Option<String> {
    if family != ApiFamily::AnthropicMessages {
        return None;
    }
    frame
        .json()?
        .pointer("/delta/stop_reason")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// An OpenAI chunk that carries usage and nothing else.
///
/// This is the extra chunk `stream_options.include_usage` adds. A client that
/// did not ask for it may not expect a chunk with no choices in it.
pub(super) fn is_usage_only_chunk(family: ApiFamily, frame: &SseFrame) -> bool {
    if family != ApiFamily::OpenAiChat {
        return false;
    }
    let Some(value) = frame.json() else {
        return false;
    };
    let choiceless = value
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| choices.is_empty());
    choiceless && value.get("usage").is_some_and(Value::is_object)
}

/// Fold the hidden rounds' usage into a usage frame, re-encoding only that
/// frame.
pub(super) fn rewrite_usage(family: ApiFamily, frame: &SseFrame, hidden: &Value) -> Option<Bytes> {
    let mut value = frame.json()?;
    let pointer = usage_pointer(family, &value)?;
    let usage = value.pointer_mut(pointer)?;
    turn::add_usage(usage, hidden);
    let data = serde_json::to_string(&value).ok()?;
    let mut out = String::with_capacity(data.len() + 32);
    if let Some(event) = frame.event() {
        // Anthropic dispatches on the event name, so a re-encoded frame that
        // lost it would be an event the client silently ignores
        out.push_str("event: ");
        out.push_str(event);
        out.push('\n');
    }
    out.push_str("data: ");
    out.push_str(&data);
    out.push_str("\n\n");
    Some(Bytes::from(out))
}

#[cfg(test)]
#[path = "usage_tests.rs"]
mod tests;
