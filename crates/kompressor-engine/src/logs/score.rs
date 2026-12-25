//! Keeping the lines that matter, and saying what was dropped.

use std::collections::{BTreeSet, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;

use super::fold::{HEX_RUN, NUMBER};
use crate::adaptive::adaptive_k;
use crate::markers::{has_marker, omission_marker};
use crate::options::EngineOptions;
use crate::refs::RefCollector;
use crate::text::join_lines;

/// What counts as an error line.
///
/// The second group is there because a native crash announces itself without
/// ever saying "error": `Segmentation fault (core dumped)` and a bare `SIGSEGV`
/// carry none of the first group's words, so a process that died hard scored
/// 0.1 — the same as a routine progress line — and was dropped out of the
/// middle of a log while the marker reported `0 ERROR`. A Python-wrapped
/// segfault was kept only because CPython prefixes it with `Fatal Python
/// error:`, which is an accident of that runtime and not a property of crashes.
///
/// The third group is the operational failures a long run actually dies of,
/// found by probing the vocabulary against real messages: five of eight common
/// ones were elided with no hint, because `Permission denied`,
/// `Connection refused`, `Operation timed out` and `No space left on device`
/// contain none of the words above.
///
/// Deliberately absent: a bare `killed`, which is the OOM killer's word but
/// also ordinary process-management vocabulary; `not found` and `no such file`,
/// which are routine in build and strace output; and `timeout`, which is a
/// configuration key as often as an event — `timed out` is the event.
/// `out of memory` and `oom-killed` catch the OOM case without claiming every
/// line that mentions killing something.
pub(super) static ERROR: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:error|fail(?:ed|ure)?|fatal|panic(?:ked|king)?|exception|critical|segfault|segmentation\s+fault|core\s+dumped|sig(?:segv|abrt|bus|ill|fpe)|double\s+free|stack\s+smashing|out\s+of\s+memory|oom[-_]?kill(?:ed|er)?|terminate\s+called|aborted|permission\s+denied|access\s+denied|operation\s+not\s+permitted|connection\s+(?:refused|reset)|broken\s+pipe|timed\s+out|no\s+space\s+left|disk\s+full|read-only\s+file\s+system|too\s+many\s+open\s+files|address\s+already\s+in\s+use|deadlock)\b",
        // A raised exception names its failure with the word glued on —
        // `KeyError: 'id'`, `java.lang.NullPointerException: …` — where
        // `\berror\b` cannot see it. Only in the shape a runtime prints one:
        // the class opening the line (package-qualified, or after `Caused by:`
        // or `Uncaught`) and ending at `:` or the line's end. Anywhere in a line
        // it also matched source — `except NotAMemberError:`, `raise
        // KeyError(k)` — and on the committed corpus routed 437 lines of
        // gutter-numbered Python to the log scorer, which elided 410 of them.
        // Case-sensitive, so `errorCount` and `MyErrorHandler` stay out.
        r"|(?-i:^\s*(?:Caused by: |Uncaught (?:\(in promise\) )?)?(?:[A-Za-z_]\w*\.)*[A-Z]\w*(?:Error|Exception)(?::|\s*$))",
        // Python opens every traceback with this header and no error word.
        r"|^\s*Traceback \(most recent call last\)",
    ))
    .unwrap()
});

/// Whether a line carries error signal, by the one definition in this crate.
///
/// Exposed so detection can ask the question without growing a second copy of
/// the vocabulary: two derivations of one value diverge, and this one decides
/// both what the log path keeps and what the detector routes here at all.
pub(crate) fn is_error_line(line: &str) -> bool {
    ERROR.is_match(line)
}

/// Whether a line is the log reporting an outcome rather than being one.
///
/// Routing consults this to subtract summaries from its error count. A test
/// log's `0 tests failed` carries error vocabulary while announcing the
/// absence of errors, and counting it diverted a clean OCaml testsuite run to
/// the scored path. An event buried mid-stream — a crash — carries error
/// vocabulary and no summary vocabulary, which is the case routing exists for.
pub(crate) fn is_summary_line(line: &str) -> bool {
    SUMMARY.is_match(line)
}
pub(super) static WARN: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bwarn(?:ing)?\b").unwrap());
static SUMMARY: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:summary|passed|failed|total|result|complete(?:d)?)\b").unwrap()
});
pub(super) static TRACE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"^\s*(?:File ".+", line \d+|at \S+\(|\.\.\.|Caused by:)"#).unwrap());

