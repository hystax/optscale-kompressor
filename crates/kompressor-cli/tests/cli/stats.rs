//! `stats` and `bench`.

use crate::support::{foldable_log, kompressor, write};
use predicates::prelude::*;
use std::path::{Path, PathBuf};

/// A statistics database holding one compression and one retrieval of it.
fn stats_database(dir: &Path) -> PathBuf {
    use kompressor_engine::types::{Kind, Mode};
    use kompressor_stats::{Event, OptimizationEvent, RetrievalEvent, StatsConfig, Surface, spawn};

    let stats_path = dir.join("stats.db");
    let config = StatsConfig::at(&stats_path);
    let (sink, handle) = spawn(&config).unwrap();

    let mut event = OptimizationEvent::new(
        1_700_000_000_000,
        "acme",
        "req-1",
        Surface::Api,
        Mode::Recoverable,
    );
    event.tokens_in = 9_000;
    event.tokens_out = 3_000;
    event.record_type(Kind::Json, 2);
    sink.send(Event::Optimization(event));

    // The debit side: without it every report reads as pure profit.
    sink.send(Event::Retrieval(RetrievalEvent {
        context: None,
        time_ms: 1_700_000_001_000,
        tenant: "acme".to_string(),
        request_id: Some("req-1".to_string()),
        surface: Surface::Mcp,
        reference: "k_AbCdEfGhIjKl".to_string(),
        found: true,
        expired: false,
        ranged: true,
        fragment_bytes: 4_000,
        fragment_chars: 4_000,
        fragment_tokens: 1_000,
        returned_chars: 2_000,
        returned_tokens: 500,
        withheld: false,
        range_status: None,
    }));

    sink.flush().unwrap();
    handle.shutdown().unwrap();
    stats_path
}

