use super::*;

#[test]
fn a_fold_of_identical_lines_mints_no_handle() {
    let mut refs = RefCollector::new(1024);
    assert_eq!(
        fold_suffix("same", &["same", "same"], &mut refs, false, true),
        Some(" [×3]".to_string())
    );
    assert!(
        refs.pairs().is_empty(),
        "nothing to store: the count says it all"
    );
}

#[test]
fn the_opt_in_restores_a_handle_on_an_identical_repeat() {
    let mut refs = RefCollector::new(1024);
    let suffix = fold_suffix("same", &["same", "same"], &mut refs, true, true).expect("stored");
    assert!(suffix.starts_with(" [×3 ref:k_"), "got {suffix:?}");
    assert_eq!(refs.pairs()[0].1, "same\nsame");
}

#[test]
fn a_fold_of_lines_that_differ_keeps_its_handle() {
    let mut refs = RefCollector::new(1024);
    let suffix = fold_suffix(
        "took 1ms",
        &["took 2ms", "took 3ms"],
        &mut refs,
        false,
        true,
    )
    .expect("stored");
    assert!(
        suffix.starts_with(" [×3 similar ref:k_"),
        "lines that differ must not be announced as a repeat: {suffix:?}"
    );
    assert_eq!(refs.pairs().len(), 1);
    assert_eq!(refs.pairs()[0].1, "took 2ms\ntook 3ms");
}

/// A mode that retains nothing still may not say something untrue.
///
/// `aggressive` and `lossless` run a disabled collector, and a disabled
/// collector used to short-circuit to a bare count before the lines were
/// ever compared. On 4,000 lines differing only in a number that produced
/// `[×3980]` against a line occurring exactly once — the same fabrication
/// the oversized-fragment path was fixed to prevent, reached by the other
/// road.
///
/// It says what left instead of inventing a repeat, which keeps the
/// compression: refusing the fold outright costs 4.02pp of aggressive
/// coverage on the shipped corpus, this costs 0.16pp.
/// The incident this wording exists for.
///
/// Eight attachment headings differing only in a digit template to one key,
/// fold to the first of them, and used to ship as `[×8 ref:…]` — which the
/// tool description defines as "a line that repeated". The other seven were
/// retained and retrievable, and the model had no reason to fetch them: it
/// had been told they were copies of a line it could already read. The task
/// lost a step as a result.
#[test]
fn a_fold_over_variants_is_not_announced_as_a_repeat() {
    let mut refs = RefCollector::new(4096);
    let suffix = fold_suffix(
        "## warmup_1.py: /tmp/kd/warmup_1.py",
        &[
            "## warmup_2.py: /tmp/kd/warmup_2.py",
            "## warmup_3.py: /tmp/kd/warmup_3.py",
        ],
        &mut refs,
        false,
        true,
    )
    .expect("stored");
    assert!(
        suffix.contains("similar"),
        "a model told these repeated will not retrieve them: {suffix:?}"
    );
    // The handle still has to be there and still has to hold the variants:
    // the wording changes what the model believes, not what it can reach.
    assert!(suffix.contains("ref:k_"), "got {suffix:?}");
    assert_eq!(
        refs.pairs()[0].1,
        "## warmup_2.py: /tmp/kd/warmup_2.py\n## warmup_3.py: /tmp/kd/warmup_3.py"
    );
}

/// An exact repeat keeps the older, shorter wording: it is true there, and
/// a model that fetches a handle holding copies of a visible line is paying
/// for nothing.
#[test]
fn an_exact_repeat_is_still_announced_as_one() {
    let mut refs = RefCollector::new(4096);
    let suffix = fold_suffix("same", &["same", "same"], &mut refs, true, true).expect("stored");
    assert!(!suffix.contains("similar"), "got {suffix:?}");
}

#[test]
fn a_mode_that_retains_nothing_describes_the_removal_rather_than_faking_a_repeat() {
    let mut off = RefCollector::disabled();
    let suffix = fold_suffix("took 1ms", &["took 2ms", "took 3ms"], &mut off, false, true)
        .expect("the removal is real and describable");
    assert!(
        !suffix.contains("[×"),
        "a count cannot describe lines that differ: {suffix:?}"
    );
    assert_eq!(suffix, " [... 2 similar lines omitted]");
    assert!(has_marker(&suffix), "and it still has to be accounted for");

    // Identical occurrences are reconstructible from the count alone, so
    // they still fold — that is the whole contract of the lossy modes and
    // it is not what was wrong.
    assert_eq!(
        fold_suffix("same", &["same", "same"], &mut off, false, true),
        Some(" [×3]".to_string())
    );
    // …including when the opt-in asks for a handle the mode cannot mint.
    assert_eq!(
        fold_suffix("same", &["same", "same"], &mut off, true, true),
        Some(" [×3]".to_string())
    );
}

