//! Compressor for path and name listings — `ls`, `find`, glob and tree output.
//!
//! Agent terminal traffic is full of these: a directory of dated log files, a
//! `find` result, a package list. They used to be mis-read as build output,
//! because a filename can begin with a date (`2025-07-03_api.log`), and the log
//! compressor's template normalization then folded `…07-03_api.log` and
//! `…07-04_api.log` into one `<n>-<n>-<n>_api.log` line — deleting exactly the
//! information a listing carries. On one benchmark run that destroyed 20 of 25
//! distinct dates in a task about date ranges.
//!
//! A listing is sampled like an array instead: entries stay **byte-identical**,
//! never normalized, and both endpoints are kept so the range the listing spans
//! stays visible, with one marker counting what sits between them.

use crate::markers::omission_marker;
use crate::options::EngineOptions;
use crate::preamble::split_harness_preamble;
use crate::refs::RefCollector;
use crate::text::{chars_len, is_blank, join_lines, split_lines};
use crate::types::Context;

/// Below this many entries a listing is sent whole: the entries *are* the
/// payload, and hiding a handful of them is not worth the bytes.
const MIN_SAMPLED_ENTRIES: usize = 50;

/// Sample a listing down to its head, a count, and its tail.
pub fn crush_listing(
    content: &str,
    opts: &EngineOptions,
    ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<String> {
    // The switch is honoured here, not only where whole payloads are routed:
    // the segmenter samples listing sections inside compound output through
    // this same function, and with the check only in routing,
    // `enable_listing_compressor = false` still dropped rows from every
    // `ls && cat` and every `objdump` section it found. `crush_code` honours
    // `enable_code_aware` the same way, for the same reason.
    if !opts.enable_listing_compressor {
        return None;
    }
    // Neither the harness frame nor a blank separator is an *entry*, and both
    // were counted as one: a 47-entry dump behind a 5-line frame cleared the
    // 50-entry floor that exists to protect it, and its marker claimed 42
    // omitted when 39 had gone. Holding the frame out also stops correctness
    // depending on the head budget happening to exceed the frame's length.
    let (preamble, body) = split_harness_preamble(content);
    if !preamble.is_empty() {
        let crushed = crush_body(body, opts, ctx, refs)?;
        let out = format!("{preamble}{crushed}");
        return (chars_len(&out) < chars_len(content)).then_some(out);
    }
    crush_body(content, opts, ctx, refs)
}

fn crush_body(
    content: &str,
    opts: &EngineOptions,
    _ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<String> {
    let lines: Vec<&str> = split_lines(content)
        .into_iter()
        .filter(|line| !is_blank(line))
        .collect();
    let budget = 4.max(opts.max_array_items);
    // Dropping entries is the only lever here, and it is not reversible from the
    // output, so lossless has nothing to gain.
    if opts.is_lossless() || lines.len() <= budget {
        return None;
    }
    if lines.len() <= MIN_SAMPLED_ENTRIES {
        // Short enough to send whole. Sampling keeps the endpoints plus a count,
        // which is right for a 100-entry `find` dump and wrong for a listing the
        // agent is inspecting: one read back the `gates.txt` it was building and
        // got 2 of 31 definitions, and earlier runs hid 12 of 17 and 9 of 17
        // document filenames on tasks required to process every document. Across
        // the benchmark corpus (1.0M chars, 326K removed) all listing
        // compression amounted to 908 chars, so this floor costs ~0.3% of
        // savings and closes a failure mode that recurred three times.
        return None;
    }

    // Weight the head, but never lose the last entry: the first and last are
    // what reveal the span a listing covers.
    let head = 1.max(budget * 3 / 5);
    let tail = 1.max(budget - head);
    let omitted = &lines[head..lines.len() - tail];

    let mut out: Vec<String> = lines[..head].iter().map(|l| (*l).to_string()).collect();
    out.push(omission_marker(
        "entry",
        omitted.len(),
        &join_lines(omitted),
        refs,
        "",
    ));
    out.extend(lines[lines.len() - tail..].iter().map(|l| (*l).to_string()));

    let result = join_lines(&out);
    (chars_len(&result) < chars_len(content)).then_some(result)
}

#[cfg(test)]
#[path = "listing_tests.rs"]
mod tests;
