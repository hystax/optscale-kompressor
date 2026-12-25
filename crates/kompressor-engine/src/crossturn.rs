//! Cross-message verbatim de-duplication.
//!
//! Every compressor in this engine reads one payload at a time, so none of them
//! can see the largest redundancy in an agent conversation: the same bytes shown
//! again in a *later* message. A coding agent does `cat foo.py`, then
//! `sed -n '75,100p' foo.py`, then `git diff`, then `cat foo.py` again, and each
//! of those four blocks compresses well on its own while the conversation
//! carries the file three times over.
//!
//! Measured on 316,526 tool outputs from 3,283 terminal-bench trials, counting
//! only lines of 40 characters or more: **90 MiB of 549 MiB — 16.4% — is a line
//! some earlier output in the same trial already showed**. Repeats *inside* a
//! single payload, which the log fold already collapses, account for 3.3%. The
//! worst trials run 45–52%.
//!
//! # The two invariants
//!
//! **Prefix-monotonic.** Messages are processed in order and a message is only
//! ever matched against text from strictly earlier ones, so the output of
//! messages `0..k` is byte-identical whether or not message `k+1` exists.
//! Appending a turn never rewrites an earlier turn, which is what keeps the
//! provider's cache prefix stable — the same property that makes every other
//! decision in this engine refuse to read the conversation.
//!
//! **The original stays in context.** Only spans present verbatim in an earlier
//! message are folded, and the earliest occurrence is never rewritten, so the
//! text a marker points at is physically above it in the same prompt. That is
//! what makes the marker honest without a handle: the content was not stored
//! somewhere, it is still on screen.
//!
//! # Why it declines in lossless
//!
//! A pointer is not the bytes. The mode whose promise is that nothing is
//! dropped cannot drop a span and name where it used to be, however findable
//! that place is.

use std::collections::HashMap;

use once_cell::sync::Lazy;
use regex::Regex;

use crate::options::EngineOptions;
use crate::refs::refs_in;
use crate::text::{chars_len, is_blank, split_lines};
use crate::types::Mode;

/// A run must be at least this many lines to be worth a pointer.
///
/// Fragmenting a payload into pointers costs the reader more than it saves, and
/// a one-line pointer is rarely shorter than the line it replaces.
pub const MIN_RUN_LINES: usize = 3;

/// …and at least this many characters, so the marker is always a net win.
pub const MIN_RUN_CHARS: usize = 120;

/// A line shorter than this is not evidence of anything: `}`, `---`, a blank,
/// and `  return` repeat everywhere and match across unrelated files.
const MIN_ANCHOR_CHARS: usize = 24;

/// How many earlier positions one line may be tried from.
///
/// A hot line would otherwise make matching quadratic. Candidates are kept in
/// first-seen order and truncated, never sampled, so the choice is stable.
const MAX_ANCHOR_CANDIDATES: usize = 16;

/// Where a line was first seen: which message, and how far into it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Origin {
    message: usize,
    line: usize,
}

/// The text earlier messages have already emitted, indexed by line.
///
/// Built from what each message *ships*, not what it arrived as: a fold can
/// only point at bytes the model will actually see.
#[derive(Default)]
pub struct SeenText {
    /// Every earlier message's emitted lines, in order.
    messages: Vec<Vec<String>>,
    /// Line content to the places it has appeared, first-seen order.
    index: HashMap<u64, Vec<Origin>>,
    /// Per earlier message, each line's number when it carries one: see
    /// [`numbered`].
    numbers: Vec<Vec<Option<u64>>>,
    /// A numbered line's text *without* its number to the places it has
    /// appeared, so a re-read whose numbers moved can still be matched.
    bodies: HashMap<u64, Vec<Origin>>,
}

/// A line-number column as file readers print one: `    12\t`, `12→`,
/// `12:`, `12: `, `12 | `. Clock-shaped prefixes are excluded separately:
/// hourly events can count up by one just like a file's line numbers.
static NUMBERED: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\s*(\d{1,9})(?:\t|\u{2192}|: ?| \| ?)").unwrap());

