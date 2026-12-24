//! `compress`, `detect`, `explain`, `retrieve` and `check-config`.

use std::path::Path;

use crate::support::{foldable_log, kompressor, no_config_dir, varying_log, write};
use assert_cmd::Command;
use predicates::prelude::*;

/// A path as a TOML basic string. Temporary directories are plain enough that
/// only the quoting itself matters, but writing it by hand is how a config
/// fixture ends up unparseable on the one machine with a space in its tmpdir.
fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

#[test]
fn compressing_from_standard_input_writes_only_the_payload_to_standard_output() {
    let log = foldable_log();
    let assert = kompressor()
        .args(["compress", "--mode", "recoverable"])
        .write_stdin(log.clone())
        .assert()
        .success();
    let output = String::from_utf8(assert.get_output().stdout.clone()).unwrap();

    assert!(output.len() < log.len(), "the payload was not compressed");
    assert!(
        output.contains("[×"),
        "a fold has to announce itself: {output}"
    );
    assert!(
        assert.get_output().stderr.is_empty(),
        "nothing but the payload unless asked"
    );
}

#[test]
fn compressing_a_file_by_name_gives_the_same_answer_as_the_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let log = foldable_log();
    let path = write(dir.path(), "tool-output.log", &log);

    let from_file = kompressor()
        .args(["compress", path.to_str().unwrap()])
        .assert()
        .success();
    let from_stdin = kompressor()
        .arg("compress")
        .write_stdin(log)
        .assert()
        .success();

    assert_eq!(
        from_file.get_output().stdout,
        from_stdin.get_output().stdout,
        "the same bytes must compress the same way whichever way they arrive"
    );
}

#[test]
fn a_protected_role_comes_back_byte_identical() {
    let log = foldable_log();
    let assert = kompressor()
        .args(["compress", "--role", "assistant"])
        .write_stdin(log.clone())
        .assert()
        .success();
    assert_eq!(
        String::from_utf8(assert.get_output().stdout.clone()).unwrap(),
        log,
        "the model's own turns are its working memory"
    );
}

#[test]
fn compress_json_reports_the_type_the_sizes_and_the_handles() {
    let assert = kompressor()
        .args(["compress", "--json"])
        .write_stdin(varying_log())
        .assert()
        .success();
    let value: serde_json::Value =
        serde_json::from_slice(&assert.get_output().stdout).expect("one JSON object");

    assert_eq!(value["kind"], "log");
    assert_eq!(value["mode"], "recoverable");
    assert!(value["chars_out"].as_u64().unwrap() < value["chars_in"].as_u64().unwrap());
    assert!(value["saved_pct"].as_f64().unwrap() > 50.0);
    assert!(
        !value["refs"].as_array().unwrap().is_empty(),
        "recoverable mode retains what it folds"
    );

    // The same fold over identical lines reports no handle at all: `[×200]`
    // reconstructs them, so there is nothing a fetch could add.
    let assert = kompressor()
        .args(["compress", "--json"])
        .write_stdin(foldable_log())
        .assert()
        .success();
    let value: serde_json::Value =
        serde_json::from_slice(&assert.get_output().stdout).expect("one JSON object");
    assert!(value["chars_out"].as_u64().unwrap() < value["chars_in"].as_u64().unwrap());
    assert!(
        value["refs"].as_array().unwrap().is_empty(),
        "an identical repeat needs no handle"
    );
    assert!(
        value["content"].as_str().unwrap().contains("[×180]"),
        "180 folded, 20 kept as the untouched tail"
    );
}

