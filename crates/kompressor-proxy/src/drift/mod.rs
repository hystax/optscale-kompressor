//! Which part of a request's cacheable prefix moved, and who moved it.
//!
//! The statistics can already say that a turn failed to read back the prefix
//! the turn before left, and put the loss down to expiry or to a
//! `prefix_change`. What they could not say is *which* part changed, or
//! whether the client or this proxy changed it — the question DESIGN §20 item 8
//! needed captured bodies and a byte diff to answer once.
//!
//! So each request is reduced to a handful of hashes, one per segment the
//! provider renders into the prompt ahead of the new turn, taken twice: over
//! the body as the client sent it and over the body as it goes upstream. The
//! next request of the same conversation is compared with both. A segment that
//! differs on the way in is the client's doing; one that differs only on the
//! way out is ours.
//!
//! Nothing here changes a byte of any request, and nothing here can fail one:
//! every function returns a value for any JSON at all.
//!
//! # What is hashed, and what is deliberately not
//!
//! Key order is kept, because the provider caches the rendered prompt and a
//! reordered schema renders differently. Three things are left out because the
//! provider leaves them out too:
//!
//! - `cache_control` markers. They say where to cache, and are not part of
//!   what is cached; Claude Code moves its marker to the newest message every
//!   turn, which would otherwise read as a rewrite of the message before it.
//! - The difference between a message whose content is a string and one whose
//!   content is a single text block. Claude Code sends a notification as a
//!   block the turn it arrives and as a string on every turn after.
//! - Tools marked `defer_loading`, which are not rendered until searched for.

mod hash;
mod segments;
mod volatile;

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use kompressor_stats::context::{
    DRIFT_BETA, DRIFT_HISTORY, DRIFT_SYSTEM, DRIFT_TOOL_DEFS, DRIFT_TOOL_ORDER, DRIFT_TOOL_SET,
    PrefixObservation,
};
use kompressor_wire::ApiFamily;

use self::hash::clamp;

pub(crate) use hash::message_hash;
pub(crate) use segments::{Hashes, Segments, beta_fingerprint, tool_name};

/// Conversations remembered, the same bound the prefix tracker keeps.
const REMEMBER: usize = 4096;

/// Per-message hashes kept for one conversation. Messages past it are folded
/// into one chain, so a change there is still seen and only its position is
/// lost.
const MESSAGES_KEPT: usize = 256;

/// What the previous request of a conversation looked like, on both sides of
/// this proxy.
struct Entry {
    at: Instant,
    incoming: Hashes,
    outgoing: Hashes,
    one_hour: bool,
    /// What `one_hour` would have been had the request gone out as received.
    incoming_one_hour: bool,
    /// The request's arrival ticket, so a correction is applied only to the
    /// entry that request left.
    ticket: u64,
}

/// The previous request of each conversation, for the next one to be compared
/// with.
#[derive(Default)]
pub struct DriftTracker {
    entries: Mutex<HashMap<u64, Entry>>,
}

/// What the tracker knows about the request before this one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Compared {
    pub(crate) compared: bool,
    pub(crate) drift_in: u8,
    pub(crate) drift_out: u8,
    /// Segments the client changed that went upstream unchanged all the same.
    pub(crate) repaired: u8,
    pub(crate) history_in_at: Option<u32>,
    pub(crate) history_out_at: Option<u32>,
    /// Whether the previous request asked for one-hour entries.
    pub(crate) previous_one_hour: Option<bool>,
}

/// The first message of `before` that `now` no longer carries unchanged.
///
/// Only what `before` held is compared: everything past it is the new turn.
fn first_changed(before: &Hashes, now: &Hashes) -> Option<u32> {
    let shared = before.messages.len().min(now.messages.len());
    if let Some(index) = (0..shared).find(|index| before.messages[*index] != now.messages[*index]) {
        return Some(index as u32);
    }
    if now.messages.len() < before.messages.len() {
        return Some(now.messages.len() as u32);
    }
    // Past the kept hashes only the chain is left: this request's, as it stood
    // where the previous one ended.
    (before.messages_count > MESSAGES_KEPT
        && now.rest_at_mark.is_some_and(|rest| rest != before.rest))
    .then_some(MESSAGES_KEPT as u32)
}

