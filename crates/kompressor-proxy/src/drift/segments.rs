//! What one request is made of, as hashes and sizes per segment.

use http::HeaderMap;
use kompressor_stats::context::Volatile;
use kompressor_wire::ApiFamily;
use serde_json::Value;

use super::MESSAGES_KEPT;
use super::hash::{Fnv, hash_message, hash_value, size_of};
use super::volatile::scan_volatile;

/// The hashes two requests are compared by.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Hashes {
    pub(super) system: u64,
    /// Every rendered tool definition, in order.
    pub(super) tool_defs: u64,
    /// The rendered tools' names, in order.
    pub(super) tool_order: u64,
    /// The same names, order removed.
    pub(super) tool_set: u64,
    pub(super) beta: u64,
    /// The first [`MESSAGES_KEPT`] messages, one hash each.
    pub(super) messages: Vec<u64>,
    /// A chain over every message past those, in order.
    pub(super) rest: u64,
    /// The same chain as it stood after the message the previous request ended
    /// on, which is what that request's `rest` is compared with. `None` when
    /// this request does not reach that far, or no previous one is known.
    pub(super) rest_at_mark: Option<u64>,
    pub(super) messages_count: usize,
}

/// What one body holds: its hashes, its sizes, and what a later request needs
/// to know about it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Segments {
    pub(crate) hashes: Hashes,
    pub(super) body_bytes: u64,
    pub(super) system_bytes: u64,
    pub(super) tools_bytes: u64,
    pub(super) tools_count: u32,
    pub(super) tools_deferred: u32,
    /// Whether the list carries the provider's own tool-search tool.
    pub(super) tool_search: bool,
    pub(super) messages_bytes: u64,
    pub(super) reasoning_bytes: u64,
    /// Whether any marker the provider reads asks for a one-hour entry.
    pub(crate) one_hour: bool,
    /// Conversation items the request carried, instructions left out.
    pub(crate) messages: usize,
    /// Whether the client named a `prompt_cache_key`; `None` where the family
    /// has no such field.
    pub(super) client_cache_key: Option<bool>,
    pub(super) volatile: Volatile,
}

fn role_of(item: &Value) -> Option<&str> {
    item.get("role").and_then(Value::as_str)
}

fn is_instruction(item: &Value) -> bool {
    matches!(role_of(item), Some("system" | "developer"))
}

/// A tool's name, wherever its family keeps it.
pub(crate) fn tool_name(tool: &Value) -> &str {
    tool.get("name")
        .and_then(Value::as_str)
        .or_else(|| tool.pointer("/function/name").and_then(Value::as_str))
        .or_else(|| tool.get("type").and_then(Value::as_str))
        .unwrap_or("")
}

/// Whether `tool` is a provider's native tool-search tool: Anthropic's
/// `tool_search_tool_regex_…` and `tool_search_tool_bm25_…`, OpenAI's
/// `tool_search`. A typed entry with no schema of its own, whose presence
/// says the client loads tools on demand even where none in this list is
/// marked `defer_loading` — an MCP toolset defers its tools by its own
/// configuration, not by a flag on each.
fn is_tool_search(tool: &Value) -> bool {
    tool.get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.starts_with("tool_search"))
}

fn tool_description(tool: &Value) -> Option<&str> {
    tool.get("description").and_then(Value::as_str).or_else(|| {
        tool.pointer("/function/description")
            .and_then(Value::as_str)
    })
}

fn asks_one_hour(object: &Value) -> bool {
    object.pointer("/cache_control/ttl").and_then(Value::as_str) == Some("1h")
}

/// Whether any marker the Messages API reads asks for an hour: the places
/// `cachettl` writes, and no others.
fn any_one_hour(body: &Value) -> bool {
    if asks_one_hour(body) {
        return true;
    }
    let blocks = |key: &str| {
        body.get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    };
    if blocks("system").iter().any(asks_one_hour) || blocks("tools").iter().any(asks_one_hour) {
        return true;
    }
    blocks("messages").iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|content| {
                content.iter().any(|block| {
                    asks_one_hour(block)
                        || block
                            .get("content")
                            .and_then(Value::as_array)
                            .is_some_and(|inner| inner.iter().any(asks_one_hour))
                })
            })
    })
}

/// Bytes of plain-text reasoning inside `<think>` spans.
fn think_spans(text: &str) -> u64 {
    let mut total = 0;
    let mut rest = text;
    while let Some(open) = rest.find("<think>") {
        let after = &rest[open + "<think>".len()..];
        match after.find("</think>") {
            Some(close) => {
                total += close as u64;
                rest = &after[close + "</think>".len()..];
            }
            None => {
                total += after.len() as u64;
                break;
            }
        }
    }
    total
}

