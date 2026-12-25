//! Putting the server-side retrieve loop's hidden rounds back into the
//! conversation, under `proxy.retrieve_replay`.
//!
//! # Why
//!
//! The loop answers `optscale_kompressor_retrieve` itself. The client asked
//! for one completion, so it is handed only the model's final answer: the
//! assistant turn that called the tool and the tool results that answered it
//! go upstream and nowhere else. The fetched text therefore never reaches the
//! client's history. On the next turn the model meets the same marker, and if
//! it still needs what was behind it, it asks again, and every round re-reads
//! the whole prompt.
//!
//! On 30 days of Claude Code traffic through one deployment that was most of
//! what retrieval cost: 62% of fetches re-fetched a handle an earlier request
//! had already fetched, one handle in 67 separate requests. Promotion
//! (`keep_inline`) is the other remedy, and deep in a conversation it rarely
//! applies. It puts the content back where it was elided, which rewrites
//! everything after that point, and at Opus 5.5 prices that is worth about
//! thirty fetches.
//!
//! # What
//!
//! When a request's loop ran at least one round and the client got its answer,
//! the messages the loop appended are remembered for the conversation, exactly
//! as they went upstream. Each such exchange is anchored on the client's
//! message count at the time (`at`) and a hash of the message it followed (the
//! last one the client sent then). A later request of the conversation whose
//! message `at - 1` still hashes the same, and that holds the model's answer at
//! `at`, gets the exchange spliced back in front of that answer.
//!
//! The result is the prompt the provider was shown during the round, followed
//! by what came after. The fragment stays in context, so the model has no
//! reason to ask again. The splice is identical on every later turn, so it is
//! cached like any other history: the first turn after the round writes it
//! once, and every turn after that reads it.
//!
//! # What it never does
//!
//! - **Anything when the history does not match.** A conversation that was
//!   rewound, compacted, or edited before the anchor simply goes without the
//!   exchange. That is how every conversation behaved before this existed, so
//!   the failure mode is the status quo, never a malformed request.
//! - **Splice into a body whose message count is not the client's.** The splice
//!   addresses messages by the client's numbering, so a body the proxy
//!   reshaped some other way is left alone.
//! - **Splice where the retrieve tool is not declared.** The provider rejects a
//!   `tool_use` block for a tool the request does not define.
//! - **Drop an exchange to make room for another.** Every exchange held is in
//!   the prefix the provider has cached, so taking an early one out rewrites
//!   everything after it. A conversation at its allowance stops recording: what
//!   it holds stays where it is, and a new fragment is simply fetched again.
//! - **Survive a restart.** The ledger lives in this process. After a restart
//!   the next fetch of a handle is a first fetch again.
//!
//! Anthropic Messages only: it is where the loop's rounds are billed as cache
//! reads of the whole prompt, and where the data behind this was measured.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use kompressor_wire::ApiFamily;

/// Exchanges remembered for one conversation. Past this it records no more:
/// see "What it never does" in the module doc.
pub(crate) const EXCHANGES_PER_CONVERSATION: usize = 64;
/// Bytes of exchanges remembered for one conversation.
pub(crate) const BYTES_PER_CONVERSATION: usize = 2 * 1024 * 1024;
/// Conversations remembered at once; the least recently used goes first.
pub(crate) const CONVERSATIONS: usize = 256;

/// One answered retrieve exchange, as it went upstream.
#[derive(Clone, Debug)]
struct Exchange {
    /// The client's message count on the request that ran the loop: the
    /// exchange goes in front of the client's message at this index.
    at: usize,
    /// [`crate::drift::message_hash`] of the client's message at `at - 1`.
    anchor: u64,
    /// The messages the loop appended, every round of it, in order.
    messages: Arc<Vec<Value>>,
    bytes: usize,
    size: Size,
}

/// What spliced messages add to a prompt, estimated the way the engine
/// estimates the rest of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) tokens: u32,
    pub(crate) chars: u64,
}

impl Size {
    fn add(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.tokens = self
            .tokens
            .saturating_add(kompressor_engine::estimate_tokens(text, ""));
        self.chars += text.chars().count() as u64;
    }

    /// The text the model reads in `messages`: what was said, what the tool was
    /// asked and what it answered. Not the JSON around it, nor signatures.
    fn of(messages: &[Value]) -> Size {
        let mut size = Size::default();
        for message in messages {
            size.add_content(message.get("content"));
        }
        size
    }

