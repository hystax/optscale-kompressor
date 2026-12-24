use super::fold::Identity;
use super::score::{ERROR, TRACE, WARN, crush_scored, warning_fingerprint};
use super::tests::{assert_no_orphan_refs, ctx, options, recoverable, scored, scored_payload};
use super::*;
use crate::text::{join_lines, split_lines};
use crate::types::Mode;

#[test]
fn the_scored_path_keeps_error_context_and_reports_what_it_omitted() {
    let lines = scored_payload();
    let content = join_lines(&lines);
    let opts = options(Mode::Recoverable, 5);
    let mut refs = recoverable();
    let out =
        crush_log(&content, &opts, &ctx(), &mut refs, Identity::Values).expect("60 lines score");

    assert!(
        out.contains("ERROR unable to reach cache node 4"),
        "got {out:?}"
    );
    assert!(
        out.contains("at cache::connect(cache.rs)"),
        "the frame under the error is context, got {out:?}"
    );
    for (offset, line) in lines.iter().enumerate().take(12).skip(5) {
        assert!(
            out.contains(line),
            "line {offset} is within three of the error and must be kept"
        );
    }
    assert!(out.contains("log lines omitted"), "got {out:?}");

    // the counts in the marker describe exactly the lines that went
    let missing: Vec<&String> = lines.iter().filter(|line| !out.contains(*line)).collect();
    let errors = missing.iter().filter(|line| ERROR.is_match(line)).count();
    let warnings = missing.iter().filter(|line| WARN.is_match(line)).count();
    assert!(
        out.contains(&format!("; {errors} ERROR, {warnings} WARN]")),
        "marker must report {errors} ERROR / {warnings} WARN, got {out:?}"
    );
    assert_no_orphan_refs(&out, &refs);
}

#[test]
fn an_exception_line_without_an_error_word_is_kept_and_counted() {
    // `KeyError: 'user_id'` names its failure in the class name and nowhere
    // else; `\berror\b` cannot see `Error` glued to `Key`. Scored as an
    // ordinary line, it went behind the handle and the marker said
    // `0 ERROR` over the one line that explains the run.
    let mut lines: Vec<String> = (0..80)
        .map(|index| format!("INFO scanning widget number {index} of the shelf inventory"))
        .collect();
    lines[5] = "WARNING: retry attempt 1 for job 77".to_string();
    lines[40] = "Traceback (most recent call last):".to_string();
    lines[41] = r#"  File "/srv/app/jobs.py", line 12, in run"#.to_string();
    lines[42] = "    owner = row['user_id']".to_string();
    lines[43] = "KeyError: 'user_id'".to_string();
    lines[60] = "java.lang.NullPointerException: owner is null".to_string();
    let content = join_lines(&lines);
    let mut refs = recoverable();
    let out = crush_scored(
        &split_lines(&content),
        &options(Mode::Recoverable, 5),
        &mut refs,
    )
    .expect("the warning scores");

    for line in [
        "KeyError: 'user_id'",
        "java.lang.NullPointerException: owner is null",
        "Traceback (most recent call last):",
    ] {
        assert!(out.contains(line), "{line:?} must survive, got {out:?}");
    }
    let missing: Vec<&String> = lines.iter().filter(|line| !out.contains(*line)).collect();
    let errors = missing.iter().filter(|line| ERROR.is_match(line)).count();
    assert!(
        out.contains(&format!("; {errors} ERROR, ")),
        "marker must report {errors} ERROR, got {out:?}"
    );
    assert_no_orphan_refs(&out, &refs);
}

#[test]
fn the_scored_path_never_drops_a_marker_an_earlier_stage_left() {
    let mut lines = scored_payload();
    // an uninteresting-looking line that is in fact a handle into the store
    let marker = "[... 9 rows omitted [ref:k_abcdefghijkl]]".to_string();
    lines[20] = marker.clone();
    let content = join_lines(&lines);
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 5),
        &ctx(),
        &mut refs,
        Identity::Values,
    )
    .expect("60 lines score");
    assert!(
        out.contains(&marker),
        "dropping it would strand a ref nothing can retrieve, got {out:?}"
    );
}

