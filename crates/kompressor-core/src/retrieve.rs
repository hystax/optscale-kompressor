//! Reading a retained fragment back, in whole or in part.
//!
//! Retrieval is the other half of recoverable mode, and it has a cost the
//! compression side does not: whatever comes back is re-injected into the next
//! request and paid for again. A model that asks for a 28 KB fragment ten times
//! can spend more than the compression ever saved. So a retrieval can be
//! narrowed — a line window, a JSON pointer, a pattern — and whatever is not
//! narrowed is capped, with the response saying plainly that it was.

use serde::{Deserialize, Serialize};

/// Which part of a fragment the caller wants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RetrieveRange {
    /// A 1-based inclusive line window, the way an editor addresses a file.
    Lines { start: usize, end: usize },
    /// An RFC 6901 pointer into a fragment that is JSON.
    JsonPointer { pointer: String },
    /// A character window, snapped outward to character boundaries.
    Chars { start: usize, end: usize },
    /// Lines matching a literal, with surrounding context.
    Grep {
        pattern: String,
        #[serde(default = "default_context")]
        context: usize,
    },
}

fn default_context() -> usize {
    2
}

/// How a range arrived: exactly as asked for, salvaged, or not at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeParse {
    /// The caller sent one variant and it deserialized.
    Exact,
    /// The caller sent several variants; one was chosen. Carries how many were
    /// on offer, for the log line that says so.
    Salvaged { offered: usize },
    /// The caller sent one window in a shape the schema does not have, but
    /// which can mean only one thing — `{"lines": 1, "end": 60}`,
    /// `{"lines": [1, 60]}`, `{"pattern": "error"}` — and it was read as that.
    Normalized,
    /// Nothing usable. The caller gets the whole fragment, capped, and is told
    /// the narrowing failed rather than left to think it asked for everything.
    Unusable,
}

impl RangeParse {
    /// The label a response and a retrieval event carry: whether the window
    /// the caller asked for is the window it got.
    pub fn as_str(self) -> &'static str {
        match self {
            RangeParse::Exact => "exact",
            RangeParse::Salvaged { .. } => "salvaged",
            RangeParse::Normalized => "normalized",
            RangeParse::Unusable => "unusable",
        }
    }
}

/// The order a salvage prefers variants in, most specific first.
///
/// `lines` beats `chars` because a model that gives both has almost always
/// meant the line window — character offsets into a fragment it has never seen
/// whole are a guess, line numbers in a marker are not. `grep` comes last
/// because it is the only one whose cost does not shrink with the argument: a
/// pattern can match everything.
const VARIANTS: [&str; 4] = ["lines", "chars", "json_pointer", "grep"];

impl RetrieveRange {
    /// Read a range the way a model actually sends one.
    ///
    /// The strict enum is tried first and is the only path that can accept an
    /// unusual shape. What it cannot read is an object naming *several*
    /// variants at once, and that is not hypothetical: offered four optional
    /// sibling objects, a real model filled in all four —
    /// `{"lines":{"start":1,"end":80},"chars":{"start":0,"end":0},"json_pointer":{"pointer":""},"grep":{"pattern":"","context":0}}`.
    /// Externally tagged enums need exactly one key, so that deserialized to
    /// nothing and the caller fell back to the whole fragment. Across two paid
    /// benchmark runs every single retrieval came back unnarrowed for this
    /// reason, and the only record of it was a `debug!` nobody captured.
    ///
    /// So: drop the members that are plainly filler — a zero-width char window,
    /// an empty pointer, an empty pattern — and if exactly one substantive
    /// variant is left, use it. On the payload above that leaves `lines`, which
    /// is what the model meant. Only a genuinely ambiguous request falls back
    /// to `VARIANTS` order, and one with nothing substantive left is
    /// [`RangeParse::Unusable`].
    pub fn parse_loose(value: &serde_json::Value) -> (Option<RetrieveRange>, RangeParse) {
        if let Ok(range) = serde_json::from_value::<RetrieveRange>(value.clone()) {
            return (Some(range), RangeParse::Exact);
        }
        let Some(object) = value.as_object() else {
            return (None, RangeParse::Unusable);
        };
        if let Some(range) = normalize(object) {
            return (Some(range), RangeParse::Normalized);
        }
        let offered = object.len();
        let mut substantive: Vec<&str> = Vec::new();
        for name in VARIANTS {
            let Some(member) = object.get(name) else {
                continue;
            };
            if is_filler(name, member) {
                continue;
            }
            substantive.push(name);
        }
        for name in &substantive {
            let mut single = serde_json::Map::new();
            single.insert((*name).to_string(), object[*name].clone());
            if let Ok(range) =
                serde_json::from_value::<RetrieveRange>(serde_json::Value::Object(single))
            {
                return (Some(range), RangeParse::Salvaged { offered });
            }
        }
        (None, RangeParse::Unusable)
    }
}

