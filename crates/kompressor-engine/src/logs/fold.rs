//! Folding lines that say the same thing.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use once_cell::sync::Lazy;
use regex::Regex;

use super::SECTION;
use super::score::{ERROR, WARN, crush_scored};
use crate::markers::{fold_suffix, has_marker};
use crate::options::EngineOptions;
use crate::refs::RefCollector;
use crate::text::{chars_len, is_blank, join_lines};

/// The placeholders, applied in the order they are declared below.
///
/// The wider datetime goes first, so the bare clock cannot eat the time half of
/// an ISO stamp and leave its date behind, and the bare number goes last, so it
/// only ever sees what the specific patterns did not claim.
static ISO_STAMP: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?")
        .unwrap()
});
static CLOCK: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d{2}:\d{2}:\d{2}(?:[.,]\d+)?").unwrap());
static UUID: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b")
        .unwrap()
});
pub(super) static HEX_RUN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b(?:0x)?[0-9a-fA-F]{8,}\b").unwrap());
pub(super) static NUMBER: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d+").unwrap());

/// What a line's identity ignores when the fold looks for repeats.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Identity {
    /// Byte-identical lines only. What a payload whose meaning *is* its numbers
    /// gets, so a count can never stand in for a value.
    Exact,
    /// Lines differing only in run-specific values: timestamps, uuids, hex
    /// runs, bare numbers.
    Values,
    /// [`Values`], folded only within a run of consecutive lines, and only a
    /// run of at least [`MIN_ADJACENT_RUN`] unless its lines are identical.
    ///
    /// What plain text gets. Folding a template wherever it recurs keeps the
    /// first occurrence and pulls every later one up into it, which is right
    /// for a progress stream and destroys anything whose *order* is the
    /// content. Measured on an 89-task run: a disassembly came back as
    /// `movss xmm10,DWORD PTR [rsp+0x90] [×46 similar ref:…]` — forty-six
    /// instructions from across a function merged into one line — and the
    /// agent, rather than fetching, paged the listing through `sed -n` in
    /// forty-line slices: 40 steps where the uncompressed run took 12. The
    /// nineteen tasks that saw such a fold took 17.5% more steps than the
    /// uncompressed run; those where nothing was elided took 3.4% fewer. Most
    /// of what the wide fold removed from the replay corpus was source the
    /// detector did not recognise as such — an interpreter's opcode handlers,
    /// Scheme, COBOL, R — which is code elision by another route.
    ///
    /// No scored sampling either: that is a log reading, and this is prose.
    ///
    /// [`Values`]: Identity::Values
    AdjacentValues,
    /// [`Exact`], folded only within a run of consecutive lines: the exact
    /// reading that goes with [`AdjacentValues`]. A line repeated far apart —
    /// the closing brace of every function, the same header in two
    /// concatenated files — keeps every occurrence where it stood; on a real
    /// `cat a.c b.c` the global reading pulled the second file's lines into the
    /// first and left `} [×17]`.
    ///
    /// [`Exact`]: Identity::Exact
    /// [`AdjacentValues`]: Identity::AdjacentValues
    AdjacentExact,
    /// Also lines differing only in a *name* — a package, a path, an artefact.
    ///
    /// Reserved for build output, where that is the whole shape of the payload:
    /// `Setting up libbsd0:amd64 (0.12.1-1build1.1) ...` repeated once per
    /// package differs from its neighbours in a name, not a number, so [`Values`]
    /// sees sixty-seven distinct lines and folds nothing. On a measured apt
    /// transcript the engine removed 9% of 27,790 characters — six lines out of
    /// 389 — while three quarters of what was left was four line shapes with one
    /// varying field each.
    ///
    /// [`Values`]: Identity::Values
    ValuesAndNames,
}

/// A token that has a name in it: at least one letter outside the placeholders
/// the value pass left behind, and at least one separator a name is built from.
///
/// Anchored on both ends so a token is classified whole. `[0-9]` cannot appear
/// outside a placeholder because the value pass already replaced every digit
/// run, which is what lets the letter test stand in for "this is a name".
static NAMED_TOKEN: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^\s]*[./:_+~-][^\s]*").unwrap());
/// Everything the value pass substitutes, so a name test can ignore it.
static PLACEHOLDER: Lazy<Regex> = Lazy::new(|| Regex::new(r"<(?:ts|uuid|hex|n)>").unwrap());

