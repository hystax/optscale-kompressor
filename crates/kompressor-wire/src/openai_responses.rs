//! OpenAI Responses: `POST /v1/responses`.
//!
//! The conversation is `input`, which is either one string — the whole user
//! turn — or a list of typed items. Only two item shapes carry text we may
//! touch: a `message` and a tool output (`function_call_output`,
//! `custom_tool_call_output`). `reasoning`, `function_call`, `item_reference`,
//! images and files are relayed as they arrived, and so is top-level
//! `instructions`, which is the system prompt under another name.
//!
//! # `previous_response_id`: tool outputs yes, turns no
//!
//! A request that quotes a previous response id is the visible tail of a
//! conversation whose earlier turns live on the provider's side, where we
//! cannot see or rewrite them. The hazard is a prompt that disagrees with
//! itself: if this request *re-sends* something the history also holds, the
//! model sees the full-fidelity copy and an elided one, with an omission marker
//! pointing at content the history contradicts.
//!
//! That needs a duplicate, and only some items can be one. Everything echoed
//! back from a previous response — `reasoning`, `function_call`,
//! `custom_tool_call`, `item_reference`, assistant turns — is already relayed
//! untouched, so it cannot produce the contradiction. What remains is:
//!
//! * **A tool output is safe.** The client produced it by running a tool
//!   *after* the response being quoted, so by construction it is not in that
//!   history. Compressing it cannot contradict anything.
//! * **A `message` is not obviously safe.** A client is free to replay its own
//!   earlier turns alongside a `previous_response_id` — forking a conversation
//!   does exactly that — and from here a replayed turn and a new one look the
//!   same. So under a previous response id, messages are left alone.
//!
//! The trade is measured rather than assumed. On a captured codex websocket
//! session, 17 of 18 requests carried a previous response id, and refusing all
//! of them declined 607,193 characters the engine compresses by 86.6%. Of the
//! request bytes, 85.7% were tool output and 4.1% were messages — so keeping
//! the guard exactly where the hazard is arguable costs almost nothing and
//! recovers nearly everything.
//!
//! A request whose items are *all* declined still yields a walk carrying the
//! model and the family, so the caller accounts for it and forwards it whole.

use serde_json::{Map, Value};

use kompressor_engine::messages::{MessageMeta, TextSlot};

use crate::path::SlotPath;
use crate::tools::{ToolCall, ToolCallIndex, file_path_in_json_arguments};
use crate::{ApiFamily, Walk, WalkBuilder, Walker, model_of};

/// The role a tool output is presented to the engine under. The wire has no
/// role for these items; `tool` is what the engine's role policy already knows.
const TOOL_ROLE: &str = "tool";

/// Walks `/v1/responses` bodies.
pub struct OpenAiResponsesWalker;

impl Walker for OpenAiResponsesWalker {
    fn family(&self) -> ApiFamily {
        ApiFamily::OpenAiResponses
    }

    fn walk(&self, body: &Value) -> Option<Walk> {
        let object = body.as_object()?;
        let input = object.get("input")?;
        let model = model_of(body);

        // Earlier turns live on the provider's side, so anything in this
        // request that might *also* be there must not be rewritten. See the
        // module docs: that narrows to `message` items, not to the whole
        // request.
        let history_elsewhere = object
            .get("previous_response_id")
            .is_some_and(|id| !id.is_null());

        let mut builder = WalkBuilder::new();
        match input {
            Value::String(text) => {
                // A bare string is the whole user turn, which is the one shape
                // that cannot be anything but this request's own content — but
                // it is still a turn, so it follows the same rule as a message.
                if history_elsewhere {
                    return Some(builder.finish(ApiFamily::OpenAiResponses, 0, model));
                }
                builder.push_text(
                    "user",
                    MessageMeta::default(),
                    text,
                    SlotPath::root().key("input"),
                );
            }
            Value::Array(items) => {
                let calls = index_calls(items);
                for (index, item) in items.iter().enumerate() {
                    let item = item.as_object()?;
                    walk_item(&mut builder, item, index, &calls, history_elsewhere)?;
                }
            }
            _ => return None,
        }

        Some(builder.finish(ApiFamily::OpenAiResponses, 0, model))
    }
}

