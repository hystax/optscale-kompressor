//! Template folding for logs, duplicate collapse for plain text.
//!
//! Lines are normalized — timestamps, uuids, hex ids and numbers become
//! placeholders — and every line whose template was seen before collapses into
//! the first occurrence plus an `[×N]` count. The first occurrence is always
//! kept verbatim, so an error and its stack trace survive untouched, and the
//! last `keep_tail_lines` lines are never folded at all: recent context is
//! disproportionately load-bearing.
//!
//! Plain text folds only within a run of consecutive lines
//! ([`Identity::AdjacentExact`], [`Identity::AdjacentValues`]), and that floor
//! is not squeamishness. Folding a payload whose *identity is its numbers*, or
//! whose order is its meaning, deletes it: a directory of dated logs folded to
//! one `<n>-<n>-<n>_api.log` and lost 20 of 25 distinct dates, and a
//! disassembly folded to `movss xmm10,… [×46 similar]` is nothing an agent can
//! read.
//!
//! The mode shows through in two places only. A disabled [`RefCollector`]
//! (aggressive, lossless) makes every marker come out plain, with no branch
//! here. Lossless additionally turns normalization off and keeps blank lines in
//! place, which leaves the fold reversible in both content and multiplicity —
//! so unlike the lossy compressors this one has no reason to decline.

mod fold;
mod score;

use std::borrow::Cow;

use once_cell::sync::Lazy;
use regex::Regex;

use crate::echo::{echoed_line_count, quoted_source_runs};
use crate::markers::omission_marker;
use crate::options::EngineOptions;
use crate::preamble::split_harness_preamble;
use crate::refs::RefCollector;
use crate::text::{chars_len, is_line_boundary, join_lines, split_lines};
use crate::types::Context;

use self::fold::{fold, fold_templates};

pub use fold::{Identity, MIN_ADJACENT_RUN, build_identity};
pub(crate) use score::{is_error_line, is_summary_line};

/// A separator line that names what follows: `==== file ====`, `--- section ---`,
/// a bare rule, or the `==> path <==` banner `head` and `tail` print over
/// several files.
///
/// The run of punctuation must *close* the line. A diff's `--- a/file` header
/// does not close, so it stays ordinary content and folding still reaches
/// across it — which is what a diff needs.
///
/// `BEGIN:VEVENT` … `END:VEVENT` bound one record in iCalendar, vCard and the
/// like. Every record repeats the pair verbatim, so folding saw eighteen
/// identical lines and collapsed them into `BEGIN:VEVENT [×18]`, leaving the
/// events with no boundaries — on a task whose whole job was finding a free
/// hour among them. A delimiter is structure: treating it as a section boundary
/// keeps it verbatim *and* stops folding reaching across records.
static SECTION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\s*(?:==+>.*<==+|={3,}(?:.*={3,})?|-{3,}(?:.*-{3,})?|(?:BEGIN|END):[A-Z][A-Z0-9-]*)\s*$",
    )
    .unwrap()
});

/// How many echo/caret lines make the diagnostic pair the payload's structure
/// rather than a coincidence. Mirrors the detector's own co-signal.
const ECHO_MIN: usize = 2;

/// Drop the source echo and caret a compiler prints under each diagnostic.
///
/// They restate what `file:line:col:` already said and they are most of the
/// bytes — on a real gcc payload, 1,873 of 2,334 characters. The diagnostics
/// themselves, and everything else, are untouched; one marker per run carries
/// the count and a handle to the exact lines removed.
///
/// Which lines count as quoted source is [`quoted_source_runs`], so the rule
/// that a run has to sit beside a diagnostic is stated once and routing and
/// elision cannot disagree. Matching the shape is not enough: a psql result set
/// is `|`-separated too.
fn elide_diagnostic_echo<'a>(
    lines: &[&'a str],
    refs: &mut RefCollector,
) -> (Vec<Cow<'a, str>>, usize) {
    let runs = quoted_source_runs(lines);
    if echoed_line_count(&runs) < ECHO_MIN {
        return (lines.iter().map(|l| Cow::Borrowed(*l)).collect(), 0);
    }
    let mut out: Vec<Cow<'a, str>> = Vec::with_capacity(lines.len());
    let mut elided = 0usize;
    let mut cursor = 0usize;
    for &(start, stop) in &runs {
        out.extend(lines[cursor..start].iter().map(|l| Cow::Borrowed(*l)));
        let block = &lines[start..stop];
        elided += block.len();
        out.push(Cow::Owned(omission_marker(
            "quoted source",
            block.len(),
            &join_lines(block),
            refs,
            "",
        )));
        cursor = stop;
    }
    out.extend(lines[cursor..].iter().map(|l| Cow::Borrowed(*l)));
    (out, elided)
}

/// Fold `content`, or `None` to leave it exactly as it is.
///
/// `Some` is returned only for output that is strictly shorter than the input;
/// anything the fold stashed on the way to a rejected candidate is rolled back,
/// so the store never holds a fragment no surviving marker names.
pub fn crush_log(
    content: &str,
    opts: &EngineOptions,
    _ctx: &Context<'_>,
    refs: &mut RefCollector,
    identity: Identity,
) -> Option<String> {
    let mark = refs.mark();
    match crush_framed(content, opts, refs, identity) {
        Some(out) if chars_len(&out) < chars_len(content) => Some(out),
        _ => {
            refs.rollback(mark);
            None
        }
    }
}