/// Precedence for `compress`: an explicit `--mode` beats the configuration
/// (file or environment), and the configuration beats the built-in default.
/// Without this, a config that says `mode = "lossless"` was silently replaced
/// by clap's default.
#[test]
fn compress_takes_the_configured_mode_unless_a_mode_flag_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let config = write(
        dir.path(),
        "lossless.toml",
        "[engine]\nmode = \"lossless\"\n",
    );
    let config = config.to_str().unwrap();

    let value_of = |args: &[&str], env: &[(&str, &str)]| -> serde_json::Value {
        let mut command = kompressor();
        command.env_remove("KOMPRESSOR_MODE");
        command.env_remove("KOMPRESSOR__ENGINE__MODE");
        for (key, value) in env {
            command.env(key, value);
        }
        let assert = command
            .args(["compress", "--json"])
            .args(args)
            .write_stdin(varying_log())
            .assert()
            .success();
        serde_json::from_slice(&assert.get_output().stdout).expect("one JSON object")
    };

    // the configuration file
    assert_eq!(
        value_of(&["--config", config], &[])["mode"],
        "lossless",
        "configured mode, no flag"
    );
    assert_eq!(
        value_of(&["--config", config, "--mode", "recoverable"], &[])["mode"],
        "recoverable",
        "an explicit flag overrides the configuration"
    );
    // the environment, flat and structured, with no file
    assert_eq!(
        value_of(&[], &[("KOMPRESSOR_MODE", "lossless")])["mode"],
        "lossless",
        "the flat environment name sets the mode"
    );
    assert_eq!(
        value_of(&[], &[("KOMPRESSOR__ENGINE__MODE", "aggressive")])["mode"],
        "aggressive",
        "the structured environment name sets the mode"
    );
    assert_eq!(
        value_of(
            &["--mode", "lossless"],
            &[("KOMPRESSOR_MODE", "aggressive")]
        )["mode"],
        "lossless",
        "an explicit flag overrides the environment"
    );
    // nothing configured: the built-in default, which is recoverable
    assert_eq!(
        value_of(&[], &[])["mode"],
        "recoverable",
        "the built-in default with no configuration"
    );
}

#[test]
fn detect_json_names_the_type_and_the_compressor_it_selects() {
    let assert = kompressor()
        .args(["detect", "--json"])
        .write_stdin(foldable_log())
        .assert()
        .success();
    let value: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();

    assert_eq!(value["content_type"], "build");
    assert_eq!(value["strategy"], "log");
    assert!(value["confidence"].as_f64().unwrap() > 0.0);
}

#[test]
fn detect_says_when_a_payload_was_never_classified_because_it_is_too_small() {
    kompressor()
        .arg("detect")
        .write_stdin("tiny")
        .assert()
        .success()
        .stdout(predicate::str::contains("below min_compress_chars"));
}

#[test]
fn explain_names_the_winning_route_and_every_decision_behind_it() {
    let assert = kompressor()
        .args(["compress", "--explain"])
        .write_stdin(foldable_log())
        .assert()
        .success();
    let explanation = String::from_utf8(assert.get_output().stderr.clone()).unwrap();

    assert!(
        explanation.contains("route        whole_message"),
        "the winning reading has to be named: {explanation}"
    );
    for expected in [
        "size gate    passed",
        "detected     build",
        "strategy     log",
        "redraw",
        "accounted    accepted: the output carries an omission marker",
        "markers",
        "refs",
    ] {
        assert!(
            explanation.contains(expected),
            "{expected} missing from:\n{explanation}"
        );
    }
    assert!(
        !assert.get_output().stdout.is_empty(),
        "the payload still goes to stdout"
    );
}

#[test]
fn explain_says_a_handleless_marker_is_a_size_cap_rather_than_a_mode() {
    // The confusion this command exists to end: in aggressive mode nothing is
    // retained, and every marker is plain. The report must say so rather than
    // leaving an operator to conclude the mode is misconfigured.
    let assert = kompressor()
        .args(["compress", "--explain", "--mode", "aggressive"])
        .write_stdin(foldable_log())
        .assert()
        .success();
    let explanation = String::from_utf8(assert.get_output().stderr.clone()).unwrap();

    assert!(
        explanation.contains("retention is off in aggressive mode"),
        "{explanation}"
    );
    assert!(explanation.contains("refs         none retained"));
}