/// Reasoning one conversation item re-sends: Chat's `reasoning_content` and
/// inline `<think>` spans, Anthropic's `thinking` blocks, a Responses
/// `reasoning` item.
fn reasoning_in(item: &Value) -> u64 {
    if item.get("type").and_then(Value::as_str) == Some("reasoning") {
        return size_of(item);
    }
    let mut total = item
        .get("reasoning_content")
        .and_then(Value::as_str)
        .map_or(0, |text| text.len() as u64);
    match item.get("content") {
        Some(Value::String(text)) if role_of(item) == Some("assistant") => {
            total += think_spans(text);
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("thinking") {
                    total += block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .map_or(0, |text| text.len() as u64);
                }
            }
        }
        _ => {}
    }
    total
}

/// [`beta_hash`], for the body capture: when two requests' beta sets differ,
/// so do these, and nothing of the header can be read back from one.
pub(crate) fn beta_fingerprint(headers: &HeaderMap) -> u64 {
    beta_hash(headers)
}

/// The sorted, de-duplicated beta tokens a request carries, as one hash.
fn beta_hash(headers: &HeaderMap) -> u64 {
    let mut tokens: Vec<String> = Vec::new();
    for name in ["anthropic-beta", "openai-beta"] {
        for value in headers.get_all(name) {
            let Ok(text) = value.to_str() else { continue };
            tokens.extend(
                text.split(',')
                    .map(|token| token.trim().to_ascii_lowercase())
                    .filter(|token| !token.is_empty()),
            );
        }
    }
    tokens.sort();
    tokens.dedup();
    let mut hash = Fnv::new();
    for token in &tokens {
        hash.mark(b's');
        hash.bytes(token.as_bytes());
    }
    hash.0
}

impl Segments {
    /// [`Self::sized`] for a body whose serialized length is not to hand.
    #[cfg(test)]
    pub(crate) fn of(
        body: &Value,
        family: ApiFamily,
        headers: &HeaderMap,
        mark: Option<usize>,
    ) -> Segments {
        Segments::sized(body, size_of(body), family, headers, mark)
    }

    /// Reduce one request body to what is compared and counted.
    ///
    /// `body_bytes` is the length of the bytes `body` was parsed from, which
    /// the caller holds: serializing the whole request again only to count it
    /// was a second pass over every request. `headers` are the client's: the
    /// proxy forwards the beta tokens it was sent, so they are the same on
    /// both sides of it. `mark` is how many messages the conversation's
    /// previous request carried ([`DriftTracker::previous_messages`]).
    ///
    /// The volatile scan is not made here: see [`Self::scan_volatile`].
    pub(crate) fn sized(
        body: &Value,
        body_bytes: u64,
        family: ApiFamily,
        headers: &HeaderMap,
        mark: Option<usize>,
    ) -> Segments {
        let mut segments = Segments {
            body_bytes,
            one_hour: family == ApiFamily::AnthropicMessages && any_one_hour(body),
            ..Segments::default()
        };
        segments.hashes.beta = beta_hash(headers);
        segments.client_cache_key = (family != ApiFamily::AnthropicMessages).then(|| {
            body.get("prompt_cache_key")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.is_empty())
        });

        // The conversation, and the instructions some families carry in it.
        let conversation_key = match family {
            ApiFamily::OpenAiResponses => "input",
            _ => "messages",
        };
        let empty = Vec::new();
        let items = body
            .get(conversation_key)
            .and_then(Value::as_array)
            .unwrap_or(&empty);

        let mut system = Fnv::new();
        for key in ["system", "instructions"] {
            if let Some(value) = body.get(key) {
                hash_value(&mut system, value, false);
                segments.system_bytes += size_of(value);
            }
        }
        // On the OpenAI families the instructions are the conversation's
        // leading system and developer items. One that arrives later is a
        // turn like any other: appended, not a change to the opening.
        let leading = leading_instructions(items, family);
        for item in &items[..leading] {
            hash_value(&mut system, item, false);
            segments.system_bytes += size_of(item);
        }
        segments.hashes.system = system.0;