#[test]
fn stats_summary_reports_gross_and_net_from_a_real_database() {
    let dir = tempfile::tempdir().unwrap();
    let stats_path = stats_database(dir.path());

    kompressor()
        .args([
            "stats",
            "summary",
            "--stats",
            stats_path.to_str().unwrap(),
            "--tenant",
            "acme",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("saved gross         6000"))
        // gross minus what the retrieval put back: a report that showed only
        // gross would be advertising the system rather than describing it
        .stdout(predicate::str::contains("saved net           5500"));

    let assert = kompressor()
        .args([
            "stats",
            "by-type",
            "--stats",
            stats_path.to_str().unwrap(),
            "--tenant",
            "acme",
            "--format",
            "json",
        ])
        .assert()
        .success();
    let rows: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(rows[0]["content_type"], "json");
}

#[test]
fn every_other_stats_report_answers_from_the_same_database() {
    let dir = tempfile::tempdir().unwrap();
    let stats_path = stats_database(dir.path());
    let path = stats_path.to_str().unwrap().to_string();

    let run = |args: &[&str]| {
        let mut command = kompressor();
        command.arg("stats");
        command.args(args);
        command.args(["--stats", &path, "--tenant", "acme"]);
        command.assert().success()
    };

    run(&["histogram", "--bucket", "day"])
        .stdout(predicate::str::contains("2023-11-14"))
        .stdout(predicate::str::contains("5500"));
    run(&["retrievals"])
        .stdout(predicate::str::contains("hits           1"))
        // a ranged read is the cheap kind, so its share is worth watching
        .stdout(predicate::str::contains("ranged         1"))
        .stdout(predicate::str::contains("k_AbCdEfGhIjKl"));
    run(&["request", "req-1"])
        .stdout(predicate::str::contains("saved gross    6000"))
        .stdout(predicate::str::contains("saved net      5500"));
    // No sweep has sampled the store, and that is not an error.
    run(&["store"]).stdout(predicate::str::contains("no store sample"));

    kompressor()
        .args(["stats", "request", "req-missing", "--stats", &path])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no events recorded"));
}

#[test]
fn stats_against_a_database_that_does_not_exist_says_so_rather_than_reporting_zeros() {
    kompressor()
        .args(["stats", "summary", "--stats", "/nonexistent/stats.db"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no statistics database"));
}

#[test]
fn a_window_bound_that_is_not_a_time_is_a_usage_error() {
    kompressor()
        .args(["stats", "summary", "--from", "last tuesday"])
        .assert()
        .code(2);
}

/// A one-payload corpus and a baseline claiming a coverage this run cannot meet.
fn regression_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let corpus = write(
        dir,
        "corpus.jsonl",
        &format!(
            "{{\"corpus_version\": 1}}\n{}\n",
            serde_json::json!({
                "content_id": "a",
                "content": foldable_log(),
                "role": "tool",
                "source_tool": "exec_command",
                "requests": 4,
            })
        ),
    );
    let baseline = write(
        dir,
        "baseline.json",
        "{\"format\": 4, \"coverage_pct\": 99.0, \"claimed_pct\": 100.0, \"payloads\": 1,
          \"chars_in\": 1000, \"chars_out\": 10}",
    );
    (corpus, baseline)
}

/// The baseline gate has to measure the engine, not the machine it runs on.
///
/// `bench replay` reads `[engine]` so a knob can be A/B'd against the corpus
/// without rebuilding, and with no `--config` it used to fall back to the same
/// discovery every other command uses — `$KOMPRESSOR_CONFIG`, then
/// `./kompressor.toml`, then the XDG path. A developer with
/// `enable_normalised_text_fold = false` in a personal config therefore ran
/// `make bench` against a baseline recorded without it and was told the `text`
/// bucket had regressed from 61.20% to 14.15%, which is a real 47-point
/// difference in a real measurement and tells you nothing about the code.
///
/// A path that does not exist is the sharpest probe available: `discover`
/// returns `$KOMPRESSOR_CONFIG` whether or not the file is there, precisely so
/// a typo is reported rather than skipped, so a replay that still consulted
/// discovery could not possibly succeed here.
#[test]
fn bench_replay_ignores_a_discovered_config() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());

    kompressor()
        .env("KOMPRESSOR_CONFIG", dir.path().join("nothing-here.toml"))
        .args(["bench", "replay", "--corpus", corpus.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("coverage"));
}

/// The same, for the search path rather than the variable: a config sitting in
/// the working directory is not read either. Unparseable on purpose — a replay
/// that read it would fail, and the point is that it is never opened.
#[test]
fn bench_replay_ignores_a_config_in_the_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());
    write(dir.path(), "kompressor.toml", "this is not toml {{{");

    kompressor()
        .current_dir(dir.path())
        .args(["bench", "replay", "--corpus", corpus.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("coverage"));
}

/// And the converse, because ignoring discovery would be the wrong fix if it
/// also ignored the flag: an explicit `--config` is still read, and a bad one
/// is still an error rather than a silent fall back to the defaults.
#[test]
fn bench_replay_still_reads_an_explicit_config() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());
    let config = write(dir.path(), "broken.toml", "this is not toml {{{");

    kompressor()
        .args([
            "bench",
            "replay",
            "--corpus",
            corpus.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ])
        .assert()
        .failure();
}

/// The file's `engine.mode` is part of that configuration. `--mode` carried a
/// default, so it always had a value and always overrode the file: a replay
/// under an aggressive config recorded a recoverable baseline.
#[test]
fn bench_replay_runs_in_the_mode_its_config_names_unless_told_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());
    let config = write(
        dir.path(),
        "aggressive.toml",
        "[engine]\nmode = \"aggressive\"\n",
    );
    let mode_of = |extra: &[&str]| {
        let output = kompressor()
            .args(["bench", "replay", "--json", "--corpus"])
            .arg(&corpus)
            .args(extra)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice::<serde_json::Value>(&output).expect("replay --json is JSON")
            ["engine"]["mode"]
            .clone()
    };
    let config = config.to_str().unwrap();
    assert_eq!(mode_of(&[]), "recoverable", "the compiled-in default");
    assert_eq!(mode_of(&["--config", config]), "aggressive");
    assert_eq!(
        mode_of(&["--config", config, "--mode", "lossless"]),
        "lossless",
        "the flag still wins when it is given"
    );
}

