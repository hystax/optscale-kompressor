//! What a pass over the messages did, and why it left what it left.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::compress::count_tokens;
use super::{Message, MessageContent};
use crate::detect::detect_result;
use crate::options::EngineOptions;
use crate::read_lifecycle::ReadDecision;
use crate::refs::{RefCollector, RefId};
use crate::text::chars_len;
use crate::types::Mode;

/// Why a run removed nothing.
///
/// Ported from headroom's `uncompressed_requests` taxonomy after a wrapped
/// Claude Code session removed 0 of 178,665 characters and *both* tools
/// reported it as a healthy request. Headroom counted it as `prefix_frozen`;
/// kompressor recorded a 0 and a clean validity line, which is the same fact
/// told in a way nobody can act on. A run that removes nothing is not a
/// failure, but "nothing was eligible" and "everything was eligible and nothing
/// was worth taking" are different problems with different fixes, and the
/// number alone cannot tell them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Something was removed.
    Compressed,
    /// Every message sat inside the provider-cached prefix.
    ///
    /// The expensive one to misread. A client that puts a `cache_control`
    /// breakpoint on its final message — Claude Code does — pins the whole
    /// request, and no compressor that honours the cache can touch a byte of
    /// it. Nothing is wrong; nothing can be done either, short of trading the
    /// cache away, which at a tenth the read rate needs a 90% reduction just to
    /// break even.
    PrefixFrozen,
    /// Every message was withheld for some other protection: a protected role,
    /// or a `cache_control`/`protected` flag on the block itself.
    AllProtected,
    /// The caller shrank the messages and threw the result away.
    ///
    /// Set by the proxy, not the engine: the body it serialized came out larger
    /// than the one it was given, so the original was forwarded. The engine's
    /// own numbers stay on the row; this says they never left the machine.
    Discarded,
    /// Messages were eligible and no compressor took anything.
    ///
    /// The one worth chasing: the content reached the engine and the engine
    /// had nothing for it.
    NoCompressibleContent,
    /// The caller's deadline passed before the engine was done, and the
    /// messages were forwarded as they arrived. See
    /// [`CompressStats::timed_out`].
    TimedOut,
}

/// The outcome of a run that ran out of time, and the reason its messages were
/// skipped.
const TIMED_OUT: &str = "timed_out";

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Compressed => "compressed",
            Outcome::PrefixFrozen => "prefix_frozen",
            Outcome::AllProtected => "all_protected",
            Outcome::TimedOut => TIMED_OUT,
            Outcome::Discarded => "discarded",
            Outcome::NoCompressibleContent => "no_compressible_content",
        }
    }
}

