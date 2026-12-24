//! Every visible marker the engine can emit, and the two predicates that
//! decide whether a shrink is accounted for.
//!
//! A shrink carrying none of these markers is indistinguishable from data loss
//! by inspection, so the pipeline ships one only when [`whitespace_only`] proves
//! nothing but layout changed, or when the output declares a reversible
//! envelope. Both predicates live beside the builders so the engine and its
//! tests cannot drift apart on what counts as a marker.

use crate::refs::{RefCollector, RefId};

/// Literals that mark an elision: the `[... N <noun> omitted]` family, the
/// `[×N]` fold, the `…[+N chars]` clip, and any embedded handle.
pub const MARKERS: [&str; 4] = [" omitted", "[×", " chars]", "ref:k_"];

/// Whether `text` carries at least one omission marker.
pub fn has_marker(text: &str) -> bool {
    MARKERS.iter().any(|m| text.contains(m))
}

/// Whether the output declares a reversible columnar envelope.
///
/// Key factoring removes the repeated key names of a homogeneous collection and
/// is reversible by construction from the envelope itself, so it needs no
/// omission marker — but it is also not "layout only", so the accounted guard
/// has to recognise it explicitly or it would refuse a transform that loses
/// nothing.
pub fn has_envelope(text: &str) -> bool {
    text.contains(ENVELOPE)
}

/// What opens key factoring's columnar envelope.
const ENVELOPE: &str = "\"__cols__\"";

/// Whether `after` announces an elision that `before` did not already carry.
///
/// [`has_marker`] alone cannot answer that: the markers are plain literals, so
/// a payload that already contains `[... 3 lines omitted]` — an agent reading
/// this project's own documentation, a log that quotes a marker, or a payload
/// written to spoof one — satisfies it before any compressor runs. A compressor
/// that then dropped lines *without* announcing them would pass the "every
/// shrink is accounted for" guard on the strength of a marker it did not write.
/// Headroom's adversarial grid (`evals/adversarial_grid.py`) probes exactly this
/// class of input.
///
/// A marker counts as new when either
///
/// - some marker literal occurs more often in `after` than in `before`, or
/// - a line of `after` carries a marker and is not a line of `before`.
///
/// The second rule is what keeps a legitimate compression of marker-bearing
/// input accepted: one that folds three quoted markers away behind a fresh
/// `[... 3 log lines omitted [ref:k_…]]` lowers the literal count while writing
/// a line the input never had.
pub fn announces_new_marker(before: &str, after: &str) -> bool {
    if !has_marker(after) {
        return false;
    }
    if !has_marker(before) {
        return true;
    }
    if MARKERS
        .iter()
        .any(|m| after.matches(m).count() > before.matches(m).count())
    {
        return true;
    }
    let seen: std::collections::HashSet<&str> = before.lines().collect();
    after
        .lines()
        .any(|line| has_marker(line) && !seen.contains(line))
}

/// Whether `after` declares a columnar envelope `before` did not already hold.
///
/// The same reasoning as [`announces_new_marker`]: an input that already
/// carries `"__cols__"` must not let an unrelated shrink pass as factoring.
pub fn declares_new_envelope(before: &str, after: &str) -> bool {
    has_envelope(after) && after.matches(ENVELOPE).count() > before.matches(ENVELOPE).count()
}

/// Whether `after` differs from `before` in layout alone.
///
/// This has to be exact rather than approximate, because a JSON round-trip can
/// silently rewrite numeric literals — `1e5` becoming `100000.0` — and that loss
/// looks identical to harmless re-indentation from the outside.
///
/// Whitespace is dropped entirely rather than tokenised: re-indenting a JSON
/// block joins tokens (`"a": 1` to `"a":1`), so a token-list comparison would
/// reject the very case this exists to allow. The trade is that deleting a space
/// *inside* prose would slip through; no compressor does that, and every one of
/// them works line-wise.
pub fn whitespace_only(before: &str, after: &str) -> bool {
    let a = before.chars().filter(|c| !c.is_whitespace());
    let b = after.chars().filter(|c| !c.is_whitespace());
    a.eq(b)
}

/// Plural noun for an omission marker, keyed by the eliding site.
fn noun_for(kind: &str) -> &str {
    match kind {
        "match" => "matches",
        "log" => "log lines",
        "diff" => "diff lines",
        "row" => "rows",
        "entry" => "entries",
        "code" => "body lines",
        "config" => "comment/blank lines",
        other => other,
    }
}

