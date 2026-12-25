//! Which file Reads in a conversation are still showing what is on disk.
//!
//! An agent reads a file, edits it, and then carries the pre-edit bytes in its
//! context for the rest of the session — often the largest single payload there
//! and, worse, a wrong one: the model reasons about lines that no longer exist.
//! Replacing a superseded Read with a marker is therefore a correction as much
//! as a saving.
//!
//! The classification is purely positional: it reads tool names and paths out
//! of the message list and touches no filesystem. That keeps it deterministic
//! and correct in the case that matters, a sandbox whose files the service
//! cannot see at all.
//!
//! # It is deterministic but **not** prefix-monotonic
//!
//! An earlier version of this comment claimed the determinism was "what the
//! provider prompt cache depends on". It is not, and the two must not be
//! conflated. Determinism is *same input, same output*. What a prompt cache
//! depends on is the stronger property `crossturn` states and every other
//! decision in this engine respects: the output of messages `0..k` is
//! byte-identical whether or not message `k+1` exists.
//!
//! This module is the one place that breaks it. Marking a read `Stale` requires
//! a *later* write, so appending a turn rewrites an earlier turn — and a
//! rewrite inside a prefix the provider has already cached costs a re-read of
//! everything after it. That is why `proxy.frozen_prefix = "first_seen"`, which
//! lowers the frozen floor precisely so history can be compressed, withholds
//! this feature: at Opus rates, re-writing a 20,000-token suffix to remove a
//! 2,000-token stale read needs ~125 further turns to break even, against
//! sessions that run 20 to 70.
//!
//! Left to decide on every run, the replacement in
//! `messages::compress_messages` handles `MessageContent::Text` only, so it
//! cannot fire for tool results that walk to `Blocks` — which is most of
//! Anthropic's. The reach is narrower than the rule suggests.
//!
//! # Deciding once: the ledger
//!
//! [`decide_reads`] is the same forward look, for a caller that records what
//! it decides and replays it (`messages::ReadLedger`). A run takes decisions
//! only when told it may — on the one turn where the provider's cache is
//! already lost — and every other run acts on the record alone, which makes
//! the lifecycle prefix-monotonic between those turns. Under a ledger it also
//! reaches a tool result delivered as one block, and it is what lets
//! `first_seen` stop withholding the feature (`proxy.cold_recompact`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Whether a Read still reflects the file.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadState {
    Fresh,
    /// A later tool call in the same conversation wrote to the same path.
    Stale,
}

impl ReadState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadState::Fresh => "fresh",
            ReadState::Stale => "stale",
        }
    }
}

/// The per-message metadata the classifier needs, so it does not depend on the
/// full message type.
pub struct ReadMessage<'a> {
    pub tool_name: Option<&'a str>,
    pub path: Option<&'a str>,
    pub protected: bool,
    /// The tool reported a failure, so a write here changed nothing.
    pub failed: bool,
}

/// Tools whose result is a file's contents.
const READ_TOOLS: [&str; 2] = ["read", "read_file"];
/// Tools that change a file's contents.
const WRITE_TOOLS: [&str; 4] = ["edit", "write", "write_file", "apply_patch"];

/// How a write tool's result opens when the write did not happen.
///
/// The OpenAI families carry no error flag on a tool result, so the result's
/// own first line is the only evidence. Claude Code's `<tool_use_error>` and
/// codex's `apply_patch verification failed` are the spellings measured; the
/// rest are the generic ones harnesses prefix an exception with.
const FAILURE_PREFIXES: [&str; 6] = [
    "error",
    "<tool_use_error>",
    "failed",
    "failure",
    "fatal",
    "apply_patch verification failed",
];

/// Whether a tool result says the call failed.
///
/// Read off the first non-blank line only: a successful write that echoes
/// file content containing the word "error" further down is still a write.
pub fn reports_failure(result: &str) -> bool {
    let Some(first) = result.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return false;
    };
    let first = first.to_ascii_lowercase();
    FAILURE_PREFIXES
        .iter()
        .any(|prefix| first.starts_with(prefix))
}