#[test]
fn a_warning_fingerprint_normalises_only_the_right_of_the_separator() {
    assert_eq!(
        warning_fingerprint("WARNING: retry attempt 1 for job 77"),
        warning_fingerprint("WARNING: retry attempt 2 for job 78"),
    );
    assert_ne!(
        warning_fingerprint("WARNING: disk full: /dev/sda1"),
        warning_fingerprint("WARNING: socket closed: peer 10"),
        "distinct classes of warning keep distinct fingerprints"
    );
    assert_eq!(
        warning_fingerprint("WARN: leak at 0xdeadbeefcafe"),
        "WARN: leak at <addr>"
    );
    assert_eq!(
        warning_fingerprint("no separator here"),
        "no separator here"
    );
}

#[test]
fn a_trace_frame_outscores_the_ordinary_line_it_looks_like() {
    assert!(TRACE.is_match("  File \"app.py\", line 42, in handler"));
    assert!(TRACE.is_match("    at server::run(main.rs)"));
    assert!(TRACE.is_match("Caused by: io error"));
    assert!(!TRACE.is_match("at the end of the run"));
}

/// A payload with diagnostics keeps the scored reading's right of way, so a
/// shorter fold can never displace the path that preserves errors.
#[test]
fn an_error_bearing_payload_still_takes_the_scored_path() {
    let mut content = String::new();
    for n in 0..120 {
        content.push_str(&format!(
            "2026-01-02T03:04:00Z INFO served id={n} status=200\n"
        ));
    }
    content.push_str("2026-01-02T03:05:00Z ERROR db connection refused attempt=1\n");
    let opts = options(Mode::Recoverable, 20);
    let mut refs = opts.collector();
    let out = crush_log(&content, &opts, &ctx(), &mut refs, Identity::ValuesAndNames)
        .expect("a long log compresses");
    assert!(
        out.contains("ERROR db connection refused"),
        "the error has to be in the output: {out}"
    );
}

/// A six-thousand-step training log whose worker dies two thirds of the
/// way through. `crash` is the three lines that announce it.
fn training_log_with(crash: &[&str]) -> String {
    let mut lines: Vec<String> = vec!["Loading dataset /data/train.jsonl".to_string()];
    for step in 1..=6000 {
        lines.push(format!(
            "epoch 1 step {step}/6000 loss=1.8520 lr=0.000300 tok/s=50000"
        ));
        if step == 3000 {
            lines.extend(crash.iter().map(|line| (*line).to_string()));
        }
    }
    lines.push("Training complete".to_string());
    join_lines(&lines)
}

#[test]
fn a_native_crash_survives_the_scored_path_without_a_python_header() {
    // `Fatal Python error:` would match on `fatal` and on `error`, so a
    // CPython-wrapped segfault was always kept. A process that dies under
    // any other runtime says none of those words, and was dropped out of
    // the middle of the log while the marker reported `0 ERROR`.
    let content = training_log_with(&[
        "Segmentation fault (core dumped)",
        "Received signal 11 SIGSEGV, address not mapped to object",
        "Restarting worker 3 from checkpoint step-2999",
    ]);
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 5),
        &ctx(),
        &mut refs,
        Identity::Values,
    )
    .expect("6000 lines score");

    assert!(
        out.contains("Segmentation fault (core dumped)"),
        "the crash must survive, got {out:?}"
    );
    assert!(
        out.contains("SIGSEGV"),
        "the signal line must survive, got {out:?}"
    );
    assert_no_orphan_refs(&out, &refs);
}

#[test]
fn the_marker_makes_no_error_claim_when_it_had_no_error_vocabulary() {
    // `0 ERROR, 0 WARN` over a span the scorer never searched for errors is
    // a claim it cannot support: it means "nothing matched words I know",
    // and it reads as "nothing is wrong in here". Only a payload that
    // exercised the vocabulary earns the count.
    let lines: Vec<String> = (0..200)
        .map(|index| format!("tick {index} of the shelf inventory"))
        .chain(std::iter::once("Summary: 200 ticks".to_string()))
        .collect();
    let content = join_lines(&lines);
    let mut refs = recoverable();
    let out = crush_scored(
        &split_lines(&content),
        &options(Mode::Recoverable, 5),
        &mut refs,
    )
    .expect("the summary line scores");

    assert!(out.contains("omitted"), "it must still omit, got {out:?}");
    assert!(
        !out.contains("ERROR"),
        "no error vocabulary was exercised, so the marker must not count \
             errors it never looked for: {out:?}"
    );
}