// A count cannot encode positions. Only the legacy non-strict mode
// permits a global fold, and never when the caller requested adjacency.
fn fold_identity(opts: &EngineOptions, identity: Identity) -> Identity {
    match identity {
        _ if !opts.is_lossless() => identity,
        Identity::AdjacentValues | Identity::AdjacentExact => Identity::AdjacentExact,
        _ if opts.declines_as_lossless() => Identity::AdjacentExact,
        _ => Identity::Exact,
    }
}

// The template renderer joins with LF. Decline other separators in strict
// mode and restore the final terminator that split_lines strips.
fn finish_fold(body: &str, opts: &EngineOptions, mut out: String) -> Option<String> {
    if opts.declines_as_lossless() {
        // A literal count and a count we generated have the same spelling.
        if body.contains("[×") || body.chars().any(|c| c != '\n' && is_line_boundary(c)) {
            return None;
        }
        if body.ends_with('\n') {
            out.push('\n');
        }
    }
    Some(out)
}

/// Fold `content` by template only, never by score.
///
/// For callers that offer a payload to the fold as a *second reading* of
/// something that is not a log — config arbitration. The scored path keeps
/// lines by error vocabulary plus the last `keep_tail_lines`, which is right
/// for a log, where the end is the newest output. On a `key: value` payload it
/// is wrong: an MCP git server's commit history reads as YAML, a few commit
/// messages say `failed`, and scoring kept a week-old commit and the oldest
/// ones while the newest went behind the handle. Template folding keeps the
/// first of each shape, so the head of the payload survives.
pub fn fold_log(
    content: &str,
    opts: &EngineOptions,
    _ctx: &Context<'_>,
    refs: &mut RefCollector,
    identity: Identity,
) -> Option<String> {
    let mark = refs.mark();
    let identity = fold_identity(opts, identity);
    let (preamble, body) = split_harness_preamble(content);
    let lines = split_lines(body);
    match fold_templates(&lines, opts, identity, refs, 0)
        .and_then(|out| finish_fold(body, opts, out))
    {
        Some(out) if chars_len(&out) < chars_len(body) => Some(format!("{preamble}{out}")),
        _ => {
            refs.rollback(mark);
            None
        }
    }
}

/// Hold the harness frame out of the fold and put it back verbatim.
///
/// The frame carries the outcome (`Process exited with code 1`) and the handle
/// for anything still running, and a compressor that scores lines dropped both
/// on a real run.
fn crush_framed(
    content: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
    identity: Identity,
) -> Option<String> {
    let (preamble, body) = split_harness_preamble(content);
    let crushed = finish_fold(body, opts, crush_body(body, opts, refs, identity)?)?;
    if preamble.is_empty() {
        return Some(crushed);
    }
    // measured against the body, because the frame it will be re-attached to is
    // the same either way
    if chars_len(&crushed) >= chars_len(body) {
        return None;
    }
    Some(format!("{preamble}{crushed}"))
}

/// Fold the body, and on a diagnostics payload decide whether eliding the
/// compiler's quoted source first actually helps.
///
/// It cannot simply be done first. Removing lines shrinks the list the scored
/// path then samples, and its keep-the-last-20 tail is a *fraction* of that
/// list — so eliding 60 echo lines makes the sampler keep proportionally more
/// of what remains, and two corpus payloads came out larger that way (2,395 to
/// 4,084 characters). Both orders are cheap at these sizes, so compute both and
/// keep the smaller, rolling the loser's refs back.
fn crush_body(
    content: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
    identity: Identity,
) -> Option<String> {
    let lossless = opts.is_lossless();
    // only byte-identical lines may fold, which is what makes the lossless
    // reading recoverable from the `[×N]` count alone. The count says nothing
    // about *where* the folded lines stood, though, so a caller that asked for
    // an adjacent reading keeps it: widening `AdjacentValues` to a global
    // `Exact` here made lossless the one mode that pulled a GenBank CDS's
    // `/codon_start=1` up onto a different gene fifteen lines earlier.
    let identity = fold_identity(opts, identity);
    let lines = split_lines(content);
    if lossless || echoed_line_count(&quoted_source_runs(&lines)) < ECHO_MIN {
        return fold(&lines, opts, identity, refs, 0);
    }

    let mark = refs.mark();
    let plain = fold(&lines, opts, identity, refs, 0);
    // collected before the rollback: handles are content-addressed, so
    // re-stashing these exact fragments later reproduces the very handles the
    // plain reading's markers already carry
    let plain_shelved = refs.shelve(mark);

    let (elided_lines, echoed) = elide_diagnostic_echo(&lines, refs);
    let view: Vec<&str> = elided_lines.iter().map(|l| l.as_ref()).collect();
    let joined = join_lines(&view);
    // `fold` only declines when nothing at all was removed, which cannot be true
    // once the echo has gone
    let elided = match fold(&view, opts, identity, refs, echoed) {
        Some(out) => out,
        None => joined,
    };
    let plain_text = plain.as_deref().unwrap_or(content);
    if chars_len(&elided) <= chars_len(plain_text) {
        return Some(elided);
    }
    refs.reinstate(mark, &plain_shelved);
    plain
}

#[cfg(test)]
mod score_tests;
#[cfg(test)]
mod tests;