/// An explicit `--config` is the whole configuration: the environment cannot
/// move it. Reproduced in the 2026-11-11 review — `min_compress_chars = 512`
/// in the file and an ambient `KOMPRESSOR_MIN_COMPRESS_CHARS=1000000` made a
/// payload that compressed 78.91% report zero eligible payloads, exit 0.
/// Both spellings are checked, because both reached `Config::load`'s overlay.
#[test]
fn bench_replay_with_an_explicit_config_ignores_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());
    let config = write(
        dir.path(),
        "replay.toml",
        "[engine]\nmin_compress_chars = 512\n",
    );
    let replay = |env: &[(&str, &str)]| {
        let mut command = kompressor();
        for (key, value) in env {
            command.env(key, value);
        }
        let output = command
            .args([
                "bench",
                "replay",
                "--json",
                "--corpus",
                corpus.to_str().unwrap(),
                "--config",
                config.to_str().unwrap(),
            ])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let mut value =
            serde_json::from_slice::<serde_json::Value>(&output).expect("replay --json is JSON");
        // wall-clock, and the one field two identical replays disagree on
        value["baseline"]
            .as_object_mut()
            .expect("a baseline object")
            .remove("timing");
        value
    };

    let clean = replay(&[]);
    assert_eq!(clean["engine"]["min_compress_chars"], 512, "{clean}");
    assert!(
        clean["baseline"]["chars_out"].as_u64() < clean["baseline"]["chars_in"].as_u64(),
        "the fixture compresses under the file's settings: {clean}"
    );
    for env in [
        [("KOMPRESSOR_MIN_COMPRESS_CHARS", "1000000")],
        [("KOMPRESSOR__ENGINE__MIN_COMPRESS_CHARS", "1000000")],
    ] {
        let ambient = replay(&env);
        assert_eq!(
            ambient["engine"], clean["engine"],
            "{env:?} reached the replay"
        );
        assert_eq!(
            ambient["baseline"], clean["baseline"],
            "{env:?} moved the result"
        );
    }
}

#[test]
fn bench_replay_prints_coverage_claimed_and_billed() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());

    kompressor()
        .args(["bench", "replay", "--corpus", corpus.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("coverage"))
        .stdout(predicate::str::contains("claimed"))
        .stdout(predicate::str::contains("billed"))
        .stdout(predicate::str::contains("no invariant violated"));
}

#[test]
fn a_bench_comparison_that_regressed_exits_three() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, baseline) = regression_fixture(dir.path());

    kompressor()
        .args([
            "bench",
            "replay",
            "--corpus",
            corpus.to_str().unwrap(),
            "--compare",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .code(3)
        .stdout(predicate::str::contains("REGRESSED"))
        .stdout(predicate::str::contains("FAIL"));
}

#[test]
fn a_run_compared_against_its_own_recording_passes() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());
    let recorded = dir.path().join("recorded.json");

    kompressor()
        .args([
            "bench",
            "replay",
            "--corpus",
            corpus.to_str().unwrap(),
            "--save",
            recorded.to_str().unwrap(),
        ])
        .assert()
        .success();
    kompressor()
        .args([
            "bench",
            "replay",
            "--corpus",
            corpus.to_str().unwrap(),
            "--compare",
            recorded.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS"));
}

#[test]
fn a_baseline_from_an_older_format_fails_loudly_instead_of_comparing_against_zeros() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, _) = regression_fixture(dir.path());
    let stale = write(
        dir.path(),
        "stale.json",
        "{\"format\": 2, \"coverage_pct\": 1}",
    );

    kompressor()
        .args([
            "bench",
            "replay",
            "--corpus",
            corpus.to_str().unwrap(),
            "--compare",
            stale.to_str().unwrap(),
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("baseline format 2, expected 4"));
}

#[test]
fn saving_and_comparing_in_one_run_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (corpus, baseline) = regression_fixture(dir.path());

    kompressor()
        .args([
            "bench",
            "replay",
            "--corpus",
            corpus.to_str().unwrap(),
            "--save",
            baseline.to_str().unwrap(),
            "--compare",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .code(2);
}
