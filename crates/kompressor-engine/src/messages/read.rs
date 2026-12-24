//! Reads of the same file, and what a later one says about an earlier one.

use std::collections::BTreeMap;

use super::Message;
use super::compress::texts_of;
use crate::read_lifecycle::{
    LedgerMessage, ReadDecision, ReadPolicy, decide_reads, reports_failure,
};

/// A conversation's decisions about its file reads, for
/// [`RequestOptions::read_ledger`].
///
/// Marking a read stale needs a *later* write; calling it superseded needs a
/// later read, and matured, later turns. So the lifecycle is the one transform
/// whose output for a message depends on what follows it: left to decide on
/// every run, appending a turn rewrites an earlier one, inside a prefix the
/// provider has cached. With a ledger a read is rewritten if and only if its
/// [`read_key`] is in `decided`, so the output for messages `0..k` depends on
/// those messages and on the ledger alone — and the ledger grows only on a run
/// with `decide` set, which the caller sets on the one turn where the
/// provider's cache is already lost and a rewrite costs nothing.
///
/// [`RequestOptions::read_ledger`]: super::RequestOptions::read_ledger
#[derive(Clone, Copy, Debug)]
pub struct ReadLedger<'a> {
    /// What earlier deciding runs decided, by [`read_key`].
    pub decided: &'a BTreeMap<u64, ReadDecision>,
    /// `Some` on a run that may decide: classify every read against what
    /// follows it and add to the ledger. Staleness is always decided on such
    /// a run; the policy says what else is. The run's decisions, replays
    /// included, come back in [`CompressStats::read_decisions`].
    ///
    /// [`CompressStats::read_decisions`]: super::CompressStats::read_decisions
    pub decide: Option<ReadPolicy>,
}

/// What names one message of a conversation for a [`ReadLedger`]:
/// its position, its role, the tool and file it came from, and its text as the
/// client sent it. The same on every turn that carries the message, and — FNV-1a,
/// no per-process seed — in every process.
pub fn read_key(index: usize, message: &Message) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // A separator no field can contain, so adjacent fields cannot trade bytes.
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    feed(&(index as u64).to_le_bytes());
    feed(message.role.as_bytes());
    feed(message.meta.tool_name.as_deref().unwrap_or("").as_bytes());
    feed(message.meta.file_path.as_deref().unwrap_or("").as_bytes());
    for text in texts_of(&message.content) {
        feed(text.as_bytes());
    }
    hash
}

/// How much of a conversation a deciding run would rewrite, in bytes of file
/// read, by what it would decide. See [`read_opportunity`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadOpportunity {
    /// Reads a later write has invalidated.
    pub stale: u64,
    /// Reads a later read of the same file contains.
    pub superseded: u64,
    /// Reads left alone long enough to be compressed as source.
    pub matured: u64,
}

/// What [`decide_reads`] would decide about this conversation right now, as
/// sizes, without rewriting anything: the measurement behind whether turning
/// the read decisions on would be worth it.
///
/// A cache breakpoint does not shield a read here, as it does not on the turn
/// this describes — one where the cache is already lost. An operator's own
/// `protected` flag still does.
pub fn read_opportunity(messages: &[Message], policy: &ReadPolicy) -> ReadOpportunity {
    let view: Vec<LedgerMessage> = messages
        .iter()
        .map(|m| LedgerMessage {
            tool_name: m.meta.tool_name.as_deref(),
            path: m.meta.file_path.as_deref(),
            protected: m.meta.protected,
            failed: m.meta.tool_error
                || (m.meta.file_path.is_some() && reports_failure(&m.content.joined_text())),
            range: m.meta.read_range,
            assistant: m.role.eq_ignore_ascii_case("assistant"),
            bytes: m.content.text_len(),
        })
        .collect();
    let mut found = ReadOpportunity::default();
    for (index, decision) in decide_reads(&view, policy) {
        let bytes = view[index].bytes as u64;
        match decision {
            ReadDecision::Stale => found.stale += bytes,
            ReadDecision::Superseded => found.superseded += bytes,
            ReadDecision::Matured => found.matured += bytes,
        }
    }
    found
}

/// The largest fragment a second read of it keeps inline. See `read_again`
/// in [`compress_messages`].
pub(super) const READ_AGAIN_MAX_TOKENS: u32 = 2_048;