/// The segments of `now` that differ from `before`, and where history changed.
fn changed(before: &Hashes, now: &Hashes) -> (u8, Option<u32>) {
    let mut mask = 0;
    if before.system != now.system {
        mask |= DRIFT_SYSTEM;
    }
    if before.tool_set != now.tool_set {
        mask |= DRIFT_TOOL_SET;
    } else if before.tool_order != now.tool_order {
        mask |= DRIFT_TOOL_ORDER;
    } else if before.tool_defs != now.tool_defs {
        mask |= DRIFT_TOOL_DEFS;
    }
    if before.beta != now.beta {
        mask |= DRIFT_BETA;
    }
    let at = first_changed(before, now);
    if at.is_some() {
        mask |= DRIFT_HISTORY;
    }
    (mask, at)
}

impl DriftTracker {
    /// Compare this request with the conversation's previous one, then
    /// remember it in that one's place.
    ///
    /// A request carrying fewer messages than the one remembered is a branch —
    /// a subagent summary or a side query re-sending an earlier history. It is
    /// not compared, and it does not replace what is remembered: the main line
    /// is still the one its next request should be measured against.
    pub(crate) fn observe(
        &self,
        conversation: u64,
        incoming: &Segments,
        outgoing: &Segments,
        ticket: u64,
    ) -> Compared {
        let Ok(mut entries) = self.entries.lock() else {
            return Compared::default();
        };
        let mut result = Compared::default();
        if let Some(previous) = entries.get(&conversation) {
            if incoming.hashes.messages_count < previous.incoming.messages_count {
                return result;
            }
            let (drift_in, history_in_at) = changed(&previous.incoming, &incoming.hashes);
            let (out, history_out_at) = changed(&previous.outgoing, &outgoing.hashes);
            // History is ours when it moved earlier on the way out than it did
            // on the way in; every other segment, when it moved only there.
            let history_is_ours = match (history_out_at, history_in_at) {
                (Some(out_at), Some(in_at)) => out_at < in_at,
                (Some(_), None) => true,
                _ => false,
            };
            let mut drift_out = out & !drift_in & !DRIFT_HISTORY;
            if history_is_ours {
                drift_out |= DRIFT_HISTORY;
            }
            // What the client changed and the provider never saw change: a
            // reorder pinned back, a beta token put back. History is left
            // out — nothing here restores a message the client rewrote.
            let repaired = drift_in & !out & !DRIFT_HISTORY;
            result = Compared {
                compared: true,
                drift_in,
                drift_out,
                repaired,
                history_in_at,
                history_out_at: history_is_ours.then_some(history_out_at).flatten(),
                previous_one_hour: Some(previous.one_hour),
            };
        } else if entries.len() >= REMEMBER
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| *key)
        {
            entries.remove(&oldest);
        }
        entries.insert(
            conversation,
            Entry {
                at: Instant::now(),
                incoming: incoming.hashes.clone(),
                outgoing: outgoing.hashes.clone(),
                one_hour: outgoing.one_hour,
                incoming_one_hour: incoming.one_hour,
                ticket,
            },
        );
        result
    }

    /// The request holding `ticket` went upstream as the client sent it after
    /// all — its rewrite could not be re-encoded — so what is remembered as
    /// sent is what was received. Nothing changes if a later request of the
    /// conversation has been observed since.
    pub(crate) fn sent_as_received(&self, conversation: u64, ticket: u64) {
        if let Ok(mut entries) = self.entries.lock()
            && let Some(entry) = entries.get_mut(&conversation)
            && entry.ticket == ticket
        {
            entry.outgoing = entry.incoming.clone();
            entry.one_hour = entry.incoming_one_hour;
        }
    }

    /// Whether a volatile scan of `incoming` would be reported: there is no
    /// earlier request to compare it with — the conversation's first, or a
    /// branch — or its instructions or tools are not the ones that request
    /// carried. The same test [`observation`] applies to what `observe`
    /// returns, asked before the scan is paid for.
    pub(crate) fn opening_is_news(&self, conversation: u64, incoming: &Segments) -> bool {
        let Ok(entries) = self.entries.lock() else {
            return false;
        };
        entries.get(&conversation).is_none_or(|previous| {
            let (before, now) = (&previous.incoming, &incoming.hashes);
            now.messages_count < before.messages_count
                || before.system != now.system
                || before.tool_set != now.tool_set
                || before.tool_order != now.tool_order
                || before.tool_defs != now.tool_defs
        })
    }

    /// How many messages the conversation's previous request carried, for
    /// [`Segments::sized`] to mark its chain at.
    pub(crate) fn previous_messages(&self, conversation: u64) -> Option<usize> {
        self.entries
            .lock()
            .ok()?
            .get(&conversation)
            .map(|entry| entry.incoming.messages_count)
    }

    /// How many messages the conversation's previous request carried **as it
    /// went upstream**, for the outgoing side's chain.
    ///
    /// The same as [`Self::previous_messages`] unless this proxy changed the
    /// count: `proxy.retrieve_replay` splices hidden retrieve rounds back in, and
    /// marking the outgoing chain at the client's count would then compare it
    /// at the wrong message and report history drift on every turn.
    pub(crate) fn previous_outgoing_messages(&self, conversation: u64) -> Option<usize> {
        self.entries
            .lock()
            .ok()?
            .get(&conversation)
            .map(|entry| entry.outgoing.messages_count)
    }

    /// Whether the conversation's previous request asked for one-hour cache
    /// entries: the lifetime a lapse is predicted against.
    pub(crate) fn previous_one_hour(&self, conversation: u64) -> Option<bool> {
        self.entries
            .lock()
            .ok()?
            .get(&conversation)
            .map(|entry| entry.one_hour)
    }

    /// Conversations remembered. For tests and for `/metrics`.
    pub fn tracked(&self) -> usize {
        self.entries.lock().map_or(0, |entries| entries.len())
    }
}

