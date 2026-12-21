//! Exactly reversible rewrites: compression with no handle behind it.
//!
//! Everything else in this engine that shortens a payload either elides
//! something behind a marker or changes layout alone. A rewrite in between —
//! one that changes the text but loses nothing a reader cannot put back — has
//! to say so, or the "every shrink is accounted for" guard cannot tell it from
//! data loss. Each fold here therefore opens with an envelope line naming the
//! form, and ships only when [`unfold`] turns its output back into the input
//! byte for byte.
//!
//! Such a fold mints no fragment, so it costs no retrieval round however short
//! the saving; that is what lets it pay on payloads below the handle gate
//! (`min_elision_saving_chars`), and in `lossless` mode, which keeps no
//! fragments at all.
//!
//! # grep output under one heading per file
//!
//! `grep -rn` repeats the path on every hit. Grouping consecutive hits under a
//! path line — ripgrep's own `--heading` layout — writes it once:
//!
//! ```text
//! src/app.rs:12:fn main() {          [grep -n output grouped by file: …]
//! src/app.rs:40:    run();       →   src/app.rs
//! src/lib.rs:3:pub mod app;          12:fn main() {
//!                                    40:    run();
//!                                    src/lib.rs
//!                                    3:pub mod app;
//! ```
//!
//! The idea is Headroom's (`lossless_compaction.py`, `search_heading`); the
//! envelope and the round-trip check are what make it admissible here.
//! Measured over the real-traffic corpora, payloads of this shape hold 2–8% of
//! all characters as repeated paths.

use once_cell::sync::Lazy;
use regex::Regex;

use crate::markers::has_marker;
use crate::text::chars_len;

/// The envelope line a grouped grep payload opens with.
pub const SEARCH_HEADING: &str = "[lines grouped by file: a path, then its line:text rows]";

/// A grep hit in its colon form, `path:line:text`, as `search.rs` reads it.
static HIT: Lazy<Regex> = Lazy::new(|| Regex::new(r"^((?:[A-Za-z]:)?[^:\n]+?):(\d+):").unwrap());

/// What a file path looks like: no whitespace, and either a directory
/// separator or a file extension. A timestamp (`2026-01-01T00:00:00Z`) splits
/// on its colons exactly like a hit, so the shape is checked rather than
/// assumed; [`TIMESTAMP`] closes the one case the rule alone lets through.
static PATH: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:[A-Za-z]:)?[^\s:]*(?:/[^\s:]*|\.[A-Za-z][A-Za-z0-9]{0,9})$").unwrap()
});

/// A date, or a date and an hour, as the part before a time's first colon.
static TIMESTAMP: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d{4}-\d{2}-\d{2}|^\d+$").unwrap());

/// Whether `path` can head a group: it looks like a file, and nothing about
/// it would read back as a row, a marker, a separator or the envelope.
fn is_path(path: &str) -> bool {
    PATH.is_match(path)
        && !TIMESTAMP.is_match(path)
        && !passes_through(path)
        && !ROW.is_match(path)
        && path != SEARCH_HEADING
}

/// A grouped row, `line:text`.
static ROW: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+):").unwrap());

/// A fold must save at least this share of the payload, and more than its own
/// envelope, before it is worth changing the bytes a prompt cache holds.
const MIN_GAIN: f32 = 0.03;

/// A line the grouped form carries through as it is.
fn passes_through(line: &str) -> bool {
    line.trim().is_empty() || line == "--" || has_marker(line)
}