    fn add_content(&mut self, content: Option<&Value>) {
        match content {
            Some(Value::String(text)) => self.add(text),
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    for field in ["text", "thinking"] {
                        if let Some(text) = block.get(field).and_then(Value::as_str) {
                            self.add(text);
                        }
                    }
                    if let Some(input) = block.get("input") {
                        self.add(&input.to_string());
                    }
                    self.add_content(block.get("content"));
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
struct Conversation {
    /// Ordered by `at`.
    exchanges: Vec<Exchange>,
    bytes: usize,
    used: Instant,
}

/// What a request can splice: exchanges and where they go, by client index.
#[derive(Clone, Debug, Default)]
pub(crate) struct Plan {
    entries: Vec<(usize, Arc<Vec<Value>>)>,
    size: Size,
}

impl Plan {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many exchanges the plan holds.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// What splicing the plan adds to the prompt.
    pub(crate) fn size(&self) -> Size {
        self.size
    }
}

/// Where a request that runs the loop would file its exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub(crate) conversation: u64,
    pub(crate) at: usize,
    pub(crate) hash: u64,
}

/// Every conversation's remembered exchanges.
#[derive(Debug, Default)]
pub struct ReplayLedger {
    conversations: Mutex<HashMap<u64, Conversation>>,
}

impl ReplayLedger {
    /// Exchanges of `conversation` that `messages` (the client's, as it sent
    /// them) still has room for: anchor message unchanged, answer present.
    pub(crate) fn plan(&self, conversation: u64, messages: &[Value]) -> Plan {
        let Ok(mut map) = self.conversations.lock() else {
            return Plan::default();
        };
        let Some(held) = map.get_mut(&conversation) else {
            return Plan::default();
        };
        let mut size = Size::default();
        let entries: Vec<(usize, Arc<Vec<Value>>)> = held
            .exchanges
            .iter()
            .filter(|exchange| {
                exchange.at > 0
                    && messages
                        .get(exchange.at)
                        .is_some_and(|answer| role(answer) == Some("assistant"))
                    && messages
                        .get(exchange.at - 1)
                        .is_some_and(|anchor| crate::drift::message_hash(anchor) == exchange.anchor)
            })
            .map(|exchange| {
                size.tokens = size.tokens.saturating_add(exchange.size.tokens);
                size.chars += exchange.size.chars;
                (exchange.at, exchange.messages.clone())
            })
            .collect();
        if !entries.is_empty() {
            held.used = Instant::now();
        }
        Plan { entries, size }
    }

    /// Remember what a request's loop appended. `messages` are the appended
    /// messages, exactly as the last round sent them.
    ///
    /// A conversation at its allowance keeps what it has and forgets this one:
    /// evicting an earlier exchange would change the prefix the provider has
    /// cached and re-write the whole history after it, on this turn and on
    /// every later one that retrieved.
    pub(crate) fn record(&self, anchor: Anchor, messages: Vec<Value>) {
        if messages.is_empty() || anchor.at == 0 {
            return;
        }
        let bytes = messages
            .iter()
            .map(|message| serde_json::to_vec(message).map_or(0, |raw| raw.len()))
            .sum::<usize>();
        // Never fits, so it should not cost another conversation its place.
        if bytes > BYTES_PER_CONVERSATION {
            return;
        }
        let Ok(mut map) = self.conversations.lock() else {
            return;
        };
        if map.len() >= CONVERSATIONS
            && !map.contains_key(&anchor.conversation)
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, held)| held.used)
                .map(|(key, _)| *key)
        {
            map.remove(&oldest);
        }
        let held = map
            .entry(anchor.conversation)
            .or_insert_with(|| Conversation {
                exchanges: Vec::new(),
                bytes: 0,
                used: Instant::now(),
            });
        held.used = Instant::now();
        // The same turn answered twice — a client retry — keeps the later one:
        // it is the one whose answer the client now holds. Nothing cached
        // follows the earlier one, so removing it is free.
        if let Some(index) = held.exchanges.iter().position(|e| e.at == anchor.at) {
            let old = held.exchanges.remove(index);
            held.bytes -= old.bytes;
        }
        if held.exchanges.len() >= EXCHANGES_PER_CONVERSATION
            || held.bytes + bytes > BYTES_PER_CONVERSATION
        {
            tracing::debug!(
                conversation = format!("{:016x}", anchor.conversation),
                exchanges = held.exchanges.len(),
                bytes = held.bytes,
                "the conversation's replay allowance is spent; not remembering this exchange"
            );
            return;
        }
        let index = held.exchanges.partition_point(|e| e.at < anchor.at);
        held.exchanges.insert(
            index,
            Exchange {
                at: anchor.at,
                anchor: anchor.hash,
                size: Size::of(&messages),
                messages: Arc::new(messages),
                bytes,
            },
        );
        held.bytes += bytes;
    }

    /// Conversations with at least one exchange remembered.
    pub fn tracked(&self) -> usize {
        self.conversations.lock().map_or(0, |map| map.len())
    }
}

/// The anchor a request would file its exchange under: its last message, if it
/// is the client's turn.
pub(crate) fn anchor_for(conversation: u64, messages: &[Value]) -> Option<Anchor> {
    let last = messages.last()?;
    (role(last) == Some("user")).then(|| Anchor {
        conversation,
        at: messages.len(),
        hash: crate::drift::message_hash(last),
    })
}

/// Splice `plan` into the body going upstream. Returns the number of messages
/// inserted, 0 when it declined.
///
/// `client_messages` is how many messages the client sent: the plan's indices
/// are in its numbering, so a body whose count differs is left alone.
pub(crate) fn splice(
    body: &mut Value,
    family: ApiFamily,
    client_messages: usize,
    plan: &Plan,
) -> usize {
    if plan.is_empty() || family != ApiFamily::AnthropicMessages {
        return 0;
    }
    if !crate::tool::client_declares_tool(body, family) {
        return 0;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return 0;
    };
    if messages.len() != client_messages {
        return 0;
    }
    let mut inserted = 0;
    // Ascending by `at`, so each insertion lands after the earlier ones and the
    // offset only grows.
    let mut entries = plan.entries.clone();
    entries.sort_by_key(|(at, _)| *at);
    for (at, exchange) in entries {
        let index = at + inserted;
        if index > messages.len() {
            break;
        }
        for (offset, message) in exchange.iter().enumerate() {
            messages.insert(index + offset, message.clone());
        }
        inserted += exchange.len();
    }
    inserted
}

/// What a request's loop appended to the body it started from: everything
/// past the first `base` messages.
pub(crate) fn appended(body: Option<&Value>, base: usize) -> Option<Vec<Value>> {
    let messages = body?.get("messages")?.as_array()?;
    (messages.len() > base).then(|| messages[base..].to_vec())
}

/// How many messages a body carries.
pub(crate) fn message_count(body: Option<&Value>) -> usize {
    body.and_then(|body| body.get("messages"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

fn role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

#[cfg(test)]
#[path = "replay_tests.rs"]
mod tests;
