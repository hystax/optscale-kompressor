//! A payload that is one thing, by what it is.

use super::arbitrate::{
    accounted, arbitrate_config, arbitrate_text, mostly_repeated_lines, shrank,
};
use super::guarded;
use crate::code::crush_code;
use crate::configs::crush_config;
use crate::crusher::crush_json;
use crate::detect::{code_starts_at, detect_result, file_joins, strategy_for};
use crate::diff::crush_diff;
use crate::listing::crush_listing;
use crate::logs::{Identity, build_identity, crush_log, fold_log};
use crate::options::EngineOptions;
use crate::refs::{Mark, RefCollector};
use crate::search::crush_search;
use crate::tabular::crush_tabular;
use crate::text::chars_len;
use crate::types::{ContentType, Context, Detection, ForcedType, Kind, Strategy};

/// Below this share of the payload removed, the segmenter's claim on it is not
/// believed.
///
/// Chosen off a plateau rather than a knee: 15%, 20% and 30% cost identical
/// needle retention and land within 2% of each other on savings, so almost no
/// payload has the segmenter saving anywhere in that band and the exact value
/// does not matter. 40% starts costing retention for very little; 10% gives up a
/// third of the win.
pub(super) const SEGMENTER_MIN_SAVING: f32 = 0.20;
/// A payload on its way through one route, and where the collector is rolled
/// back to when a reading of it is discarded.
struct Routed<'a> {
    content: &'a str,
    role: &'a str,
    opts: &'a EngineOptions,
    ctx: &'a Context<'a>,
    mark: Mark,
}

/// Hand the whole body to the one compressor its detected type selects.
pub(super) fn route_whole(
    content: &str,
    role: &str,
    opts: &EngineOptions,
    forced: Option<ForcedType>,
    refs: &mut RefCollector,
    ctx: &Context,
    applied: &mut Vec<Kind>,
) -> Option<(String, Kind)> {
    let mark = refs.mark();

    // Fragments stashed below are stamped with the kind the route reports.
    match forced {
        Some(ForcedType::Json) => refs.set_kind(Kind::Json),
        Some(ForcedType::Log) => refs.set_kind(Kind::Log),
        Some(ForcedType::Text) => refs.set_kind(Kind::Text),
        Some(ForcedType::Config) => refs.set_kind(Kind::Config),
        None => {}
    }

    let payload = Routed {
        content,
        role,
        opts,
        ctx,
        mark,
    };
    let (out, kind, folded_instead) = match forced {
        Some(forced) => {
            let (out, kind) = compress_as_told(&payload, forced, refs);
            (out, kind, false)
        }
        None => compress_as_detected(&payload, refs),
    };

    let Some(out) = out else {
        refs.rollback(mark);
        return None;
    };
    if !shrank(content, &out, opts) {
        refs.rollback(mark);
        return None;
    }
    match accounted(content, out, kind, opts, applied) {
        Some(result) => {
            if folded_instead {
                // Record both: what the payload is, and what actually shrank it.
                // Reporting only the detected type would hide that its own
                // compressor declined, which is the signal that the detector is
                // over-claiming; reporting only the fold would hide what the
                // payload was.
                applied.push(kind);
                applied.push(Kind::Text);
            }
            Some(result)
        }
        None => {
            refs.rollback(mark);
            None
        }
    }
}

/// The compressor the caller named, whatever the payload looks like.
fn compress_as_told(
    payload: &Routed<'_>,
    forced: ForcedType,
    refs: &mut RefCollector,
) -> (Option<String>, Kind) {
    let Routed {
        content, opts, ctx, ..
    } = *payload;
    match forced {
        ForcedType::Json => (guarded(|| crush_json(content, opts, ctx, refs)), Kind::Json),
        ForcedType::Log => (
            guarded(|| crush_log(content, opts, ctx, refs, Identity::Values)),
            Kind::Log,
        ),
        // forced text keeps duplicate folding, without template normalisation:
        // a payload whose identity is its numbers must not have them replaced
        // by placeholders
        ForcedType::Text => (
            guarded(|| crush_log(content, opts, ctx, refs, Identity::Exact)),
            Kind::Text,
        ),
        ForcedType::Config => (
            guarded(|| crush_config(content, opts, ctx, refs)),
            Kind::Config,
        ),
    }
}

