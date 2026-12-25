//! Anthropic Messages: `POST /v1/messages`.
//!
//! The conversation is `messages`; `system` and `tools` are not part of it and
//! are never walked. That is not only a scope decision: both sit at the front
//! of the prompt, which is where callers put their cache breakpoints, so every
//! byte of them is part of a cache key we would be paying to invalidate.
//!
//! # Blocks whose bytes are load-bearing
//!
//! Inside a message, three markers make a block untouchable regardless of role
//! or position, and each is marked as a protected slot rather than dropped —
//! the rest of the message still compresses:
//!
//! - `cache_control`: a prompt-cache breakpoint. Its bytes are in the cache key.
//! - `citations`: character offsets into this exact text point at it from the
//!   model's own output; shortening the text moves what they point at.
//! - `signature`: a cryptographic signature over the block, which a rewrite
//!   invalidates and the provider then rejects.
//!
//! # The frozen floor
//!
//! Prompt caching pins the prefix up to and including the last breakpoint —
//! the last **block**, not the last message containing one. So the floor has
//! two parts. `frozen_message_count` is one past the last message that is
//! *wholly* inside the prefix, and where the prefix ends part-way through a
//! message the floor stops before it and the blocks up to the breakpoint are
//! protected individually, as slots.
//!
//! Freezing the whole message instead is safe and costs real compression: the
//! blocks after a breakpoint are in nobody's cache. Claude Code marks
//! `block[0]` of its final message and puts the tool output after it, so under
//! a message-granular floor every such request recorded `prefix_frozen` and
//! removed nothing at all (docs/CLAUDE-CODE.md). Rewriting a single byte inside that prefix does not
//! fail the request — it silently drops the cache hit rate to zero and raises
//! the bill, which is exactly the kind of regression nobody attributes to the
//! compressor. Markers in `system` or `tools` do not move this floor: they pin
//! a region that precedes the messages, and that region is never touched
//! anyway.

use serde_json::{Map, Value};

use kompressor_engine::messages::{MessageMeta, Protection, TextSlot};
use kompressor_engine::tokens::estimate_tokens;

use crate::path::SlotPath;
use crate::tools::{ToolCall, ToolCallIndex, file_path_in_arguments, read_range_in_arguments};
use crate::{ApiFamily, Walk, WalkBuilder, Walker, model_of};

/// Block keys that make a block's exact bytes load-bearing.
const PINNING_KEYS: [&str; 3] = ["cache_control", "citations", "signature"];

/// Walks `/v1/messages` bodies.
pub struct AnthropicMessagesWalker;

impl Walker for AnthropicMessagesWalker {
    fn family(&self) -> ApiFamily {
        ApiFamily::AnthropicMessages
    }

    fn walk(&self, body: &Value) -> Option<Walk> {
        let messages = body.as_object()?.get("messages")?.as_array()?;
        let uses = index_tool_uses(messages);
        let mut builder = WalkBuilder::new();
        let mut frozen_message_count = 0;

        for (index, message) in messages.iter().enumerate() {
            let message = message.as_object()?;
            let role = message.get("role")?.as_str()?;
            let here = SlotPath::root().key("messages").index(index);

            // unlike the OpenAI families, a message here always has content:
            // its absence means we are not looking at a Messages body at all
            match message.get("content")? {
                Value::String(text) => {
                    // One block to the provider's cache lookback, and never a
                    // breakpoint: a plain string has nowhere to carry one.
                    let meta = MessageMeta {
                        cache_blocks: Some(1),
                        ..MessageMeta::default()
                    };
                    builder.push_text(role, meta, text, here.key("content"));
                }
                Value::Array(blocks) => {
                    let marker = cache_marker_position(blocks);
                    let (tool_name, file_path, read_range) = tool_metadata(blocks, &uses);
                    let slots = text_slots(blocks, here.key("content"), marker)?;
                    // Whether anything in this message outlives the breakpoint.
                    // When nothing does, the message is wholly inside the cached
                    // prefix and is reported exactly as it always was — the floor
                    // moves past it and the message-level flag is set, so nothing
                    // downstream sees a change. When something does, the floor
                    // stops *before* this message and protection becomes the
                    // slots' own: a message-wide flag there would withhold
                    // precisely the blocks this exists to reach.
                    let wholly_cached =
                        marker.is_some() && slots.iter().all(|(slot, _)| slot.protected);
                    if marker.is_some() {
                        frozen_message_count = builder.next_index() + usize::from(wholly_cached);
                    }
                    let meta = MessageMeta {
                        cache_control: wholly_cached,
                        protected: false,
                        tool_name,
                        file_path,
                        // What the provider's 20-block lookback counts, so the
                        // engine can tell a rewrite it will find a cache entry
                        // behind from one it will not. Earlier turns' thinking
                        // is not counted: with it, three promotions that hit
                        // the cache 22-23 blocks back read as misses; without
                        // it, hits span 17-20 blocks and misses 29-32.
                        cache_blocks: Some(
                            u32::try_from(
                                blocks.iter().filter(|block| !is_thinking(block)).count(),
                            )
                            .unwrap_or(u32::MAX),
                        ),
                        cache_breakpoint: marker.is_some(),
                        unseen_tokens: unseen_tokens(blocks),
                        one_text_block: matches!(blocks.as_slice(), [only]
                            if only.get("type").and_then(Value::as_str) == Some("text")),
                        tool_error: blocks.iter().any(|block| {
                            block.get("type").and_then(Value::as_str) == Some("tool_result")
                                && block.get("is_error").and_then(Value::as_bool) == Some(true)
                        }),
                        read_range,
                    };
                    builder.push_blocks(role, meta, slots);
                }
                _ => return None,
            }
        }

        Some(builder.finish(
            ApiFamily::AnthropicMessages,
            frozen_message_count,
            model_of(body),
        ))
    }
}