/// What one compression run did.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CompressStats {
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub ratio: f32,
    pub chars_in: u64,
    pub chars_out: u64,
    pub compressed_messages: u32,
    pub skipped_messages: u32,
    pub by_type: BTreeMap<String, u32>,
    pub mode: Mode,
    pub refs_emitted: u32,
    pub ref_bytes_emitted: u64,
    /// Why a message was withheld: `role:assistant`, `frozen`, `flagged`.
    pub protected_by_reason: BTreeMap<String, u32>,
    /// Why each skipped message was skipped, over *every* skip path.
    ///
    /// `skipped_messages` has always been a bare count, and on agent traffic it
    /// is the majority: one Harbor run skipped 6,368 of 8,928 messages and
    /// nothing recorded why. That number is where the remaining headroom is, so
    /// leaving it unattributed means the most useful question about a run —
    /// "what would it take to compress the rest?" — cannot be asked of the data.
    ///
    /// `protected_by_reason` answered part of it and only part: it covers the
    /// messages protection withheld, not the ones that reached the compressors
    /// and were declined, nor the opaque ones that never had readable text.
    /// Those two were invisible, and the declines are the interesting half —
    /// on a git workload every diff is declined by the §7.6 gates and the run
    /// reported `diff: 0`, indistinguishable from "no diffs present", because
    /// `by_type` only counts successes.
    ///
    /// The keys are a closed set, so they can be counted on:
    ///
    /// * `opaque` — no text this engine can read.
    /// * `protected:<reason>` — the `protected_by_reason` key, prefixed, so the
    ///   two maps reconcile against `skipped_messages` without double counting.
    /// * `below_min_chars` — shorter than `min_compress_chars`; the engine
    ///   never looked at it.
    /// * `above_max_bytes` — longer than `max_compress_bytes`; the engine
    ///   never looked at it either, so no one payload can spend the request's
    ///   compress deadline.
    /// * `declined:<type>` — the compressors ran on content detected as
    ///   `<type>` and none of them shrank it. This is the key that answers the
    ///   diff question.
    /// * `below_min_saving` — it compressed, and `min_elision_saving_chars`
    ///   shipped it whole: the handle would have invited a fetch worth more
    ///   than the characters it saved.
    /// * `retrieved_before` — it compressed, and the compression was thrown
    ///   away because it would have re-elided a fragment the model already
    ///   fetched back. Not a decline: the engine could have taken these tokens
    ///   and chose not to, because a retrieve round costs far more than they
    ///   are worth.
    /// * `read_again` — it compressed, and the compression was thrown away
    ///   because it would have elided, a second time, a fragment an earlier
    ///   message of this conversation already elided. The model reading the
    ///   same bytes again is the same demand as a fetch, made through its own
    ///   tools instead of ours.
    /// * `timed_out` — the caller's deadline passed first, so nothing is known
    ///   about the message but its size.
    pub skipped_by_reason: BTreeMap<String, u32>,
    /// The same partition, weighted by tokens instead of messages.
    ///
    /// The count map alone cannot rank anything, and ranking is the whole
    /// point of attributing skips. Measured over 16 Harbor runs, 32,082
    /// skipped messages: `below_min_chars` is 20.9% of them and tiny by
    /// construction, while `opaque` is 17.9% and could be enormous. Those two
    /// read identically in a count and could hardly differ more in what they
    /// are worth pursuing.
    ///
    /// **`opaque` is necessarily 0 here, and that is not a measurement.** The
    /// engine holds no text for an opaque message — an image, a structured
    /// tool result, an assistant turn of `tool_use` blocks — so it cannot say
    /// how many tokens the provider billed for it. The honest reading of an
    /// `opaque` row is "unknown, and invisible from here"; sizing it needs
    /// instrumentation at the wire layer, where the serialized bytes exist.
    /// Every other key is a real estimate over text the engine did hold.
    pub skipped_tokens_by_reason: BTreeMap<String, u32>,
    /// Handles found inside content this request declined to compress.
    ///
    /// A handle can never be *created* in protected content, because protection
    /// short-circuits compression. It gets there by drift: a tool result
    /// compressed on an early turn keeps its marker verbatim, and later the
    /// frozen prefix grows past that message, or the model quotes the marker
    /// into its own turn. From then on nothing re-stashes the fragment, so it
    /// ages out while the marker lives on, inviting the model to ask for
    /// something that is gone. Reporting them lets the caller refresh their
    /// retention instead.
    #[serde(skip_serializing)]
    pub protected_refs: Vec<RefId>,
    /// Fragments this run shipped whole rather than eliding, because the model
    /// had fetched them back often enough to pay for the prefix rewrite.
    ///
    /// Reported so the caller can **pin** them. The decision is priced against
    /// a bar that moves — the prompt grows behind the message, and the measured
    /// cache hit rate converges — so re-taking it every turn lets a fragment be
    /// promoted on one turn and demoted on the next, which rewrites the prefix
    /// a second time and loses the cache again. Measured 2026-10-08: a message
    /// promoted while the running hit rate read 82% was re-elided once it
    /// reached 94%, for 8,192 tokens. A promotion is paid for once and must
    /// therefore be taken once.
    #[serde(skip_serializing)]
    pub kept_inline_refs: Vec<RefId>,
    /// Every read this run rewrote under a [`ReadLedger`], by [`read_key`],
    /// with what was decided about it: the ledger's next value. Empty without
    /// one.
    ///
    /// [`ReadLedger`]: super::ReadLedger
    /// [`read_key`]: super::read_key
    #[serde(skip_serializing)]
    pub read_decisions: Vec<(u64, ReadDecision)>,
    /// Messages the net-cost gate decided for the first time on this run, by
    /// [`read_key`](super::read_key), with the inputs it decided them against. The caller pins
    /// them and hands them back on every later run — see [`crate::gate`].
    /// Empty without a gate.
    #[serde(skip_serializing)]
    pub gate_pins: Vec<(u64, crate::gate::GatePin)>,
    pub protected_ref_reasons: BTreeSet<String>,
    pub protected_ref_messages: u32,
    pub router_version: &'static str,

    /// How many of the skipped messages were skipped because they sat inside
    /// the frozen prefix, as opposed to any other protection.
    pub frozen_messages: u32,
}