/// One visible omission marker, with its exact hidden bytes retained.
///
/// `[... 412 matches omitted [ref:k_AbC123] in src/app.rs]`
pub fn omission_marker(
    kind: &str,
    count: usize,
    fragment: &str,
    refs: &mut RefCollector,
    suffix: &str,
) -> String {
    let handle = match refs.stash(fragment) {
        Some(id) => format!(" [ref:{id}]"),
        None => String::new(),
    };
    format!("[... {count} {} omitted{handle}{suffix}]", noun_for(kind))
}

/// The tail embedded inside an existing bracket, as the string clip does:
/// `…[+1840 chars ref:k_DeF456]`.
/// Cut `text` down to `limit` characters, announcing the tail.
///
/// The marker is `…[+N chars ref:k_…]`, the same shape a clipped JSON string
/// field carries, because a reader should not have to learn two spellings for
/// "the rest of this is behind a handle".
///
/// The cut backs up to a line break or a space rather than landing mid-token —
/// but only as far as halfway, because past that the clip gives away more than
/// it saves, and ending at the limit beats keeping a sliver.
pub fn clip_to(text: &str, limit: usize, refs: &mut RefCollector) -> String {
    use crate::text::{byte_offset_of_char, char_prefix, chars_len};

    if chars_len(text) <= limit {
        return text.to_string();
    }
    let window = char_prefix(text, limit);
    let half = limit / 2;
    let boundary = |c: char| window.rfind(c).map(|byte| chars_len(&window[..byte]));
    let cut = match boundary('\n').filter(|&index| index >= half) {
        Some(index) => index + 1,
        None => match boundary(' ').filter(|&index| index >= half) {
            Some(index) => index + 1,
            None => limit,
        },
    };
    let (head, elided) = text.split_at(byte_offset_of_char(text, cut));
    format!(
        "{head}…[+{} chars{}]",
        chars_len(elided),
        ref_tag(refs, elided)
    )
}

pub fn ref_tag(refs: &mut RefCollector, fragment: &str) -> String {
    match refs.stash(fragment) {
        Some(id) => format!(" ref:{id}"),
        None => String::new(),
    }
}

