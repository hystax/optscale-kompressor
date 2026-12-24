//! Clipping lines that are too long for any line-oriented compressor to help.
//!
//! Every compressor in this engine selects, folds or groups **lines**. A payload
//! whose content sits inside one enormous line therefore defeats all of them at
//! once, and does it quietly: the detector classifies it, a compressor claims
//! it, finds nothing it can drop — there is only one line, and dropping it would
//! drop everything — and the payload is returned whole.
//!
//! On a corpus of 8,617 real agent tool results this was the single largest
//! remaining loss. 179 payloads that nothing else could touch carried 718,425
//! characters in lines over 512 characters long: a 21,488-character mount table
//! on one line, `openssl` progress meters, FASTA and protein sequences, base64
//! blobs, and `grep` hits whose matched line is a minified bundle.
//!
//! What they have in common is that the *interesting* part is at the front. A
//! reader needs to know the line is there and roughly what it is; the remaining
//! twenty kilobytes are almost never what the agent was looking for, and in
//! `recoverable` mode they are one tool call away regardless.
//!
//! # Why this runs last
//!
//! It is a fallback, not a stage. Clipping is blunt — it cuts mid-structure by
//! definition — so it only ever sees payloads that every real compressor has
//! already declined. That ordering is what makes it safe: it cannot take a
//! payload away from a compressor that understood it, and it cannot make a
//! result that was already good worse.

use crate::markers::{clip_to, has_marker, ref_tag};
use crate::options::EngineOptions;
use crate::preamble::split_harness_preamble;
use crate::refs::RefCollector;
use crate::text::{byte_offset_of_char, char_prefix, chars_len, split_lines};
use crate::types::Mode;

/// A line must exceed this to be worth clipping, unless configured otherwise.
///
/// The marker costs roughly 30 characters plus a handle, so a limit much below
/// this would spend more on saying what left than it recovers. 512 also happens
/// to be the size gate, which keeps one number in the reader's head.
pub const DEFAULT_MAX_LINE_CHARS: usize = 512;

/// Characters of a clipped line's end kept by default (`long_line_tail_chars`).
///
/// Headroom's dense-line elider keeps a 160-character head and an
/// 80-character tail, and 80 is the value to set to get its behaviour: how an
/// opaque blob *ends* — the closing bracket of a JSON document on one line, the
/// checksum after a base64 body, a bundle's `sourceMappingURL` — is the part a
/// reader most often needs after its opening.
///
/// Off by default, on a measurement. Replaying eight Claude Code runs, the
/// one effect of an 80-character tail was 80 more characters on every request
/// that carried a clipped line, which a conversation re-sends every turn: 101
/// requests over four runs grew, none shrank, and one run sent 4,594 more bytes
/// upstream. The tail is a retention trade the replay cannot price, so it is
/// opt-in.
pub const DEFAULT_TAIL_CHARS: usize = 0;

/// A long line is only clipped when it contains an unbroken non-whitespace run
/// at least this long.
///
/// Length alone is the wrong test, and the corpus says so. A 1,200-character
/// line of English is long because it is a paragraph; clipping it throws away
/// readable content the model may well need, which is the same mistake the
/// listing floor exists to prevent. A 1,200-character line containing a single
/// 3,000-character token is long because something opaque is embedded in it —
/// a path list, a base64 blob, a FASTA sequence, a minified bundle — and the
/// tail of that token is almost never what the agent was looking for.
///
/// Prose has no 120-character words. Measured over the untouched payloads of a
/// 8,617-payload corpus, requiring the run gives up 0.77pp of the 2.99pp that
/// clipping on length alone would take, and in exchange it never cuts a
/// sentence.
const MIN_OPAQUE_RUN: usize = 120;

/// The longest unbroken run of non-whitespace in `line`, in characters.
fn longest_opaque_run(line: &str) -> usize {
    line.split_whitespace()
        .map(|token| token.chars().count())
        .max()
        .unwrap_or(0)
}

/// Fewest tokens a line needs before it can read as a token list.
const MIN_LIST_TOKENS: usize = 64;

/// Share of a token list's tokens that must be machine-shaped.
///
/// The second way a line is opaque: no single token is long, but almost every
/// one is a symbol, a number pair or a path. `nm` symbol tables, `addr:count`
/// dumps and opcode histograms came to 19% of the untouched bytes on the Claude
/// Code replay corpus, one 17,932-character symbol list on two lines re-sent 38
/// times. Measured over every long line in both corpora, prose scores 0.00 to
/// 0.01; the highest-scoring lines that must survive are C++ template
/// diagnostics (0.52 to 0.65) and an HTML row (0.68). 0.8 clears all of them.
const MIN_MACHINE_SHARE: f32 = 0.8;

/// A token a person would not write in a sentence: it carries a digit or one
/// of `_ : / = $`, or a dot that is not closing punctuation.
fn machine_token(token: &str) -> bool {
    token
        .bytes()
        .any(|b| b.is_ascii_digit() || matches!(b, b'_' | b':' | b'/' | b'=' | b'$'))
        || token
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')'])
            .contains('.')
}