#[test]
fn explain_in_json_carries_the_same_report_as_one_field() {
    let assert = kompressor()
        .args(["compress", "--json", "--explain"])
        .write_stdin(foldable_log())
        .assert()
        .success();
    let value: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();

    assert_eq!(value["explain"]["route"]["winner"], "whole_message");
    assert_eq!(value["explain"]["strategy"], "log");
    assert!(
        value["explain"]["accounted"]["marker_present"]
            .as_bool()
            .unwrap()
    );
    assert!(!value["explain"]["markers"].as_array().unwrap().is_empty());
}

/// Standard output and standard error of one `compress` run.
fn compress_streams(args: &[&str], stdin: &str) -> (Vec<u8>, String) {
    let assert = kompressor()
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE")
        .arg("compress")
        .args(args)
        .write_stdin(stdin.to_string())
        .assert()
        .success();
    let output = assert.get_output();
    (
        output.stdout.clone(),
        String::from_utf8(output.stderr.clone()).unwrap(),
    )
}

/// `text` without its SGR colour sequences.
fn strip_sgr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            for d in chars.by_ref() {
                if d == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[test]
fn colour_never_touches_standard_output() {
    let payload = varying_log();
    let (plain, _) = compress_streams(&[], &payload);
    for args in [
        &["--explain"][..],
        &["--explain", "--color", "always"],
        &["--show-output", "--color", "always"],
        &["--explain", "--show-output", "--color", "always"],
        &["--explain", "--show-output", "--color", "never"],
    ] {
        let (stdout, _) = compress_streams(args, &payload);
        assert_eq!(stdout, plain, "standard output changed under {args:?}");
    }
}

#[test]
fn a_coloured_report_is_the_plain_report_with_colour_added() {
    let payload = varying_log();
    let (_, plain) = compress_streams(&["--explain", "--color", "never"], &payload);
    let (_, coloured) = compress_streams(&["--explain", "--color", "always"], &payload);
    let (_, auto) = compress_streams(&["--explain"], &payload);
    assert!(
        !plain.contains('\u{1b}'),
        "never means no escapes: {plain:?}"
    );
    assert!(coloured.contains("\u{1b}["), "always means colour");
    assert_eq!(strip_sgr(&coloured), plain);
    assert_eq!(
        auto, plain,
        "auto on a pipe is plain, so existing scripts see what they always saw"
    );
}

#[test]
fn auto_colour_follows_clicolor_force_and_json_is_never_coloured() {
    let payload = varying_log();
    let forced = kompressor()
        .env_remove("NO_COLOR")
        .env("CLICOLOR_FORCE", "1")
        .args(["compress", "--explain"])
        .write_stdin(payload.clone())
        .assert()
        .success();
    let stderr = String::from_utf8(forced.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("\u{1b}["), "auto honours CLICOLOR_FORCE");

    let (stdout, stderr) = compress_streams(
        &["--json", "--explain", "--show-output", "--color", "always"],
        &payload,
    );
    assert!(
        !stdout.contains(&0x1b),
        "JSON on standard output stays plain"
    );
    let value: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(value["explain"]["strategy"], "log");
    assert!(
        strip_sgr(&stderr).starts_with("output       "),
        "with --json the view alone goes to standard error: {stderr}"
    );
}

#[test]
fn show_output_numbers_the_payload_and_picks_out_markers() {
    let payload = varying_log();
    let (stdout, stderr) = compress_streams(&["--show-output", "--color", "always"], &payload);
    let output = String::from_utf8(stdout).unwrap();
    let view = strip_sgr(&stderr);
    let mut lines = view.lines();
    assert!(
        lines.next().unwrap().contains("read as log"),
        "the detector's verdict picks the reading: {view}"
    );
    let shown: Vec<String> = lines
        .map(|l| l.split_once(" │ ").map_or("", |(_, t)| t).to_string())
        .collect();
    let expected: Vec<&str> = output.trim_end_matches('\n').split('\n').collect();
    assert_eq!(shown, expected, "each view line is the payload's line");
    // Bold yellow opens every marker span.
    assert!(
        stderr.contains("\u{1b}[1m\u{1b}[33m["),
        "markers are highlighted: {stderr:?}"
    );

    let json =
        r#"[{"id": 1, "name": "alpha", "ok": true}, {"id": 2, "name": "beta", "ok": false}]"#;
    let (_, stderr) = compress_streams(
        &["--show-output", "--type", "json", "--color", "always"],
        json,
    );
    assert!(strip_sgr(&stderr).contains("read as json"));
}

#[test]
fn a_payload_cannot_send_its_own_escapes_to_the_terminal() {
    // Under the size gate, so it passes through untouched.
    let payload = "title\u{1b}]0;pwned\u{7}\nclear\u{1b}[2J";
    let (stdout, stderr) = compress_streams(&["--show-output", "--color", "never"], payload);
    assert_eq!(
        stdout,
        payload.as_bytes(),
        "standard output is the payload, verbatim"
    );
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert!(stderr.contains("title␛]0;pwned␇"));
    assert!(stderr.contains("clear␛[2J"));
}

#[test]
fn check_config_accepts_the_built_in_defaults_and_prints_them_back() {
    kompressor()
        .arg("check-config")
        .assert()
        .success()
        .stdout(predicate::str::contains("[server]"))
        .stdout(predicate::str::contains("min_compress_chars = 512"));
}

#[test]
fn check_config_reads_a_file_and_redacts_its_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        dir.path(),
        "kompressor.toml",
        "[server]\nlisten = \"127.0.0.1:9123\"\n\n[auth]\nsecret = \"hunter2\"\n",
    );
    kompressor()
        .args(["check-config", "--config", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("127.0.0.1:9123"))
        .stdout(predicate::str::contains("<redacted>"))
        .stdout(predicate::str::contains("hunter2").not());
}

