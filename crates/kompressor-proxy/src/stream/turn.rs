//! What a streamed turn has said so far.

use kompressor_wire::ApiFamily;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

use crate::sse::SseFrame;
use crate::tool::RETRIEVE_TOOL_NAME;
use crate::turn::ModelToolCall;

/// What a frame tells the state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Signal {
    /// Nothing the machine reacts to.
    None,
    /// Output the client is waiting for.
    ///
    /// Reasoning and thinking deltas are deliberately *not* content: on
    /// Anthropic a tool-use turn with extended thinking always opens with a
    /// thinking block, so treating it as content would mean the retrieve loop
    /// never ran for exactly the models most likely to use it. The cost is time
    /// to first byte on a thinking turn, bounded by the buffer limit, which
    /// falls back to passthrough.
    ///
    /// Carries the length of the *text*, not of the frame that delivered it.
    /// The grace used to count `frame.raw().len()`, which is mostly JSON
    /// envelope: a live turn narrating 1,857 bytes before calling the tool sent
    /// those as a hundred-odd deltas and spent the whole 8 KiB on overhead. The
    /// relay went passthrough, the retrieve call reached a client that answered
    /// `"unsupported call: optscale_kompressor_retrieve"`, and the run reported zero
    /// retrievals while the model had plainly asked. Counting what the bound is
    /// named for makes 8 KiB mean 8 KiB of prose again.
    Content(usize),
    /// Reasoning or thinking the model is doing before it decides.
    ///
    /// Not content (see above), and not `None` either, because what it is
    /// charged against the held-bytes bounds is the *text*, not the frame. The
    /// same envelope problem `Content` had, at a far worse ratio: an
    /// OpenRouter-style Chat frame repeats each reasoning token in both
    /// `reasoning` and `reasoning_details`, under a full id/model/choices
    /// envelope, so one token of reasoning cost ~340 bytes of the 256 KiB
    /// deciding window. A live opencode turn on mimo-v2.6-flash reasoned for
    /// ~2,800 tokens and then asked for twelve retrievals; the window filled
    /// at ~770, the relay went passthrough, all twelve calls were filtered out
    /// as ours, and the client got a text-only turn that ended the session.
    /// The raw bytes are still bounded, by `hold_ceiling`.
    ///
    /// Only in a round that can intercept. Without one there is no retrieve
    /// call to wait for, so the text discount would buy nothing but latency:
    /// up to 256 KiB of reasoning *text*, tens of megabytes of frames, held
    /// back from the client. Such a round charges the whole frame, as before.
    Reasoning(usize),
    /// A call to our tool started.
    RetrieveCall,
    /// A call to something else started.
    OtherCall,
}

/// One partially streamed tool call.
#[derive(Clone, Debug, Default)]
pub(super) struct PartialCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) arguments: String,
    /// What else a Chat dialect put on the call, sent back as it came: a
    /// provider that signs its calls refuses one returned unsigned.
    pub(super) extra: Map<String, Value>,
}

/// Accumulates a streamed assistant turn well enough to replay it as a
/// request.
pub(super) struct StreamTurn {
    pub(super) family: ApiFamily,
    pub(super) calls: Vec<PartialCall>,
    /// Wire key (index, item id) to position in `calls`.
    pub(super) index: BTreeMap<String, usize>,
    /// Completed Responses output items, kept verbatim so a reasoning item is
    /// carried into the next round rather than made the model redo it.
    pub(super) items: Vec<Value>,
    /// Anthropic content blocks by index, assembled from their deltas, for the
    /// same reason: a turn that opens with a signed `thinking` block has to be
    /// sent back with it, in place, or the next round is refused or the model
    /// starts over without what it had just worked out.
    pub(super) blocks: BTreeMap<u64, Value>,
    /// The input of an Anthropic block that streams one and is not a call of
    /// ours or the client's: a tool the provider runs itself.
    pub(super) block_inputs: BTreeMap<u64, String>,
    /// What a Chat turn said beside its calls: text, a refusal, reasoning in
    /// whichever field the dialect uses.
    pub(super) said: Map<String, Value>,
    /// The call slot the frame currently being observed belongs to.
    ///
    /// Set by `entry`, read once by `observe`. A frame has to be attributable
    /// to a call for the relay to be able to take one call's frames out of a
    /// replay, and the wire keys that do the attributing are already computed
    /// here — recomputing them at replay time would be a second parser that
    /// could disagree with this one.
    pub(super) touched: Option<usize>,
}

impl StreamTurn {
    pub(super) fn new(family: ApiFamily) -> StreamTurn {
        StreamTurn {
            family,
            calls: Vec::new(),
            index: BTreeMap::new(),
            items: Vec::new(),
            blocks: BTreeMap::new(),
            block_inputs: BTreeMap::new(),
            said: Map::new(),
            touched: None,
        }
    }

    pub(super) fn has_calls(&self) -> bool {
        !self.calls.is_empty()
    }

    pub(super) fn slot(&mut self, key: String) -> usize {
        match self.index.get(&key) {
            Some(position) => *position,
            None => {
                self.calls.push(PartialCall::default());
                let position = self.calls.len() - 1;
                self.index.insert(key, position);
                position
            }
        }
    }

    pub(super) fn entry(&mut self, key: String) -> &mut PartialCall {
        let position = self.slot(key);
        self.touched = Some(position);
        &mut self.calls[position]
    }

    /// Whether the frames of `slot` are a call to our own tool.
    pub(super) fn is_ours(&self, slot: usize) -> bool {
        self.calls
            .get(slot)
            .is_some_and(|call| call.name == RETRIEVE_TOOL_NAME)
    }

