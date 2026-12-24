//! Our own calls inside a turn, and taking them out of what the client sees.

use std::collections::BTreeSet;

use bytes::Bytes;
use kompressor_wire::ApiFamily;
use serde_json::{Value, json};

use crate::sse::SseFrame;
use crate::tool::RETRIEVE_TOOL_NAME;

/// What the relay has taken out of a turn.
#[derive(Default)]
pub(super) struct OurCalls {
    /// What the frames of our calls are recognised by: an item id (Responses),
    /// a block index (Anthropic), a call index or id (Chat).
    keys: Vec<String>,
    /// The positions they held, by Chat choice (0 for the other families).
    gone: BTreeSet<(u64, u64)>,
    /// Chat choices have independent call indices and finish reasons.
    pub(super) chat_removed: BTreeSet<u64>,
    pub(super) chat_kept: BTreeSet<u64>,
}

impl OurCalls {
    fn has(&self, key: &str) -> bool {
        self.keys.iter().any(|known| known == key)
    }

    fn add(&mut self, key: &str) {
        if !self.has(key) {
            self.keys.push(key.to_string());
        }
    }

    /// Where the part at `index` belongs once ours before it are gone.
    fn closed_up(&self, choice: u64, index: u64) -> u64 {
        index - self.gone.range((choice, 0)..(choice, index)).count() as u64
    }
}

/// Renumber the parts of a turn that came after a call of ours.
///
/// Every family numbers the parts of a turn, and an accumulating client keeps
/// them in a list at that number. With ours removed and the rest as they were,
/// `[ours, Read]` reached the client as a lone block at index 1, and the
/// providers' own SDKs raise on it (`IndexError: list index out of range`).
///
/// `None` when nothing was removed, or nothing in the frame moves.
pub(super) fn close_gaps(family: ApiFamily, frame: &SseFrame, ours: &OurCalls) -> Option<Bytes> {
    if ours.gone.is_empty() {
        return None;
    }
    let mut value = frame.json()?;
    let mut moved = false;
    let mut close = |choice: u64, holder: &mut Value, field: &str| {
        if let Some(index) = holder.get(field).and_then(Value::as_u64) {
            let closed = ours.closed_up(choice, index);
            if closed != index {
                holder[field] = json!(closed);
                moved = true;
            }
        }
    };
    match family {
        ApiFamily::AnthropicMessages => close(0, &mut value, "index"),
        ApiFamily::OpenAiResponses => close(0, &mut value, "output_index"),
        ApiFamily::OpenAiChat => {
            for choice in value.get_mut("choices")?.as_array_mut()? {
                let at = choice.get("index").and_then(Value::as_u64).unwrap_or(0);
                let calls = choice
                    .get_mut("delta")
                    .and_then(|delta| delta.get_mut("tool_calls"))
                    .and_then(Value::as_array_mut);
                for call in calls.into_iter().flatten() {
                    close(at, call, "index");
                }
            }
        }
    }
    moved.then(|| reframe(frame, &value))
}

/// Whether an Anthropic frame opens a call the client has to answer.
///
/// The other families need no asking: Chat's calls are read by
/// `filter_our_chat_calls`, and a Responses ending does not say a tool was
/// called.
pub(super) fn opens_client_call(family: ApiFamily, frame: &SseFrame) -> bool {
    family == ApiFamily::AnthropicMessages
        && frame.json().is_some_and(|value| {
            value["type"] == "content_block_start"
                && value["content_block"]["type"] == "tool_use"
                && value["content_block"]["name"] != RETRIEVE_TOOL_NAME
        })
}

/// What filtering a Chat frame produced.
pub(super) enum ChatFilter {
    /// Nothing of ours in it.
    Untouched,
    /// Ours removed, something left worth sending.
    Rewritten(Bytes),
    /// Ours removed and nothing else was in the frame.
    Dropped,
}