#[test]
fn check_config_rejects_an_invalid_file_with_the_usage_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "broken.toml", "[server\nlisten = ");
    kompressor()
        .args(["check-config", "--config", path.to_str().unwrap()])
        .assert()
        .code(2);
}

#[test]
fn retrieve_returns_a_fragment_and_a_line_window_of_it() {
    use kompressor_engine::refs::ref_for;
    use kompressor_engine::types::Kind;
    use kompressor_store::SqliteRefStore;
    use kompressor_store::types::{PutMeta, RefStore, Tenant};

    let dir = tempfile::tempdir().unwrap();
    let refs_path = dir.path().join("refs.db");
    let fragment = "line one\nline two\nline three\nline four";
    let handle = ref_for(fragment);
    {
        let store = SqliteRefStore::open(&refs_path).unwrap();
        store
            .put_many(
                &Tenant::new("acme"),
                &[(handle, fragment.to_string())],
                &PutMeta::new(Kind::Log),
            )
            .unwrap();
    }

    kompressor()
        .args([
            "retrieve",
            &handle.to_string(),
            "--refs",
            refs_path.to_str().unwrap(),
            "--tenant",
            "acme",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("line one"))
        .stdout(predicate::str::contains("line four"));

    kompressor()
        .args([
            "retrieve",
            &handle.to_string(),
            "--refs",
            refs_path.to_str().unwrap(),
            "--tenant",
            "acme",
            "--lines",
            "2:3",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("line two"))
        .stdout(predicate::str::contains("line three"))
        .stdout(predicate::str::contains("line one").not())
        .stdout(predicate::str::contains("line four").not());
}

#[test]
fn retrieving_a_handle_from_another_tenant_fails_with_a_hint_that_does_not_invite_invention() {
    use kompressor_engine::refs::ref_for;
    use kompressor_engine::types::Kind;
    use kompressor_store::SqliteRefStore;
    use kompressor_store::types::{PutMeta, RefStore, Tenant};

    let dir = tempfile::tempdir().unwrap();
    let refs_path = dir.path().join("refs.db");
    let handle = ref_for("tenant acme's tool output");
    {
        let store = SqliteRefStore::open(&refs_path).unwrap();
        store
            .put_many(
                &Tenant::new("acme"),
                &[(handle, "tenant acme's tool output".to_string())],
                &PutMeta::new(Kind::Log),
            )
            .unwrap();
    }

    kompressor()
        .args([
            "retrieve",
            &handle.to_string(),
            "--refs",
            refs_path.to_str().unwrap(),
            "--tenant",
            "beta",
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("rather than reconstructing"));
}

#[test]
fn a_handle_that_is_not_shaped_like_a_handle_is_a_usage_error() {
    kompressor()
        .args(["retrieve", "refs/heads/main"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("is not a handle"));
}

#[test]
fn version_reports_the_build_and_whether_the_grammars_are_compiled_in() {
    // Against the compiled-in version rather than a literal. Pinning the
    // number made this the one test that fails on a release, which teaches
    // whoever bumps it that a red suite is routine — and it never checked
    // anything the build did not already guarantee.
    kompressor()
        .arg("version")
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "kompressor {}",
            env!("CARGO_PKG_VERSION")
        )))
        .stdout(predicate::str::contains("code-aware"));
}

#[test]
fn recoverable_cli_handles_survive_the_compress_process() {
    let dir = tempfile::tempdir().unwrap();
    let log = varying_log();
    let output = kompressor()
        .current_dir(dir.path())
        .args(["compress", "--json"])
        .write_stdin(log.clone())
        .assert()
        .success();
    let compressed: serde_json::Value =
        serde_json::from_slice(&output.get_output().stdout).unwrap();
    let refs = compressed["refs"].as_array().unwrap();
    assert!(!refs.is_empty());
    for reference in refs {
        let handle = reference["handle"].as_str().unwrap();
        let retrieved = kompressor()
            .current_dir(dir.path())
            .args(["retrieve", handle])
            .assert()
            .success();
        let fragment = std::str::from_utf8(&retrieved.get_output().stdout)
            .unwrap()
            .trim_end();
        assert!(!fragment.is_empty());
        assert!(log.contains(fragment));
        assert_eq!(
            fragment.len(),
            reference["bytes"].as_u64().unwrap() as usize
        );
    }
}

#[test]
fn a_configured_refs_path_round_trips_from_compress_to_retrieve() {
    // The packaged installs write a config naming a refs path outside the
    // working directory. `retrieve` used to ignore the configuration entirely
    // and open the compiled-in `./data/refs.db`, so every handle `compress`
    // minted on those installs failed to resolve.
    let dir = tempfile::tempdir().unwrap();
    let refs_path = dir.path().join("store").join("refs.db");
    let config = write(
        dir.path(),
        "config.toml",
        &format!(
            "[refs]\npath = {}\n",
            toml_string(refs_path.to_str().unwrap())
        ),
    );
    let config = config.to_str().unwrap();
    let log = varying_log();

    let output = kompressor()
        .current_dir(dir.path())
        .args(["compress", "--json", "--config", config])
        .write_stdin(log.clone())
        .assert()
        .success();
    let compressed: serde_json::Value =
        serde_json::from_slice(&output.get_output().stdout).unwrap();
    let refs = compressed["refs"].as_array().unwrap();
    assert!(!refs.is_empty(), "nothing was retained to retrieve");
    assert!(
        refs_path.exists(),
        "the fragments went somewhere other than the configured store"
    );
    assert!(
        !dir.path().join("data").exists(),
        "the compiled-in default store was written despite the configuration"
    );

    for reference in refs {
        let handle = reference["handle"].as_str().unwrap();
        // Named explicitly, the way a user debugging this would.
        let retrieved = kompressor()
            .current_dir(dir.path())
            .args(["retrieve", handle, "--config", config])
            .assert()
            .success();
        let fragment = std::str::from_utf8(&retrieved.get_output().stdout)
            .unwrap()
            .trim_end();
        assert!(log.contains(fragment));

        // And discovered, which is what the packaged installs actually do.
        kompressor()
            .current_dir(dir.path())
            .env("KOMPRESSOR_CONFIG", config)
            .args(["retrieve", handle])
            .assert()
            .success()
            .stdout(predicate::str::contains(fragment.to_string()));

        // `--refs` still wins over the configuration rather than being the
        // only way to reach a store.
        kompressor()
            .current_dir(dir.path())
            .args([
                "retrieve",
                handle,
                "--config",
                config,
                "--refs",
                dir.path().join("elsewhere.db").to_str().unwrap(),
            ])
            .assert()
            .code(1);
    }
}

#[test]
fn cli_falls_back_when_fragments_cannot_survive_exit() {
    for refs_config in [
        "backend = \"memory\"",
        "path = \"blocked/refs.db\"",
        "max_bytes = 1",
    ] {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "blocked", "a file, not a directory");
        let config = write(
            dir.path(),
            "config.toml",
            &format!("[refs]\n{refs_config}\n"),
        );
        let log = varying_log();
        let output = kompressor()
            .current_dir(dir.path())
            .args(["compress", "--json", "--config", config.to_str().unwrap()])
            .write_stdin(log.clone())
            .assert()
            .success();
        let compressed: serde_json::Value =
            serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert_eq!(compressed["content"], log);
        assert!(compressed["refs"].as_array().unwrap().is_empty());
        assert!(compressed["applied"].as_array().unwrap().is_empty());
    }
}

