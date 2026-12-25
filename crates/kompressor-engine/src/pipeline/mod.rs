//! Routing, arbitration, and the guards every compression has to pass.
//!
//! The compressors are independent and none of them can opt out of the
//! invariants, because the invariants are enforced here instead of in each of
//! them. Two decisions live at this level and nowhere else:
//!
//! * **which reading of a payload wins.** A heterogeneous body has more than one
//!   defensible interpretation and they are not ordered by quality, so the
//!   candidates are computed and compared rather than ranked in advance.
//! * **whether a shrink is allowed to ship.** Output that is shorter has to say
//!   what it removed. A rewrite that is neither marked nor provably
//!   layout-preserving is refused and the original returned.

mod arbitrate;
mod gutter;
mod whole;

use std::borrow::Cow;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::detect::detect_result;
use crate::markers::redraw_marker;
use crate::mixed::{crush_mixed, has_mixed_content};
use crate::options::EngineOptions;
use crate::redraw::collapse_redraws;
use crate::refs::RefCollector;
use crate::text::chars_len;
use crate::types::{Context, ForcedType, Kind, Mode};

use self::arbitrate::{accounted, clip_overlong};
use self::gutter::lift_gutter;
use self::whole::{SEGMENTER_MIN_SAVING, route_whole};

pub(crate) use arbitrate::{
    arbitrate_config, arbitrate_text, clip_after_win, fold_reversibly, mostly_repeated_lines,
};

/// A layout-only rewrite below this share of the payload is not worth shipping:
/// it changes bytes the provider prompt cache is holding, and records a
/// compression that removed no information. Measured against a real agent
/// envelope, reserialization there won 0.27%.
const MIN_REFORMAT_GAIN: f32 = 0.02;

/// Terminal redraws below this many characters cannot pay for the marker that
/// accounts for them, and trying costs a second pass over the whole payload. Set
/// from the marker's own width plus slack: of 303 corpus candidates the split was
/// 182 wins to 121 losses without it, and the losses were all marker-sized.
const MIN_REDRAW_CHARS: usize = 128;

/// Compress one message body.
///
/// Returns the new content and the type that claimed it; `None` for the type
/// means the body was left untouched, and in that case the returned content is
/// the input byte for byte.
///
/// `applied` collects the constituent types actually compressed, so a caller can
/// unfold one heterogeneous message into the real types it contained instead of
/// reporting the opaque `mixed`.
pub fn compress_content<'a>(
    content: &'a str,
    role: &str,
    opts: &EngineOptions,
    forced: Option<ForcedType>,
    refs: &mut RefCollector,
    ctx: &Context,
    applied: &mut Vec<Kind>,
) -> (Cow<'a, str>, Option<Kind>) {
    let oversized_before = refs.oversized_attempts();
    let mark = refs.mark();
    let applied_before = applied.len();
    // A line-number column has to come off before anything else looks at the
    // payload, because it is what stops everything else from recognising it.
    // Skipped under a forced type — the caller has already said what this is —
    // and below the size gate, where the engine's answer is to leave it alone.
    let result = if opts.enable_line_gutter
        && forced.is_none()
        && chars_len(content) >= opts.min_compress_chars
    {
        match lift_gutter(content, role, opts, refs, ctx, applied) {
            Some((out, kind)) => (Cow::Owned(out), Some(kind)),
            None => compress_framed(content, role, opts, forced, refs, ctx, applied),
        }
    } else {
        compress_framed(content, role, opts, forced, refs, ctx, applied)
    };
    if refs.is_enabled() && refs.oversized_attempts() != oversized_before {
        refs.rollback(mark);
        applied.truncate(applied_before);
        return (Cow::Borrowed(content), None);
    }
    if refs.is_enabled()
        && result.1.is_some()
        && chars_len(content).saturating_sub(chars_len(&result.0)) < opts.min_elision_saving_chars
        && !crate::refs::refs_in(&result.0).is_empty()
    {
        // Worth less than the fetch it invites: see `min_elision_saving_chars`.
        refs.rollback(mark);
        refs.note_gated();
        applied.truncate(applied_before);
        // A handle-free fold invites no fetch, so the gate has nothing against
        // it: it is what this payload can still have.
        return fold_reversibly(content, (Cow::Borrowed(content), None), opts, applied);
    }
    result
}