#[test]
fn the_marker_still_reports_counts_when_the_vocabulary_was_exercised() {
    // The other half of the rule: when the payload did carry error words,
    // the scorer found them and kept them, so a zero in the omitted span
    // means "nothing wrong went behind the handle" and is worth saying.
    let content = training_log_with(&[
        "Fatal Python error: Segmentation fault",
        "Segmentation fault (core dumped)",
        "Restarting worker 3 from checkpoint step-2999",
    ]);
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 5),
        &ctx(),
        &mut refs,
        Identity::Values,
    )
    .expect("6000 lines score");
    assert!(
        out.contains("ERROR, ") && out.contains(" WARN]"),
        "the count is supported here and must be reported, got {out:?}"
    );
}

/// Every term the vocabulary claims to recognise, asserted one by one.
///
/// This table exists because the alternation was once written across
/// several source lines with a trailing `\` on each, which inside a Rust
/// *raw* string is a literal backslash and a newline rather than a line
/// continuation. Five terms silently came to require a trailing newline and
/// matched nothing; the compression gates did not move, because no corpus
/// payload contained them. Only naming each term catches that.
#[test]
fn the_error_vocabulary_recognises_every_term_it_claims() {
    for line in [
        "ERROR unable to reach cache node 4",
        "build failed after 3 retries",
        "FAILURE: task :app:compile",
        "Fatal Python error: Segmentation fault",
        "thread 'main' panicked at src/main.rs:4",
        "Uncaught exception in handler",
        "CRITICAL disk controller offline",
        "Segmentation fault (core dumped)",
        "segfault at 0 ip 00007f sp 00007f error 4",
        "Received signal 11 SIGSEGV, address not mapped to object",
        "SIGABRT received, dumping core",
        "double free or corruption (out)",
        "*** stack smashing detected ***",
        "CUDA out of memory. Tried to allocate 2.00 GiB",
        "Out of memory: oom-killed process 1234",
        "terminate called after throwing an instance of 'std::bad_alloc'",
        "Aborted (core dumped)",
        "ls: cannot open directory '/srv/x': Permission denied",
        "mount: /mnt: access denied",
        "chown: changing ownership: Operation not permitted",
        "ConnectionRefusedError: [Errno 111] Connection refused",
        "upstream connection reset by peer",
        "write: broken pipe",
        "curl: (28) Operation timed out after 30001 milliseconds",
        "OSError: [Errno 28] No space left on device",
        "cannot write checkpoint: disk full",
        "touch: cannot touch '/x': Read-only file system",
        "accept: too many open files",
        "bind: address already in use",
        "deadlock detected while waiting on lock 7",
        "KeyError: 'user_id'",
        "json.decoder.JSONDecodeError: Expecting value: line 1 column 1",
        "java.lang.NullPointerException: owner is null",
        "Caused by: org.postgresql.util.PSQLException: relation missing",
        "Uncaught TypeError: x is undefined",
        "Traceback (most recent call last):",
    ] {
        assert!(
            ERROR.is_match(line),
            "the vocabulary must recognise {line:?}"
        );
    }

    // …and the words deliberately left out, so a later widening is a
    // decision rather than an accident.
    for line in [
        "Killed",
        "killed 3 stale workers",
        "config: timeout=30",
        "no such file or directory",
        "W&B: run limit reached, metrics will be dropped",
        "registered MyErrorHandler for /api",
        "metrics: errorCount=0 exceptionsSeen=0",
        "mounted ErrorBoundary around <App>",
        // an exception class named in source, not raised
        "125:        except NotAMemberError:",
        "    raise KeyError(name)",
        "class QuotaError(ValueError):",
    ] {
        assert!(
            !ERROR.is_match(line),
            "{line:?} is deliberately not error vocabulary"
        );
    }
}