/// Compare two paths the way an agent harness spells them.
///
/// The same file arrives as `./src/a.rs`, `src/a.rs`, `src\a.rs` and
/// `src//a.rs` within one conversation, depending on which tool reported it, so
/// a byte comparison would miss most write-after-read pairs.
///
/// Only spellings of the same path are folded: separators, empty components
/// and `.` components. A leading dot is part of a name (`.env` is not `env`),
/// `..` leaves the directory, and a leading `/` is the root, not the working
/// directory — stripping any of those made a write to one file mark a read of
/// another stale. `..` is kept rather than resolved, because through a symlink
/// `a/..` is not where `a` came from.
pub fn normalize_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let absolute = path.starts_with('/');
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Classify every Read in `messages` as fresh or stale.
///
/// The returned map holds only Read messages, keyed by their index.
///
/// A Read inside the frozen prefix, or one the caller flagged protected, stays
/// fresh no matter what follows it: those bytes are what the provider's prompt
/// cache is holding, and rewriting them invalidates that prefix and everything
/// after it — a cache miss on the whole conversation costs far more than the
/// stale payload does.
pub fn classify_reads(
    messages: &[ReadMessage],
    frozen_message_count: usize,
) -> BTreeMap<usize, ReadState> {
    let mut reads: Vec<(usize, String, bool)> = Vec::new();
    let mut writes: Vec<(usize, String)> = Vec::new();

    for (index, message) in messages.iter().enumerate() {
        let Some(path) = message.path else { continue };
        let tool = message.tool_name.unwrap_or("").to_ascii_lowercase();
        let path = normalize_path(path);
        if READ_TOOLS.contains(&tool.as_str()) {
            let protected = index < frozen_message_count || message.protected;
            reads.push((index, path, protected));
        } else if WRITE_TOOLS.contains(&tool.as_str()) && !message.failed {
            // A failed write left the file as it was: the read before it is
            // still the truth, and the one the agent needs to retry.
            writes.push((index, path));
        }
    }

    reads
        .into_iter()
        .map(|(index, path, protected)| {
            let stale = !protected
                && writes
                    .iter()
                    .any(|(write_index, write_path)| *write_index > index && *write_path == path);
            (
                index,
                if stale {
                    ReadState::Stale
                } else {
                    ReadState::Fresh
                },
            )
        })
        .collect()
}

/// What a ledger says became of a read. Ordered by which wins when more than
/// one applies: a read a later edit invalidated is wrong, which matters more
/// than its being repeated, which matters more than its being old.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadDecision {
    /// Nothing has touched the file for a while: compress the read as source.
    Matured,
    /// A later read of the same file contains this one: replace it.
    Superseded,
    /// A later write changed the file: replace it.
    Stale,
}

impl ReadDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadDecision::Matured => "matured",
            ReadDecision::Superseded => "superseded",
            ReadDecision::Stale => "stale",
        }
    }
}

/// When an untouched read counts as finished with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Maturity {
    /// Assistant turns since anything read or wrote the file.
    pub quiesce_turns: u32,
    /// Assistant turns since the read itself, however recently the file was
    /// touched again.
    pub max_hold_turns: u32,
    /// The smallest read worth the decision.
    pub min_bytes: usize,
}

/// What a deciding run may decide, beyond staleness.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ReadPolicy {
    /// Replace a read a later read of the same file contains.
    pub superseded: bool,
    /// Compress a read nothing has touched for this long.
    pub matured: Option<Maturity>,
}

/// One message, as [`decide_reads`] needs it.
pub struct LedgerMessage<'a> {
    pub tool_name: Option<&'a str>,
    pub path: Option<&'a str>,
    /// The caller said not to touch it.
    pub protected: bool,
    /// The tool reported a failure: a write that changed nothing, or a read
    /// that returned no file.
    pub failed: bool,
    /// The lines a read asked for, `[first, past)`.
    pub range: Option<(u64, u64)>,
    /// The model's own turn, which is what time is counted in.
    pub assistant: bool,
    /// The size of the result.
    pub bytes: usize,
}