static CLOCK: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^[ \t]*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d+)?(?:[ \t]|$|Z|[+-]\d{2})").unwrap()
});

/// A line's number and the text after its number column.
fn numbered(line: &str) -> Option<(u64, &str)> {
    if CLOCK.is_match(line) {
        return None;
    }
    let caps = NUMBERED.captures(line)?;
    let n = caps.get(1)?.as_str().parse().ok()?;
    Some((n, &line[caps.get(0)?.end()..]))
}

fn line_key(line: &str) -> u64 {
    // FNV-1a: stable across runs and builds, which a `DefaultHasher` is not.
    // The engine's output bytes depend on which lines match, so the hash has to
    // be as deterministic as everything else here.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in line.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn is_anchorable(line: &str) -> bool {
    !is_blank(line) && chars_len(line) >= MIN_ANCHOR_CHARS
}

/// Whether `line` names a fragment the model can fetch back.
///
/// Such a line is never folded. The pointer this module writes is honest only
/// because the text it replaces is still on screen, but a handle is not text
/// the model reads; it is the one way back to what an earlier compression
/// elided. Folding it leaves a pointer to a pointer, and a model that does not
/// make the second hop has nothing left to act on.
///
/// Measured on two opencode bughunt runs (glm-5.3-flash, 2026-11-08), both cut
/// off by the 30-minute stage limit. `ledger.c` and `ledger.cpp` have the same
/// function bodies, so their elided reads differ only in the `#include` line.
/// The cpp read shipped as two lines and `[... 30 lines omitted; shown in full
/// earlier in this conversation]`, with all twelve of its handles under the
/// fold. The model guessed a handle that did not exist, then read the file 386
/// more times, each read folded to the same 126 characters. The second run did
/// the same with `cat ledger.py` 477 times, each read folded to a single line.
fn carries_handle(line: &str) -> bool {
    !refs_in(line).is_empty()
}

/// A run shorter than this may not hide a field: see [`is_field`].
///
/// A long run is a re-read — a file, a listing, a log shown again — and the
/// reader knows what it was. A short one is a few lines of a record that
/// otherwise differs, and there the count on the marker says nothing about
/// *which* lines went.
const MIN_FIELD_RUN_LINES: usize = 12;

/// Whether `line` is one named value of a record: `<name>value</name>`, whole,
/// on its own line.
///
/// A short fold never hides one. The marker carries a count and no place, which
/// is honest for boilerplate — the reader does not need to know which preamble
/// was repeated — and is not for a field, because a record is read by its
/// fields and one that is missing reads as absent, or gets guessed.
///
/// Measured on a terminal-bench run (claude-opus-5-5, 2026-11-19,
/// `crack-7z-hash`). Claude Code reports a background monitor with a
/// `<task-notification>` of a `<task-id>`, a `<summary>` and an `<event>`. Two
/// monitors expired with the same event text, so the second notification
/// shipped with its id and summary and `[... 3 lines omitted; shown in full
/// earlier in this conversation]` where the event and the closing tags had
/// been. The event said the monitor expired with nothing delivered; the model
/// replied that the event "just confirms the crack finished".
fn is_field(line: &str) -> bool {
    let line = line.trim();
    let Some(rest) = line.strip_prefix('<') else {
        return false;
    };
    let name_len = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.')))
        .unwrap_or(rest.len());
    let name = &rest[..name_len];
    if name.is_empty() {
        return false;
    }
    // The opening tag ends at the first `>`; attributes may sit before it.
    let Some(open_end) = rest.find('>') else {
        return false;
    };
    if !matches!(rest.as_bytes().get(name_len), Some(b'>' | b' ' | b'\t')) {
        return false;
    }
    let Some(value) = rest[open_end + 1..]
        .strip_suffix('>')
        .and_then(|r| r.strip_suffix(name))
        .and_then(|r| r.strip_suffix("</"))
    else {
        return false;
    };
    !is_blank(value)
}