/// Read the flat shapes a model sends when it skips the inner object.
///
/// Recorded on the 2026-11-10 Harbor run: `{"lines":1,"end":60}`, logged as
/// unusable and answered with the whole fragment. Each shape accepted here has
/// exactly one reading — one variant named, its window given as a number plus
/// a sibling `end`, a two-element array, or an `"a-b"` string; or the one
/// field of a variant (`pattern`, `pointer`) given without the variant around
/// it. Anything with two readings stays unusable: `{"lines": 60}` could be the
/// first sixty lines or line sixty, and a bare `{"start", "end"}` could count
/// lines or characters.
fn normalize(object: &serde_json::Map<String, serde_json::Value>) -> Option<RetrieveRange> {
    use serde_json::Value;
    let number = |value: &Value| value.as_u64().and_then(|n| usize::try_from(n).ok());
    let window = |value: &Value, end: Option<&Value>| -> Option<(usize, usize)> {
        match (value, end) {
            (Value::Number(_), Some(end)) => Some((number(value)?, number(end)?)),
            (Value::Array(pair), None) if pair.len() == 2 => {
                Some((number(&pair[0])?, number(&pair[1])?))
            }
            (Value::String(text), None) => {
                let (start, end) = text.split_once('-')?;
                Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
            }
            _ => None,
        }
    };
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };

    let named: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| VARIANTS.contains(key))
        .collect();
    let only = |allowed: &[&str]| object.keys().all(|key| allowed.contains(&key.as_str()));
    match named.as_slice() {
        [variant] if only(&[variant, "end"]) => {
            let member = &object[*variant];
            let end = object.get("end");
            match *variant {
                "lines" => window(member, end)
                    .filter(|(start, end)| *start >= 1 && start <= end)
                    .map(|(start, end)| RetrieveRange::Lines { start, end }),
                "chars" => window(member, end)
                    .filter(|(start, end)| start < end)
                    .map(|(start, end)| RetrieveRange::Chars { start, end }),
                "json_pointer" if end.is_none() => {
                    text(Some(member)).map(|pointer| RetrieveRange::JsonPointer { pointer })
                }
                "grep" if end.is_none() => text(Some(member)).map(|pattern| RetrieveRange::Grep {
                    pattern,
                    context: default_context(),
                }),
                _ => None,
            }
        }
        [] if only(&["pattern", "context"]) => {
            let pattern = text(object.get("pattern"))?;
            let context = match object.get("context") {
                Some(value) => number(value)?,
                None => default_context(),
            };
            Some(RetrieveRange::Grep { pattern, context })
        }
        [] if only(&["pointer"]) => {
            text(object.get("pointer")).map(|pointer| RetrieveRange::JsonPointer { pointer })
        }
        _ => None,
    }
}