/// Decide, over a whole conversation, which reads are stale, superseded or
/// matured. Only reads with a decision are returned, keyed by index.
///
/// Like [`classify_reads`] this looks *forward* from each read, so its answer
/// for a message changes as the conversation grows. It is for a run that is
/// allowed to rewrite history — the one turn on which the provider's cache is
/// already lost — and its answers are then recorded and replayed, never taken
/// again on a turn where they would cost a cached prefix.
///
/// A read is **superseded** when a later read of the same file, itself
/// successful, asked for a range that contains this one's. Both ranges must be
/// known: a read whose selection is not understood covers nothing and is
/// covered by nothing. With no write in between, the later result holds every
/// line this one does. (With a write after it, the read is stale, which wins.)
///
/// A read is **matured** when it is large enough and either the file has gone
/// untouched — not read, not written — for `quiesce_turns` assistant turns, or
/// the read itself is `max_hold_turns` old.
pub fn decide_reads(
    messages: &[LedgerMessage],
    policy: &ReadPolicy,
) -> BTreeMap<usize, ReadDecision> {
    struct Read {
        index: usize,
        path: String,
        range: Option<(u64, u64)>,
        bytes: usize,
        protected: bool,
    }
    let mut reads: Vec<Read> = Vec::new();
    let mut writes: Vec<(usize, String)> = Vec::new();
    // Assistant turns strictly before each message.
    let mut turns_before: Vec<u32> = Vec::with_capacity(messages.len());
    let mut turns = 0u32;

    for (index, message) in messages.iter().enumerate() {
        turns_before.push(turns);
        if message.assistant {
            turns += 1;
        }
        let Some(path) = message.path else { continue };
        if message.failed {
            continue;
        }
        let tool = message.tool_name.unwrap_or("").to_ascii_lowercase();
        let path = normalize_path(path);
        if READ_TOOLS.contains(&tool.as_str()) {
            reads.push(Read {
                index,
                path,
                range: message.range,
                bytes: message.bytes,
                protected: message.protected,
            });
        } else if WRITE_TOOLS.contains(&tool.as_str()) {
            writes.push((index, path));
        }
    }

    let mut decided = BTreeMap::new();
    for read in reads.iter().filter(|read| !read.protected) {
        if writes
            .iter()
            .any(|(index, path)| *index > read.index && *path == read.path)
        {
            decided.insert(read.index, ReadDecision::Stale);
            continue;
        }
        let later = || {
            reads
                .iter()
                .filter(|other| other.index > read.index && other.path == read.path)
        };
        // The range a read asked for is not what it got back. A harness may
        // answer a repeat with a stub -- "unchanged since the last read, see
        // the earlier result" -- which is not a failure by any prefix this
        // recognises, and which points back at the very read it would
        // supersede: the content would then be on screen nowhere. A result
        // that covers this range cannot be smaller than this one, so one that
        // is does not hold it.
        let contained = |other: &Read| match (read.range, other.range) {
            (Some((first, past)), Some((other_first, other_past))) => {
                other_first <= first && past <= other_past && other.bytes >= read.bytes
            }
            _ => false,
        };
        if policy.superseded && later().any(contained) {
            decided.insert(read.index, ReadDecision::Superseded);
            continue;
        }
        let Some(maturity) = policy.matured else {
            continue;
        };
        if read.bytes < maturity.min_bytes {
            continue;
        }
        // No write follows it, or it would be stale: the last touch is a read.
        let last_touch = later().map(|other| other.index).max().unwrap_or(read.index);
        let quiet = turns - turns_before[last_touch];
        let held = turns - turns_before[read.index];
        if quiet >= maturity.quiesce_turns || held >= maturity.max_hold_turns {
            decided.insert(read.index, ReadDecision::Matured);
        }
    }
    decided
}

#[cfg(test)]
#[path = "read_lifecycle_tests.rs"]
mod tests;
