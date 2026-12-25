//! Bounded, file-grouped compression of grep and ripgrep output.
//!
//! A search result is already a selection the agent asked for, so the only safe
//! lever is sampling *within* it: group the hits by the file they came from,
//! rank the files, and keep a bounded slice of each. Everything that leaves is
//! counted, including whole files — see [`crush_search`].

use std::collections::{HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;

use crate::adaptive::adaptive_k;
use crate::markers::omission_marker;
use crate::options::EngineOptions;
use crate::refs::RefCollector;
use crate::text::{chars_len, join_lines, split_lines};
use crate::types::Context;

/// grep's hit form, `path:line:text`.
///
/// The path is **non-greedy**, which is safe precisely because a path can never
/// span a colon: the match stops at the real separator however many hyphens the
/// filename holds.
static MATCH_COLON: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^((?:[A-Za-z]:)?[^:\n]+?):(\d+):").unwrap());

/// ripgrep's *context* form, `path-line-text`.
///
/// Here the separator is a hyphen, which filenames use freely, so the path has
/// to be **greedy** and take the last `-<digits>-` rather than the first.
///
/// The two patterns are separate for exactly this reason. One pattern accepting
/// either separator with a non-greedy path split
/// `/app/logs/2025-07-03_api.log:12:ERROR …` into path `/app/logs/2025` and
/// line `07`, collapsing 41 dated files into a single pseudo-file on a real run.
static MATCH_DASH: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^((?:[A-Za-z]:)?[^:\n]+)-(\d+)-").unwrap());

/// Words that make one hit worth keeping over its neighbours.
static SIGNAL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:error|fail(?:ed|ure)?|exception|panic|warn(?:ing)?|todo|fixme)\b")
        .unwrap()
});

/// Fewer hits than this and the payload is its own summary already.
const MIN_MATCHES: usize = 8;

/// The path a grep line reports, preferring the unambiguous colon form.
fn match_path(line: &str) -> Option<&str> {
    let caps = MATCH_COLON
        .captures(line)
        .or_else(|| MATCH_DASH.captures(line))?;
    Some(caps.get(1).unwrap().as_str())
}

/// How much one hit is worth keeping, judged from the line alone.
///
/// This deliberately does **not** score the line against the question that
/// prompted the search. Query relevance used to add up to 0.3 here, and it was
/// removed because of what it cost against what it bought.
///
/// The cost is the provider prompt cache. An agent re-sends its history every
/// turn under a *different* latest question, so a payload scored against that
/// question changes bytes inside a prefix the provider is caching — and 93% of
/// billed input on this traffic is a cache read. Over the corpus, the
/// query-scored engine left 292 payloads (4.85M chars, 14% of the total)
/// producing different output for different questions; without it, none do.
///
/// What it bought, measured against what the agent actually went on to use: 3
/// needles out of 5,786, 91.01% retention against 90.96%. Coverage was 0.03pp
/// *better* without it. Signal words were carrying the weight anyway (0.5
/// against at most 0.3). Reviving query awareness needs frozen-prefix wiring
/// first, so scoring can touch the live tail and never rewrite cached bytes.
fn score(line: &str) -> f64 {
    if SIGNAL.is_match(line) {
        0.51
    } else {
        // a deterministic preference order inside a file with no signal at all
        0.01
    }
}

/// Half-to-even rounding, which the per-file allowance is derived from.
///
/// Rust's `f64::round` is half-away-from-zero, so a budget landing exactly on
/// `.5` would keep one more line than the allowance intends. A one-character
/// difference in a marker count is still a different prompt, and a different
/// prompt is a prompt-cache miss.
fn round_half_even(value: f64) -> f64 {
    let floor = value.floor();
    let frac = value - floor;
    if frac > 0.5 || (frac == 0.5 && (floor as i64) % 2 != 0) {
        floor + 1.0
    } else {
        floor
    }
}

struct Entry<'a> {
    /// Position in the original payload, the tiebreak that keeps ranking stable.
    index: usize,
    line: &'a str,
    score: f64,
}

struct Group<'a> {
    path: &'a str,
    entries: Vec<Entry<'a>>,
}