/// Whether `line` is a long run of short machine tokens.
fn token_list(line: &str) -> bool {
    let (mut tokens, mut machine) = (0usize, 0usize);
    for token in line.split_whitespace() {
        tokens += 1;
        machine += usize::from(machine_token(token));
    }
    tokens >= MIN_LIST_TOKENS && machine as f32 >= tokens as f32 * MIN_MACHINE_SHARE
}

/// Whether `line` is both long enough and opaque enough to clip.
fn worth_clipping(line: &str, limit: usize) -> bool {
    chars_len(line) > limit && (longest_opaque_run(line) >= MIN_OPAQUE_RUN || token_list(line))
}

/// Clip every line longer than `opts.max_line_chars`.
///
/// Returns `None` when there is nothing over the limit, when the result is not
/// actually shorter, or in `lossless` mode — a clip drops bytes and is not
/// reversible from the output, whatever handle it leaves behind.
pub fn clip_long_lines(
    content: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
) -> Option<String> {
    if opts.mode == Mode::Lossless {
        return None;
    }
    let limit = opts.max_line_chars;
    if limit == 0 {
        return None;
    }

    // The harness frame is short by construction and carries the outcome, so it
    // is held out rather than measured: nothing in it can be over the limit, and
    // a clip landing there would cut the exit code off the payload.
    let (preamble, body) = split_harness_preamble(content);

    let clipped = clip_kept_lines(body, opts, refs)?;
    Some(format!("{preamble}{clipped}"))
}

/// Clip one line, keeping its head and, when `tail` allows, its last
/// characters: `head…[+N chars ref:k_…]…tail`.
///
/// The handle holds exactly the characters between the two ellipses. A tail
/// that would leave less than half the limit for the head is not worth its
/// marker, and the plain head-only clip is used instead.
fn clip_line(line: &str, limit: usize, tail: usize, refs: &mut RefCollector) -> String {
    let total = chars_len(line);
    if tail == 0 || tail > limit / 2 || total.saturating_sub(limit) <= tail {
        return clip_to(line, limit, refs);
    }
    let head_limit = limit - tail;
    // The head backs up to a space as `clip_to` does, but only as far as half
    // its budget.
    let window = char_prefix(line, head_limit);
    let head_cut = window
        .rfind(' ')
        .map(|byte| chars_len(&window[..byte]) + 1)
        .filter(|&index| index >= head_limit / 2)
        .unwrap_or(head_limit);
    // The tail starts after a space when one falls in its first half, so it
    // opens on a token rather than inside one.
    let tail_start = total - tail;
    let tail_text = &line[byte_offset_of_char(line, tail_start)..];
    let tail_cut = tail_text
        .find(' ')
        .map(|byte| tail_start + chars_len(&tail_text[..byte]) + 1)
        .filter(|&index| index - tail_start <= tail / 2)
        .unwrap_or(tail_start);
    let (head, rest) = line.split_at(byte_offset_of_char(line, head_cut));
    let middle_chars = tail_cut - head_cut;
    let (middle, kept_tail) = rest.split_at(byte_offset_of_char(rest, middle_chars));
    format!(
        "{head}…[+{} chars{}]…{kept_tail}",
        chars_len(middle),
        ref_tag(refs, middle)
    )
}

/// Clip the over-long opaque lines a compressor *kept*.
///
/// `clip_long_lines` runs only when nothing else claimed a payload. A partial
/// win leaves the same lines behind: a `grep` hit whose matched line is a
/// minified bundle survives the search compressor's sampling at full length,
/// and so does a log line carrying a base64 blob. Headroom runs its dense-line
/// elider over the *result* of every text strategy for this reason, and
/// measured novel savings on a replayed Codex session going from 7.2% to 25.1%.
///
/// A line carrying a marker is never cut: a handle moved inside another
/// fragment is a handle the reader can no longer see.
pub fn clip_kept_lines(
    content: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
) -> Option<String> {
    if opts.mode == Mode::Lossless || opts.max_line_chars == 0 {
        return None;
    }
    let limit = opts.max_line_chars;
    let lines = split_lines(content);
    let eligible = |line: &str| !has_marker(line) && worth_clipping(line, limit);
    if !lines.iter().any(|line| eligible(line)) {
        return None;
    }
    let mut out = Vec::with_capacity(lines.len());
    for line in &lines {
        if eligible(line) {
            out.push(clip_line(line, limit, opts.long_line_tail_chars, refs));
        } else {
            out.push((*line).to_string());
        }
    }
    let mut joined = out.join("\n");
    if content.ends_with('\n') {
        joined.push('\n');
    }
    (chars_len(&joined) < chars_len(content)).then_some(joined)
}

#[cfg(test)]
#[path = "longline_tests.rs"]
mod tests;