/// Take our `tool_calls` entries out of a Chat delta, leaving the client's.
///
/// Chat coalesces: one delta may carry several calls, and some of them may be
/// the client's. Dropping the whole frame — the way Responses does, where each
/// item has its own frames — would take the client's call or its text with it.
/// So entries are removed individually and the frame is re-encoded.
///
/// Our entries are matched by name on the frame that names them, and by
/// `index` afterwards: an argument continuation carries only the index, so the
/// index has to be remembered the way Responses remembers an item id and
/// Anthropic a block index.
///
/// The finish reason may arrive in the same delta or a later one.
pub(super) fn filter_our_chat_calls(frame: &SseFrame, ours: &mut OurCalls) -> ChatFilter {
    let Some(mut value) = frame.json() else {
        return ChatFilter::Untouched;
    };
    let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) else {
        return ChatFilter::Untouched;
    };
    let mut removed = false;
    let mut anything_left = false;
    for choice in choices.iter_mut() {
        let at = choice.get("index").and_then(Value::as_u64).unwrap_or(0);
        if let Some(delta) = choice.get_mut("delta")
            && let Some(calls) = delta.get_mut("tool_calls").and_then(Value::as_array_mut)
        {
            calls.retain(|call| {
                let key = call
                    .get("index")
                    .map(|index| index.to_string())
                    .or_else(|| call.get("id").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| "0".to_string());
                let key = format!("{at}:{key}");
                let named_ours = call
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    == Some(RETRIEVE_TOOL_NAME);
                if named_ours {
                    ours.add(&key);
                    ours.chat_removed.insert(at);
                }
                if ours.has(&key) {
                    if let Some(index) = call.get("index").and_then(Value::as_u64) {
                        ours.gone.insert((at, index));
                    }
                    removed = true;
                    return false;
                }
                if call
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.is_empty())
                {
                    ours.chat_kept.insert(at);
                }
                true
            });
            if !calls.is_empty() {
                anything_left = true;
            } else if removed && let Some(delta) = delta.as_object_mut() {
                // An emptied `tool_calls: []` still reads as a call delta.
                delta.remove("tool_calls");
            }
        }
        // Text, a refusal or a role the client is waiting for keeps the frame
        // alive even with every call taken out of it.
        if let Some(delta) = choice.get("delta").and_then(Value::as_object)
            && delta
                .iter()
                .any(|(key, v)| key != "tool_calls" && !v.is_null())
        {
            anything_left = true;
        }
        if choice
            .get("finish_reason")
            .is_some_and(|reason| !reason.is_null())
        {
            anything_left = true;
            if choice["finish_reason"] == "tool_calls"
                && ours.chat_removed.contains(&at)
                && !ours.chat_kept.contains(&at)
            {
                choice["finish_reason"] = json!("stop");
                removed = true;
            }
        }
    }
    if !removed {
        return ChatFilter::Untouched;
    }
    if anything_left {
        ChatFilter::Rewritten(reframe(frame, &value))
    } else {
        ChatFilter::Dropped
    }
}

/// Record the item id or block index a frame of ours belongs to, so its later parts can be
/// recognised.
///
/// Responses names the tool only on `output_item.added`/`done`; the argument
/// deltas in between carry an `item_id` and nothing else. A frame dropped
/// before hand-over therefore has to leave its id behind, or a delta arriving
/// after hand-over is unrecognisable and reaches a client that never saw the
/// call it belongs to.
pub(super) fn note_our_item(family: ApiFamily, frame: &SseFrame, ours: &mut OurCalls) {
    if family == ApiFamily::AnthropicMessages {
        // The opening block may be buffered while its deltas arrive after
        // hand-over. Preserve its index before dropping that opening frame.
        belongs_to_our_call(family, frame, ours);
        return;
    }
    if family != ApiFamily::OpenAiResponses {
        return;
    }
    let Some(value) = frame.json() else {
        return;
    };
    if let Some(id) = value
        .get("item")
        .and_then(|item| item.get("id"))
        .and_then(Value::as_str)
    {
        ours.add(id);
    }
    note_output_index(&value, ours);
}

/// Remember the place in the output list a Responses item of ours held.
fn note_output_index(value: &Value, ours: &mut OurCalls) {
    if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
        ours.gone.insert((0, index));
    }
}