/// One `input` item. Returns `None` only for a shape we cannot classify at all;
/// an item we simply may not touch is skipped without a message.
fn walk_item(
    builder: &mut WalkBuilder,
    item: &Map<String, Value>,
    index: usize,
    calls: &ToolCallIndex,
    history_elsewhere: bool,
) -> Option<()> {
    let here = SlotPath::root().key("input").index(index);
    match item.get("type").and_then(Value::as_str) {
        // a bare `{"role": …, "content": …}` with no `type` is the shorthand
        // the API accepts for a message
        Some("message") | None => {
            let role = item.get("role")?.as_str()?;
            // A turn replayed alongside a `previous_response_id` is
            // indistinguishable from a new one, and rewriting a replay would
            // contradict the copy the provider already holds. Presented to the
            // engine as opaque rather than skipped, so the message still
            // occupies its position — the engine's own indices, and anything
            // that reasons about what came before what, stay honest.
            if history_elsewhere {
                builder.push_opaque(role, MessageMeta::default());
                return Some(());
            }
            match item.get("content") {
                Some(Value::String(text)) => {
                    builder.push_text(role, MessageMeta::default(), text, here.key("content"));
                }
                Some(Value::Array(parts)) => {
                    let slots = text_slots(parts, here.key("content"))?;
                    builder.push_blocks(role, MessageMeta::default(), slots);
                }
                _ => builder.push_opaque(role, MessageMeta::default()),
            }
        }
        Some("function_call_output") | Some("custom_tool_call_output") => {
            let meta = meta_for(item, calls);
            match item.get("output") {
                Some(Value::String(text)) => {
                    builder.push_text(TOOL_ROLE, meta, text, here.key("output"));
                }
                Some(Value::Array(parts)) => {
                    let slots = text_slots(parts, here.key("output"))?;
                    builder.push_blocks(TOOL_ROLE, meta, slots);
                }
                _ => builder.push_opaque(TOOL_ROLE, meta),
            }
        }
        // reasoning, function_call, custom_tool_call, item_reference, the
        // built-in tool calls: all relayed byte for byte, and none of them is a
        // conversation turn we would have anything to say about
        Some(_) => {}
    }
    Some(())
}

/// The text parts of a content or output array.
///
/// `input_text` is what a user turn and a tool output use; `output_text` is
/// what the model's own turns come back as when a client replays them. A part
/// of any other type — `input_image`, `input_file`, a refusal — is not text and
/// is skipped.
fn text_slots(parts: &[Value], base: SlotPath) -> Option<Vec<(TextSlot, SlotPath)>> {
    let mut slots = Vec::new();
    for (position, part) in parts.iter().enumerate() {
        let part = part.as_object()?;
        match part.get("type").and_then(Value::as_str) {
            Some("input_text") | Some("output_text") => {}
            _ => continue,
        }
        let Some(text) = part.get("text").and_then(Value::as_str) else {
            continue;
        };
        slots.push((
            TextSlot::new(text),
            base.clone().index(position).key("text"),
        ));
    }
    Some(slots)
}

/// Every call item in the request, keyed by the `call_id` its output quotes.
fn index_calls(items: &[Value]) -> ToolCallIndex {
    let mut index = ToolCallIndex::new();
    for item in items {
        // a custom tool's arguments arrive in `input` rather than `arguments`,
        // and are free-form text that only sometimes parses as JSON
        let arguments_key = match item.get("type").and_then(Value::as_str) {
            Some("function_call") => "arguments",
            Some("custom_tool_call") => "input",
            _ => continue,
        };
        let Some(call_id) = item.get("call_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let file_path = item
            .get(arguments_key)
            .and_then(Value::as_str)
            .and_then(file_path_in_json_arguments);
        index.insert(
            call_id.to_string(),
            ToolCall {
                name: name.to_string(),
                file_path,
                // Not read on this family: its read tools differ by harness.
                read_range: None,
            },
        );
    }
    index
}

/// Tool metadata for an output whose call is in this request.
fn meta_for(item: &Map<String, Value>, calls: &ToolCallIndex) -> MessageMeta {
    let Some(call) = item
        .get("call_id")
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
#[path = "openai_responses_tests.rs"]
mod tests;
