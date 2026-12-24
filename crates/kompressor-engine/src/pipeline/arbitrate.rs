//! Choosing between two forms of one payload.

use std::borrow::Cow;

use super::{MIN_REFORMAT_GAIN, guarded};
use crate::logs::{Identity, crush_log, fold_log};
use crate::markers::{announces_new_marker, declares_new_envelope, whitespace_only};
use crate::options::{EngineOptions, TokenGuard};
use crate::refs::{Mark, RefCollector};
use crate::text::chars_len;
use crate::tokens::estimate_tokens;
use crate::types::{Context, Kind, Mode};

/// Too few lines for repetition to mean anything.
const MIN_REPEATED_LINES: usize = 5;
/// Share of distinct lines below which duplicate folding is the right answer,
/// whatever the payload was classified as. Same value the listing detector uses
/// to refuse a block of repeated lines.
const MAX_DISTINCT_FOR_FOLD: f32 = 0.6;

/// Apply a handle-free reversible fold (`crate::reversible`) to whatever the
/// route produced, when it makes the result shorter.
///
/// On a compressed result it folds the lines the compressor kept; on an
/// untouched payload it is the whole compression, and it has to pass the same
/// accounting guard as any other candidate — which it does by round-tripping.
pub(crate) fn fold_reversibly<'a>(
    content: &'a str,
    routed: (Cow<'a, str>, Option<Kind>),
    opts: &EngineOptions,
    applied: &mut Vec<Kind>,
) -> (Cow<'a, str>, Option<Kind>) {
    if !opts.enable_reversible_folds {
        return routed;
    }
    let (out, kind) = routed;
    // Only what was read as search output, or what nothing claimed: a log, a
    // diff or a listing that happens to carry `path:line:` prefixes was read as
    // that, and regrouping it would change what it looks like to the reader.
    if !matches!(kind, None | Some(Kind::Search)) {
        return (out, kind);
    }
    let Some(folded) = guarded(|| crate::reversible::heading_search(&out)) else {
        return (out, kind);
    };
    if !shrank(&out, &folded, opts) {
        return (out, kind);
    }
    match kind {
        Some(kind) => {
            applied.push(Kind::Reformat);
            (Cow::Owned(folded), Some(kind))
        }
        None => {
            let mut types = Vec::new();
            match accounted(content, folded, Kind::Search, opts, &mut types) {
                Some((checked, kind)) => {
                    applied.extend(types);
                    (Cow::Owned(checked), Some(kind))
                }
                None => (out, None),
            }
        }
    }
}

/// Clip the opaque over-long lines a winning compressor kept.
///
/// Only for the line-selecting routes, whose kept lines are verbatim input:
/// source code must still parse, a diff must still read as a patch, a table's
/// rows are its cells, and JSON clips its own string fields. Mixed output can
/// contain all of these, so it must keep clipping scoped to typed spans.
/// Anything the clip could not retain in `recoverable` mode is rolled back,
/// so it never leaves a marker with nothing behind it.
pub(crate) fn clip_after_win(
    out: String,
    kind: Kind,
    opts: &EngineOptions,
    refs: &mut RefCollector,
) -> String {
    if !matches!(kind, Kind::Log | Kind::Search | Kind::Text | Kind::Listing) {
        return out;
    }
    let mark = refs.mark();
    let refused_before = refs.oversized_attempts();
    match guarded(|| crate::longline::clip_kept_lines(&out, opts, refs)) {
        Some(clipped)
            if refs.oversized_attempts() == refused_before && shrank(&out, &clipped, opts) =>
        {
            clipped
        }
        _ => {
            refs.rollback(mark);
            out
        }
    }
}

