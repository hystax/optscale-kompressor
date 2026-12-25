//! Keeping a conversation's prefix spelled the way its first request spelled it.
//!
//! A provider caches the prompt it renders, and it renders the tool list ahead
//! of the conversation. A client that sends the same tools in another order on
//! a later turn, or drops a beta token it sent before, has changed that
//! rendering without meaning to change anything, and the cache is lost from
//! the first byte that moved. Both are visible on the `/prefix` dashboard, as
//! `tool_order` and `beta` drift on the client's side.
//!
//! Two things are remembered per conversation, each from its first request:
//! the order of its tool names, and the beta tokens it has sent. With
//! `proxy.tools_order = "pinned"` a later request's tools go upstream in the
//! remembered order; with `proxy.sticky_beta = true` a later request that
//! carries fewer tokens goes upstream with all of them.
//!
//! # What this never does
//!
//! - **Touch the first request of a conversation.** There is nothing to pin it
//!   to. So a client that never reorders is never rewritten, and switching
//!   either setting on changes no conversation that was already consistent.
//! - **Sort.** A sorted list is stable too, but it differs from what every
//!   client already sends, so switching it on would cost each open
//!   conversation its cache and Claude Code the opening it shares across
//!   conversations.
//! - **Add a beta token the conversation never sent.** The union is of the
//!   client's own tokens.
//! - **Move a tool across a cache breakpoint.** A `cache_control` marker pins
//!   everything up to and including the tool that carries it; a reorder that
//!   would change what a marker covers is not made.
//!
//! Both are off by default, and both edit bytes the client sent, which the
//! rest of this proxy declines to do. They exist for a client the dashboard
//! has shown to drift.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Instant;

use http::{HeaderMap, HeaderValue};
use serde_json::Value;

use crate::drift::tool_name;
use crate::tool::RETRIEVE_TOOL_NAME;

/// Conversations remembered, the same bound the prefix tracker keeps.
const REMEMBER: usize = 4096;

/// The header whose tokens are kept.
const BETA: &str = "anthropic-beta";

#[derive(Default)]
struct Pinned {
    at: Option<Instant>,
    /// Tool names in the order they were first seen, ours left out.
    tools: Vec<String>,
    /// Beta tokens in the order they were first seen, as first spelled.
    betas: Vec<String>,
}

/// What each conversation's first request established.
#[derive(Default)]
pub struct Stabilizer {
    entries: Mutex<HashMap<u64, Pinned>>,
}

impl Stabilizer {
    fn with<T>(&self, conversation: u64, apply: impl FnOnce(&mut Pinned) -> T) -> Option<T> {
        let mut entries = self.entries.lock().ok()?;
        if entries.len() >= REMEMBER
            && !entries.contains_key(&conversation)
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| *key)
        {
            entries.remove(&oldest);
        }
        let entry = entries.entry(conversation).or_default();
        entry.at = Some(Instant::now());
        Some(apply(entry))
    }

    /// Record the tool names this request carries, and return the order they
    /// should go upstream in when that is not the order they came in.
    ///
    /// `None` on the conversation's first request, on one that already keeps
    /// the pinned order, and on one whose names cannot be told apart.
    pub(crate) fn pin_tools(&self, conversation: u64, names: &[&str]) -> Option<Vec<String>> {
        let client: Vec<&str> = names
            .iter()
            .copied()
            .filter(|name| *name != RETRIEVE_TOOL_NAME)
            .collect();
        let distinct: HashSet<&str> = client.iter().copied().collect();
        if client.is_empty() || distinct.len() != client.len() || distinct.contains("") {
            return None;
        }
        self.with(conversation, |pinned| {
            for name in &client {
                if !pinned.tools.iter().any(|known| known == name) {
                    pinned.tools.push((*name).to_string());
                }
            }
            let wanted: Vec<&str> = pinned
                .tools
                .iter()
                .map(String::as_str)
                .filter(|name| distinct.contains(name))
                .collect();
            (wanted != client).then(|| pinned.tools.clone())
        })
        .flatten()
    }

    /// Record the beta tokens this request carries, and put back the ones the
    /// conversation sent before and this request left out. Returns whether
    /// the header was rewritten.
    pub(crate) fn keep_betas(&self, conversation: u64, headers: &mut HeaderMap) -> bool {
        // A line that is not text cannot be carried into a rewritten header,
        // and dropping it would be a change the client never made.
        if headers
            .get_all(BETA)
            .iter()
            .any(|value| value.to_str().is_err())
        {
            return false;
        }
        let sent = beta_tokens(headers);
        let union = self.with(conversation, |pinned| {
            for token in &sent {
                if !pinned
                    .betas
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(token))
                {
                    pinned.betas.push(token.clone());
                }
            }
            pinned.betas.clone()
        });
        let Some(union) = union else { return false };
        if union.len() <= sent.len() {
            return false;
        }
        let Ok(value) = HeaderValue::from_str(&union.join(",")) else {
            return false;
        };
        // One line in place of however many the client sent.
        headers.remove(BETA);
        headers.insert(BETA, value);
        true
    }

    /// Conversations remembered. For tests.
    pub fn tracked(&self) -> usize {
        self.entries.lock().map_or(0, |entries| entries.len())
    }
}

/// The beta tokens a request carries, in order, each once.
fn beta_tokens(headers: &HeaderMap) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for value in headers.get_all(BETA) {
        let Ok(text) = value.to_str() else { continue };
        for token in text.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if !tokens.iter().any(|known| known.eq_ignore_ascii_case(token)) {
                tokens.push(token.to_string());
            }
        }
    }
    tokens
}

fn marked(tool: &Value) -> bool {
    tool.get("cache_control")
        .is_some_and(|mark| !mark.is_null())
}

/// Put `tools` into the `pinned` order. Returns whether anything moved.
///
/// Tools `pinned` does not name keep their relative order after the ones it
/// does, and the retrieve tool stays last, where [`crate::tool::inject`] put
/// it. Nothing moves when a move would change which tools a `cache_control`
/// marker covers.
pub(crate) fn reorder(tools: &mut Vec<Value>, pinned: &[String]) -> bool {
    let rank = |tool: &Value| {
        let name = tool_name(tool);
        if name == RETRIEVE_TOOL_NAME {
            usize::MAX
        } else {
            pinned
                .iter()
                .position(|known| known == name)
                .unwrap_or(usize::MAX - 1)
        }
    };
    let mut order: Vec<usize> = (0..tools.len()).collect();
    // Stable, so tools of equal rank keep the order they arrived in.
    order.sort_by_key(|index| rank(&tools[*index]));
    if order.iter().enumerate().all(|(now, was)| now == *was) {
        return false;
    }
    // A marker pins the tools up to and including its own. After the move it
    // must still be the last of exactly the same set.
    for (now, was) in order.iter().enumerate() {
        if !marked(&tools[*was]) {
            continue;
        }
        let before: HashSet<usize> = (0..=*was).collect();
        let after: HashSet<usize> = order[..=now].iter().copied().collect();
        if before != after {
            return false;
        }
    }
    let mut taken: Vec<Option<Value>> = std::mem::take(tools).into_iter().map(Some).collect();
    *tools = order
        .into_iter()
        .filter_map(|index| taken[index].take())
        .collect();
    true
}

#[cfg(test)]
#[path = "stabilize_tests.rs"]
mod tests;