/// The shortest run of consecutive same-template lines [`Identity::AdjacentValues`]
/// folds when they are not byte-identical. Two or three similar lines in a row
/// are what code and instruction streams look like; a progress or retry stream
/// repeats far longer than that.
pub const MIN_ADJACENT_RUN: usize = 4;

/// The identity of a line: what is left once its run-specific values are gone.
fn template(line: &str, identity: Identity) -> String {
    let out = ISO_STAMP.replace_all(line, "<ts>");
    let out = CLOCK.replace_all(&out, "<ts>");
    let out = UUID.replace_all(&out, "<uuid>");
    let out = HEX_RUN.replace_all(&out, "<hex>");
    let out = NUMBER.replace_all(&out, "<n>").into_owned();
    if identity != Identity::ValuesAndNames || is_diagnostic(line) {
        return out;
    }
    NAMED_TOKEN
        .replace_all(&out, |caps: &regex::Captures<'_>| {
            let token = &caps[0];
            let bare = PLACEHOLDER.replace_all(token, "");
            if bare.chars().any(|c| c.is_ascii_alphabetic()) {
                "<id>".to_string()
            } else {
                token.to_string()
            }
        })
        .into_owned()
}

/// The identity build output folds by, given the options.
///
/// One place, because three call sites route build output into the log
/// compressor — the detector's own strategy, the nested router and the mixed
/// segmenter — and a flag honoured by two of them would be a flag that does
/// nothing depending on how the payload arrived.
pub fn build_identity(opts: &EngineOptions) -> Identity {
    if opts.enable_build_templates {
        Identity::ValuesAndNames
    } else {
        Identity::Values
    }
}

/// Whether a line is the kind whose *name* is the information.
///
/// Name folding is what makes a build transcript compressible, and it is also
/// the one thing that must not touch its diagnostics: `error: foo.c:12` and
/// `error: bar.c:99` differ in exactly the field name folding erases, and a
/// build log exists to be read for those two lines. They fall back to value
/// identity, where the file names keep them apart.
fn is_diagnostic(line: &str) -> bool {
    ERROR.is_match(line) || WARN.is_match(line)
}

/// Collapse repeated templates, `echoed` saying how many lines the diagnostic
/// elision already took out.
///
/// `None` means the input is to be handed back untouched, which is why the
/// original `content` is not a parameter: every path that would have returned it
/// verbatim answers `None` instead, and the caller keeps what it already has.
pub(super) fn fold(
    lines: &[&str],
    opts: &EngineOptions,
    identity: Identity,
    refs: &mut RefCollector,
    echoed: usize,
) -> Option<String> {
    if matches!(
        identity,
        Identity::Exact | Identity::AdjacentExact | Identity::AdjacentValues
    ) || lines.len() < 50
    {
        return fold_templates(lines, opts, identity, refs, echoed);
    }
    let mark = refs.mark();

    // Build output is the one shape where scoring and templating have to be
    // compared rather than tried in order. Everywhere else scoring goes first
    // and wins the moment it beats the *input*, which is the behaviour every
    // other log payload was measured against; the scored reading is also the
    // one that keeps error context, and letting a shorter fold displace it
    // would trade a diagnostic for bytes.
    //
    // A build transcript has no such context to lose and a great deal to fold:
    // on a measured apt payload scoring removed six lines of 389 and, by
    // returning first, prevented a name fold that would have removed 265. So
    // here both readings are computed and the shorter wins.
    // Length is only a fair test between the two readings when neither can win
    // it by discarding something the other kept. The scored reading exists to
    // preserve errors and warnings, so on any payload that has some it keeps
    // its historical right of way: it runs first and wins the moment it beats
    // the input, exactly as before. A build transcript that reports a problem
    // is therefore compressed today's way, unchanged.
    //
    // Pure bookkeeping — the apt and dpkg transcripts that make up most build
    // output, where every measured payload had not one diagnostic line — has
    // nothing to lose that way, and there the two readings are compared on
    // length.
    if identity != Identity::ValuesAndNames || lines.iter().any(|line| is_diagnostic(line)) {
        match crush_scored(lines, opts, refs) {
            Some(out) if chars_len(&out) < chars_len(&join_lines(lines)) => return Some(out),
            _ => refs.rollback(mark),
        }
        return fold_templates(lines, opts, identity, refs, echoed);
    }

    let templated = fold_templates(lines, opts, identity, refs, echoed);
    // Set aside rather than snapshotted from `pairs()`: a fold that elides
    // under a handle an earlier message already holds adds nothing to `pairs`,
    // and a snapshot of it would bring the reading back without that stash.
    let templated_shelved = refs.shelve(mark);
    let templated_len = templated.as_deref().map(chars_len);

    match crush_scored(lines, opts, refs) {
        Some(out)
            if chars_len(&out) < chars_len(&join_lines(lines))
                && templated_len.is_none_or(|folded| chars_len(&out) < folded) =>
        {
            return Some(out);
        }
        _ => {}
    }
    refs.reinstate(mark, &templated_shelved);
    templated
}

