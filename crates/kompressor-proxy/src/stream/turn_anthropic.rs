//! [`StreamTurn`] over Anthropic Messages frames.

use serde_json::{Value, json};

use super::turn::{Signal, StreamTurn, named};

impl StreamTurn {
    /// Fold an Anthropic content-block frame into [`StreamTurn::blocks`].
    fn assemble_anthropic(&mut self, kind: &str, value: &Value) {
        let Some(index) = value.get("index").and_then(Value::as_u64) else {
            return;
        };
        match kind {
            "content_block_start" => {
                if let Some(block) = value.get("content_block").filter(|b| b.is_object()) {
                    self.blocks.insert(index, block.clone());
                }
            }
            "content_block_delta" => {
                let (Some(block), Some(delta)) = (self.blocks.get_mut(&index), value.get("delta"))
                else {
                    return;
                };
                // Each delta type extends one string field of its block.
                let field = match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => "text",
                    Some("thinking_delta") => "thinking",
                    Some("signature_delta") => "signature",
                    Some("citations_delta") => {
                        if let (Some(citation), Some(block)) =
                            (delta.get("citation"), block.as_object_mut())
                        {
                            let list = block.entry("citations").or_insert_with(|| json!([]));
                            if !list.is_array() {
                                *list = json!([]);
                            }
                            if let Some(list) = list.as_array_mut() {
                                list.push(citation.clone());
                            }
                        }
                        return;
                    }
                    // `input_json_delta` is assembled per call, in `calls`.
                    _ => return,
                };
                let Some(piece) = delta.get(field).and_then(Value::as_str) else {
                    return;
                };
                if let Some(block) = block.as_object_mut() {
                    let mut text = block
                        .get(field)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    text.push_str(piece);
                    block.insert(field.to_string(), Value::String(text));
                }
            }
            _ => {}
        }
    }

    pub(super) fn observe_anthropic(&mut self, value: &Value) -> Signal {
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return Signal::None;
        };
        let key = value
            .get("index")
            .map(|index| index.to_string())
            .unwrap_or_else(|| "0".to_string());
        self.assemble_anthropic(kind, value);
        match kind {
            "content_block_start" => {
                let block = value.get("content_block").unwrap_or(&Value::Null);
                match block.get("type").and_then(Value::as_str) {
                    // The block only opens here; its text arrives in the
                    // deltas that follow, so this contributes nothing to the
                    // grace.
                    Some("text") => Signal::Content(0),
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let entry = self.entry(key);
                        entry.id = id;
                        entry.name = name.clone();
                        named(&name)
                    }
                    _ => Signal::None,
                }
            }
            "content_block_delta" => {
                let delta = value.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => Signal::Content(
                        delta
                            .get("text")
                            .and_then(Value::as_str)
                            .map_or(0, str::len),
                    ),
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            // A tool the provider runs (`server_tool_use`)
                            // streams its input the same way and is no call:
                            // giving it a slot put a nameless one in the turn.
                            if self.index.contains_key(&key) {
                                self.entry(key).arguments.push_str(partial);
                            } else if let Some(index) = value.get("index").and_then(Value::as_u64) {
                                self.block_inputs
                                    .entry(index)
                                    .or_default()
                                    .push_str(partial);
                            }
                        }
                        Signal::None
                    }
                    Some("thinking_delta") => Signal::Reasoning(
                        delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .map_or(0, str::len),
                    ),
                    Some("signature_delta") => Signal::Reasoning(
                        delta
                            .get("signature")
                            .and_then(Value::as_str)
                            .map_or(0, str::len),
                    ),
                    _ => Signal::None,
                }
            }
            // Closes a block this turn already knows about. Attributed but
            // never *opened*: a stop for an index nothing started is not a
            // call, and inventing a slot for it would put an empty call in the
            // turn the next round then has to replay.
            "content_block_stop" => {
                self.touched = self.index.get(&key).copied();
                Signal::None
            }
            _ => Signal::None,
        }
    }
}