/// A six-thousand-step training loop, optionally interrupted at step 3000.
///
/// The shape matters: every line shares a template with its neighbour and
/// differs only in a varying tail, which is what makes detection read it as a
/// uniform stream and hand it to the head-and-tail sampler.
fn training_log(interruption: &[&str]) -> String {
    let mut lines: Vec<String> = vec!["Loading dataset /data/train.jsonl".to_string()];
    for step in 1..=6000 {
        lines.push(format!(
            "epoch 1 step {step}/6000 loss=1.8520 lr=0.000300 tok/s=50000"
        ));
        if step == 3000 {
            lines.extend(interruption.iter().map(|line| (*line).to_string()));
        }
    }
    lines.push("Training complete".to_string());
    lines.join("\n")
}

/// `compress --json --explain` over a payload, in a directory of its own so the
/// handles it mints can be fetched back afterwards.
fn compress_explaining(payload: &str, dir: &Path) -> serde_json::Value {
    let assert = Command::new(env!("CARGO_BIN_EXE_kompressor"))
        .env_remove("KOMPRESSOR_CONFIG")
        .env("XDG_CONFIG_HOME", no_config_dir())
        .current_dir(dir)
        .args(["compress", "--json", "--explain"])
        .write_stdin(payload.to_string())
        .assert()
        .success();
    serde_json::from_slice(&assert.get_output().stdout).expect("one JSON object")
}