/// Compress a payload whose line-number column, if it had one, is already off.
fn compress_framed<'a>(
    content: &'a str,
    role: &str,
    opts: &EngineOptions,
    forced: Option<ForcedType>,
    refs: &mut RefCollector,
    ctx: &Context,
    applied: &mut Vec<Kind>,
) -> (Cow<'a, str>, Option<Kind>) {
    // The redraw fold is arbitrated, not applied. It costs one marker, which on
    // 121 of 303 corpus payloads was more than the frames it removed, and
    // resolving can also change routing — so both answers are computed and the
    // smaller wins, the same shape as the diagnostic-echo decision inside the
    // log compressor.
    //
    // It is skipped without a collector, because a marker whose handle has
    // nowhere to be stored is not a trade worth making; in lossless mode, which
    // keeps every byte it was given; under a forced type, which is the caller
    // saying it already knows what this is; and below the size gate, where the
    // engine's answer is "leave it alone" and that has to include this.
    if !refs.is_enabled()
        || !opts.enable_redraw_fold
        || forced.is_some()
        || opts.mode == Mode::Lossless
        || chars_len(content) < opts.min_compress_chars
    {
        return route(content, role, opts, forced, refs, ctx, applied);
    }

    let Some((collapsed, frames)) = collapse_redraws(content) else {
        return route(content, role, opts, forced, refs, ctx, applied);
    };
    // What the fold actually removes, not how long the lines carrying it were: a
    // 200-character line that resolves to 190 pays for no marker at all. This is
    // also the cheap exit for the common case of a stray carriage return.
    if chars_len(content).saturating_sub(chars_len(&collapsed)) < MIN_REDRAW_CHARS {
        return route(content, role, opts, forced, refs, ctx, applied);
    }

    let mark = refs.mark();
    let mut plain_types = Vec::new();
    let (plain, plain_kind) = route(content, role, opts, forced, refs, ctx, &mut plain_types);
    let plain = plain.into_owned();
    let plain_shelved = refs.shelve(mark);

    let mut folded_types = Vec::new();
    let (folded, folded_kind) = route(&collapsed, role, opts, forced, refs, ctx, &mut folded_types);
    let mut folded = folded.into_owned();
    let handle = refs.stash(&frames.join("\n"));
    // When the frames are most of the payload, the plain reading is a reading
    // of the frames: a meter's hundreds of `Progress: n%` "lines" decide what
    // the payload is detected as and which lines a scorer keeps, and the lines
    // around the meter go behind its omission. On the 2026-12-16 path-tracing
    // runs that reading came out a few hundred characters shorter than the fold
    // and shipped without the listing, the error and the header the agent ran
    // the command for, in all three trials. Size decides only while the frames
    // are the minority, which is where the marker's cost is what's in question.
    // Not without a handle: a fold whose frames could not be stored is an
    // elision with nothing behind it.
    let frames_dominate = handle.is_some()
        && chars_len(content).saturating_sub(chars_len(&collapsed)) * 2 >= chars_len(content);
    if !folded.ends_with('\n') {
        folded.push('\n');
    }
    folded.push_str(&redraw_marker(frames.len(), handle));
    folded.push('\n');

    if frames_dominate || chars_len(&folded) < chars_len(&plain) {
        applied.extend(folded_types);
        // The payload is whatever it was; the fold is an extra saving on it, not
        // a new kind of content, so the reported type stays as it was.
        let kind =
            folded_kind.unwrap_or_else(|| detect_result(content, role, opts).content_type.kind());
        return (Cow::Owned(folded), Some(kind));
    }

    refs.reinstate(mark, &plain_shelved);
    applied.extend(plain_types);
    match plain_kind {
        Some(kind) => (Cow::Owned(plain), Some(kind)),
        None => (Cow::Borrowed(content), None),
    }
}