/// Group `content`'s grep hits under one path line per run of hits from the
/// same file.
///
/// Every line must be a colon-form hit, a `--` separator, a blank line or a
/// line carrying a marker; anything else makes the layout ambiguous and the
/// payload is declined. So is a result that does not round-trip, or that saves
/// too little.
pub fn heading_search(content: &str) -> Option<String> {
    let mut out: Vec<String> = vec![SEARCH_HEADING.to_string()];
    let mut current: Option<&str> = None;
    let mut last_number = 0u64;
    let mut grouped = 0usize;
    for line in content.split('\n') {
        if passes_through(line) {
            out.push(line.to_string());
            continue;
        }
        let caps = HIT.captures(line)?;
        let path = caps.get(1)?.as_str();
        let number = caps.get(2)?.as_str();
        // grep numbers lines from 1, with no padding; a zero-led number is a
        // clock, a version or a date, not a line.
        if !is_path(path) || number.starts_with('0') {
            return None;
        }
        let number: u64 = number.parse().ok()?;
        let rest = &line[path.len() + 1..];
        if current != Some(path) {
            out.push(path.to_string());
            current = Some(path);
        } else {
            // A file's hits come in line order. Numbers that go backwards
            // under one path are some other column that happens to parse.
            if number < last_number {
                return None;
            }
            grouped += 1;
        }
        last_number = number;
        out.push(rest.to_string());
    }
    if grouped == 0 {
        return None;
    }
    let folded = out.join("\n");
    let saved = chars_len(content).saturating_sub(chars_len(&folded));
    if saved == 0 || (saved as f32) < chars_len(content) as f32 * MIN_GAIN {
        return None;
    }
    (unfold(&folded).as_deref() == Some(content)).then_some(folded)
}

/// Single-file grep output has no path to factor. Keep the exact number
/// strings, including gaps and padding, on runs of adjacent identical hits.
const NUMBERED: &str = "[identical hits grouped by line number: 12,15:text]";
const MAX_GROUP: usize = 64;