#[test]
fn a_crash_buried_in_a_training_log_stays_visible() {
    // The reported failure: 353KB of training log went to 11 lines — five
    // steps, a marker, three steps — with `Fatal Python error: Segmentation
    // fault` inside the fragment. It was retrievable, and nothing in the
    // output said there was anything worth retrieving.
    let dir = tempfile::tempdir().unwrap();
    let value = compress_explaining(
        &training_log(&[
            "Fatal Python error: Segmentation fault",
            "Segmentation fault (core dumped)",
            "Restarting worker 3 from checkpoint step-2999",
        ]),
        dir.path(),
    );

    let content = value["content"].as_str().unwrap();
    for line in [
        "Fatal Python error: Segmentation fault",
        "Segmentation fault (core dumped)",
        "Restarting worker 3 from checkpoint step-2999",
    ] {
        assert!(
            content.contains(line),
            "{line:?} must survive in:\n{content}"
        );
    }

    // It is still a uniform stream — the fix routes it, it does not reclassify
    // it — and the route it took is the one that scores errors.
    let detection = &value["explain"]["detection"];
    assert_eq!(detection["uniform_stream"], true);
    assert_eq!(detection["error_signal"], true);
    assert_eq!(value["explain"]["strategy"], "log");
    // and the diversion is visible to analytics, which read `kind`
    assert_eq!(value["kind"], "log");

    // Keeping the crash costs about a kilobyte out of 353.
    assert!(
        value["saved_pct"].as_f64().unwrap() > 99.0,
        "still compresses hard, got {}",
        value["saved_pct"]
    );

    // The routine steps it did elide remain fetchable. `retrieve` truncates a
    // fragment this size by default, so assert on a line near its head rather
    // than one in the middle that the cap cuts off.
    let handle = value["refs"][0]["handle"].as_str().expect("a handle");
    Command::new(env!("CARGO_BIN_EXE_kompressor"))
        .env_remove("KOMPRESSOR_CONFIG")
        .env("XDG_CONFIG_HOME", no_config_dir())
        .current_dir(dir.path())
        .args([
            "retrieve",
            handle,
            "--refs",
            dir.path().join("data/refs.db").to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("step 20/6000"));
}

#[test]
fn a_native_crash_with_no_python_header_stays_visible() {
    // `Fatal Python error:` matches on `fatal` and on `error`, so a
    // CPython-wrapped segfault was always scored. A process that dies under
    // any other runtime says none of those words.
    let dir = tempfile::tempdir().unwrap();
    let value = compress_explaining(
        &training_log(&[
            "Segmentation fault (core dumped)",
            "Received signal 11 SIGSEGV, address not mapped to object",
            "Restarting worker 3 from checkpoint step-2999",
        ]),
        dir.path(),
    );

    let content = value["content"].as_str().unwrap();
    assert!(
        content.contains("Segmentation fault (core dumped)"),
        "the crash must survive without a Python header:\n{content}"
    );
    assert!(content.contains("SIGSEGV"), "and so must the signal line");
    assert_eq!(value["explain"]["detection"]["error_signal"], true);
    assert_eq!(value["kind"], "log");
}

#[test]
fn a_clean_training_log_still_samples_head_and_tail() {
    // The other half of the bargain: diverting every uniform stream to the
    // scored path would cost a clean progress log its ratio for nothing.
    let dir = tempfile::tempdir().unwrap();
    let value = compress_explaining(&training_log(&[]), dir.path());

    let detection = &value["explain"]["detection"];
    assert_eq!(detection["uniform_stream"], true);
    assert_eq!(detection["error_signal"], false, "nothing went wrong in it");
    assert_eq!(value["explain"]["strategy"], "listing");
    assert_eq!(value["kind"], "listing");
    assert!(
        value["content"]
            .as_str()
            .unwrap()
            .contains("entries omitted"),
        "the sampler's marker, not the log path's"
    );
    assert!(
        value["saved_pct"].as_f64().unwrap() > 99.5,
        "head-and-tail sampling stays as aggressive as it was, got {}",
        value["saved_pct"]
    );
}

#[test]
fn the_failures_a_long_run_actually_dies_of_all_stay_visible() {
    // The segfault was one member of a family. Probing the vocabulary against
    // real messages found five of eight common operational failures elided
    // with no hint, because `Permission denied`, `Connection refused`,
    // `Operation timed out` and `No space left on device` carry none of the
    // words the scorer knew. Each of these is a whole run lost.
    for failure in [
        "ls: cannot open directory '/srv/data/shard_0200': Permission denied",
        "ConnectionRefusedError: [Errno 111] Connection refused",
        "curl: (28) Operation timed out after 30001 milliseconds",
        "OSError: [Errno 28] No space left on device",
        "thread 'main' panicked at src/worker.rs:412",
        "Aborted (core dumped)",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let value = compress_explaining(&training_log(&[failure]), dir.path());
        assert!(
            value["content"].as_str().unwrap().contains(failure),
            "{failure:?} must survive, got:\n{}",
            value["content"].as_str().unwrap()
        );
        assert!(
            value["saved_pct"].as_f64().unwrap() > 99.0,
            "and keeping it must stay nearly free, got {}",
            value["saved_pct"]
        );
    }
}

/// The payload from the report, line for line.
///
/// Reproduced faithfully rather than simplified: the loss decays and `tok/s`
/// varies per step, so each line differs from its neighbour in three fields
/// rather than one. That matters — a stream whose lines vary more is a weaker
/// uniform-stream signal, and a test built on a constant `loss=` would be an
/// easier payload than the one that was filed.
///
/// Python's Mersenne Twister is not reproduced, so the bytes are not identical
/// to the reporter's; the shape, the field count and the size are.
fn reported_training_log() -> String {
    let mut seed: u64 = 3;
    let mut next = move || {
        // xorshift64*, so the varying tail is deterministic across runs
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        48_000 + (seed.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % 4_001
    };
    let mut lines: Vec<String> = vec!["Loading dataset /data/train.jsonl".to_string()];
    let mut loss = 2.5f64;
    for step in 1..=6000 {
        loss *= 0.9999;
        lines.push(format!(
            "epoch 1 step {step}/6000 loss={loss:.4} lr=0.000300 tok/s={}",
            next()
        ));
        if step == 3000 {
            lines.push("Fatal Python error: Segmentation fault".to_string());
            lines.push("Segmentation fault (core dumped)".to_string());
            lines.push("Restarting worker 3 from checkpoint step-2999".to_string());
        }
    }
    lines.push("Training complete".to_string());
    lines.join("\n")
}

#[test]
fn the_reported_segfault_buried_in_a_training_log_is_no_longer_hidden() {
    // Reported: 353,063 chars went to 556 — the first five steps, the last
    // three, and `[... 5995 entries omitted [ref:k_…]]`. The segfault was
    // inside that fragment. It was retrievable, and nothing in the output
    // said there was anything worth retrieving.
    let dir = tempfile::tempdir().unwrap();
    let payload = reported_training_log();
    assert!(
        (340_000..370_000).contains(&payload.len()),
        "the reported payload was 353,063 chars; this one is {}",
        payload.len()
    );
    let value = compress_explaining(&payload, dir.path());
    let content = value["content"].as_str().unwrap();

    // The symptom, named exactly as the report named it.
    assert_eq!(
        value["explain"]["detection"]["uniform_stream"], true,
        "the report's `detection.uniform_stream: true`"
    );
    for line in [
        "Fatal Python error: Segmentation fault",
        "Segmentation fault (core dumped)",
        "Restarting worker 3 from checkpoint step-2999",
    ] {
        assert!(
            content.contains(line),
            "{line:?} was inside the fragment and must now be in the output:\n{content}"
        );
    }
    assert!(
        !content.contains("entries omitted"),
        "`entries omitted` is the sampler's marker — the report's failure mode:\n{content}"
    );

    // …and the compression the report measured is substantially kept: 99.84%
    // became 99.5%, about a kilobyte of the 353.
    assert!(
        value["saved_pct"].as_f64().unwrap() > 99.0,
        "got {}",
        value["saved_pct"]
    );
}

/// `kompressor setup` asks the service's binary whether it reads overlays by
/// exactly this probe (`setup::service::reads_overlays`): a base and one
/// overlay that changes a value, through `check-config`. This build must pass
/// it, or setup would refuse to configure a service running this very binary.
#[test]
fn check_config_applies_and_names_an_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("probe.toml");
    std::fs::write(&base, "[engine]\nmode = \"aggressive\"\n").unwrap();
    std::fs::create_dir(dir.path().join("probe.d")).unwrap();
    std::fs::write(
        dir.path().join("probe.d/50.toml"),
        "[engine]\nmode = \"lossless\"\n",
    )
    .unwrap();
    kompressor()
        .args(["check-config", "--config"])
        .arg(&base)
        .assert()
        .success()
        .stdout(predicate::str::contains("mode = \"lossless\""))
        .stderr(predicate::str::contains("# overlay"));
}