/// The last-resort clip, guarded exactly like every other candidate.
pub(super) fn clip_overlong(
    content: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
    applied: &mut Vec<Kind>,
) -> Option<(String, Kind)> {
    let mark = refs.mark();
    // `clip_long_lines` mints a handle per clipped line *before* it can know
    // whether the finished result is shorter, so a refusal leaves fragments
    // behind. Rolling back on the `None` path is what keeps them from becoming
    // orphans — a stored fragment no marker points at, which is a write nothing
    // can ever read and an invariant violation on the replay corpus.
    let Some(out) = guarded(|| crate::longline::clip_long_lines(content, opts, refs)) else {
        refs.rollback(mark);
        return None;
    };
    let mut types = Vec::new();
    match accounted(content, out, Kind::Text, opts, &mut types) {
        Some((checked, kind)) if shrank(content, &checked, opts) => {
            applied.extend(types);
            Some((checked, kind))
        }
        _ => {
            refs.rollback(mark);
            None
        }
    }
}

/// Whether a payload is mostly the same lines over and over.
///
/// The threshold mirrors the listing detector's own distinctness rule, and
/// deliberately so: that rule exists because a block of repeated lines is not a
/// listing whatever its shape, and duplicate folding serves it better than
/// sampling would. This is the same judgement applied one step later, to a
/// payload some other compressor claimed and then could not help.
/// Fold plain text, keeping whichever identity takes more.
///
/// Prose folds on byte-identical lines and nothing else — normalising its
/// numbers would merge sentences that differ only in one, and `Identity::Exact`
/// is the reading that has always been applied here. It is the wrong reading
/// for *generated* text, which is the other thing that arrives classified as
/// plain: a markdown guide of 80 near-identical fenced blocks came back at
/// 7.15% under `Exact` and 97.10% under `Values`.
///
/// So both are computed and the shorter ships. Exact runs first and wins ties,
/// which keeps prose exactly where it was — a payload whose lines repeat
/// verbatim folds the same under either identity, so the normalised reading can
/// only win where the lines actually differ, which is where it should.
///
/// `normalised` is the reading the second candidate folds by. Text that reached
/// the plain route, and source the fold fallback reaches, get
/// [`Identity::AdjacentValues`] — with [`Identity::AdjacentExact`] as the exact
/// reading — which keeps every line where it stood; any other payload already
/// shown to be mostly repeated lines gets [`Identity::Values`], since there a
/// template recurring across the whole payload is the shape being folded.
pub(crate) fn arbitrate_text(
    content: &str,
    opts: &EngineOptions,
    ctx: &Context,
    refs: &mut RefCollector,
    normalised: Identity,
) -> Option<String> {
    let mark = refs.mark();
    let exact_identity = if normalised == Identity::AdjacentValues {
        Identity::AdjacentExact
    } else {
        Identity::Exact
    };
    let exact = guarded(|| crush_log(content, opts, ctx, refs, exact_identity));
    let exact_len = exact.as_deref().map(chars_len);
    let exact_shelved = refs.shelve(mark);

    if !opts.enable_normalised_text_fold {
        refs.reinstate(mark, &exact_shelved);
        return exact;
    }
    match guarded(|| crush_log(content, opts, ctx, refs, normalised)) {
        Some(values) if exact_len.is_none_or(|e| chars_len(&values) < e) => Some(values),
        _ => {
            refs.reinstate(mark, &exact_shelved);
            exact
        }
    }
}

/// Keep whichever of the config compressor's output and a value-normalised
/// fold is smaller.
///
/// Only reached from the config route. `None` in, `None` out: a payload the
/// config compressor declined outright is already handled by the fold fallback
/// below, and adding a second path to the same place would make which one ran
/// depend on the order of two ifs.
pub(crate) fn arbitrate_config(
    content: &str,
    claimed: Option<String>,
    opts: &EngineOptions,
    ctx: &Context,
    refs: &mut RefCollector,
    mark: Mark,
) -> Option<String> {
    let claimed = claimed?;
    // Worth arbitrating only when the claim was thin. A config compressor that
    // already took a third of the payload has read it correctly, and folding it
    // as a log would trade that reading for bytes.
    if !opts.enable_fold_fallback
        || chars_len(&claimed) < (chars_len(content) as f32 * CONFIG_THIN) as usize
    {
        return Some(claimed);
    }
    let claimed_shelved = refs.shelve(mark);
    let folded = guarded(|| fold_log(content, opts, ctx, refs, Identity::Values));
    match folded {
        Some(folded) if chars_len(&folded) < chars_len(&claimed) => Some(folded),
        _ => {
            refs.reinstate(mark, &claimed_shelved);
            Some(claimed)
        }
    }
}