/// The compressor the detected type selects, or the duplicate fold where that
/// one passes. The flag says whether the fold is what ran.
fn compress_as_detected(
    payload: &Routed<'_>,
    refs: &mut RefCollector,
) -> (Option<String>, Kind, bool) {
    let Routed {
        content,
        role,
        opts,
        ..
    } = *payload;
    let detection = detect_result(content, role, opts);
    let strategy = strategy_for(&detection, opts);
    // A uniform stream diverted to the scored path because it carries a
    // crash reports what ran, not what it was detected as. The type is
    // still `listing` and that is what detection records; a route that
    // reported `listing` here would be unmeasurable in analytics, and
    // the whole point of the diversion is being able to see how often
    // it fires.
    let kind = if detection.meta.error_signal && strategy == Strategy::Log {
        Kind::Log
    } else {
        detection.content_type.kind()
    };
    refs.set_kind(kind);
    let out = run_strategy(payload, &detection, strategy, refs);
    // A compressor that claimed a payload and then declined leaves it
    // with nothing, even when something obvious was available. On a
    // corpus of real agent traffic that cost 117,608 characters across
    // 14 payloads: warning spew that reads as YAML because every line is
    // `Name: message` (572 lines, 15 distinct) and repeated compiler
    // invocations that read as source. Each was claimed, declined, and
    // returned whole.
    //
    // So when the chosen compressor passes and the payload is mostly
    // repeated lines, fall back to duplicate folding. The guard is what
    // keeps this from undoing the reasons compressors decline: a listing
    // is distinct entries by construction, a real source file is mostly
    // distinct lines, and neither reaches this. What does reach it is
    // output that is the same handful of lines over and over, where
    // folding is the right answer whatever the payload looked like.
    //
    // Except an instruction stream. Its repeats are `pxor xmm0,xmm0`
    // and `ret`, which pass the guard, and folding them moves
    // instructions out of the order that is their meaning.
    let mut folded_instead = false;
    let out = match out {
        Some(out) => Some(out),
        None if opts.enable_fold_fallback
            && !detection.meta.assembly
            && mostly_repeated_lines(content) =>
        {
            let folded = fold_after_a_decline(payload, &detection, refs);
            folded_instead = folded.is_some();
            folded
        }
        None => None,
    };
    (out, kind, folded_instead)
}

fn run_strategy(
    payload: &Routed<'_>,
    detection: &Detection,
    strategy: Strategy,
    refs: &mut RefCollector,
) -> Option<String> {
    let Routed {
        content,
        role,
        opts,
        ctx,
        mark,
    } = *payload;
    match strategy {
        Strategy::SmartCrusher => guarded(|| crush_json(content, opts, ctx, refs)),
        Strategy::Log => {
            // build output is the one log shape whose repeats differ in
            // a name rather than a value
            let identity = if detection.content_type == ContentType::BuildOutput {
                build_identity(opts)
            } else {
                Identity::Values
            };
            guarded(|| crush_log(content, opts, ctx, refs, identity))
        }
        Strategy::Search => guarded(|| crush_search(content, opts, ctx, refs)),
        Strategy::Diff => guarded(|| crush_diff(content, opts, ctx, refs)),
        Strategy::Tabular => guarded(|| crush_tabular(content, opts, ctx, refs)),
        Strategy::Listing => guarded(|| crush_listing(content, opts, ctx, refs)),
        Strategy::Config => {
            // Config is the one route that regularly claims a payload
            // and then removes almost nothing. Its transforms elide
            // *values* one key at a time, which is the right answer for
            // a hand-written file and the wrong one for the generated
            // kind an agent actually cats: 600 `[worker.pool_N]` blocks
            // repeating five keys came back at 0.85%, and a 700-section
            // INI at 0.00%, while the value-normalised log fold took
            // 97.96% and 98.39% of the same two payloads.
            //
            // So both readings are computed and the shorter ships —
            // the same arbitration the gutter lift and the redraw fold
            // already use, and the loser's fragments are rolled back.
            // The fold's occurrences keep a handle in recoverable mode,
            // which is what makes it safe here: a config's values are
            // the whole point of it, and folding them is only
            // acceptable while they stay fetchable.
            let claimed = guarded(|| crush_config(content, opts, ctx, refs));
            arbitrate_config(content, claimed, opts, ctx, refs, mark)
        }
        Strategy::CodeAware => {
            let language = detection.meta.language;
            guarded(|| crush_code(content, opts, ctx, refs, language))
                .or_else(|| {
                    refs.rollback(mark);
                    code_behind_a_lead_in(content, role, opts, ctx, refs)
                })
                .or_else(|| {
                    refs.rollback(mark);
                    code_across_files(content, role, opts, ctx, refs)
                })
        }
        Strategy::Passthrough => {
            // Duplicate folding still applies, but only to prose: every
            // other type that reaches here has a reason for declining,
            // and folding its lines would undo that reason.
            if detection.content_type == ContentType::PlainText {
                arbitrate_text(content, opts, ctx, refs, Identity::AdjacentValues)
            } else {
                None
            }
        }
    }
}

