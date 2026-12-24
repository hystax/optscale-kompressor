//! [`StreamTurn`] over Chat Completions frames.

use serde_json::{Value, json};
use std::collections::BTreeSet;

use super::turn::{Signal, StreamTurn, named};

/// A choice can finish while the provider is still streaming another. Keep
/// the indices separate even when choices arrive in different chunks.
#[derive(Default)]
pub(super) struct ChatCompletion {
    pub(super) open: BTreeSet<u64>,
    pub(super) finished: BTreeSet<u64>,
}

impl StreamTurn {
    pub(super) fn observe_chat(&mut self, value: &Value) -> Signal {
        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return Signal::None;
        };
        // A single follow-up cannot continue multiple alternative answers.
        // Providers can interleave choices or send them in the same frame.
        if choices.len() > 1
            || choices
                .first()
                .and_then(|c| c["index"].as_u64())
                .is_some_and(|i| i != 0)
        {
            return Signal::OtherCall;
        }
        let Some(delta) = choices.first().and_then(|choice| choice.get("delta")) else {
            return Signal::None;
        };
        self.keep_chat_prose(delta);
        // **Calls before text.** Text used to be checked first and returned
        // early, so a delta carrying both — glm-5.3-flash ends its narration
        // and opens the retrieve call in one frame, `{"content":" cat):",
        // "tool_calls":[{…"name":"optscale_kompressor_retrieve"}]}` — read as
        // `Content`: the call was never seen starting, its arguments were never
        // recorded, the relay never intercepted, and hand-over stripped the
        // call from a turn the client then saw end on `tool_calls` with no
        // tool in it. 14 of 14 failed opencode stages across ten sweeps had
        // at least one such frame. The calls are always recorded; a call
        // outranks the text beside it, which interception tolerates anyway.
        let text = ["content", "refusal"].into_iter().find_map(|key| {
            delta
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::len)
        });
        let calls = delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .filter(|calls| !calls.is_empty());
        let signal = calls.map_or(Signal::None, |calls| self.observe_chat_calls(calls));
        match (signal, text) {
            (Signal::None, Some(len)) => Signal::Content(len),
            (Signal::None, None) if calls.is_none() => {
                chat_reasoning(delta).map_or(Signal::None, Signal::Reasoning)
            }
            (signal, _) => signal,
        }
    }

    /// Fold what a Chat delta says beside its calls into [`StreamTurn::said`].
    ///
    /// The buffered path sends the provider's message back whole. This one sent
    /// the calls alone, so a model that must be given its reasoning back with
    /// them was refused, and any other answered without what it had just said.
    fn keep_chat_prose(&mut self, delta: &Value) {
        for key in ["content", "refusal", "reasoning", "reasoning_content"] {
            let Some(piece) = delta.get(key).and_then(Value::as_str) else {
                continue;
            };
            if piece.is_empty() {
                continue;
            }
            match self.said.get_mut(key) {
                Some(Value::String(text)) => text.push_str(piece),
                _ => {
                    self.said.insert(key.to_string(), json!(piece));
                }
            }
        }
        let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) else {
            return;
        };
        let held = self
            .said
            .entry("reasoning_details")
            .or_insert_with(|| json!([]));
        if let Some(held) = held.as_array_mut() {
            for detail in details {
                merge_reasoning_detail(held, detail);
            }
        }
    }

    /// Record a Chat delta's calls, and say whether one of them started.
    fn observe_chat_calls(&mut self, calls: &[Value]) -> Signal {
        // **Foreign-call precedence, not last-one-wins.** A Chat delta may carry
        // several `tool_calls`, and this used to overwrite the signal per entry
        // and report whichever came last. Both orders were then wrong in
        // opposite directions: `[ours, theirs]` classified as `OtherCall`, so
        // hand-over forwarded the whole frame — our undeclared call with it —
        // and `[theirs, ours]` classified as `RetrieveCall`, so the relay
        // intercepted and ran the client's call through `Retriever` instead of
        // letting the client execute it.
        //
        // A frame carrying any call the client owns is the client's turn to
        // finish, whatever else is in it. Ours is removed from the bytes
        // instead, by `filter_our_chat_calls`.
        let mut signal = Signal::None;
        for call in calls {
            let key = call
                .get("index")
                .map(|index| index.to_string())
                .or_else(|| call.get("id").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "0".to_string());
            let entry = self.entry(key);
            // Some dialects repeat `"id": ""` and `"name": ""` on every
            // continuation delta. An empty id would leave the next round
            // answering a call by no id at all.
            if let Some(id) = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                entry.id = id.to_string();
            }
            for (key, value) in call.as_object().into_iter().flatten() {
                if !matches!(key.as_str(), "index" | "id" | "type" | "function") && !value.is_null()
                {
                    entry.extra.insert(key.clone(), value.clone());
                }
            }
            let function = call.get("function");
            // An empty name names nothing: letting it overwrite the recorded one
            // made the call anonymous — no longer ours, no longer foreign.
            if let Some(name) = function
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
            {
                entry.name = name.to_string();
                signal = match (signal, named(name)) {
                    (Signal::OtherCall, _) | (_, Signal::OtherCall) => Signal::OtherCall,
                    (Signal::RetrieveCall, _) | (_, Signal::RetrieveCall) => Signal::RetrieveCall,
                    _ => signal,
                };
            }
            if let Some(arguments) = function
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
            {
                entry.arguments.push_str(arguments);
            }
        }
        signal
    }
}

/// Add one streamed `reasoning_details` entry to those already held.
///
/// Entries of one `index` and `type` are pieces of one block: their text is
/// joined, and any other field — a signature arrives on the last — is set.
fn merge_reasoning_detail(held: &mut Vec<Value>, detail: &Value) {
    let same = |other: &Value| {
        detail.get("index").is_some_and(|index| !index.is_null())
            && other.get("index") == detail.get("index")
            && other.get("type") == detail.get("type")
    };
    let Some(open) = held
        .iter_mut()
        .rev()
        .find(|other| same(other))
        .and_then(Value::as_object_mut)
    else {
        held.push(detail.clone());
        return;
    };
    for (key, value) in detail.as_object().into_iter().flatten() {
        match (open.get_mut(key), value) {
            (_, Value::Null) => {}
            (Some(Value::String(text)), Value::String(piece))
                if matches!(key.as_str(), "text" | "summary" | "data") =>
            {
                text.push_str(piece);
            }
            _ => {
                open.insert(key.clone(), value.clone());
            }
        }
    }
}

/// The reasoning text a Chat delta carries, when it carries any.
///
/// Chat has no standard field for it, so the dialects seen in the wild:
/// `reasoning` (OpenRouter, OpenCode Zen/Go), `reasoning_content` (DeepSeek,
/// vLLM, several Chinese providers) and `reasoning_details` (OpenRouter's
/// structured copy, which repeats `reasoning` and may be the only one present
/// for encrypted reasoning). The plain fields are preferred, so a frame that
/// carries both is charged once, not twice.
fn chat_reasoning(delta: &Value) -> Option<usize> {
    for key in ["reasoning", "reasoning_content"] {
        if let Some(text) = delta
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return Some(text.len());
        }
    }
    let details = delta.get("reasoning_details").and_then(Value::as_array)?;
    let len = details
        .iter()
        .flat_map(|detail| ["text", "summary", "data"].map(|key| detail.get(key)))
        .filter_map(|text| text.and_then(Value::as_str))
        .map(str::len)
        .sum();
    (!details.is_empty()).then_some(len)
}