/// How much a config compressor has to have removed for its reading to stand
/// unchallenged. Below this the payload is offered to the fold as well.
const CONFIG_THIN: f32 = 0.70;

pub(crate) fn mostly_repeated_lines(content: &str) -> bool {
    let lines: Vec<&str> = crate::text::split_lines(content)
        .into_iter()
        .filter(|line| !crate::text::is_blank(line))
        .collect();
    if lines.len() < MIN_REPEATED_LINES {
        return false;
    }
    let distinct: std::collections::HashSet<&&str> = lines.iter().collect();
    (distinct.len() as f32 / lines.len() as f32) < MAX_DISTINCT_FOR_FOLD
}

/// Whether `out` is genuinely smaller than `content`.
///
/// Characters by default, which is what the recorded corpus baseline is
/// measured in. Under [`TokenGuard::Tokens`] the
/// estimated token count has to fall too: roughly a tenth of compressed payloads
/// lose characters without losing tokens, because compression strips cheap
/// letters and spaces while keeping expensive digits and separators, so the
/// remainder is denser than what it replaced.
pub(super) fn shrank(content: &str, out: &str, opts: &EngineOptions) -> bool {
    if chars_len(out) >= chars_len(content) {
        return false;
    }
    match opts.token_guard {
        TokenGuard::Chars => true,
        TokenGuard::Tokens => estimate_tokens(out, "") < estimate_tokens(content, ""),
    }
}

/// Gate every shrink on being accounted for.
///
/// Returns the compression when it carries a marker or declares a reversible
/// envelope, or when nothing but layout changed and that saved enough to be
/// worth the rewrite — declaring `reformat` in that case, since a marker-less
/// shrink is otherwise indistinguishable from data loss by inspection. Anything
/// else is refused.
///
/// This closes a real hole: a JSON round-trip can rewrite numeric literals, so a
/// segmenter could compact a pretty-printed block by 44% while silently changing
/// values, with no marker to show it.
pub(super) fn accounted(
    content: &str,
    out: String,
    kind: Kind,
    opts: &EngineOptions,
    applied: &mut Vec<Kind>,
) -> Option<(String, Kind)> {
    if opts.enable_reversible_folds && crate::reversible::unfolds_to(content, &out) {
        // Declared, and undone and compared: nothing was lost. Checked
        // first so that lossless, which needs no account, still reports it.
        applied.push(Kind::Reformat);
        return Some((out, kind));
    }
    // A marker or envelope the input already carried accounts for nothing: see
    // `announces_new_marker`.
    if opts.mode == Mode::Lossless || announces_new_marker(content, &out) {
        return Some((out, kind));
    }
    if declares_new_envelope(content, &out) {
        // A columnar envelope removes repeated key names and is reversible from
        // its own contents, so it needs no omission marker — but it is not
        // "layout only" either, and without this it would be refused.
        applied.push(Kind::Factored);
        return Some((out, kind));
    }
    if !whitespace_only(content, &out) {
        // Something changed that is not layout and was never signposted.
        return None;
    }
    if chars_len(content) - chars_len(&out)
        < (chars_len(content) as f32 * MIN_REFORMAT_GAIN) as usize
    {
        // Rewriting bytes for a rounding error's worth of layout costs
        // prompt-cache stability and records a compression that removed nothing.
        return None;
    }
    applied.push(Kind::Reformat);
    Some((out, kind))
}