/// What the prefix tracker knew of the conversation as this request arrived.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Idle {
    pub(crate) idle_ms: u64,
    pub(crate) was_warm: bool,
    /// Whether the request carries more messages than any before it.
    pub(crate) continues: bool,
    /// Tokens of the conversation's first request the provider held in its
    /// cache after answering it (`PrefixTracker::opened_with`).
    pub(crate) opened_with: Option<u32>,
}

/// Put one request's observation together.
pub(crate) fn observation(
    family: ApiFamily,
    incoming: &Segments,
    outgoing: &Segments,
    compared: Compared,
    text_bytes: u64,
    idle: Option<Idle>,
) -> PrefixObservation {
    // Reported only where it is news: the first request of a conversation,
    // and one whose instructions or tools changed. The caller scans only
    // then (`DriftTracker::opening_is_news`); this is the same test, on what
    // the comparison found.
    let fresh = !compared.compared
        || compared.drift_in & (DRIFT_SYSTEM | DRIFT_TOOL_DEFS | DRIFT_TOOL_ORDER | DRIFT_TOOL_SET)
            != 0;
    PrefixObservation {
        compared: compared.compared,
        drift_in: compared.drift_in,
        drift_out: compared.drift_out,
        repaired: compared.repaired,
        history_in_at: compared.history_in_at,
        history_out_at: compared.history_out_at,
        body_bytes: clamp(incoming.body_bytes),
        system_bytes: clamp(incoming.system_bytes),
        tools_bytes: clamp(incoming.tools_bytes),
        tools_count: incoming.tools_count,
        tools_deferred: incoming.tools_deferred,
        // What the provider caches in front of the conversation is what was
        // sent, not what arrived: the retrieve tool is in it.
        opening_bytes: clamp(outgoing.system_bytes + outgoing.tools_bytes),
        tool_search: incoming.tool_search,
        messages_bytes: clamp(incoming.messages_bytes),
        messages_count: clamp(incoming.hashes.messages_count as u64),
        text_bytes: clamp(text_bytes),
        reasoning_bytes: clamp(incoming.reasoning_bytes),
        volatile: (fresh && incoming.volatile.any()).then_some(incoming.volatile),
        idle_ms: idle.map(|idle| idle.idle_ms),
        was_warm: idle.is_some_and(|idle| idle.was_warm),
        continues: idle.map(|idle| idle.continues),
        shared_read: idle.and_then(|idle| idle.opened_with).unwrap_or(0),
        lifetime_s: (family == ApiFamily::AnthropicMessages)
            .then_some(compared.previous_one_hour)
            .flatten()
            .map(|one_hour| if one_hour { 3_600 } else { 300 }),
        // Stamped by the caller, which knows what the turn did.
        recompacted: None,
        ledger_reads: 0,
        tools_compacted_bytes: 0,
        reasoning_elided_bytes: 0,
        client_cache_key: incoming.client_cache_key,
        // Stamped by the caller, which measures them.
        tools_compactable_bytes: 0,
        stale_read_bytes: 0,
        superseded_read_bytes: 0,
        quiet_read_bytes: 0,
    }
}

#[cfg(test)]
mod tests;