/// Whether a key is present *and* carries a value.
///
/// The API's own responses spell an absent field as `"citations": null`, and
/// clients replay assistant turns verbatim. Treating that as a marker would
/// protect every text block in every replayed conversation and quietly turn
/// compression off.
fn is_set(block: &Map<String, Value>, key: &str) -> bool {
    block.get(key).is_some_and(|value| !value.is_null())
}

/// Whether this block's exact bytes are load-bearing.
fn is_pinned(block: &Map<String, Value>) -> bool {
    PINNING_KEYS.iter().any(|key| is_set(block, key))
}

/// Why a block's bytes are load-bearing, once they are.
///
/// Only two of the three markers survive a lapsed cache. `citations` carries
/// character offsets into this exact text and `signature` is computed over it,
/// so both are load-bearing whatever any cache is doing. `cache_control` is
/// load-bearing *because* its bytes are in a cache key — and a cache key that
/// no longer exists protects nothing.
///
/// A block pinned only by its position inside the cached prefix is the same
/// case as `cache_control`: it is being withheld to keep a cache entry alive,
/// so it is [`Protection::WhileCached`] by default here and the caller's
/// `Always` markers override it.
fn protection_of(block: &Map<String, Value>) -> Protection {
    if is_set(block, "citations") || is_set(block, "signature") {
        Protection::Always
    } else {
        Protection::WhileCached
    }
}

/// The position of the *last* block in this message carrying a cache
/// breakpoint, or `None` when it carries none.
///
/// The position, not merely the fact, because the provider caches the prefix up
/// to and including the marked **block** — not up to the message containing it.
/// Freezing the whole message is safe but pays for that safety twice: the
/// blocks after the marker are not in anyone's cache and were being withheld
/// anyway. On Claude Code that is the difference between compressing nothing
/// and compressing the tool results, because it marks `block[0]` of its final
/// message and puts the output after it (see docs/CLAUDE-CODE.md).
///
/// Nested `tool_result` content is scanned too: a marker there pins the prefix
/// just as much as one on the block that contains it.
/// What a block costs the provider that no text slot will show the engine.
///
/// An estimate, for pricing a promotion and nothing else: the walker hands the
/// engine text, and on a Claude Code turn most of what the provider bills is
/// not text — the `tool_use` input that ran a command, an image, a server tool
/// result. Earlier turns' thinking is left out because the provider does not
/// bill it as input. An image is a fixed allowance: its size in base64 says
/// nothing about its size in tokens.
fn unseen_tokens(blocks: &[Value]) -> u32 {
    const IMAGE_TOKENS: u32 = 1_600;
    fn json_tokens(value: &Value) -> u32 {
        estimate_tokens(&value.to_string(), "tool")
    }
    fn block_tokens(block: &Value) -> u32 {
        match block.get("type").and_then(Value::as_str) {
            Some("text") | Some("thinking") | Some("redacted_thinking") => 0,
            Some("image") | Some("document") => IMAGE_TOKENS,
            Some("tool_use") | Some("server_tool_use") => {
                let name = block.get("name").map_or(0, json_tokens);
                name.saturating_add(block.get("input").map_or(0, json_tokens))
            }
            // A string body is a text slot; a block list is slots for its text
            // and unseen for the rest.
            Some("tool_result") => match block.get("content") {
                Some(Value::Array(inner)) => {
                    inner.iter().map(block_tokens).fold(0, u32::saturating_add)
                }
                _ => 0,
            },
            _ => json_tokens(block),
        }
    }
    blocks.iter().map(block_tokens).fold(0, u32::saturating_add)
}