/// Collapse lines that share a template, keeping the first of each.
pub(super) fn fold_templates(
    lines: &[&str],
    opts: &EngineOptions,
    identity: Identity,
    refs: &mut RefCollector,
    echoed: usize,
) -> Option<String> {
    let echo_mark = refs.mark();
    let keep_tail = opts.keep_tail_lines;
    if lines.len() <= keep_tail {
        // Short once the echo went, but the echo still went: hand back the
        // reduced body, or that elision is silently lost.
        return if echoed > 0 {
            Some(join_lines(lines))
        } else {
            None
        };
    }
    // Split at `len - keep_tail`, computed as an index. The tempting form is
    // a negative offset counted from the end, and at `keep_tail_lines = 0` that
    // wraps to mean *everything* rather than nothing — routing the whole payload
    // into the untouched tail and silently disabling compression.
    let split = lines.len() - keep_tail;
    let (body, tail) = lines.split_at(split);

    let adjacent = matches!(identity, Identity::AdjacentValues | Identity::AdjacentExact);
    let groups = group_by_template(body, identity, adjacent, opts.is_lossless());

    if !groups.counts.iter().any(|&count| count > 1) {
        // Nothing folded. Rebuilding the body here would still read as a win to
        // a `len(out) < len(content)` test, because splitlines drops the
        // trailing newline and the loop above drops blank lines — a few bytes of
        // whitespace, no omission marker, and a bogus optimization event. On one
        // run 5 of 6 text payloads were "compressed" by 1 to 8 bytes that way.
        // Hand back the input untouched instead, unless the diagnostic echo
        // went, which is a real removal carrying its own marker and has to
        // survive nothing else folding.
        if echoed > 0 {
            // `lines` already holds the echo markers in place of the echo. The
            // Python appends the tail a second time here, which duplicates
            // `keep_tail_lines` lines of real output; this returns the reduced
            // body once, as the comparison against the original expects.
            return Some(join_lines(lines));
        }
        // declining leaves the store exactly as this fold found it, so no
        // fragment outlives the marker that would have named it
        refs.rollback(echo_mark);
        return None;
    }

    let suffixes = groups.suffixes(adjacent, opts, refs);
    if suffixes.iter().all(Option::is_none) {
        // Every group that could have folded refused. That is the same position
        // as nothing having repeated at all, and takes the same exit.
        if echoed > 0 {
            return Some(join_lines(lines));
        }
        refs.rollback(echo_mark);
        return None;
    }

    let Groups { out, slot_of, .. } = groups;
    let mut rebuilt: Vec<Cow<'_, str>> = Vec::with_capacity(out.len() + tail.len());
    let mut folded_yet = vec![false; out.len()];
    for (&line, slot) in body.iter().zip(slot_of.iter()) {
        let Some(pos) = *slot else {
            // a blank the non-lossless pass drops
            continue;
        };
        match &suffixes[pos] {
            Some(suffix) => {
                if !folded_yet[pos] {
                    folded_yet[pos] = true;
                    rebuilt.push(Cow::Owned(format!("{}{suffix}", out[pos])));
                }
            }
            // Either a line that never repeated, or a group whose fold was
            // refused: every occurrence stays, in the place it stood.
            None => rebuilt.push(Cow::Borrowed(line)),
        }
    }
    rebuilt.extend(tail.iter().map(|line| Cow::Borrowed(*line)));
    Some(join_lines(&rebuilt))
}

/// The lines of a body gathered by what they say.
struct Groups<'a> {
    /// The first line of each group.
    out: Vec<&'a str>,
    counts: Vec<usize>,
    members: Vec<Vec<&'a str>>,
    // Which slot of `out` each body line belongs to, `None` for a line this
    // pass drops outright. It is what lets a group that declines to fold put
    // its occurrences back **where they were**: `out` holds only the first of
    // each, so rebuilding from it alone would move the others up to join it.
    slot_of: Vec<Option<usize>>,
}