    /// Whether any call in the turn belongs to somebody else.
    ///
    /// What decides whether a turn still makes sense to a client once our own
    /// call has been taken out of it: with another call left the turn is still
    /// a tool-use turn and the client answers that one, and without it the turn
    /// has to stop looking like one at all.
    pub(super) fn has_foreign_call(&self) -> bool {
        self.calls
            .iter()
            .any(|call| !call.name.is_empty() && call.name != RETRIEVE_TOOL_NAME)
    }

    /// Fold one frame into the turn and say what it means, and which call it
    /// was part of.
    pub(super) fn observe(&mut self, frame: &SseFrame) -> (Signal, Option<usize>) {
        let Some(value) = frame.json() else {
            return (Signal::None, None);
        };
        self.observe_value(&value)
    }

    /// The same classification, over a parsed event rather than an SSE frame.
    ///
    /// Split out because the events are the transport's, not SSE's: the same
    /// `response.output_item.added` / `function_call_arguments.done` vocabulary
    /// arrives over a relayed websocket, where there are no `data:` lines to
    /// parse. A second classifier for that transport would be a second thing to
    /// disagree with this one about what a turn is.
    pub(crate) fn observe_value(&mut self, value: &Value) -> (Signal, Option<usize>) {
        self.touched = None;
        let signal = match self.family {
            ApiFamily::OpenAiChat => self.observe_chat(value),
            ApiFamily::OpenAiResponses => self.observe_responses(value),
            ApiFamily::AnthropicMessages => self.observe_anthropic(value),
        };
        (signal, self.touched.take())
    }

    /// The calls, in the shape the retriever and the next request want.
    pub(super) fn calls(&self) -> Vec<ModelToolCall> {
        self.calls
            .iter()
            .map(|call| ModelToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: match self.family {
                    ApiFamily::AnthropicMessages => {
                        serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}))
                    }
                    _ => Value::String(if call.arguments.is_empty() {
                        "{}".to_string()
                    } else {
                        call.arguments.clone()
                    }),
                },
            })
            .collect()
    }

    /// The turn as a complete response, so the next request is built by the
    /// same code the buffered path uses.
    pub(super) fn as_response(&self) -> Value {
        match self.family {
            ApiFamily::OpenAiChat => {
                let calls: Vec<Value> = self
                    .calls
                    .iter()
                    .map(|call| {
                        let mut value = json!({
                            "id": call.id,
                            "type": "function",
                            "function": {"name": call.name, "arguments": call.arguments},
                        });
                        if let Some(object) = value.as_object_mut() {
                            object.extend(call.extra.clone());
                        }
                        value
                    })
                    .collect();
                let mut message = json!({"role": "assistant", "content": null});
                if let Some(object) = message.as_object_mut() {
                    object.extend(self.said.clone());
                    object.insert("tool_calls".to_string(), Value::Array(calls));
                }
                json!({"choices": [{
                    "message": message,
                    "finish_reason": "tool_calls",
                }]})
            }
            ApiFamily::OpenAiResponses => {
                if !self.items.is_empty() {
                    return json!({"output": self.items});
                }
                let items: Vec<Value> = self
                    .calls
                    .iter()
                    .map(|call| {
                        json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.name,
                            "arguments": call.arguments,
                        })
                    })
                    .collect();
                json!({"output": items})
            }
            ApiFamily::AnthropicMessages => {
                let tool_use = |call: &PartialCall| {
                    json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": serde_json::from_str::<Value>(&call.arguments)
                            .unwrap_or_else(|_| json!({})),
                    })
                };
                // The whole turn, in the order it was streamed: thinking with
                // its signature, any text, and the calls. The buffered path
                // replays `content` verbatim and this has to say the same
                // thing. Replaying the calls alone dropped the thinking block
                // an extended-thinking turn must begin with.
                let mut used = vec![false; self.calls.len()];
                let mut blocks: Vec<Value> = Vec::new();
                for (index, block) in &self.blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            let id = block.get("id").and_then(Value::as_str);
                            let at = self
                                .calls
                                .iter()
                                .position(|call| Some(call.id.as_str()) == id);
                            if let Some(at) = at.filter(|&at| !used[at]) {
                                used[at] = true;
                                blocks.push(tool_use(&self.calls[at]));
                            }
                        }
                        // An empty text block is refused upstream.
                        Some("text")
                            if block
                                .get("text")
                                .and_then(Value::as_str)
                                .is_none_or(str::is_empty) => {}
                        _ => {
                            let mut block = block.clone();
                            if let Some(input) = self
                                .block_inputs
                                .get(index)
                                .and_then(|input| serde_json::from_str::<Value>(input).ok())
                            {
                                block["input"] = input;
                            }
                            blocks.push(block);
                        }
                    }
                }
                // A call whose opening frame carried no index still goes back.
                for (call, used) in self.calls.iter().zip(used) {
                    if !used {
                        blocks.push(tool_use(call));
                    }
                }
                json!({"content": blocks})
            }
        }
    }
}

pub(super) fn named(name: &str) -> Signal {
    if name == RETRIEVE_TOOL_NAME {
        Signal::RetrieveCall
    } else if name.is_empty() {
        Signal::None
    } else {
        Signal::OtherCall
    }
}

/// The key a Responses frame addresses its item by.
pub(super) fn item_key(value: &Value, item: &Value) -> String {
    for source in [value, item] {
        for key in ["item_id", "id"] {
            if let Some(id) = source.get(key).and_then(Value::as_str) {
                return id.to_string();
            }
        }
    }
    value
        .get("output_index")
        .map(|index| index.to_string())
        .unwrap_or_else(|| "0".to_string())
}