/// The `[×37 ref:k_…]` suffix a folded log line carries.
///
/// `folded` is what the fold removed — the 2nd..Nth occurrences — and `kept` is
/// the one line left standing in their place.
///
/// # Why most folds carry no handle
///
/// When every folded-away line is byte-identical to the one kept, the count
/// *is* the fragment: `line [×4]` reconstructs to four copies of `line` and
/// nothing else, so a handle adds a second way to say the same thing. It is not
/// free to add. In one measured run **241 of 275 stored fragments** were such
/// repeats, holding 15,639 bytes for content the marker already carried, and
/// they made up 88% of every marker the model saw — averaging 64 bytes behind
/// each, 158 of them a single duplicate line. Retrieval across that run was
/// zero. A model that spends a round trip on two of those has learned the right
/// lesson about markers, and it is the wrong lesson.
///
/// So the handle is minted only when the fold really did drop something the
/// count cannot give back: lines that share a template but differ in their
/// values, which is the case the handle exists for. `always_handle`
/// (`fold_handles_identical_repeats`) restores the older behaviour for a caller
/// that wants one fetchable fragment per elision whatever it holds.
///
/// # Why this can refuse
///
/// `None` means "do not fold this group". It is returned when the fold would
/// drop lines the count cannot reconstruct *and* no fragment was stored to
/// hold them — whether because the store refused an oversized one or because
/// the mode retains nothing at all. That is the only combination where a
/// marker would be a lie rather than a summary. The caller keeps every
/// occurrence instead.
pub fn fold_suffix(
    kept: &str,
    folded: &[&str],
    refs: &mut RefCollector,
    always_handle: bool,
    marks_variants: bool,
) -> Option<String> {
    use crate::text::join_lines;

    let count = folded.len() + 1;
    let identical = folded.iter().all(|line| *line == kept);
    let bare = || Some(format!(" [×{count}]"));

    if identical && !always_handle {
        return bare();
    }
    match refs.stash(&join_lines(folded)) {
        // A repeat and a group of variants reach this line by different roads
        // and must not arrive wearing the same marker. `[×N ref:…]` is
        // documented to the model as "a line that repeated", so a model that
        // reads it over lines which merely *shared a template* is told the
        // handle holds more of what it can already see, and has no reason to
        // fetch it. Measured on eight distinct attachment headings folded to
        // `## warmup_1.py … [×8 ref:…]`: the differing seven were retained and
        // retrievable, and the task still lost the instruction to read them.
        //
        // The distinction is already computed. Saying it costs one word and
        // borrows the vocabulary §7.4 uses when no fragment exists at all.
        Some(id) if identical || !marks_variants => Some(format!(" [×{count} ref:{id}]")),
        Some(id) => Some(format!(" [×{count} similar ref:{id}]")),
        // Identical repeats reconstruct from the count whether or not a
        // fragment could be stored, so the opt-in degrades rather than refuses.
        None if identical => {
            // Refused for size, but the count alone reconstructs these lines,
            // so nothing unfetchable ships and the refusal is retracted.
            refs.forgive_oversized();
            bare()
        }
        // Nothing was stored and the lines were not the same bytes, so a bare
        // `[×N]` here would assert a repeat that did not happen. That is the
        // one thing this must never do. Measured at the default 65,536, a
        // payload of 4,000 lines differing only in a number came back as one
        // line and `[×3980]`, a line that occurs exactly *once* in the input,
        // with 3,979 distinct lines destroyed.
        //
        // A mode that retains nothing by design was never going to have a
        // fragment here, and that is not an anomaly — it is the contract. The
        // removal is real and describable, so it is described, in the omission
        // vocabulary the engine already uses everywhere else. Declining
        // instead would be honest but needlessly expensive: measured over the
        // shipped corpus it costs 4.02pp of aggressive coverage against the
        // 0.16pp this costs.
        None if !refs.is_enabled() => Some(format!(" [... {} similar lines omitted]", count - 1)),
        // The store *refused* a fragment the mode promised to keep — it is
        // over `max_ref_bytes`. That is a broken promise rather than a
        // contract, so this declines rather than papering over it, and the
        // caller keeps every occurrence.
        //
        // Having declined, the refusal is retracted: every occurrence is still
        // in the output, so there is no unfetchable marker for the pipeline's
        // guard to protect anyone from, and leaving the count raised discards
        // the groups that folded cleanly alongside this one.
        None => {
            refs.forgive_oversized();
            None
        }
    }
}

/// Announce the lines the redraw fold resolved.
///
/// Its own builder rather than [`omission_marker`] because nothing was elided
/// from between the lines: each counted line is still present, holding what the
/// terminal was showing once its carriage returns had been applied. The handle
/// returns those lines with every overwritten frame intact.
pub fn redraw_marker(count: usize, id: Option<RefId>) -> String {
    let handle = match id {
        Some(id) => format!(" [ref:{id}]"),
        None => String::new(),
    };
    let noun = if count == 1 { "line" } else { "lines" };
    format!("[... {count} overwritten progress {noun} resolved{handle}]")
}

/// The comment a code body elision leaves behind.
pub fn code_marker(
    symbol: &str,
    count: usize,
    fragment: &str,
    refs: &mut RefCollector,
    comment: &str,
) -> String {
    let handle = match refs.stash(fragment) {
        Some(id) => format!("; retrieve: ref:{id}"),
        None => String::new(),
    };
    format!("{comment} [... {count} body lines omitted from {symbol}{handle}]")
}

/// The replacement for a file Read a later edit invalidated.
pub fn stale_read_marker(path: &str, content: &str, refs: &mut RefCollector) -> String {
    let inner = omission_marker("read", 1, content, refs, "");
    format!("[Read content stale: {path} {inner}]")
}

/// What a read becomes when a later read of the same file contains it.
///
/// It says where the content is now, because the model may otherwise fetch the
/// handle for bytes that are already on screen further down. The handle is
/// kept all the same: the file can have changed outside the conversation, and
/// then the two reads are not the same text.
pub fn superseded_read_marker(path: &str, content: &str, refs: &mut RefCollector) -> String {
    let inner = omission_marker("read", 1, content, refs, "");
    format!("[Read superseded: {path} was read again later in this conversation {inner}]")
}

#[cfg(test)]
#[path = "markers_tests.rs"]
mod tests;
