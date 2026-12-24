//! Conservative CSV/TSV/markdown-table row sampling.
//!
//! A table is uniform by construction, so a handful of rows shows its shape and
//! the rest mostly repeat it. What makes that safe is the parse gate below: the
//! payload has to survive a real CSV read with every row the same width before a
//! single row is dropped. Ragged output is not a table — it is text that happens
//! to hold commas, and eliding "rows" from it removes arbitrary lines.

use std::collections::HashSet;

use crate::adaptive::adaptive_k;
use crate::markers::omission_marker;
use crate::options::EngineOptions;
use crate::refs::RefCollector;
use crate::text::{chars_len, join_lines, split_lines};
use crate::types::Context;

/// Fewest rows that can still be called a table rather than a few lines.
const MIN_ROWS: usize = 4;

/// Compress a delimited or markdown table by sampling its body rows.
pub fn crush_tabular(
    content: &str,
    opts: &EngineOptions,
    _ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<String> {
    // Dropped rows cannot be rebuilt from the output, so lossless declines. The
    // reference engine had no mode check here, which made lossless mode silently
    // lose table rows.
    if opts.declines_as_lossless() {
        return None;
    }

    let lines = split_lines(content);
    if lines.len() <= 3.max(opts.max_array_items) {
        return None;
    }

    // The header decides the dialect: a table's first line carries its
    // separators whatever its cells hold.
    let delimiter = if lines[0].contains('\t') {
        b'\t'
    } else if lines[0].contains(',') {
        b','
    } else {
        return crush_markdown(&lines, content, opts, refs);
    };

    if !is_uniform_table(content, delimiter) {
        return None;
    }

    // Selection runs over the *lines*, not the parsed cells: the parse is a gate
    // proving the payload really is a table, and re-serialising cells would
    // rewrite quoting the model can see.
    let (kept, omitted) = select(&lines[1..], opts);
    let mut out: Vec<String> = vec![lines[0].to_string()];
    append_rows(&mut out, kept, &omitted, refs);
    let result = join_lines(&out);
    (chars_len(&result) < chars_len(content)).then_some(result)
}

/// Whether the payload parses as CSV with at least [`MIN_ROWS`] rows, all of the
/// same width.
///
/// The empty-line test is not redundant. The `csv` crate silently *skips* blank
/// lines rather than yielding a zero-width row for them, so a payload whose
/// blank lines break its column structure would still pass the uniform-width
/// test below and be claimed. Selection runs over lines, so a skipped blank
/// would also make the marker's count disagree with what actually left.
fn is_uniform_table(content: &str, delimiter: u8) -> bool {
    let lines = split_lines(content);
    if lines.iter().any(|line| line.is_empty()) {
        return false;
    }
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .quoting(true)
        .double_quote(true)
        .from_reader(content.as_bytes());
    let mut width: Option<usize> = None;
    let mut rows = 0usize;
    for record in reader.records() {
        let Ok(record) = record else { return false };
        rows += 1;
        match width {
            None => width = Some(record.len()),
            Some(expected) if expected != record.len() => return false,
            Some(_) => {}
        }
    }
    // One record per line, or it is not a table selection can work on. A
    // quoted cell may hold a newline, so a record can span several lines, and
    // the reader does not break on the form feeds and Unicode separators that
    // `split_lines` does. Selection drops *lines*: on such a payload it kept
    // one half of a record and omitted the other, leaving a quote open.
    rows >= MIN_ROWS && rows == lines.len()
}

/// Markdown tables carry no delimiter the header test can see, so they are
/// recognised by their pipes instead: a header, a rule, and a first body row.
fn crush_markdown(
    lines: &[&str],
    content: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
) -> Option<String> {
    if lines.len() < MIN_ROWS || !lines[..3].iter().all(|l| l.trim_start().starts_with('|')) {
        return None;
    }
    let (kept, omitted) = select(&lines[2..], opts);
    let mut out: Vec<String> = lines[..2].iter().map(|l| (*l).to_string()).collect();
    append_rows(&mut out, kept, &omitted, refs);
    let result = join_lines(&out);
    (chars_len(&result) < chars_len(content)).then_some(result)
}

/// The kept rows, with the marker where the rows it stands for were.
///
/// [`select`] keeps a run from the front and the last row, so what it omits is
/// one run between the two, and that is where the marker goes. It used to be
/// pushed after everything: header, rows 1 to 9, row 500, then "490 rows
/// omitted" -- which reads as row 500 following row 9 and the gap trailing the
/// table. The log compressor moved its markers in place for the same
/// misreading. It also left the gutter lift matching the last row forward
/// from the head, onto whichever omitted row happened to repeat its text.
fn append_rows(out: &mut Vec<String>, kept: Vec<&str>, omitted: &[&str], refs: &mut RefCollector) {
    let Some((last, head)) = kept.split_last().filter(|_| !omitted.is_empty()) else {
        out.extend(kept.into_iter().map(str::to_string));
        return;
    };
    out.extend(head.iter().map(|row| (*row).to_string()));
    out.push(omission_marker(
        "row",
        omitted.len(),
        &join_lines(omitted),
        refs,
        "",
    ));
    out.push((*last).to_string());
}

/// Split body rows into `(kept, omitted)`.
///
/// The first two rows establish the shape and the last one reports where the
/// table ends, so all three are kept unconditionally; the budget fills in from
/// the front of what is left.
fn select<'a>(rows: &[&'a str], opts: &EngineOptions) -> (Vec<&'a str>, Vec<&'a str>) {
    if rows.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let budget = adaptive_k(rows, 3, opts.max_array_items.min(rows.len()), 1.0);
    let mut keep: HashSet<usize> = (0..2.min(rows.len())).collect();
    keep.insert(rows.len() - 1);
    for index in 2..budget.saturating_sub(1).min(rows.len() - 1) {
        keep.insert(index);
    }
    let kept = rows
        .iter()
        .enumerate()
        .filter(|(index, _)| keep.contains(index))
        .map(|(_, row)| *row)
        .collect();
    let omitted = rows
        .iter()
        .enumerate()
        .filter(|(index, _)| !keep.contains(index))
        .map(|(_, row)| *row)
        .collect();
    (kept, omitted)
}

#[cfg(test)]
#[path = "tabular_tests.rs"]
mod tests;