/// A distinct word per index, so lines do not collapse into one template
/// and the adaptive budget has room to choose.
fn word(i: usize) -> String {
    let letters = b"bcdfghjklmnpqrstvwxz";
    let mut n = i + 7;
    let mut out = String::new();
    for _ in 0..4 {
        out.push(letters[n % letters.len()] as char);
        n = n / letters.len() + 3 * i + 1;
    }
    out
}

#[test]
fn debug_chatter_does_not_displace_info_lines() {
    // DEBUG lines come first, so while every line without signal scored
    // alike, the earliest-line tie break handed the spare budget to them.
    let mut content = String::new();
    for i in 0..150 {
        content.push_str(&format!("DEBUG probe {} {} hit\n", word(i), word(i + 500)));
    }
    for i in 0..20 {
        content.push_str(&format!(
            "INFO stage {} finished {}\n",
            word(i + 1000),
            word(i + 2000)
        ));
    }
    for i in 0..10 {
        content.push_str(&format!("TRACE poll {}\n", word(i + 3000)));
    }
    content.push_str("ERROR stage checksum mismatch");
    let lines = split_lines(&content);
    let mut refs = recoverable();
    let out = crush_scored(&lines, &options(Mode::Recoverable, 0), &mut refs).expect("scored");
    assert_no_orphan_refs(&out, &refs);
    let debug = out.lines().filter(|l| l.starts_with("DEBUG")).count();
    let info = out.lines().filter(|l| l.starts_with("INFO")).count();
    assert_eq!(
        debug, 0,
        "no DEBUG line takes a slot an INFO line wanted:\n{out}"
    );
    assert!(info > 0, "the spare budget goes to INFO lines:\n{out}");
}

#[test]
fn the_last_error_of_a_long_cascade_keeps_its_context() {
    let mut content = String::new();
    for i in 0..30 {
        content.push_str(&format!("worker {i}: ERROR retry budget exhausted\n"));
        for j in 0..12 {
            content.push_str(&format!("worker {i}: progress tick {j}\n"));
        }
    }
    content.push_str("context line before the end\n");
    content.push_str("FATAL: giving up after 30 workers failed\n");
    for j in 0..40 {
        content.push_str(&format!("cleanup {j}\n"));
    }
    let out = scored(&content);
    assert!(
        out.contains("context line before the end\nFATAL: giving up"),
        "the final failure keeps the lines before it:\n{out}"
    );
}

#[test]
fn a_marker_names_the_exceptions_it_hides_and_only_those() {
    let mut content = String::from("ERROR start: KeyError: 'id'\n");
    for i in 0..60 {
        content.push_str(&format!("step {i} ok\n"));
        if i == 30 {
            content.push_str("  raised ZeroDivisionError in helper\n");
            content.push_str("  then TimeoutError while retrying\n");
            content.push_str("  and KeyError: 'id' again\n");
        }
    }
    content.push_str("SUMMARY: 1 failed\n");
    let out = scored(&content);
    let marker = out
        .lines()
        .find(|line| line.contains("hides "))
        .unwrap_or_else(|| panic!("a marker names what it hides:\n{out}"));
    assert!(
        marker.contains("; hides TimeoutError, ZeroDivisionError]"),
        "sorted, and KeyError is already on screen: {marker}"
    );
}

#[test]
fn a_marker_lists_at_most_five_names() {
    let names = [
        "AError", "BError", "CError", "DError", "EError", "FError", "GError",
    ];
    let mut lines: Vec<String> = vec!["ERROR boot failed".into()];
    for i in 0..80 {
        lines.push(format!("tick {i}"));
    }
    for name in names {
        lines.push(format!("  noted {name} in a dependency"));
    }
    for i in 0..80 {
        lines.push(format!("tock {i}"));
    }
    lines.push("SUMMARY done".into());
    let out = scored(&lines.join("\n"));
    assert!(
        out.contains("; hides AError, BError, CError, DError, EError and 2 more]"),
        "got:\n{out}"
    );
}