/// Whether a variant is present but says nothing — the shape a model emits when
/// a schema invited it to fill a field it had no use for.
fn is_filler(name: &str, member: &serde_json::Value) -> bool {
    let get = |key: &str| member.get(key);
    match name {
        // A window that selects nothing cannot have been meant. The two
        // differ in where they start counting: `lines` is 1-based inclusive,
        // so `{1, 1}` is a real request for the first line, while `chars` is
        // 0-based half-open and `{0, 0}` is empty.
        "lines" => {
            let start = get("start").and_then(serde_json::Value::as_u64);
            let end = get("end").and_then(serde_json::Value::as_u64);
            matches!((start, end), (Some(s), Some(e)) if s == 0 || s > e)
        }
        "chars" => {
            let start = get("start").and_then(serde_json::Value::as_u64);
            let end = get("end").and_then(serde_json::Value::as_u64);
            matches!((start, end), (Some(s), Some(e)) if s >= e)
        }
        "json_pointer" => get("pointer")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty),
        "grep" => get("pattern")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty),
        _ => true,
    }
}

/// The answer to a retrieval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retrieved {
    pub content: Option<String>,
    pub found: bool,
    /// The fragment was held and its retention window has passed.
    ///
    /// Distinguished from a plain miss so an operator can tell "we let this go"
    /// from "we never had it" — the first is a retention setting to change, the
    /// second is a handle from somewhere else entirely.
    pub expired: bool,
    /// A range was applied, so `content` is part of the fragment.
    pub ranged: bool,
    pub total_lines: usize,
    pub total_chars: usize,
    /// The result was cut to the configured cap; narrow it with a range.
    pub truncated: bool,
    /// Why a range selected nothing, when one did.
    ///
    /// A narrowed retrieval that matches nothing is a *hit* — the handle
    /// resolved, the fragment is there — so [`Retrieved::miss_hint`] never
    /// fires and the caller is handed `found: true` with empty content and no
    /// idea what to do next. Measured cost: a model spent two of its four
    /// retrieval rounds on empty answers, exhausted the budget, and lost an
    /// answer it could otherwise have given. The remedy is to say which way
    /// the range missed and what to try instead.
    ///
    /// Serialized as `hint`, the same key a miss uses: both answer "what do I
    /// do now", the caller does not care which of them it got, and two names
    /// for one idea is how a client ends up handling only the case it happened
    /// to see first.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "hint")]
    pub range_hint: Option<String>,
}

impl Retrieved {
    pub fn miss() -> Retrieved {
        Retrieved {
            content: None,
            found: false,
            expired: false,
            ranged: false,
            total_lines: 0,
            total_chars: 0,
            truncated: false,
            range_hint: None,
        }
    }

    pub fn expired() -> Retrieved {
        Retrieved {
            expired: true,
            ..Retrieved::miss()
        }
    }

    /// What the model should be told when a handle does not resolve.
    ///
    /// It has to be actionable and it has to be honest: the one thing that must
    /// never happen is the model inventing the data it could not fetch.
    pub fn miss_hint(&self) -> &'static str {
        if self.expired {
            "the elided content was cached and has since expired; re-run the command or re-read \
             the file to get it again, and do not reconstruct it from memory"
        } else {
            "no such handle is held for this tenant; it may belong to another conversation. \
             Re-run the command or re-read the file rather than reconstructing the content"
        }
    }
}

/// Apply a range to a fragment and cap the result.
pub fn slice(fragment: &str, range: Option<&RetrieveRange>, max_chars: usize) -> Retrieved {
    let total_chars = fragment.chars().count();
    let total_lines = fragment.lines().count();

    let (selected, ranged) = match range {
        None => (fragment.to_string(), false),
        Some(range) => (apply(fragment, range), true),
    };

    let (content, truncated) = cap(selected, max_chars);
    // Computed here rather than by the caller because this is the only place
    // that still holds both the range and the fragment it was applied to.
    let range_hint = match range {
        Some(range) if content.is_empty() => {
            Some(empty_range_hint(range, total_lines, total_chars))
        }
        _ => None,
    };
    Retrieved {
        content: Some(content),
        found: true,
        expired: false,
        ranged,
        total_lines,
        total_chars,
        truncated,
        range_hint,
    }
}