/// Fold the repeats of a payload its own compressor passed on.
fn fold_after_a_decline(
    payload: &Routed<'_>,
    detection: &Detection,
    refs: &mut RefCollector,
) -> Option<String> {
    let Routed {
        content,
        opts,
        ctx,
        mark,
        ..
    } = *payload;
    refs.rollback(mark);
    // Both identities, shorter wins. `Exact` alone is the wrong
    // reading for the shape that reaches here most often — a
    // generated file repeating one key with a different value on
    // every line. A 700-section INI came back at 32.96% folding
    // only its byte-identical lines, where normalising the
    // values takes 98.39%.
    // Source keeps its lines in order and is never sampled: the
    // wide reading runs the log scorer on fifty lines or more,
    // and with code elision off a C file reached it and came
    // back as `233 log lines omitted`, 79% of the file gone.
    // Config takes the template fold, for the reason the config
    // arbitration below does: the scorer keeps error lines and
    // the last `keep_tail_lines`, which is a log's reading, and a
    // `key: value` payload's head is not its oldest part. A
    // progress meter written one frame per line read as YAML,
    // its compressor declined, and the scorer kept 20 lines of
    // `Progress:` and put the listing and header above it behind
    // `1809 log lines omitted`. The template fold still folds by
    // value, so the INI above folds as well as it did.
    if detection.content_type == ContentType::Config {
        guarded(|| fold_log(content, opts, ctx, refs, Identity::Values))
    } else {
        let normalised = if detection.content_type == ContentType::SourceCode {
            Identity::AdjacentValues
        } else {
            Identity::Values
        };
        arbitrate_text(content, opts, ctx, refs, normalised)
    }
}

/// Run a compressor, treating a panic as a decline.
///
/// Compression is best-effort: it may refuse a payload, but it must never take
/// the request down with it. A parse tree is as deep as the source nests and a
/// *wrong* grammar nests it much further, so an unexpected panic in a compressor
/// is a real possibility on adversarial input — and the caller's contract is
/// that the original content survives it.
/// Source code behind a lead-in the grammar cannot parse.
///
/// The code compressor refuses a parse with errors in it, which is right for a
/// file and wrong for `ls && cat interp.py`: the file is fine, the listing in
/// front of it is the error. Set the lead-in aside verbatim, compress what
/// follows as the code it is, and put the two back together — the lead-in's
/// bytes are untouched, so nothing about it needs accounting.
fn code_behind_a_lead_in(
    content: &str,
    role: &str,
    opts: &EngineOptions,
    ctx: &Context,
    refs: &mut RefCollector,
) -> Option<String> {
    let (lead_in, body) = content.split_at(code_starts_at(content)?);
    let found = detect_result(body, role, opts);
    if found.content_type != ContentType::SourceCode {
        return None;
    }
    let body = guarded(|| crush_code(body, opts, ctx, refs, found.meta.language))?;
    Some(format!("{lead_in}{body}"))
}

/// Several source files concatenated by `cat`, compressed one file at a time.
///
/// Each file goes to the grammar of its own language, behind any listing in
/// front of it. A file that does not compress is kept byte for byte and its
/// fragments are rolled back, so the result is the concatenation it arrived
/// as with only the files that understood themselves rewritten. `None` when
/// there is one file, or when none of them compressed.
fn code_across_files(
    content: &str,
    role: &str,
    opts: &EngineOptions,
    ctx: &Context,
    refs: &mut RefCollector,
) -> Option<String> {
    let joins = file_joins(content);
    if joins.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(content.len());
    let mut compressed = false;
    let mut start = 0;
    for end in joins.into_iter().chain(std::iter::once(content.len())) {
        let file = &content[start..end];
        start = end;
        let mark = refs.mark();
        let found = detect_result(file, role, opts);
        let shrunk = (found.content_type == ContentType::SourceCode)
            .then(|| guarded(|| crush_code(file, opts, ctx, refs, found.meta.language)))
            .flatten()
            .or_else(|| {
                refs.rollback(mark);
                code_behind_a_lead_in(file, role, opts, ctx, refs)
            })
            .filter(|shrunk| chars_len(shrunk) < chars_len(file));
        match shrunk {
            Some(shrunk) => {
                out.push_str(&shrunk);
                compressed = true;
            }
            None => {
                refs.rollback(mark);
                out.push_str(file);
            }
        }
    }
    compressed.then_some(out)
}