#[test]
fn a_fold_the_store_will_not_take_is_refused_rather_than_faked() {
    // `max_ref_bytes` is the realistic trigger: the fragment is over the
    // cap, the lines differ, and a bare `[×N]` would claim a repeat that
    // never happened.
    let mut refs = RefCollector::new(8);
    assert_eq!(
        fold_suffix(
            "took 1ms",
            &["took 2ms", "took 3ms"],
            &mut refs,
            false,
            true
        ),
        None
    );
    assert!(refs.pairs().is_empty());

    // Identical lines are reconstructible from the count, so the same
    // refusal does not apply to them.
    assert_eq!(
        fold_suffix("same", &["same", "same"], &mut refs, false, true),
        Some(" [×3]".to_string())
    );
}

#[test]
fn a_collector_that_is_off_still_folds_identical_lines() {
    // Aggressive mode keeps no fragments by design, and that is no
    // obstacle to folding occurrences that were the same bytes: the count
    // is the whole of what a fetch could return. What a disabled collector
    // may *not* do is fold lines that differed — this used to assert
    // exactly that, with `took 1ms [×3]` against a line occurring once.
    let mut refs = RefCollector::disabled();
    assert_eq!(
        fold_suffix("same", &["same", "same"], &mut refs, false, true),
        Some(" [×3]".to_string())
    );
}

#[test]
fn the_marker_predicate_covers_every_shape_the_engine_emits() {
    let mut refs = RefCollector::new(1024);
    assert!(has_marker(&omission_marker("match", 3, "x", &mut refs, "")));
    assert!(has_marker(&omission_marker("log", 3, "x", &mut refs, "")));
    assert!(has_marker(
        &fold_suffix("x", &["y", "z"], &mut refs, false, true).unwrap()
    ));
    // the handle-free shape is still a marker: `[×` is what `MARKERS` names
    assert!(has_marker(
        &fold_suffix("x", &["x", "x"], &mut refs, false, true).unwrap()
    ));
    assert!(has_marker(&format!(
        "head…[+12 chars{}]",
        ref_tag(&mut refs, "y")
    )));
    assert!(has_marker(&redraw_marker(
        2,
        Some(crate::refs::ref_for("z"))
    )));
    assert!(has_marker(&code_marker("f", 30, "x", &mut refs, "#")));
    assert!(!has_marker("an ordinary line of output"));
}

#[test]
fn nouns_are_pluralised_per_site() {
    let mut refs = RefCollector::disabled();
    assert_eq!(
        omission_marker("entry", 12, "", &mut refs, ""),
        "[... 12 entries omitted]"
    );
    assert_eq!(
        omission_marker("config", 4, "", &mut refs, ""),
        "[... 4 comment/blank lines omitted]"
    );
    assert_eq!(
        omission_marker("quoted source", 4, "", &mut refs, ""),
        "[... 4 quoted source omitted]"
    );
}

#[test]
fn a_disabled_collector_yields_a_plain_marker() {
    let mut refs = RefCollector::disabled();
    let marker = omission_marker("match", 5, "fragment", &mut refs, " in a.rs");
    assert_eq!(marker, "[... 5 matches omitted in a.rs]");
    assert!(!marker.contains("ref:"));
}

#[test]
fn indentation_alone_is_whitespace_only() {
    assert!(whitespace_only("{\n  \"a\": 1\n}", "{\"a\":1}"));
    assert!(whitespace_only("a b  c", "a\nb\tc"));
}

#[test]
fn a_changed_number_is_not_whitespace_only() {
    assert!(!whitespace_only("{\"a\": 1e5}", "{\"a\":100000.0}"));
    assert!(!whitespace_only("keep this line", "keep line"));
}

#[test]
fn an_envelope_is_recognised_as_a_declared_transform() {
    assert!(has_envelope(r#"{"__cols__":["a"],"__rows__":[[1]]}"#));
    assert!(!has_envelope(r#"{"cols":["a"]}"#));
}