/// Compress grep-shaped output by sampling hits per file.
///
/// Returns `None` when the payload is left alone: too few hits to be worth
/// sampling, or nothing actually dropped.
pub fn crush_search(
    content: &str,
    opts: &EngineOptions,
    _ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<String> {
    // Sampling hits is not reversible from the output, and lossless is the one
    // mode that exists to drop nothing. The reference engine had no mode check
    // here at all, so lossless silently lost grep matches.
    if opts.declines_as_lossless() {
        return None;
    }

    let lines = split_lines(content);
    let mut order: HashMap<&str, usize> = HashMap::new();
    let mut groups: Vec<Group<'_>> = Vec::new();
    // Lines that parse as no file's hit — a `Searching …` banner, a blank
    // separator. They are hoisted ahead of the groups, which is the one
    // reordering this function performs.
    let mut outside: Vec<&str> = Vec::new();

    for (index, line) in lines.iter().enumerate() {
        match match_path(line) {
            Some(path) => {
                let slot = *order.entry(path).or_insert_with(|| {
                    groups.push(Group {
                        path,
                        entries: Vec::new(),
                    });
                    groups.len() - 1
                });
                groups[slot].entries.push(Entry {
                    index,
                    line,
                    score: score(line),
                });
            }
            None => outside.push(line),
        }
    }

    let total: usize = groups.iter().map(|g| g.entries.len()).sum();
    if groups.is_empty() || total < MIN_MATCHES {
        return None;
    }

    // Most signal first, path as the tiebreak so the same payload always ranks
    // the same way regardless of how the hash map happened to order it.
    groups.sort_by(|a, b| {
        let left: f64 = a.entries.iter().map(|e| e.score).sum();
        let right: f64 = b.entries.iter().map(|e| e.score).sum();
        right
            .partial_cmp(&left)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.path.cmp(b.path))
    });

    let kept_files = opts.search_max_files.min(groups.len());
    let (ranked, cut) = groups.split_at(kept_files);

    let candidates: Vec<&str> = ranked
        .iter()
        .flat_map(|g| g.entries.iter().map(|e| e.line))
        .collect();
    let budget = adaptive_k(&candidates, 5, 30.min(candidates.len()), 1.0);

    let mut out: Vec<String> = outside.iter().map(|l| (*l).to_string()).collect();
    let mut dropped = false;

    for group in ranked {
        let entries = &group.entries;
        let share = budget as f64 * entries.len() as f64 / candidates.len() as f64;
        let allowance = (round_half_even(share) as usize).max(2);

        // The first and last hit in a file are never negotiable: together they
        // report the span of the file the search actually reached.
        let mut keep: HashSet<usize> = HashSet::from([0, entries.len() - 1]);
        let mut by_signal: Vec<usize> = (0..entries.len()).collect();
        by_signal.sort_by(|&a, &b| {
            entries[b]
                .score
                .partial_cmp(&entries[a].score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| entries[a].index.cmp(&entries[b].index))
        });
        for index in by_signal {
            if keep.len() >= allowance {
                break;
            }
            keep.insert(index);
        }

        let omitted: Vec<&str> = entries
            .iter()
            .enumerate()
            .filter(|(index, _)| !keep.contains(index))
            .map(|(_, entry)| entry.line)
            .collect();
        out.extend(
            entries
                .iter()
                .enumerate()
                .filter(|(index, _)| keep.contains(index))
                .map(|(_, entry)| entry.line.to_string()),
        );
        if !omitted.is_empty() {
            dropped = true;
            out.push(omission_marker(
                "match",
                omitted.len(),
                &join_lines(&omitted),
                refs,
                &format!(" in {}", group.path),
            ));
        }
    }

    if !cut.is_empty() {
        // Files past the budget used to be dropped with no marker at all: the
        // per-file marker above only covers hits omitted *inside* a kept file. A
        // grep over 25 files came back as 8, and an agent reading that concludes
        // the other 17 hold no matches. Whatever leaves has to be counted.
        dropped = true;
        let hidden: Vec<&str> = cut
            .iter()
            .flat_map(|g| g.entries.iter().map(|e| e.line))
            .collect();
        out.push(omission_marker(
            "match",
            hidden.len(),
            &join_lines(&hidden),
            refs,
            &format!(" across {} further files", cut.len()),
        ));
    }

    if !dropped {
        // Nothing left out, so the only difference from the input would be this
        // function's own regrouping plus the trailing newline `splitlines` ate:
        // a mutated payload, no marker, and a bogus optimization event. grep's
        // ordering is information; keep it when there is nothing to gain.
        return None;
    }

    let result = join_lines(&out);
    (chars_len(&result) < chars_len(content)).then_some(result)
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
