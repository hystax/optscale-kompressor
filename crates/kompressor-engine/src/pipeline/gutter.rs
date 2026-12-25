//! Compressing what is behind a line-number gutter.

use super::arbitrate::{accounted, shrank};
use super::compress_framed;
use crate::detect::detect_result;
use crate::gutter::split_line_gutter;
use crate::options::EngineOptions;
use crate::preamble::split_harness_preamble;
use crate::refs::RefCollector;
use crate::text::chars_len;
use crate::types::{ContentType, Context, Kind};

/// Lift a line-number column off `content`, compress what is underneath, and
/// number the surviving lines again.
///
/// **Arbitrated, not applied** — the same shape as the redraw fold above, and
/// for the same reason. Stripping the column is not free: it changes what the
/// payload is classified as, and on a payload that was already routing well
/// that is a change for the worse. `grep -n` output is the case that proves it.
/// The search compressor reads `file:line:match` natively and scores matches
/// against each other; lift the numbers off first and the same payload reads as
/// plain text. Applying the lift unconditionally cost 1.45pp of corpus coverage
/// while *raising* the claimed share — more payloads taken, each handled worse,
/// which is exactly the signature of a transform that is winning arguments it
/// should be losing.
///
/// So both readings are computed and the shorter ships. Only payloads that
/// actually carry a column pay for the second pass.
///
/// Returns `None` — having rolled back anything the inner pass retained —
/// whenever the detour did not earn itself: no column, nothing claimed the body,
/// the plain reading was at least as good, the numbers cost more than the
/// compression saved, or the result could not satisfy the accounting guard.
pub(super) fn lift_gutter(
    content: &str,
    role: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
    ctx: &Context,
    applied: &mut Vec<Kind>,
) -> Option<(String, Kind)> {
    // The harness frame sits *above* the numbering and is not part of it, so it
    // is held out here rather than confusing the column check below.
    let (preamble, body) = split_harness_preamble(content);
    let gutter = split_line_gutter(body)?;
    // A count cannot restore the distinct prefixes on identical lines.
    // Only use a layout that carries every number and proves the round trip.
    if opts.declines_as_lossless() {
        if !opts.enable_reversible_folds {
            return None;
        }
        let grouped = crate::reversible::group_numbered(body, opts.keep_tail_lines)?;
        let out = format!("{preamble}{grouped}");
        if !shrank(content, &out, opts) || !crate::reversible::unfolds_to(content, &out) {
            return None;
        }
        applied.push(Kind::Reformat);
        return Some((out, Kind::Reformat));
    }

    let inner_opts = options_under_the_lift(opts);

    let mark = refs.mark();
    let mut inner_types = Vec::new();
    let (out, kind) = compress_framed(
        &gutter.body,
        role,
        &inner_opts,
        None,
        refs,
        ctx,
        &mut inner_types,
    );
    // Nothing claimed the stripped body, so the column was not what was in the
    // way and there is nothing to put back.
    let Some(kind) = kind else {
        refs.rollback(mark);
        return None;
    };

    let restored = format!("{preamble}{}", gutter.reattach(&out));

    // What the payload compresses to with its column left on. Computed second so
    // that a body nothing claimed costs nothing beyond the split above.
    let mut plain_scratch = refs.scratch();
    let mut plain_types = Vec::new();
    let (plain, plain_kind) = compress_framed(
        content,
        role,
        opts,
        None,
        &mut plain_scratch,
        ctx,
        &mut plain_types,
    );
    // Smaller wins, with one exception: a row sampler must not outbid the code
    // compressor on source.
    //
    // Both results are retrievable — a listing's omission marker carries a
    // handle just as an elided body does — so size looks like the only axis
    // and for most types it is. It is not for code. The lifted result keeps
    // every signature and elides the bodies; the column-on result keeps the
    // head and tail of the file and drops the middle. An agent reading source
    // needs the signatures, and the one it can act on is worth more than the
    // one that is 7 KB smaller.
    //
    // Measured on a 400-line Rust file numbered `cat -n` style: lifted and
    // compressed as code came to ~13 KB against 5,491 bytes as a listing, so
    // size chose the sampler every time and `Read` output — which is how
    // Claude Code delivers every file it opens — was routed to row-dropping.
    // This costs ratio, deliberately, and it is the kind of trade that needle
    // retention (§19) exists to arbitrate properly once it is built.
    // Keyed on what the *stripped body* is, not on the kinds either side
    // reports. Two earlier attempts keyed on `plain_kind` and both failed:
    // naming `Listing | Tabular | Mixed` missed the text fold, and the broader
    // rule missed that a row-sampled result still reports `SourceCode` when the
    // numbered copy was detected as source — the kind says what the payload
    // was, never how it was reduced. The body's own type says it plainly.
    let body_is_code = matches!(
        detect_result(&gutter.body, role, opts).content_type,
        ContentType::SourceCode
    );
    if let Some(plain_kind) = plain_kind
        .filter(|_| !body_is_code)
        .filter(|_| chars_len(&plain) <= chars_len(&restored))
    {
        let plain = plain.into_owned();
        refs.rollback(mark);
        refs.adopt(plain_scratch);
        applied.extend(plain_types);
        return Some((plain, plain_kind));
    }
    drop(plain);
    drop(plain_scratch);

    let mut types = Vec::new();
    match accounted(content, restored, kind, opts, &mut types) {
        // `accounted` enforces that a shrink is explained; this enforces that
        // there *is* one. Re-attachment adds the column back to every surviving
        // line, so a compressor that saved less than the column costs comes out
        // no smaller, and shipping it would rewrite cached bytes for nothing.
        Some((checked, kind)) if chars_len(&checked) < chars_len(content) => {
            applied.extend(inner_types);
            applied.extend(types);
            Some((checked, kind))
        }
        _ => {
            refs.rollback(mark);
            None
        }
    }
}

