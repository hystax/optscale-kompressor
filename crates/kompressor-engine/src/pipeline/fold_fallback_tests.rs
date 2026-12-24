use super::arbitrate::mostly_repeated_lines;
use super::*;
use crate::options::EngineOptions;
use crate::types::{Context, Kind, Mode};

fn opts() -> EngineOptions {
    EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    }
}

fn run(content: &str, opts: &EngineOptions) -> (String, Option<Kind>, Vec<Kind>) {
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) = compress_content(content, "tool", opts, None, &mut refs, &ctx, &mut applied);
    (out.into_owned(), kind, applied)
}

/// Warning spew where every line reads as a YAML mapping. The config
/// classifier claims it, the config compressor finds no comments to elide,
/// and without the fallback the payload comes back whole — 572 lines of 15
/// distinct ones, at full price.
fn warning_spew() -> String {
    let distinct = [
        "MassiveIntentClassification: Missing subsets {'da', 'nb'} for split test",
        "MassiveIntentClassification: Missing splits {'validation'}",
        "MassiveScenarioClassification: Missing subsets {'da', 'nb'} for split test",
        "MassiveScenarioClassification: Missing splits {'validation'}",
    ];
    let mut lines = Vec::new();
    for _ in 0..60 {
        lines.extend(distinct.iter().copied());
    }
    lines.join("\n")
}

#[test]
fn a_claimed_then_declined_payload_of_repeated_lines_is_folded_after_all() {
    let content = warning_spew();
    let without = EngineOptions {
        enable_fold_fallback: false,
        ..opts()
    };
    let (untouched, kind, _) = run(&content, &without);
    assert_eq!(kind, None, "its own compressor declines it");
    assert_eq!(untouched, content);

    let (folded, kind, applied) = run(&content, &opts());
    assert!(kind.is_some(), "the fallback rescues it");
    assert!(
        folded.chars().count() < content.chars().count() / 4,
        "240 lines of four distinct ones should mostly go: {} -> {}",
        content.chars().count(),
        folded.chars().count()
    );
    assert!(folded.contains("[×"), "the fold announces its counts");
    assert!(
        applied.contains(&Kind::Text),
        "the transform that ran is recorded, not just the type detected"
    );
}

#[test]
fn a_payload_of_distinct_lines_is_left_to_its_own_compressor() {
    // The guard is what keeps the fallback from undoing the reasons a
    // compressor declines. A listing is distinct entries by construction and
    // a real source file is mostly distinct lines; neither should reach it.
    let listing: String = (0..80)
        .map(|i| format!("/app/logs/2026-01-{:02}_service_{i}.log", (i % 28) + 1))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!mostly_repeated_lines(&listing));

    let header: String = std::iter::once("#ifndef GRAPHX_H".to_string())
        .chain((0..60).map(|i| format!("int function_{i}(int a);")))
        .chain(std::iter::repeat_n("#endif".to_string(), 8))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !mostly_repeated_lines(&header),
        "a header with repeated #endif is still mostly distinct, and its \
             guards are structure rather than redundancy"
    );
}

#[test]
fn the_repetition_guard_needs_enough_lines_to_mean_anything() {
    assert!(!mostly_repeated_lines("a\na\na"));
    assert!(mostly_repeated_lines("a\na\na\na\na\na"));
    assert!(!mostly_repeated_lines(""));
}

#[test]
fn the_fallback_still_obeys_never_larger_and_determinism() {
    let content = warning_spew();
    let (first, kind, _) = run(&content, &opts());
    let (second, kind2, _) = run(&content, &opts());
    assert_eq!(first, second);
    assert_eq!(kind, kind2);
    assert!(first.chars().count() < content.chars().count());
}