impl SeenText {
    /// Record what a message shipped, so later messages can point at it.
    pub fn push(&mut self, text: &str) {
        let ordinal = self.messages.len();
        let lines: Vec<String> = split_lines(text).into_iter().map(str::to_string).collect();
        let mut numbers = Vec::with_capacity(lines.len());
        for (offset, line) in lines.iter().enumerate() {
            let origin = Origin {
                message: ordinal,
                line: offset,
            };
            let parsed = numbered(line);
            numbers.push(parsed.map(|(n, _)| n));
            if let Some((_, body)) = parsed
                && is_anchorable(body)
            {
                let slot = self.bodies.entry(line_key(body)).or_default();
                if slot.len() < MAX_ANCHOR_CANDIDATES {
                    slot.push(origin);
                }
            }
            if !is_anchorable(line) {
                continue;
            }
            let slot = self.index.entry(line_key(line)).or_default();
            if slot.len() < MAX_ANCHOR_CANDIDATES {
                slot.push(origin);
            }
        }
        self.messages.push(lines);
        self.numbers.push(numbers);
    }

    /// How many messages have been recorded.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Whether anything has been recorded.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// The longest run at `origin` that also runs forward from `lines[at]`.
    ///
    /// A run ends at the first line that carries a retrieve handle: see
    /// [`carries_handle`].
    fn run_length(&self, lines: &[&str], at: usize, origin: Origin) -> usize {
        let earlier = &self.messages[origin.message];
        let mut n = 0usize;
        while at + n < lines.len()
            && origin.line + n < earlier.len()
            && lines[at + n] == earlier[origin.line + n].as_str()
            && !carries_handle(lines[at + n])
        {
            n += 1;
        }
        n
    }

    /// The longest run at `origin` whose lines match `lines[at..]` once their
    /// numbers are set aside, with the offset between the two numberings.
    ///
    /// Every line on both sides has to carry a number, the numbers have to
    /// count up by one on both sides, and the offset has to be the same for
    /// the whole run: a re-read after an edit higher up the file, where every
    /// line moved by the same amount. A line carrying a retrieve handle ends
    /// the run, as it does for an exact match.
    fn renumbered_run(&self, lines: &[&str], at: usize, origin: Origin) -> (usize, i64) {
        let earlier = &self.messages[origin.message];
        let earlier_numbers = &self.numbers[origin.message];
        let mut n = 0usize;
        let mut delta = 0i64;
        while at + n < lines.len() && origin.line + n < earlier.len() {
            let line = lines[at + n];
            let Some((now, body)) = numbered(line) else {
                break;
            };
            let Some(then) = earlier_numbers[origin.line + n] else {
                break;
            };
            let Some((_, then_body)) = numbered(&earlier[origin.line + n]) else {
                break;
            };
            let offset = now as i64 - then as i64;
            if body != then_body || carries_handle(line) {
                break;
            }
            if n == 0 {
                delta = offset;
            } else if offset != delta
                || numbered(lines[at + n - 1]).map(|(p, _)| p + 1) != Some(now)
            {
                break;
            }
            n += 1;
        }
        (n, delta)
    }

    /// The longest renumbered run starting at `lines[at]`, over every earlier
    /// place its text appeared, with its offset. The first such place wins a
    /// tie, which is deterministic because candidates are kept in first-seen
    /// order. A run of no fields, for the same reason as the exact match: see
    /// [`is_field`].
    fn longest_renumbered(&self, lines: &[&str], at: usize) -> Option<(usize, i64)> {
        let (_, body) = numbered(lines[at])?;
        if !is_anchorable(body) {
            return None;
        }
        let mut best: Option<(usize, i64)> = None;
        for origin in self.bodies.get(&line_key(body))? {
            let (run, delta) = self.renumbered_run(lines, at, *origin);
            if best.is_none_or(|(b, _)| run > b) {
                best = Some((run, delta));
            }
        }
        best.map(|(run, delta)| {
            if run >= MIN_FIELD_RUN_LINES {
                return (run, delta);
            }
            let cut = lines[at..at + run]
                .iter()
                .position(|l| numbered(l).is_some_and(|(_, b)| is_field(b)))
                .unwrap_or(run);
            (cut, delta)
        })
    }