/// Why the compressors left a message alone.
///
/// The size gate is answered without detecting anything: below
/// `min_compress_chars` nothing ran, so naming a type would describe a
/// classification the engine never performed. Above it, the content is
/// detected *again* — the pipeline consumed its own answer and returns only
/// `Option<Kind>`, which is `None` for every decline regardless of what the
/// payload was. Widening that return would touch every caller of
/// `compress_content`; paying one more detection pass on the declines alone is
/// the cheaper trade, and declines are exactly the messages where the
/// compressors already did their work and stopped.
///
/// Blocks report the type of their largest slot: a message is one row in the
/// breakdown, and the biggest piece is the one worth naming.
pub(super) fn decline_reason(content: &MessageContent, role: &str, opts: &EngineOptions) -> String {
    let text = match content {
        MessageContent::Text(text) => text.as_str(),
        MessageContent::Blocks(slots) => slots
            .iter()
            .filter(|slot| !slot.protected)
            .max_by_key(|slot| slot.text.len())
            .map(|slot| slot.text.as_str())
            .unwrap_or(""),
        MessageContent::Opaque => return "opaque".to_string(),
    };
    if chars_len(text) < opts.min_compress_chars {
        return "below_min_chars".to_string();
    }
    // Before detection, which would read the whole of a payload the bound
    // exists to leave unread.
    if opts.above_max_bytes(text) {
        return "above_max_bytes".to_string();
    }
    format!(
        "declined:{}",
        detect_result(text, role, opts).content_type.as_str()
    )
}

impl CompressStats {
    /// Record why one message was skipped, and how much it was worth.
    ///
    /// `tokens` is 0 for an opaque message because the engine has no text to
    /// measure, not because the message was empty — see
    /// [`CompressStats::skipped_tokens_by_reason`].
    pub(super) fn skip(&mut self, reason: &str, tokens: u32) {
        *self
            .skipped_by_reason
            .entry(reason.to_string())
            .or_insert(0) += 1;
        *self
            .skipped_tokens_by_reason
            .entry(reason.to_string())
            .or_insert(0) += tokens;
    }

    /// What to record for `messages` when the deadline passes before the
    /// engine is done with them: their size, and nothing removed.
    pub fn timed_out(messages: &[Message], mode: Mode) -> CompressStats {
        let mut stats = CompressStats {
            mode,
            ratio: 1.0,
            router_version: "algorithmic-v2-rs",
            ..Default::default()
        };
        for message in messages {
            stats.skipped_messages += 1;
            if message.content.is_opaque() {
                stats.skip("opaque", 0);
                continue;
            }
            let tokens = count_tokens(&message.content, &message.role);
            stats.chars_in += message.content.text_len() as u64;
            stats.tokens_in += tokens;
            stats.skip(TIMED_OUT, tokens);
        }
        stats.chars_out = stats.chars_in;
        stats.tokens_out = stats.tokens_in;
        stats
    }

    /// Name what this run did, so a zero can be acted on.
    pub fn outcome(&self) -> Outcome {
        if self.compressed_messages > 0 {
            return Outcome::Compressed;
        }
        if self.skipped_by_reason.contains_key(TIMED_OUT) {
            return Outcome::TimedOut;
        }
        let protected: u32 = self.protected_by_reason.values().sum();
        if self.frozen_messages > 0 && self.frozen_messages == self.skipped_messages {
            return Outcome::PrefixFrozen;
        }
        if protected > 0 && protected == self.skipped_messages {
            return Outcome::AllProtected;
        }
        Outcome::NoCompressibleContent
    }

    pub(super) fn finish(mut self, mode: Mode, refs: &RefCollector) -> Self {
        self.mode = mode;
        self.refs_emitted = refs.len() as u32;
        self.ref_bytes_emitted = refs.bytes();
        self.ratio = if self.tokens_in > 0 {
            self.tokens_out as f32 / self.tokens_in as f32
        } else {
            1.0
        };
        self.router_version = "algorithmic-v2-rs";
        self
    }
}
