//! OpenAI Chat Completions: `POST /v1/chat/completions`.
//!
//! The conversation is the top-level `messages` array. A message's `content` is
//! either one string or a list of typed parts, and only `text` parts are ours —
//! an `image_url`, `input_audio` or `file` part is a reference the provider
//! resolves, and rewriting one would at best waste tokens and at worst break
//! the request.
//!
//! The prize here is the `tool` role. A `role:"tool"` message carries the raw
//! output of a call — a file, a test log, an API response — and that is where
//! the bytes in an agent conversation actually are. The matching assistant
//! turn's `tool_calls` are *never* touched: their `arguments` are a JSON string
//! the provider parses, so a compressor that shortened one would change what
//! the tool was asked to do.

use serde_json::{Map, Value};

use kompressor_engine::messages::{MessageMeta, TextSlot};

use crate::path::SlotPath;
use crate::tools::{ToolCall, ToolCallIndex, file_path_in_json_arguments};
use crate::{ApiFamily, Walk, WalkBuilder, Walker, model_of};

/// Walks `/v1/chat/completions` bodies.
pub struct OpenAiChatWalker;

impl Walker for OpenAiChatWalker {
    fn family(&self) -> ApiFamily {
        ApiFamily::OpenAiChat
    }

    fn walk(&self, body: &Value) -> Option<Walk> {
        let messages = body.as_object()?.get("messages")?.as_array()?;
        let calls = index_tool_calls(messages);
        let mut builder = WalkBuilder::new();

        for (index, message) in messages.iter().enumerate() {
            // a non-object entry, or one without a role, is not a shape we can
            // reason about; the caller relays the request rather than guessing
            let message = message.as_object()?;
            let role = message.get("role")?.as_str()?;
            let mut meta = meta_for(message, role, &calls);
            // Billed, never readable: the arguments of the calls an assistant
            // turn made. Counted for promotion pricing only.
            meta.unseen_tokens = message
                .get("tool_calls")
                .filter(|calls| !calls.is_null())
                .map_or(0, |calls| {
                    kompressor_engine::estimate_tokens(&calls.to_string(), "tool")
                });
            let here = SlotPath::root().key("messages").index(index);

            match message.get("content") {
                Some(Value::String(text)) => {
                    builder.push_text(role, meta, text, here.key("content"));
                }
                Some(Value::Array(parts)) => {
                    let mut slots = Vec::new();
                    for (position, part) in parts.iter().enumerate() {
                        let part = part.as_object()?;
                        if part.get("type").and_then(Value::as_str) != Some("text") {
                            continue;
                        }
                        let Some(text) = part.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        slots.push((
                            TextSlot::new(text),
                            here.clone().key("content").index(position).key("text"),
                        ));
                    }
                    builder.push_blocks(role, meta, slots);
                }
                // `content: null` is how an assistant turn that only calls
                // tools arrives, and a content shape we do not know is treated
                // the same way: present in the conversation, not ours to read
                _ => builder.push_opaque(role, meta),
            }
        }

        // OpenAI marks no cached prefix in the request, so nothing in the body
        // can tell us where one ends. Whether to freeze a prefix anyway is an
        // operator policy (`proxy.openai_frozen_prefix`) applied by the caller,
        // not something this walker may invent.
        Some(builder.finish(ApiFamily::OpenAiChat, 0, model_of(body)))
    }
}

/// Every `tool_calls` entry in the request, keyed by the id its output quotes.
fn index_tool_calls(messages: &[Value]) -> ToolCallIndex {
    let mut index = ToolCallIndex::new();
    for message in messages {
        let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            let Some(id) = call.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(function) = call.get("function") else {
                continue;
            };
            let Some(name) = function.get("name").and_then(Value::as_str) else {
                continue;
            };
            let file_path = function
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(file_path_in_json_arguments);
            index.insert(
                id.to_string(),
                ToolCall {
                    name: name.to_string(),
                    file_path,
                    // Not read on this family: its read tools differ by harness.
                    read_range: None,
                },
            );
        }
    }
    index
}

/// Tool metadata for a `role:"tool"` message whose call is in this request.
fn meta_for(message: &Map<String, Value>, role: &str, calls: &ToolCallIndex) -> MessageMeta {
    if !role.eq_ignore_ascii_case("tool") {
        return MessageMeta::default();
    }
    let Some(call) = message
        .get("tool_call_id")
        .and_then(Value::as_str)
        .and_then(|id| calls.get(id))
    else {
        return MessageMeta::default();
    };
    MessageMeta {
        tool_name: Some(call.name.clone()),
        file_path: call.file_path.clone(),
        ..MessageMeta::default()
    }
}

#[cfg(test)]
#[path = "openai_chat_tests.rs"]
mod tests;