        let mut rest = Fnv::new();
        for item in &items[leading..] {
            let hash = hash_message(item);
            if segments.hashes.messages.len() < MESSAGES_KEPT {
                segments.hashes.messages.push(hash);
            } else {
                rest.word(hash);
            }
            segments.hashes.messages_count += 1;
            if mark == Some(segments.hashes.messages_count) {
                segments.hashes.rest_at_mark = Some(rest.0);
            }
            segments.messages_bytes += size_of(item);
            segments.reasoning_bytes += reasoning_in(item);
        }
        segments.hashes.rest = rest.0;
        // A Responses request may carry its whole input as one string.
        if let Some(Value::String(text)) = body.get(conversation_key) {
            let mut hash = Fnv::new();
            hash.mark(b's');
            hash.bytes(text.as_bytes());
            segments.hashes.messages.push(hash.0);
            segments.hashes.messages_count = 1;
            segments.messages_bytes = text.len() as u64;
        }

        let mut defs = Fnv::new();
        let mut order = Fnv::new();
        let mut names: Vec<&str> = Vec::new();
        for tool in body
            .get("tools")
            .and_then(Value::as_array)
            .unwrap_or(&empty)
        {
            if tool.get("defer_loading").and_then(Value::as_bool) == Some(true) {
                segments.tools_deferred += 1;
                continue;
            }
            segments.tools_count += 1;
            segments.tool_search |= is_tool_search(tool);
            segments.tools_bytes += size_of(tool);
            hash_value(&mut defs, tool, false);
            let name = tool_name(tool);
            order.mark(b's');
            order.bytes(name.as_bytes());
            names.push(name);
        }
        segments.messages = segments.hashes.messages_count;
        segments.hashes.tool_defs = defs.0;
        segments.hashes.tool_order = order.0;
        names.sort_unstable();
        let mut set = Fnv::new();
        for name in &names {
            set.mark(b's');
            set.bytes(name.as_bytes());
        }
        segments.hashes.tool_set = set.0;
        segments
    }

    /// Count the volatile-looking values in the instructions and the rendered
    /// tools' descriptions of `body`, the request these segments were made
    /// from.
    ///
    /// Apart from [`Self::sized`] because it is wanted on few requests — the
    /// first of a conversation, and one whose instructions or tools changed
    /// ([`DriftTracker::opening_is_news`]) — and walks every byte of the
    /// system prompt and tool descriptions when it runs. Made on every
    /// request, it was most of what observing one cost.
    pub(crate) fn scan_volatile(&mut self, body: &Value, family: ApiFamily) {
        let mut strings: Vec<&str> = Vec::new();
        for key in ["system", "instructions"] {
            if let Some(value) = body.get(key) {
                collect_strings(value, &mut strings);
            }
        }
        let conversation_key = match family {
            ApiFamily::OpenAiResponses => "input",
            _ => "messages",
        };
        if let Some(items) = body.get(conversation_key).and_then(Value::as_array) {
            for item in &items[..leading_instructions(items, family)] {
                if let Some(content) = item.get("content") {
                    collect_strings(content, &mut strings);
                }
            }
        }
        if let Some(tools) = body.get("tools").and_then(Value::as_array) {
            strings.extend(
                tools
                    .iter()
                    .filter(|tool| tool.get("defer_loading").and_then(Value::as_bool) != Some(true))
                    .filter_map(tool_description),
            );
        }
        let mut found = Volatile::default();
        for text in strings {
            scan_volatile(text.as_bytes(), &mut found);
        }
        self.volatile = found;
    }
}

/// How many of a conversation's leading items are its instructions: none on
/// Anthropic, which carries them beside the conversation.
fn leading_instructions(items: &[Value], family: ApiFamily) -> usize {
    if family == ApiFamily::AnthropicMessages {
        0
    } else {
        items.iter().take_while(|item| is_instruction(item)).count()
    }
}

impl Segments {
    /// What names this request's tool definitions: the same while they are.
    pub(crate) fn tool_defs(&self) -> u64 {
        self.hashes.tool_defs
    }

    /// The same request with the beta tokens that actually go upstream, when
    /// `proxy.sticky_beta` put back what the client left out.
    pub(crate) fn with_beta(&self, headers: &HeaderMap) -> Segments {
        let mut sent = self.clone();
        sent.hashes.beta = beta_hash(headers);
        sent
    }
}

/// Every string under `value`, for the volatile scan of the system prompt.
fn collect_strings<'a>(value: &'a Value, into: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => into.push(text),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, into)),
        Value::Object(object) => {
            for (key, item) in object {
                if key != "cache_control" {
                    collect_strings(item, into);
                }
            }
        }
        _ => {}
    }
}