/// Route one body, arbitrating between the segmenter and whole-message routing.
///
/// A heterogeneous body has two readings and they are not ordered by quality.
/// The segmenter compresses the structured spans it recognises and leaves every
/// other byte alone; whole-message routing asks what the payload *is* and hands
/// all of it to one compressor. Which reading is better is a property of the
/// payload: a build log with one grep block in it is a log, and taking the grep
/// block out of it saves a few hundred bytes where the log compressor saves 97%.
///
/// Preferring the segmenter on any shrink at all — which is what this used to do
/// — cost 1,535,678 characters over the replay corpus, and lost on 682 of 960
/// mixed payloads. The worst single case was a 40,222-character log where the
/// segmenter saved 306 bytes and the log compressor would have left 1,385.
///
/// Asking instead for "whichever result is shorter" is the obvious repair and it
/// is also wrong. Shorter is what a *blunter* compressor produces: handed a log
/// with a grep block and one sentence of prose, the listing compressor reads the
/// whole payload as a single listing, keeps five entries and elides everything
/// between — the prose included. Length cannot separate the candidates, because
/// they differ in *what* they discard. So the question asked is about the
/// segmenter alone: did it earn the payload?
fn route<'a>(
    content: &'a str,
    role: &str,
    opts: &EngineOptions,
    forced: Option<ForcedType>,
    refs: &mut RefCollector,
    ctx: &Context,
    applied: &mut Vec<Kind>,
) -> (Cow<'a, str>, Option<Kind>) {
    if forced.is_none() && chars_len(content) < opts.min_compress_chars {
        return (Cow::Borrowed(content), None);
    }

    let mut mixed_candidate: Option<(String, Kind, Vec<Kind>, RefCollector)> = None;
    if forced.is_none() && opts.enable_mixed_content && has_mixed_content(content, opts) {
        let mut scratch = refs.scratch();
        if let Some((out, subtypes)) = guarded(|| crush_mixed(content, opts, ctx, &mut scratch))
            && chars_len(&out) < chars_len(content)
            // …and the same disqualification, stated once for both readings.
            && scratch.oversized_attempts() == 0
        {
            let mut types = Vec::new();
            if let Some((checked, kind)) = accounted(content, out, Kind::Mixed, opts, &mut types) {
                types.extend(subtypes);
                let earned = (chars_len(content) - chars_len(&checked)) as f32
                    / chars_len(content).max(1) as f32
                    >= SEGMENTER_MIN_SAVING;
                if earned {
                    // Settled, and the second reading is not computed at all,
                    // so a payload the segmenter handles well costs exactly
                    // what it did before. Only the ones it barely touched pay
                    // for two routes.
                    refs.adopt(scratch);
                    applied.extend(types);
                    return (Cow::Owned(checked), Some(kind));
                }
                mixed_candidate = Some((checked, kind, types, scratch));
            }
        }
    }

    let mut whole_scratch = refs.scratch();
    let mut whole_types = Vec::new();
    let whole = route_whole(
        content,
        role,
        opts,
        forced,
        &mut whole_scratch,
        ctx,
        &mut whole_types,
    );
    // A reading that could not retain what it elided is not a candidate.
    //
    // Its output is short — the elision happened, only the fragment behind it
    // was refused — so it wins the size comparison below, is adopted, and then
    // trips the caller's oversized guard, which discards *everything* including
    // the reading that was shippable. Measured: a 1.1 MB payload whose uniform
    // body exceeded `max_ref_bytes` returned byte-for-byte at 0.00%, throwing
    // away a segmented reading that had already removed 21 KB of it.
    //
    // This is the arbitration-level twin of the refusal count `Mark` restores
    // on rollback, and it exists for the same reason: a candidate that cannot
    // ship must not veto the one that can.
    let whole = whole.filter(|_| whole_scratch.oversized_attempts() == 0);
    // A reading that is dropped — disqualified here, or beaten below — takes
    // its refusals with it unless they are carried across; they are the only
    // account of why this payload compressed less than it could have. A reading
    // that is *adopted* brings its own count, so absorbing it up front as well
    // reported every refusal twice.

    let routed = match (mixed_candidate, whole) {
        (Some((mixed_out, mixed_kind, mixed_types, mixed_refs)), whole) => {
            let whole_is_better = whole
                .as_ref()
                .is_some_and(|(out, _)| chars_len(out) <= chars_len(&mixed_out));
            if whole_is_better {
                let (out, kind) = whole.expect("checked above");
                refs.adopt(whole_scratch);
                applied.extend(whole_types);
                let out = clip_after_win(out, kind, opts, refs);
                (Cow::Owned(out), Some(kind))
            } else {
                refs.absorb_oversized_refusals(&whole_scratch);
                refs.adopt(mixed_refs);
                applied.extend(mixed_types);
                let out = clip_after_win(mixed_out, mixed_kind, opts, refs);
                (Cow::Owned(out), Some(mixed_kind))
            }
        }
        (None, Some((out, kind))) => {
            refs.adopt(whole_scratch);
            applied.extend(whole_types);
            let out = clip_after_win(out, kind, opts, refs);
            (Cow::Owned(out), Some(kind))
        }
        // Nothing understood this payload. Before giving up, check whether it is
        // one of the ones that defeats every compressor by construction: content
        // inside a single enormous line, which a line-oriented compressor can
        // neither fold nor select from. See `crate::longline` for why this runs
        // here and nowhere earlier.
        (None, None) => {
            refs.absorb_oversized_refusals(&whole_scratch);
            match clip_overlong(content, opts, refs, applied) {
                Some((out, kind)) => (Cow::Owned(out), Some(kind)),
                None => (Cow::Borrowed(content), None),
            }
        }
    };
    fold_reversibly(content, routed, opts, applied)
}

fn guarded<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!("compressor panicked; payload left uncompressed");
            None
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fold_fallback_tests;

#[cfg(all(test, feature = "code-aware"))]
mod lead_in_tests;

#[cfg(test)]
mod longline_tests;

#[cfg(test)]
mod gutter_tests;
