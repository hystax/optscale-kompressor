use super::*;
use crate::corpus::COMMITTED_CORPUS_PAYLOADS;
use crate::metrics::Violation;
use crate::replay::PayloadResult;
use kompressor_engine::options::EngineOptions;
use kompressor_engine::types::{ContentType, Kind};

/// A result with everything but the numbers held constant.
fn result(id: &str, bucket: &str, chars_in: usize, chars_out: usize) -> PayloadResult {
    PayloadResult {
        content_id: id.to_string(),
        bucket: bucket.to_string(),
        detected_as: ContentType::PlainText,
        kind: (!bucket.starts_with("untouched:")).then_some(Kind::Text),
        eligible: true,
        chars_in,
        chars_out,
        elapsed_ms: 1.0,
        refs: 0,
        ref_bytes: 0,
        violations: Vec::new(),
        requests: 1,
    }
}

fn report(results: Vec<PayloadResult>) -> ReplayReport {
    ReplayReport {
        results,
        options: EngineOptions::default(),
        determinism_verified: true,
    }
}

#[test]
fn a_baseline_from_another_format_is_rejected_rather_than_read_as_zeros() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("baseline.json");
    std::fs::write(&path, "{\"format\": 3, \"coverage_pct\": 40.0}").unwrap();
    match load_baseline(&path).unwrap_err() {
        BenchError::BaselineFormat {
            found, expected, ..
        } => {
            assert_eq!(found, 3);
            assert_eq!(expected, BASELINE_FORMAT);
        }
        other => panic!("expected a format refusal, got {other}"),
    }
}

#[test]
fn a_baseline_round_trips_through_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("baseline.json");
    let report = report(vec![result("a", "log", 1000, 250)]);
    save_baseline(&report, &path).unwrap();

    let loaded = load_baseline(&path).unwrap();
    assert_eq!(loaded.format, BASELINE_FORMAT);
    assert_eq!(loaded.coverage_pct, 75.0);
    assert_eq!(loaded.per_payload["a"].0, "log");
}

#[test]
fn the_recorded_reference_baseline_is_readable_and_compares() {
    // The recorded floor shipped in fixtures/: whatever it currently holds,
    // this exact file has to load and has to cover the committed corpus
    // payload for payload. Pinning the count to the corpus rather than to a
    // literal is the point — a baseline recorded against a different corpus
    // is not a floor, it is a coincidence.
    let path = std::path::Path::new("../../fixtures/baseline.json");
    let baseline = load_baseline(path).expect("the recorded reference baseline loads");
    assert_eq!(baseline.payloads, COMMITTED_CORPUS_PAYLOADS);
    assert!(baseline.coverage_pct > 0.0);
    assert!(baseline.billed.is_some());
    assert_eq!(baseline.per_payload.len(), COMMITTED_CORPUS_PAYLOADS);

    // and a run of the same shape compares against it without panicking
    let current = report(vec![result("01e36758efab39f4", "log", 1695, 1216)]);
    let comparison = compare_baseline(&current, &baseline, Tolerance::default());
    assert!(
        comparison
            .notes
            .iter()
            .any(|n| n.contains("not in this corpus"))
    );
}

#[test]
fn a_pure_mix_shift_is_not_reported_as_a_bucket_regression() {
    // Before: two source files compress 60%, and a third payload nothing
    // claimed. After: a grammar lands and claims the third at 20%. The
    // `source_code` average falls from 60% to ~46% and every payload is at
    // least as good as it was.
    let mut baseline = report(vec![
        result("a", "source_code", 1000, 400),
        result("b", "source_code", 1000, 400),
        result("c", "untouched:source_code", 1000, 1000),
    ])
    .to_baseline();
    baseline.format = BASELINE_FORMAT;

    let current = report(vec![
        result("a", "source_code", 1000, 400),
        result("b", "source_code", 1000, 400),
        result("c", "source_code", 1000, 800),
    ]);

    let comparison = compare_baseline(&current, &baseline, Tolerance::default());
    assert!(
        comparison.passed,
        "a mix shift that improves the corpus must pass: {:?}",
        comparison.regressions
    );
    let source = comparison
        .buckets
        .iter()
        .find(|b| b.name == "source_code")
        .expect("the bucket has stable members");
    assert_eq!(source.stable_payloads, 2, "c is excluded: it moved");
    assert_eq!(source.delta, 0.0);
    assert_eq!(comparison.membership.len(), 1);
    assert_eq!(comparison.membership[0].own_delta, 20.0);
    assert!(comparison.headline.iter().all(|m| !m.regressed));
}

#[test]
fn a_real_bucket_regression_fails_the_comparison() {
    let baseline = report(vec![result("a", "log", 1000, 200)]).to_baseline();
    let current = report(vec![result("a", "log", 1000, 600)]);
    let comparison = compare_baseline(&current, &baseline, Tolerance::default());
    assert!(!comparison.passed);
    assert!(
        comparison
            .regressions
            .iter()
            .any(|r| r.contains("coverage_pct"))
    );
    assert!(
        comparison
            .regressions
            .iter()
            .any(|r| r.contains("bucket log"))
    );
}

#[test]
fn a_broken_invariant_fails_a_comparison_whose_numbers_improved() {
    let baseline = report(vec![result("a", "log", 1000, 600)]).to_baseline();
    let mut better = result("a", "log", 1000, 200);
    better.violations.push(Violation::Nondeterministic);
    let comparison = compare_baseline(&report(vec![better]), &baseline, Tolerance::default());
    assert!(
        !comparison.passed,
        "safety is not tradeable against ratio: {:?}",
        comparison.headline
    );
    assert_eq!(comparison.violations["nondeterministic"], 1);
}

#[test]
fn a_corpus_without_request_counts_does_not_fail_a_billed_baseline() {
    let baseline = report(vec![result("a", "log", 1000, 200)]).to_baseline();
    assert!(baseline.billed.is_some());

    let mut unmeasured = result("a", "log", 1000, 200);
    unmeasured.requests = 0;
    let comparison = compare_baseline(&report(vec![unmeasured]), &baseline, Tolerance::default());
    assert!(comparison.passed);
    assert!(comparison.notes.iter().any(|n| n.starts_with("billed:")));
    assert!(comparison.headline.iter().all(|m| m.name != "billed_pct"));
}