    /// Replace runs of `text` that an earlier message already showed.
    ///
    /// `None` when nothing was folded, which is also what a caller gets for a
    /// payload with no repeats — the input is then kept exactly, rather than
    /// rebuilt, so a message that gains nothing cannot lose a trailing newline
    /// to a round trip.
    pub fn fold(&self, text: &str, opts: &EngineOptions) -> Option<String> {
        if self.messages.is_empty() || opts.mode == Mode::Lossless {
            return None;
        }
        let lines = split_lines(text);
        let mut out: Vec<String> = Vec::with_capacity(lines.len());
        let mut at = 0usize;
        let mut folded = 0usize;

        while at < lines.len() {
            let line = lines[at];
            // The longest run wins, and *only* its length is used: the marker
            // carries a count, not a place. An earlier version also broke ties
            // toward the earliest occurrence, which read well and decided
            // nothing — equal-length runs produce identical bytes — so the
            // origin is no longer carried out of this search.
            //
            // Naming the message was considered and rejected. An ordinal costs
            // a dozen characters on every turn the marker survives into, and
            // the model cannot resolve one anyway: it sees a conversation, not
            // an indexed array. The content is a few thousand tokens above;
            // that is the whole address it needs.
            let best = if is_anchorable(line) {
                self.index
                    .get(&line_key(line))
                    .and_then(|origins| {
                        origins
                            .iter()
                            .map(|origin| self.run_length(&lines, at, *origin))
                            .max()
                    })
                    // A short run stops before the first field it would
                    // hide: see [`is_field`]. The lines are this message's
                    // own, so the cut is the same whichever origin won.
                    .map(|run| {
                        if run >= MIN_FIELD_RUN_LINES {
                            return run;
                        }
                        lines[at..at + run]
                            .iter()
                            .position(|l| is_field(l))
                            .unwrap_or(run)
                    })
                    .filter(|run| *run >= MIN_RUN_LINES)
            } else {
                None
            };

            // A re-read whose line numbers all moved by the same amount — an
            // edit above the region shifted it — matches no earlier line
            // exactly, though every line's text is on screen. Matched on the
            // text after the number, and announced with the offset so the
            // reader can still map each line back. The idea is Headroom's
            // (`cross_turn_dedup.py`).
            let renumbered = if opts.crossturn_renumbered {
                self.longest_renumbered(&lines, at)
                    .filter(|(run, _)| *run >= MIN_RUN_LINES && best.is_none_or(|b| *run > b))
            } else {
                None
            };

            let (run, delta) = match (best, renumbered) {
                (_, Some((run, delta))) => (run, Some(delta)),
                (Some(run), None) => (run, None),
                (None, None) => {
                    out.push(line.to_string());
                    at += 1;
                    continue;
                }
            };
            let span: usize = lines[at..at + run].iter().map(|l| chars_len(l) + 1).sum();
            if span < MIN_RUN_CHARS {
                out.push(line.to_string());
                at += 1;
                continue;
            }
            out.push(match delta {
                None => format!("[... {run} lines omitted; shown in full earlier in this conversation]"),
                Some(delta) => format!(
                    "[... {run} lines omitted; shown earlier in this conversation, numbered {delta:+} here]"
                ),
            });
            folded += run;
            at += run;
        }

        if folded == 0 {
            return None;
        }
        let mut rebuilt = out.join("\n");
        if text.ends_with('\n') {
            rebuilt.push('\n');
        }
        // A fold that did not shrink the message is a marker bought for nothing.
        (chars_len(&rebuilt) < chars_len(text)).then_some(rebuilt)
    }
}

#[cfg(test)]
#[path = "crossturn_tests.rs"]
mod tests;