/// Is this passthrough frame part of *our* retrieve call?
///
/// Once the relay has handed a turn over it stops buffering, so our own call's
/// frames flow straight to a client that never declared the tool. `scrub` does
/// not help: it only rewrites the terminal frame, which is one of several that
/// name the call. The frames to drop are the item's own `added` and `done`, and
/// the argument deltas, which reference the item by id rather than by name —
/// hence the running set.
///
/// Responses and Anthropic. Chat reports calls alongside text in the same
/// delta frames, so `filter_our_chat_calls` filters their entries instead.
pub(super) fn belongs_to_our_call(
    family: ApiFamily,
    frame: &SseFrame,
    ours: &mut OurCalls,
) -> bool {
    let Some(value) = frame.json() else {
        return false;
    };
    // Anthropic blocks a whole turn when this is missed: a client told the turn
    // stopped for `tool_use` waits for a `tool_result` it was never given a call
    // to produce. Our block is named on `content_block_start`; its
    // `input_json_delta` and `content_block_stop` carry only the block `index`,
    // so the index is remembered the way Responses remembers an item id.
    if family == ApiFamily::AnthropicMessages {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let index = value.get("index").and_then(Value::as_u64);
        return match kind {
            "content_block_start" => {
                let named_ours = value
                    .get("content_block")
                    .and_then(|block| block.get("name"))
                    .and_then(Value::as_str)
                    == Some(RETRIEVE_TOOL_NAME);
                if named_ours && let Some(index) = index {
                    ours.add(&index.to_string());
                    ours.gone.insert((0, index));
                }
                named_ours
            }
            "content_block_delta" | "content_block_stop" => {
                index.is_some_and(|index| ours.has(&index.to_string()))
            }
            _ => false,
        };
    }
    if family != ApiFamily::OpenAiResponses {
        return false;
    }
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let item = value.get("item");
    let named_ours = item
        .and_then(|item| item.get("name"))
        .and_then(Value::as_str)
        == Some(RETRIEVE_TOOL_NAME);

    match kind {
        "response.output_item.added" | "response.output_item.done" => {
            if named_ours {
                if let Some(id) = item.and_then(|item| item.get("id")).and_then(Value::as_str) {
                    ours.add(id);
                }
                note_output_index(&value, ours);
                return true;
            }
            false
        }
        "response.function_call_arguments.delta" | "response.function_call_arguments.done" => value
            .get("item_id")
            .and_then(Value::as_str)
            .is_some_and(|id| ours.has(id)),
        _ => false,
    }
}

pub(super) fn scrub(family: ApiFamily, frame: &SseFrame, others_remain: bool) -> Option<Bytes> {
    let value = frame.json()?;
    match family {
        // The terminal frame repeats the entire output list, so the call has to
        // come out of it as well as off the wire. `status` is left alone: the
        // response really did complete.
        ApiFamily::OpenAiResponses => {
            let kind = value.get("type").and_then(Value::as_str)?;
            if !matches!(kind, "response.completed" | "response.incomplete") {
                return None;
            }
            let mut value = value;
            let output = value
                .get_mut("response")?
                .get_mut("output")?
                .as_array_mut()?;
            let before = output.len();
            output.retain(|item| {
                item.get("name").and_then(Value::as_str) != Some(RETRIEVE_TOOL_NAME)
            });
            (output.len() != before).then(|| reframe(frame, &value))
        }
        // Handled per choice by filter_our_chat_calls.
        ApiFamily::OpenAiChat => None,
        // Anthropic is the one that hangs if this is missed: a client told the
        // turn stopped for `tool_use` waits for a `tool_result` it was never
        // given a call to produce.
        ApiFamily::AnthropicMessages => {
            if others_remain || value.get("type").and_then(Value::as_str) != Some("message_delta") {
                return None;
            }
            let mut value = value;
            let delta = value.get_mut("delta")?;
            if delta.get("stop_reason").and_then(Value::as_str) != Some("tool_use") {
                return None;
            }
            delta["stop_reason"] = Value::String("end_turn".to_string());
            Some(reframe(frame, &value))
        }
    }
}

/// Rebuild a frame around new data, keeping the `event:` line the provider sent.
///
/// Anthropic dispatches on `event:` and would not recognise a frame that lost
/// it; the OpenAI families do not send one, and adding one is not this proxy's
/// business either.
fn reframe(frame: &SseFrame, value: &Value) -> Bytes {
    let data = serde_json::to_string(value).unwrap_or_else(|_| frame.data().to_string());
    match frame.event() {
        Some(event) => Bytes::from(format!("event: {event}\ndata: {data}\n\n")),
        None => Bytes::from(format!("data: {data}\n\n")),
    }
}