pub(crate) fn group_numbered(body: &str, keep_tail: usize) -> Option<String> {
    let lines: Vec<_> = body.split_terminator('\n').collect();
    let end = lines.len().saturating_sub(keep_tail);
    let mut out = String::from(NUMBERED);
    let mut i = 0;
    while i < lines.len() {
        let (number, text) = lines[i].split_once(':')?;
        out.push('\n');
        out.push_str(number);
        i += 1;
        let stop = end.min(i.saturating_add(MAX_GROUP - 1));
        while i < stop {
            let (next, other) = lines[i].split_once(':')?;
            if other != text {
                break;
            }
            out.push(',');
            out.push_str(next);
            i += 1;
        }
        out.push(':');
        out.push_str(text);
    }
    if body.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

fn unfold_numbered(text: &str) -> Option<String> {
    let (frame, grouped) = crate::preamble::split_harness_preamble(text);
    let rows = grouped.strip_prefix(NUMBERED)?.strip_prefix('\n')?;
    let mut out = String::from(frame);
    for row in rows.split_terminator('\n') {
        let (numbers, value) = row.split_once(':')?;
        for (i, number) in numbers.split(',').enumerate() {
            if i >= MAX_GROUP || number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            out.push_str(number);
            out.push(':');
            out.push_str(value);
            out.push('\n');
        }
    }
    if !rows.ends_with('\n') {
        out.pop();
    }
    Some(out)
}

/// The text a reversible fold was made from, or `None` when `text` is not one.
pub fn unfold(text: &str) -> Option<String> {
    if !text.starts_with(SEARCH_HEADING) {
        return unfold_numbered(text);
    }
    let body = text.strip_prefix(SEARCH_HEADING)?.strip_prefix('\n')?;
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<&str> = None;
    for line in body.split('\n') {
        if passes_through(line) {
            out.push(line.to_string());
        } else if ROW.is_match(line) {
            out.push(format!("{}:{line}", current?));
        } else {
            current = Some(line);
        }
    }
    Some(out.join("\n"))
}

/// Whether `after` is a reversible fold of exactly `before`.
///
/// The accounting guard's test for a shrink that carries no marker: the fold
/// declares itself, and declaring is not enough, so it is undone and compared.
pub fn unfolds_to(before: &str, after: &str) -> bool {
    (after.starts_with(SEARCH_HEADING) || after.contains(NUMBERED))
        && unfold(after).as_deref() == Some(before)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hits(path: &str, n: usize) -> String {
        (0..n)
            .map(|i| format!("{path}:{}:    let value_{i} = compute({i});", i * 3 + 1))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hits_are_grouped_under_their_path_and_come_back_exactly() {
        let content = format!(
            "{}\n{}\n",
            hits("src/engine/pipeline.rs", 6),
            hits("src/engine/markers.rs", 4)
        );
        let folded = heading_search(&content).expect("folds");
        assert!(folded.starts_with(SEARCH_HEADING));
        assert_eq!(folded.matches("src/engine/pipeline.rs").count(), 1);
        assert!(folded.contains("\nsrc/engine/markers.rs\n1:    let value_0"));
        assert_eq!(unfold(&folded).as_deref(), Some(content.as_str()));
        assert!(unfolds_to(&content, &folded));
        assert!(chars_len(&folded) < chars_len(&content));
    }

    #[test]
    fn a_file_that_reappears_later_gets_a_second_heading() {
        let (a, d) = ("crates/engine/src/alpha.rs", "crates/engine/src/delta.rs");
        let content = format!("{}\n{}\n{}", hits(a, 4), hits(d, 4), hits(a, 4));
        let folded = heading_search(&content).expect("folds");
        assert_eq!(folded.matches(&format!("\n{a}\n")).count(), 2);
        assert_eq!(unfold(&folded).unwrap(), content);
    }

    #[test]
    fn markers_separators_and_blanks_pass_through() {
        let content = format!(
            "{}\n--\n[... 12 matches omitted [ref:k_AAAAAAAAAAAA] in src/x.rs]\n\n{}",
            hits("crates/engine/src/x_module.rs", 5),
            hits("crates/engine/src/y_module.rs", 5)
        );
        let folded = heading_search(&content).expect("folds");
        assert!(
            folded.contains("\n--\n[... 12 matches omitted [ref:k_AAAAAAAAAAAA] in src/x.rs]\n\n")
        );
        assert_eq!(unfold(&folded).unwrap(), content);
    }

    #[test]
    fn a_line_that_is_not_a_hit_declines_the_fold() {
        let content = format!("Searching 40 files...\n{}", hits("src/x.rs", 8));
        assert!(heading_search(&content).is_none());
    }

    #[test]
    fn one_hit_per_file_saves_nothing_and_is_declined() {
        let content = (0..10)
            .map(|i| format!("src/file_{i}.rs:1:use std::io;"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(heading_search(&content).is_none());
    }

    #[test]
    fn a_short_path_repeated_twice_is_not_worth_the_envelope() {
        assert!(heading_search("a.rs:1:x\na.rs:2:y\n").is_none());
    }

    #[test]
    fn a_path_that_looks_like_a_row_is_declined() {
        let content = (0..8)
            .map(|i| format!("42:{i}:some text that matched here"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(heading_search(&content).is_none());
    }

    #[test]
    fn text_without_the_envelope_is_not_a_fold() {
        assert!(unfold("src/a.rs\n1:x").is_none());
        assert!(!unfolds_to("src/a.rs:1:x", "src/a.rs\n1:x"));
    }

    #[test]
    fn a_row_before_any_path_does_not_unfold() {
        assert!(unfold(&format!("{SEARCH_HEADING}\n1:orphan")).is_none());
    }

    #[test]
    fn timestamps_are_not_paths() {
        let content = (0..50)
            .map(|i| format!("2026-01-01T00:00:00Z INFO worker heartbeat ok, queue depth {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(heading_search(&content).is_none());
        let clock = (0..50)
            .map(|i| format!("12:{:02}:07 build step {i} finished in time", i % 60))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(heading_search(&clock).is_none());
    }

    #[test]
    fn a_word_without_a_separator_or_extension_is_not_a_path() {
        let content = (1..40)
            .map(|i| format!("warning:{i}: unused variable in the generated bindings"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(heading_search(&content).is_none());
    }

    #[test]
    fn line_numbers_that_go_backwards_are_not_hits() {
        let content = (0..20)
            .map(|i| {
                format!(
                    "crates/engine/src/lib.rs:{}:    let value = compute();",
                    100 - i
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(heading_search(&content).is_none());
    }

    #[test]
    fn folding_is_deterministic() {
        let content = format!("{}\n{}", hits("p/q.rs", 9), hits("r/s.rs", 9));
        assert_eq!(heading_search(&content), heading_search(&content));
    }
}