/// What to tell a caller whose range selected nothing.
///
/// Specific to the variant, because the useful next step differs: a line
/// window that overshot wants the real line count, and a pattern that did not
/// match wants to know the match is literal rather than a regular expression —
/// which is the mistake a model makes when a plain substring fails it.
fn empty_range_hint(range: &RetrieveRange, total_lines: usize, total_chars: usize) -> String {
    match range {
        RetrieveRange::Lines { start, end } => format!(
            "lines {start}-{end} selected nothing; the fragment has {total_lines} lines. Retry \
             with a window inside that, or omit the range to get the whole fragment."
        ),
        RetrieveRange::Chars { start, end } => format!(
            "characters {start}-{end} selected nothing; the fragment has {total_chars} \
             characters. Retry with a window inside that, or omit the range."
        ),
        RetrieveRange::JsonPointer { pointer } => format!(
            "the pointer {pointer:?} resolved to nothing; the fragment may not be JSON, or that \
             path may not exist in it. Omit the range to see the fragment."
        ),
        RetrieveRange::Grep { pattern, .. } => format!(
            "nothing matched {pattern:?}; the pattern is matched literally, not as a regular \
             expression. Try a shorter literal, or omit the range."
        ),
    }
}

fn apply(fragment: &str, range: &RetrieveRange) -> String {
    match range {
        RetrieveRange::Lines { start, end } => {
            let start = (*start).max(1);
            if end < &start {
                return String::new();
            }
            fragment
                .lines()
                .skip(start - 1)
                .take(end - start + 1)
                .collect::<Vec<_>>()
                .join("\n")
        }
        RetrieveRange::Chars { start, end } => {
            if end <= start {
                return String::new();
            }
            fragment
                .chars()
                .skip(*start)
                .take(end - start)
                .collect::<String>()
        }
        RetrieveRange::JsonPointer { pointer } => {
            // A pointer into something that is not JSON is a caller mistake, not
            // a reason to hand back the whole fragment: silently widening the
            // answer is how a narrowed retrieval becomes an expensive one.
            match serde_json::from_str::<serde_json::Value>(fragment) {
                Ok(value) => match value.pointer(pointer) {
                    Some(found) => serde_json::to_string(found).unwrap_or_default(),
                    None => String::new(),
                },
                Err(_) => String::new(),
            }
        }
        RetrieveRange::Grep { pattern, context } => {
            if pattern.is_empty() {
                return String::new();
            }
            let lines: Vec<&str> = fragment.lines().collect();
            // Both ends of the context window advance monotonically. Visit
            // each selected line once, even if every line matches and every
            // window spans the entire fragment.
            let mut selected = Vec::new();
            let mut covered = 0;
            for (index, line) in lines.iter().enumerate() {
                if line.contains(pattern.as_str()) {
                    let low = index.saturating_sub(*context).max(covered);
                    // Saturating, like the lower bound beside it. `context` is
                    // an unrestricted `usize` off the wire, so `index + context`
                    // overflows on a large valid integer: a debug build panics,
                    // and a release build wraps to a `high` below `low`, which
                    // selects nothing and returns the lines *around* the match
                    // without the matching line itself. A huge context means
                    // "all of it", which is what this now gives.
                    let high = index
                        .saturating_add(*context)
                        .min(lines.len().saturating_sub(1));
                    covered = high + 1;
                    selected.extend_from_slice(&lines[low..covered]);
                    if covered == lines.len() {
                        break;
                    }
                }
            }
            selected.join("\n")
        }
    }
}

fn cap(text: String, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text, false);
    }
    let kept: String = text.chars().take(max_chars).collect();
    (kept, true)
}

#[cfg(test)]
#[path = "retrieve_tests.rs"]
mod tests;