fn is_thinking(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("thinking" | "redacted_thinking")
    )
}

fn cache_marker_position(blocks: &[Value]) -> Option<usize> {
    blocks
        .iter()
        .enumerate()
        .rev()
        .find_map(|(position, block)| block_carries_marker(block).then_some(position))
}

fn block_carries_marker(block: &Value) -> bool {
    (|| {
        let Some(block) = block.as_object() else {
            return false;
        };
        if is_set(block, "cache_control") {
            return true;
        }
        block
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|inner| {
                inner.iter().any(|nested| {
                    nested
                        .as_object()
                        .is_some_and(|nested| is_set(nested, "cache_control"))
                })
            })
    })()
}

/// The readable text of one message's blocks, each with its address.
///
/// `thinking`, `redacted_thinking`, `image`, `document` and `tool_use` produce
/// no slot at all: there is no text in them we could shorten, and `tool_use`
/// input is what a tool was asked to do.
/// `frozen_through` is the position of the last cache breakpoint in this
/// message, if it has one. Every block at or before it is inside the provider's
/// cached prefix and must come back byte-identical; every block after it is
/// not, whatever message it happens to share.
fn text_slots(
    blocks: &[Value],
    base: SlotPath,
    frozen_through: Option<usize>,
) -> Option<Vec<(TextSlot, SlotPath)>> {
    let mut slots = Vec::new();
    for (position, block) in blocks.iter().enumerate() {
        let block = block.as_object()?;
        let pinned = is_pinned(block) || frozen_through.is_some_and(|last| position <= last);
        let here = base.clone().index(position);
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    slots.push((
                        TextSlot {
                            text: text.to_string(),
                            protected: pinned,
                            protection: protection_of(block),
                        },
                        here.key("text"),
                    ));
                }
            }
            Some("tool_result") => match block.get("content") {
                Some(Value::String(text)) => slots.push((
                    TextSlot {
                        text: text.clone(),
                        protected: pinned,
                        protection: protection_of(block),
                    },
                    here.key("content"),
                )),
                Some(Value::Array(inner)) => {
                    for (nested_position, nested) in inner.iter().enumerate() {
                        let nested = nested.as_object()?;
                        if nested.get("type").and_then(Value::as_str) != Some("text") {
                            continue;
                        }
                        let Some(text) = nested.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        slots.push((
                            TextSlot {
                                text: text.to_string(),
                                // a marker on the enclosing block pins
                                // everything it contains
                                protected: pinned || is_pinned(nested),
                                // and the stricter of the two reasons wins: an
                                // enclosing signature is not weakened by a
                                // nested block that merely sits in the cache.
                                protection: match (protection_of(block), protection_of(nested)) {
                                    (Protection::Always, _) | (_, Protection::Always) => {
                                        Protection::Always
                                    }
                                    _ => Protection::WhileCached,
                                },
                            },
                            here.clone()
                                .key("content")
                                .index(nested_position)
                                .key("text"),
                        ));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    Some(slots)
}

/// Every `tool_use` block in the request, keyed by the id its result quotes.
fn index_tool_uses(messages: &[Value]) -> ToolCallIndex {
    let mut index = ToolCallIndex::new();
    for message in messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(id) = block.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(name) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            // Anthropic sends tool input as an object, not a JSON string
            let file_path = block.get("input").and_then(file_path_in_arguments);
            index.insert(
                id.to_string(),
                ToolCall {
                    name: name.to_string(),
                    file_path,
                    read_range: block.get("input").and_then(read_range_in_arguments),
                },
            );
        }
    }
    index
}

/// The tool name and file path for a message's `tool_result` blocks.
///
/// A user turn may batch several results from parallel calls, and the engine's
/// view has room for one name and one path. Agreement is required: if the
/// results in one message came from different calls, or any of them names a
/// call this request does not contain, both fields stay `None`. A wrong tool
/// name produces a wrong staleness verdict, which replaces content the model
/// still needs.
fn tool_metadata(
    blocks: &[Value],
    uses: &ToolCallIndex,
) -> (Option<String>, Option<String>, Option<(u64, u64)>) {
    let mut agreed: Option<&ToolCall> = None;
    let mut seen = 0usize;

    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        seen += 1;
        let resolved = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .and_then(|id| uses.get(id));
        match (resolved, agreed) {
            (Some(call), None) if seen == 1 => agreed = Some(call),
            (Some(call), Some(previous)) if call == previous => {}
            _ => return (None, None, None),
        }
    }

    match agreed {
        Some(call) => (
            Some(call.name.clone()),
            call.file_path.clone(),
            call.read_range,
        ),
        None => (None, None, None),
    }
}

#[cfg(test)]
#[path = "anthropic_tests.rs"]
mod tests;