/// Keep bounded error context, unique warnings, summaries and the tail.
///
/// `None` when there is no signal to score by, or when the selection omits
/// nothing, so the caller falls through to template folding.
pub(super) fn crush_scored(
    lines: &[&str],
    opts: &EngineOptions,
    refs: &mut RefCollector,
) -> Option<String> {
    if !lines
        .iter()
        .any(|line| ERROR.is_match(line) || WARN.is_match(line) || SUMMARY.is_match(line))
    {
        return None;
    }

    let scores = score_lines(lines);
    let keep = lines_to_keep(lines, &scores, opts);
    if keep.len() >= lines.len() {
        return None;
    }

    // `0 ERROR, 0 WARN` is two different statements and only one of them is
    // supported. When the payload carried error or warning vocabulary, the
    // scorer looked, found it, and kept it, so zero in the omitted span means
    // "nothing wrong went behind the handle" — worth saying. When the selection
    // was driven by summary lines alone, the scorer never had error vocabulary
    // to exercise, and the same `0 ERROR` asserts the span is clean when all it
    // knows is that nothing matched words it recognises. A bare
    // `Segmentation fault (core dumped)` read as clean on exactly that path.
    // An absent claim is honest; a zero is not.
    let vocabulary_exercised = lines
        .iter()
        .any(|line| ERROR.is_match(line) || WARN.is_match(line));
    // Exception names the reader can already see need no mention in a marker.
    let visible_names: BTreeSet<&str> = (0..lines.len())
        .filter(|index| keep.contains(index))
        .flat_map(|index| exception_names(lines[index]))
        .collect();
    if !opts.log_markers_in_place {
        let omitted: Vec<&str> = (0..lines.len())
            .filter(|index| !keep.contains(index))
            .map(|index| lines[index])
            .collect();
        let kept: Vec<&str> = (0..lines.len())
            .filter(|index| keep.contains(index))
            .map(|index| lines[index])
            .collect();
        let mut note = if vocabulary_exercised {
            let errors = omitted.iter().filter(|line| ERROR.is_match(line)).count();
            let warnings = omitted.iter().filter(|line| WARN.is_match(line)).count();
            format!("; {errors} ERROR, {warnings} WARN")
        } else {
            String::new()
        };
        note.push_str(&hidden_names_note(&omitted, &visible_names));
        let marker = omission_marker("log", omitted.len(), &join_lines(&omitted), refs, &note);
        let mut out = join_lines(&kept);
        if !kept.is_empty() {
            out.push('\n');
        }
        out.push_str(&marker);
        return Some(out);
    }

    // Each run of dropped lines is announced where it was. One marker at the
    // end read as "everything above is what came before": on a commit history
    // the newest entries went behind it and the oldest visible one passed for
    // the latest. In place, the reader sees there is a gap and exactly where.
    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if keep.contains(&index) {
            out.push(lines[index].to_string());
            index += 1;
            continue;
        }
        let start = index;
        while index < lines.len() && !keep.contains(&index) {
            index += 1;
        }
        let run = &lines[start..index];
        let mut note = if vocabulary_exercised {
            let errors = run.iter().filter(|line| ERROR.is_match(line)).count();
            let warnings = run.iter().filter(|line| WARN.is_match(line)).count();
            format!("; {errors} ERROR, {warnings} WARN")
        } else {
            String::new()
        };
        note.push_str(&hidden_names_note(run, &visible_names));
        out.push(omission_marker(
            "log",
            run.len(),
            &join_lines(run),
            refs,
            &note,
        ));
    }
    Some(out.join("\n"))
}

/// How much each line is worth keeping.
fn score_lines(lines: &[&str]) -> Vec<f32> {
    let mut scores: Vec<f32> = Vec::with_capacity(lines.len());
    let mut warning_seen: HashSet<String> = HashSet::new();
    for &line in lines {
        // A line with no signal of its own is ranked by its level: debug and
        // trace chatter fills a budget ahead of INFO lines when all three score
        // alike, and ties go to the earliest line. Headroom's
        // `score_log_line` weighs them the same way (INFO 0.1, DEBUG 0.05,
        // TRACE 0.02).
        let mut score = if LEVEL_TRACE.is_match(line) {
            0.02
        } else if LEVEL_DEBUG.is_match(line) {
            0.05
        } else {
            0.1f32
        };
        if ERROR.is_match(line) {
            score = 1.0;
        } else if WARN.is_match(line) {
            // the tenth copy of one warning is worth far less than the first
            let fingerprint = warning_fingerprint(line);
            score = if warning_seen.contains(&fingerprint) {
                0.05
            } else {
                0.5
            };
            warning_seen.insert(fingerprint);
        } else if SUMMARY.is_match(line) {
            score = 0.5;
        }
        if TRACE.is_match(line) && score < 0.8 {
            // a frame carries no error word of its own, but dropping it out of
            // the middle of a traceback loses the path to the error
            score = 0.8;
        }
        scores.push(score);
    }
    scores
}

