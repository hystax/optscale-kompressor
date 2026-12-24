//! [`StreamTurn`] over Responses frames.

use serde_json::Value;

use super::turn::{Signal, StreamTurn, item_key, named};
use crate::tool::RETRIEVE_TOOL_NAME;

impl StreamTurn {
    pub(super) fn observe_responses(&mut self, value: &Value) -> Signal {
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return Signal::None;
        };
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => Signal::Content(
                value
                    .get("delta")
                    .and_then(Value::as_str)
                    .map_or(0, str::len),
            ),
            "response.output_item.added" | "response.output_item.done" => {
                let Some(item) = value.get("item") else {
                    return Signal::None;
                };
                if kind == "response.output_item.done" {
                    self.items.push(item.clone());
                }
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if crate::turn::is_client_side_call(item_type) {
                    // A call the client must answer that is not a
                    // `function_call` — Codex's `apply_patch` is a
                    // `custom_tool_call`. Recorded under its own name (or its
                    // type, when it has none) so the turn knows a foreign call
                    // is in it and hands over.
                    let key = item_key(value, item);
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty() && *name != RETRIEVE_TOOL_NAME)
                        .unwrap_or(item_type)
                        .to_string();
                    let entry = self.entry(key);
                    if let Some(id) = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                    {
                        entry.id = id.to_string();
                    }
                    entry.name = name;
                    return Signal::OtherCall;
                }
                if item_type != "function_call" {
                    return Signal::None;
                }
                let key = item_key(value, item);
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let entry = self.entry(key);
                if let Some(id) = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                {
                    entry.id = id.to_string();
                }
                if !name.is_empty() {
                    entry.name = name.clone();
                }
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str)
                    && !arguments.is_empty()
                {
                    entry.arguments = arguments.to_string();
                }
                named(&name)
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                Signal::Reasoning(
                    value
                        .get("delta")
                        .and_then(Value::as_str)
                        .map_or(0, str::len),
                )
            }
            "response.function_call_arguments.delta" => {
                let key = item_key(value, &Value::Null);
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.entry(key).arguments.push_str(delta);
                }
                Signal::None
            }
            "response.function_call_arguments.done" => {
                let key = item_key(value, &Value::Null);
                if let Some(arguments) = value.get("arguments").and_then(Value::as_str) {
                    self.entry(key).arguments = arguments.to_string();
                }
                Signal::None
            }
            _ => Signal::None,
        }
    }
}