/// The options the body is compressed under while its column is off.
fn options_under_the_lift(opts: &EngineOptions) -> EngineOptions {
    let mut inner_opts = opts.clone();
    inner_opts.enable_line_gutter = false;
    // The numbers are put back on the lines that survive, which a regrouped
    // layout no longer lines up with.
    inner_opts.enable_reversible_folds = false;
    // The body is a file the agent read by line number, and the segmenter is
    // not for those (`mixed::has_mixed_content` refuses the numbered form for
    // the same reason). With the column off it no longer looks numbered, so
    // the refusal has to be carried in here: a README read this way had the
    // list inside it sampled down to 70 entries omitted.
    inner_opts.enable_mixed_content = false;
    // Two lines that are byte-identical *once the column is off* were not
    // identical in the payload — their numbers differed, which is the whole
    // point of a line number. A bare `[×N]` says "this exact line, N times",
    // and against the original that is false: measured on a 43-line ASCII
    // render whose rows read ` 358|`, ` 359|`, … the engine emitted one
    // unnumbered row and `[×5]`, and rows 359 to 362 were gone with nothing
    // pointing at them. So inside the lift every fold mints a handle, and the
    // occurrences stay fetchable instead of being asserted away.
    //
    // It is applied to every fold under the lift rather than only to the ones
    // that would lie, because under a lift they all do: the gutter check
    // requires the numbers to *increase*, so two lines that are identical once
    // the column is off were necessarily different with it on. Checked against
    // the shipped corpus, on the one payload this costs anything: 288 of its
    // 294 lines carry a number and not one long line repeats verbatim, so all
    // 26 of its folds were claiming repeats the payload does not contain.
    //
    // The price is recorded rather than absorbed: `html` 66.54% -> 65.69% over
    // 5 payloads and corpus coverage 70.0766% -> 70.0385%, which is 494
    // characters of handle on that single payload. `fixtures/baseline.json`
    // was re-recorded for it.
    inner_opts.fold_handles_identical_repeats = true;
    inner_opts
}