/// Put every line of `body` in the group it repeats, or in one of its own.
fn group_by_template<'a>(
    body: &[&'a str],
    identity: Identity,
    adjacent: bool,
    lossless: bool,
) -> Groups<'a> {
    let mut out: Vec<&'a str> = Vec::new();
    let mut counts: Vec<usize> = Vec::new();
    let mut members: Vec<Vec<&'a str>> = Vec::new();
    let mut index: HashMap<Cow<'_, str>, usize> = HashMap::new();
    let mut slot_of: Vec<Option<usize>> = Vec::with_capacity(body.len());
    // The template of the line before, under `AdjacentValues`: a line that
    // does not continue its run starts a new one, and nothing earlier can be
    // joined again.
    let mut previous: Option<String> = None;
    for &line in body {
        if SECTION.is_match(line) {
            // A separator starts a new document: fold within one, never across.
            // Folding keeps the *first* occurrence globally, so a line repeated
            // once per section was being moved into the earliest section and
            // deleted from the rest. On a real run one tool result held the
            // extracted text of six PDFs; three contained the line `Invoice`,
            // all three collapsed into the first, the agent classified the other
            // two as something else and its total came out 1336.00 short. A
            // count says how often a line occurred, never in which document.
            index.clear();
            previous = None;
            slot_of.push(Some(out.len()));
            out.push(line);
            counts.push(1);
            members.push(Vec::new());
            continue;
        }
        if has_marker(line) {
            // A marker is the only path back to the fragment it names, so a
            // line carrying one has to survive verbatim. Folding would keep the
            // *first* such line and hide the rest inside a fragment, leaving
            // their handles reachable only from text the model can no longer
            // see. Name folding made that easy to hit — every handle is a token
            // full of separators, so `[... 2 quoted source omitted [ref:k_A]]`
            // and `[... 2 quoted source omitted [ref:k_B]]` share a template
            // and twelve compiler diagnostics collapsed into one — but value
            // folding could reach it too, with two handles differing only in a
            // digit. Excluded once, here, for both.
            previous = None;
            slot_of.push(Some(out.len()));
            out.push(line);
            counts.push(1);
            members.push(Vec::new());
            continue;
        }
        if is_blank(line) {
            if lossless {
                previous = None;
                // preserved in place and never folded, so the blank structure
                // of the original is reproducible
                slot_of.push(Some(out.len()));
                out.push(line);
                counts.push(1);
                members.push(Vec::new());
            } else {
                slot_of.push(None);
            }
            continue;
        }
        let key = match identity {
            Identity::Exact | Identity::AdjacentExact => Cow::Borrowed(line),
            Identity::Values | Identity::AdjacentValues | Identity::ValuesAndNames => {
                Cow::Owned(template(line, identity))
            }
        };
        if adjacent {
            if previous.as_deref() != Some(key.as_ref()) {
                index.clear();
            }
            previous = Some(key.to_string());
        }
        match index.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(out.len());
                slot_of.push(Some(out.len()));
                out.push(line);
                counts.push(1);
                members.push(vec![line]);
            }
            Entry::Occupied(slot) => {
                let pos = *slot.get();
                slot_of.push(Some(pos));
                counts[pos] += 1;
                members[pos].push(line);
            }
        }
    }
    Groups {
        out,
        counts,
        members,
        slot_of,
    }
}

impl Groups<'_> {
    /// What each group's kept line says about the lines it stands for.
    fn suffixes(
        &self,
        adjacent: bool,
        opts: &EngineOptions,
        refs: &mut RefCollector,
    ) -> Vec<Option<String>> {
        // The suffix each group will carry, or `None` for a group that does not
        // fold. `fold_suffix` refuses when the lines it would remove are not
        // recoverable from the count *and* the store would not hold them — see its
        // docs; a bare `[×N]` there would assert a repeat that never happened.
        //
        // The folded-away occurrences (2nd..Nth) otherwise go behind the handle, so
        // their specific values survive normalization and stay retrievable — unless
        // they are byte-identical to the line kept, in which case `[×N]` already
        // says everything a fetch could, and no handle is minted.
        self.out
            .iter()
            .zip(self.counts.iter())
            .zip(self.members.iter())
            .map(|((line, &count), member)| {
                let short_run = adjacent
                    && count < MIN_ADJACENT_RUN
                    && member.iter().any(|other| other != line);
                if count > 1 && !short_run {
                    fold_suffix(
                        line,
                        &member[1..],
                        refs,
                        opts.fold_handles_identical_repeats,
                        opts.fold_marks_variants,
                    )
                } else {
                    None
                }
            })
            .collect()
    }
}
