use super::*;
use kompressor_engine::types::Mode;

/// A payload with the given content and request count.
fn payload(id: &str, content: &str, requests: u32) -> Payload {
    Payload {
        content_id: id.to_string(),
        role: "tool".to_string(),
        content: content.to_string(),
        preceding_user_text: String::new(),
        source_tool: "exec_command".to_string(),
        occurrences: 1,
        requests,
        task: "t".to_string(),
    }
}

/// Identical log lines, comfortably more than `keep_tail_lines`: the log
/// compressor folds the head and keeps the tail verbatim, so a payload of
/// 40 lines would be half tail and score like a mediocre compression.
/// Lines that share a template but differ in their values, so the count
/// cannot give them back and the fold has to keep a handle.
fn varying_log() -> String {
    (0..200)
        .map(|i| format!("2026-01-01T00:00:00Z INFO worker heartbeat ok, queue depth {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn foldable_log() -> String {
    (0..200)
        .map(|_| "2026-01-01T00:00:00Z INFO worker heartbeat ok, queue depth 0")
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn coverage_and_claimed_are_computed_over_eligible_payloads_only() {
    let options = EngineOptions::default();
    let log = foldable_log();
    // 1000 characters of prose with nothing to remove: eligible, unclaimed.
    let prose = "the quick brown fox jumps over the lazy dog. "
        .repeat(23)
        .to_string();
    // Under the 512-character gate: must not count either way.
    let tiny = "short".to_string();

    let report = replay(
        &[
            payload("a", &log, 1),
            payload("b", &prose, 1),
            payload("c", &tiny, 1),
        ],
        &options,
        false,
    );

    let coverage = report.coverage();
    let expected_in = (chars_len(&log) + chars_len(&prose)) as u64;
    assert_eq!(
        coverage.chars_in, expected_in,
        "the payload under the gate must not be in the denominator"
    );
    assert!(coverage.pct > 50.0, "a folded log dominates: {coverage:?}");

    // The log is claimed and the prose is not, so claimed is the log's share.
    let expected_claimed = chars_len(&log) as f64 * 100.0 / expected_in as f64;
    assert!((report.claimed_pct() - expected_claimed).abs() < 0.001);
    assert!(
        report.claimed_pct() > coverage.pct,
        "claimed is an upper bound on coverage"
    );
}

#[test]
fn billed_weights_a_payload_by_the_requests_that_carried_it() {
    let options = EngineOptions::default();
    let log = foldable_log();
    let prose = "the quick brown fox jumps over the lazy dog. ".repeat(23);

    // The uncompressible payload is the one carried 261 times, so weighting
    // must pull billed coverage *below* flat coverage.
    let report = replay(
        &[payload("a", &log, 1), payload("b", &prose, 261)],
        &options,
        false,
    );
    let billed = report.billed().expect("request counts were recorded");
    assert_eq!(billed.cache_read_rate, CACHE_READ_RATE);

    let weight = 1.0 + 260.0 * CACHE_READ_RATE;
    let expected_in = chars_len(&log) as f64 + weight * chars_len(&prose) as f64;
    assert!((billed.chars_in - expected_in).abs() < 0.001);
    assert!(
        billed.pct < report.coverage().pct,
        "the expensive payload is the one that does not compress"
    );
}

#[test]
fn billed_is_absent_rather_than_zero_when_the_corpus_counts_no_requests() {
    let options = EngineOptions::default();
    let report = replay(&[payload("a", &foldable_log(), 0)], &options, false);
    assert!(
        report.billed().is_none(),
        "an unmeasured run must never read as a measured one"
    );
    // and a single send weighs one, so the metric is still defined
    assert_eq!(report.results[0].weight(), 1.0);
}

#[test]
fn an_untouched_payload_is_bucketed_by_what_the_detector_called_it() {
    let options = EngineOptions::default();
    let prose = "the quick brown fox jumps over the lazy dog. ".repeat(23);
    let report = replay(&[payload("a", &prose, 1)], &options, false);
    assert_eq!(report.results[0].bucket, "untouched:text");
    assert!(!report.results[0].claimed());
}

#[test]
fn a_claimed_payload_is_bucketed_by_the_compressor_that_took_it() {
    let options = EngineOptions::default();
    let report = replay(&[payload("a", &foldable_log(), 1)], &options, false);
    assert_eq!(report.results[0].bucket, "log");
}

#[test]
fn every_retained_fragment_is_named_by_the_output_that_replaced_it() {
    let options = EngineOptions::default();
    let report = replay(&[payload("a", &varying_log(), 1)], &options, false);
    let result = &report.results[0];
    assert!(result.refs > 0, "recoverable mode retains what it folds");
    assert!(result.violations.is_empty(), "{:?}", result.violations);
}

#[test]
fn a_fold_of_identical_lines_retains_nothing_to_name() {
    // `[×200]` reconstructs to two hundred copies of the line above it, so
    // there is nothing for a handle to add. Storing one anyway is what put
    // 241 of 275 fragments in a measured run behind markers no model ever
    // fetched.
    let options = EngineOptions::default();
    let report = replay(&[payload("a", &foldable_log(), 1)], &options, false);
    let result = &report.results[0];
    assert!(
        result.chars_out < result.chars_in,
        "the fold still happened"
    );
    assert_eq!(result.refs, 0, "an identical repeat needs no handle");
    assert!(result.violations.is_empty(), "{:?}", result.violations);
}

#[test]
fn the_checkers_gutter_matches_the_engines() {
    // `|` and the arrow are gutter separators to `gutter::split_prefix` and
    // were not to this checker, so a boxed ASCII render numbered ` 358|`
    // reported `claimed x5, found 0` — a disagreement about what a line is,
    // reported as a fault in the compressor.
    let boxed = " 358|....\n 359|....\n 360|....\n";
    assert!(
        check_bare_folds(boxed, ".... [\u{d7}3]\n").is_empty(),
        "the column comes off before the count is checked"
    );
    let arrowed = "1\u{2192}same\n2\u{2192}same\n3\u{2192}same\n";
    assert!(
        check_bare_folds(arrowed, "same [\u{d7}3]\n").is_empty(),
        "and so does an arrow column"
    );
    // Still a real check: three claimed, two in the input.
    assert_eq!(
        check_bare_folds(" 1|a\n 2|a\n", "a [\u{d7}3]\n"),
        vec![Violation::FoldCountUnsupported {
            line: "a".to_string(),
            claimed: 3,
            found: 2,
        }]
    );
}

#[test]
fn the_checker_counts_redraw_frames_the_way_the_compressors_do() {
    // dpkg writes progress as `\r`-separated frames inside one `\n` line.
    // The compressors fold over the frames; a checker that splits only on
    // `\n` sees one line, finds zero, and calls an honest fold a safety
    // violation. Measured on a corpus extracted from real runs: 6 of 19
    // reported violations were exactly this, and all of them were dpkg.
    let content = "(Reading database ... \r(Reading database ... \r                       (Reading database ... \rdone\n";
    assert!(
        check_bare_folds(content, "(Reading database ...  [×3]\n").is_empty(),
        "three frames support a claim of three"
    );
    // Still a real check: the frames do not invent repeats that are absent.
    assert!(
        !check_bare_folds(content, "(Reading database ...  [×9]\n").is_empty(),
        "nine were never there"
    );
}

#[test]
fn a_bare_fold_that_claims_a_repeat_the_input_lacks_is_a_violation() {
    // The shape of the real defect: `max_ref_bytes` refused the fragment,
    // the fold went ahead anyway, and the marker asserts three copies of a
    // line the input holds once.
    let content = "queue depth 0\nqueue depth 1\nqueue depth 2\n";
    assert_eq!(
        check_bare_folds(content, "queue depth 0 [\u{d7}3]\n"),
        vec![Violation::FoldCountUnsupported {
            line: "queue depth 0".to_string(),
            claimed: 3,
            found: 1,
        }]
    );
}

#[test]
fn a_bare_fold_the_input_supports_is_not_a_violation() {
    let same = "same line\nsame line\nsame line\n";
    assert!(check_bare_folds(same, "same line [\u{d7}3]\n").is_empty());

    // A `grep -n` gutter comes off before anything folds, so the count is
    // over the stripped bodies and the numbered original still supports it.
    let numbered = "291-  }\n292-  }\n293-  }\n";
    assert!(check_bare_folds(numbered, "  } [\u{d7}3]\n").is_empty());

    // A fold that kept its handle makes no such claim, so it is not checked
    // however little the input supports the bare reading.
    let differing = "took 1ms\ntook 2ms\ntook 3ms\n";
    assert!(check_bare_folds(differing, "took 1ms [\u{d7}3 ref:k_AbC123dEf456]\n").is_empty());
}

#[test]
fn the_engine_never_emits_an_unsupported_fold_count_for_the_whole_corpus() {
    // The regression guard for the fix: a fold whose fragment the store
    // will not take must decline, not degrade to a bare marker. A tiny
    // `max_ref_bytes` makes every fragment too large.
    let options = EngineOptions {
        max_ref_bytes: 8,
        ..EngineOptions::default()
    };
    let report = replay(&[payload("a", &varying_log(), 1)], &options, false);
    let result = &report.results[0];
    assert!(result.violations.is_empty(), "{:?}", result.violations);
    assert_eq!(
        result.chars_out, result.chars_in,
        "with nowhere to put the fragment the fold is refused, not faked"
    );
}

#[test]
fn the_orphaned_ref_check_fires_when_a_handle_goes_nowhere() {
    // A collector holding a fragment the output never names is exactly the
    // write-nothing-can-read case, so the checker must report it rather
    // than relying on the pipeline never producing one.
    let mut refs = RefCollector::new(65536);
    let handle = refs
        .stash("the fragment that was removed")
        .expect("stashed");
    let violations = check_invariants(
        "a payload with some content in it",
        "a payload [... 1 line omitted]",
        Some(Kind::Log),
        &refs,
    );
    assert_eq!(
        violations,
        vec![Violation::OrphanedRef {
            handle: handle.to_string()
        }]
    );
}

#[test]
fn the_declining_payload_check_fires_on_any_edit() {
    let violations = check_invariants("original", "originaL", None, &RefCollector::disabled());
    assert_eq!(violations, vec![Violation::MutatedWhileDeclining]);
}

#[test]
fn the_longer_than_input_check_fires_when_output_grows() {
    let violations = check_invariants("ab", "abc", Some(Kind::Text), &RefCollector::disabled());
    assert_eq!(
        violations,
        vec![Violation::LongerThanInput {
            chars_in: 2,
            chars_out: 3
        }]
    );
}

#[test]
fn retention_that_announces_nothing_is_reported() {
    let mut refs = RefCollector::new(65536);
    refs.stash("removed bytes");
    let violations = check_invariants("aaaa", "aa", Some(Kind::Text), &refs);
    assert!(violations.iter().any(|v| v.name() == "refs_without_marker"));
    assert!(violations.iter().any(|v| v.name() == "orphaned_ref"));
}

#[test]
fn an_empty_retained_fragment_is_reported() {
    let mut refs = RefCollector::new(65536);
    let handle = refs.stash("").expect("an empty fragment is under the cap");
    let output = format!("kept [... 0 lines omitted [ref:{handle}]]");
    let content = "kept, and then a great deal more that was removed from it";
    let violations = check_invariants(content, &output, Some(Kind::Log), &refs);
    assert_eq!(
        violations,
        vec![Violation::EmptyRefFragment {
            handle: handle.to_string()
        }]
    );
}

#[test]
fn the_engine_is_deterministic_and_query_independent_on_a_folded_log() {
    let options = EngineOptions {
        mode: Mode::Recoverable,
        ..EngineOptions::default()
    };
    let mut p = payload("a", &foldable_log(), 3);
    p.preceding_user_text = "why is the worker stuck?".to_string();

    let report = replay(&[p], &options, true);
    assert!(report.determinism_verified);
    assert!(report.is_clean(), "{:?}", report.results[0].violations);
    assert!(report.query_dependent().is_empty());
}

#[test]
fn timing_reports_a_tail_and_a_throughput() {
    let options = EngineOptions::default();
    let report = replay(&[payload("a", &foldable_log(), 1)], &options, false);
    let timing = report.timing();
    assert!(timing.max_ms >= timing.p50_ms);
    assert!(timing.ms_per_kb > 0.0);
}