/// Choose the lines that stay, by score and by where they stand.
fn lines_to_keep(lines: &[&str], scores: &[f32], opts: &EngineOptions) -> HashSet<usize> {
    let budget = adaptive_k(lines, 10, 100.min(lines.len()), 1.0);
    let mut keep: HashSet<usize> =
        (lines.len().saturating_sub(opts.keep_tail_lines)..lines.len()).collect();
    // A marker already in the input is not content to be scored: an earlier
    // stage put it there and stashed a fragment behind it, so dropping it
    // strands a ref nothing can retrieve. Scoring found them uninteresting (no
    // error word, no summary word) and cut two of them on the corpus.
    keep.extend(
        lines
            .iter()
            .enumerate()
            .filter(|(_, line)| has_marker(line))
            .map(|(index, _)| index),
    );
    let error_indices: Vec<usize> = scores
        .iter()
        .enumerate()
        .filter(|&(_, &score)| score >= 1.0)
        .map(|(index, _)| index)
        .collect();
    // bounded at ten so a payload that is nothing but errors does not keep
    // itself whole through the context rule alone — plus the final error. In a
    // cascade the first error is the cause and the last is where the run gave
    // up, and a window on the first ten alone left the final failure with no
    // surroundings unless it happened to fall in the tail. Headroom keeps both
    // ends (`select_with_first_last`). Measured on the committed corpus, a
    // window on the last *ten* cost the log bucket 0.23 points; on the last
    // one it costs nothing.
    let first = error_indices.iter().take(10);
    let last = error_indices
        .iter()
        .skip(10.max(error_indices.len().saturating_sub(1)));
    for &index in first.chain(last) {
        for around in index.saturating_sub(3)..(index + 4).min(lines.len()) {
            keep.insert(around);
        }
    }
    let mut order: Vec<usize> = (0..lines.len()).collect();
    // highest score first, earliest line breaking the tie, so the selection is
    // byte-stable across turns
    order.sort_by(|&left, &right| {
        scores[right]
            .total_cmp(&scores[left])
            .then_with(|| left.cmp(&right))
    });
    for index in order {
        if keep.len() >= budget {
            break;
        }
        keep.insert(index);
    }

    // A gap this short costs more as a marker than as the lines themselves, so
    // it stays verbatim rather than scattering markers through the output.
    let mut index = 0;
    while opts.log_markers_in_place && index < lines.len() {
        if keep.contains(&index) {
            index += 1;
            continue;
        }
        let start = index;
        while index < lines.len() && !keep.contains(&index) {
            index += 1;
        }
        if index - start < MIN_SCORED_GAP {
            keep.extend(start..index);
        }
    }
    keep
}

/// Dropped runs shorter than this stay in place: two lines are cheaper than the
/// marker that would announce them.
const MIN_SCORED_GAP: usize = 3;

/// A log line's level, when it states one, in the spellings loggers print.
static LEVEL_DEBUG: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bDEBUG\b|\[debug\]|\blevel=debug\b|\bDBG\b").unwrap());
static LEVEL_TRACE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bTRACE\b|\[trace\]|\blevel=trace\b|\bTRC\b").unwrap());

/// The name of an exception class or a compiler error code: `KeyError`,
/// `java.lang.IllegalStateException` (as `IllegalStateException`), `E0425`.
static EXCEPTION_NAME: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b([A-Z][A-Za-z0-9_]*(?:Error|Exception|Panic|Fault))\b|\berror\[(E\d{4})\]")
        .unwrap()
});

/// Most names a marker spells out; past this it says how many more.
const MAX_HIDDEN_NAMES: usize = 5;

fn exception_names(line: &str) -> impl Iterator<Item = &str> {
    EXCEPTION_NAME
        .captures_iter(line)
        .filter_map(|caps| caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()))
}

/// `; hides KeyError, TypeError` — the exception names an omitted run holds
/// that nothing left visible mentions.
///
/// A count of `ERROR` lines tells the reader something failed behind the
/// handle; the names tell it *what*, which is what decides whether fetching is
/// worth a round trip. The idea is Headroom's (`summarize_omitted` in its log
/// compressor). Names are listed in sorted order, so the marker is the same on
/// every turn, and only names that appear nowhere in the kept lines, so the
/// note never repeats what is on screen.
fn hidden_names_note(run: &[&str], visible: &BTreeSet<&str>) -> String {
    let hidden: BTreeSet<&str> = run
        .iter()
        .flat_map(|line| exception_names(line))
        .filter(|name| !visible.contains(name))
        .collect();
    if hidden.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = hidden.iter().take(MAX_HIDDEN_NAMES).copied().collect();
    let more = hidden.len() - shown.len();
    if more > 0 {
        format!("; hides {} and {more} more", shown.join(", "))
    } else {
        format!("; hides {}", shown.join(", "))
    }
}

/// The identity of a warning, for deciding whether it is the same one again.
///
/// Everything left of the first `:` or `=` is the message and is kept verbatim;
/// only the right-hand side has its addresses and counters normalized. Running
/// the full template over the line instead collapses distinct classes of
/// warning into one fingerprint, and then only the first of them scores as new.
pub(super) fn warning_fingerprint(line: &str) -> String {
    let Some(position) = line.find([':', '=']) else {
        return line.to_string();
    };
    let (left, rest) = line.split_at(position);
    let (separator, right) = rest.split_at(1);
    let right = HEX_RUN.replace_all(right, "<addr>");
    let right = NUMBER.replace_all(&right, "<n>");
    format!("{left}{separator}{right}")
}
