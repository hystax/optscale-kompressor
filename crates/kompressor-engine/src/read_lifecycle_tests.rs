use super::*;

fn msg<'a>(tool: &'a str, path: &'a str) -> ReadMessage<'a> {
    ReadMessage {
        tool_name: Some(tool),
        path: Some(path),
        protected: false,
        failed: false,
    }
}

/// An ordinary conversation turn: no tool, no path.
fn plain<'a>() -> ReadMessage<'a> {
    ReadMessage {
        tool_name: None,
        path: None,
        protected: false,
        failed: false,
    }
}

#[test]
fn a_read_followed_by_a_write_to_the_same_file_is_stale() {
    let messages = [msg("Read", "src/a.rs"), msg("Edit", "src/a.rs")];
    let states = classify_reads(&messages, 0);
    assert_eq!(states.get(&0), Some(&ReadState::Stale));
    assert_eq!(states.len(), 1, "only reads are classified");
}

#[test]
fn a_write_before_the_read_leaves_it_fresh() {
    let messages = [msg("Write", "src/a.rs"), msg("Read", "src/a.rs")];
    assert_eq!(
        classify_reads(&messages, 0).get(&1),
        Some(&ReadState::Fresh)
    );
}

#[test]
fn a_write_to_a_different_file_leaves_the_read_fresh() {
    let messages = [msg("read", "src/a.rs"), msg("edit", "src/b.rs")];
    assert_eq!(
        classify_reads(&messages, 0).get(&0),
        Some(&ReadState::Fresh)
    );
}

#[test]
fn every_writing_tool_invalidates_a_read() {
    for tool in ["edit", "write", "write_file", "apply_patch", "Apply_Patch"] {
        let messages = [msg("read_file", "a.rs"), msg(tool, "a.rs")];
        assert_eq!(
            classify_reads(&messages, 0).get(&0),
            Some(&ReadState::Stale),
            "{tool} should invalidate"
        );
    }
}

#[test]
fn a_tool_that_is_neither_read_nor_write_is_ignored() {
    let messages = [msg("Bash", "src/a.rs"), msg("grep", "src/a.rs")];
    assert!(classify_reads(&messages, 0).is_empty());
}

#[test]
fn a_message_without_a_path_is_ignored() {
    let messages = [
        plain(),
        ReadMessage {
            tool_name: Some("read"),
            path: None,
            protected: false,
            failed: false,
        },
    ];
    assert!(classify_reads(&messages, 0).is_empty());
}

#[test]
fn a_read_inside_the_frozen_prefix_is_never_rewritten() {
    let messages = [msg("read", "src/a.rs"), msg("edit", "src/a.rs")];
    // index 0 is inside the first message of the frozen prefix
    assert_eq!(
        classify_reads(&messages, 1).get(&0),
        Some(&ReadState::Fresh)
    );
    assert_eq!(
        classify_reads(&messages, 0).get(&0),
        Some(&ReadState::Stale)
    );
}

#[test]
fn a_protected_read_is_never_rewritten() {
    let messages = [
        ReadMessage {
            tool_name: Some("read"),
            path: Some("src/a.rs"),
            protected: true,
            failed: false,
        },
        msg("edit", "src/a.rs"),
    ];
    assert_eq!(
        classify_reads(&messages, 0).get(&0),
        Some(&ReadState::Fresh)
    );
}

#[test]
fn the_same_file_spelled_differently_is_still_the_same_file() {
    let messages = [msg("Read", "./src/a.rs"), msg("Edit", "src\\a.rs")];
    assert_eq!(
        classify_reads(&messages, 0).get(&0),
        Some(&ReadState::Stale)
    );
}

#[test]
fn only_the_reads_before_the_write_go_stale() {
    let messages = [
        msg("read", "a.rs"),
        msg("edit", "a.rs"),
        msg("read", "a.rs"),
    ];
    let states = classify_reads(&messages, 0);
    assert_eq!(states.get(&0), Some(&ReadState::Stale));
    assert_eq!(
        states.get(&2),
        Some(&ReadState::Fresh),
        "the re-read is current"
    );
}

#[test]
fn normalisation_folds_the_spellings_a_harness_produces() {
    assert_eq!(normalize_path("src\\a.rs"), "src/a.rs");
    assert_eq!(normalize_path("./src/a.rs"), "src/a.rs");
    assert_eq!(normalize_path("././src/a.rs"), "src/a.rs");
    assert_eq!(normalize_path("src//a.rs"), "src/a.rs");
    assert_eq!(normalize_path("src/./a.rs"), "src/a.rs");
    assert_eq!(normalize_path("/src//a.rs"), "/src/a.rs");
    assert_eq!(normalize_path("src/a.rs"), "src/a.rs");
}

#[test]
fn normalisation_keeps_what_names_a_different_file() {
    // A leading dot is part of the name, `..` leaves the directory, and a
    // leading slash is the root rather than the working directory.
    assert_eq!(normalize_path(".env"), ".env");
    assert_eq!(normalize_path("./.env"), ".env");
    assert_eq!(normalize_path("../src/a.rs"), "../src/a.rs");
    assert_eq!(normalize_path("/etc/config"), "/etc/config");
    // Not resolved: through a symlink, `a/..` is not where `a` came from.
    assert_eq!(normalize_path("a/../b.rs"), "a/../b.rs");
}

#[test]
fn a_write_to_a_different_file_with_a_similar_spelling_leaves_the_read_fresh() {
    for (read, write) in [
        (".env", "env"),
        ("src/a.rs", "../src/a.rs"),
        ("/etc/config", "etc/config"),
    ] {
        let messages = [msg("Read", read), msg("Write", write)];
        assert_eq!(
            classify_reads(&messages, 0).get(&0),
            Some(&ReadState::Fresh),
            "a write to {write} says nothing about {read}"
        );
    }
}

#[test]
fn a_failed_write_leaves_the_read_fresh() {
    let messages = [
        msg("read", "src/a.rs"),
        ReadMessage {
            tool_name: Some("edit"),
            path: Some("src/a.rs"),
            protected: false,
            failed: true,
        },
    ];
    assert_eq!(
        classify_reads(&messages, 0).get(&0),
        Some(&ReadState::Fresh)
    );
}

#[test]
fn a_failure_is_read_off_the_first_line_only() {
    assert!(reports_failure("ERROR: permission denied; file unchanged"));
    assert!(reports_failure(
        "\n  <tool_use_error>File has not been read yet."
    ));
    assert!(reports_failure(
        "apply_patch verification failed: no such hunk"
    ));
    assert!(!reports_failure(
        "The file a.rs has been updated.\nerror: kept"
    ));
    assert!(!reports_failure("ok"));
    assert!(!reports_failure(""));
}

#[test]
fn classification_is_stable_across_runs() {
    let messages = [
        msg("read", "a.rs"),
        msg("read", "b.rs"),
        msg("edit", "b.rs"),
    ];
    let once = classify_reads(&messages, 0);
    let twice = classify_reads(&messages, 0);
    assert_eq!(once, twice);
    assert_eq!(
        once.keys().copied().collect::<Vec<_>>(),
        vec![0, 1],
        "keys come back in message order"
    );
}

fn turn<'a>() -> LedgerMessage<'a> {
    LedgerMessage {
        tool_name: None,
        path: None,
        protected: false,
        failed: false,
        range: None,
        assistant: true,
        bytes: 0,
    }
}

fn call<'a>(tool: &'a str, path: &'a str, range: Option<(u64, u64)>) -> LedgerMessage<'a> {
    LedgerMessage {
        tool_name: Some(tool),
        path: Some(path),
        protected: false,
        failed: false,
        range,
        assistant: false,
        bytes: 10_000,
    }
}

const WHOLE: Option<(u64, u64)> = Some((1, 2_001));
const BOTH: ReadPolicy = ReadPolicy {
    superseded: true,
    matured: Some(Maturity {
        quiesce_turns: 5,
        max_hold_turns: 25,
        min_bytes: 2_048,
    }),
};
const SUPERSEDED_ONLY: ReadPolicy = ReadPolicy {
    superseded: true,
    matured: None,
};

fn first(messages: &[LedgerMessage], policy: &ReadPolicy) -> Option<ReadDecision> {
    decide_reads(messages, policy).get(&0).copied()
}

#[test]
fn a_later_read_supersedes_only_what_it_contains() {
    let pair = |earlier, later| [call("Read", "a.rs", earlier), call("Read", "a.rs", later)];
    let superseded = Some(ReadDecision::Superseded);
    // Whole covers whole and any part; a part covers a part inside it.
    assert_eq!(first(&pair(WHOLE, WHOLE), &SUPERSEDED_ONLY), superseded);
    assert_eq!(
        first(&pair(Some((40, 60)), WHOLE), &SUPERSEDED_ONLY),
        superseded
    );
    assert_eq!(
        first(&pair(Some((40, 60)), Some((30, 80))), &SUPERSEDED_ONLY),
        superseded
    );
    assert_eq!(
        first(&pair(Some((40, 60)), Some((40, 60))), &SUPERSEDED_ONLY),
        superseded
    );
    // A part does not cover the whole, nor a range it only overlaps.
    assert_eq!(first(&pair(WHOLE, Some((40, 60))), &SUPERSEDED_ONLY), None);
    assert_eq!(
        first(&pair(Some((40, 60)), Some((50, 90))), &SUPERSEDED_ONLY),
        None
    );
    // A selection that is not understood covers nothing, and is covered
    // by nothing.
    assert_eq!(first(&pair(Some((40, 60)), None), &SUPERSEDED_ONLY), None);
    assert_eq!(first(&pair(None, WHOLE), &SUPERSEDED_ONLY), None);
    // The later read is never the superseded one.
    assert_eq!(decide_reads(&pair(WHOLE, WHOLE), &SUPERSEDED_ONLY).len(), 1);
}

/// A repeat read can come back as a stub that sends the model to the earlier
/// result. Judged on the range it asked for, that stub superseded the only
/// copy of the content.
#[test]
fn a_later_read_that_came_back_smaller_supersedes_nothing() {
    let stub = LedgerMessage {
        bytes: 120,
        ..call("Read", "a.rs", WHOLE)
    };
    let messages = [call("Read", "a.rs", WHOLE), stub];
    assert_eq!(first(&messages, &SUPERSEDED_ONLY), None);

    // The same size, or larger, still covers it.
    let grown = LedgerMessage {
        bytes: 10_001,
        ..call("Read", "a.rs", WHOLE)
    };
    assert_eq!(
        first(&[call("Read", "a.rs", WHOLE), grown], &SUPERSEDED_ONLY),
        Some(ReadDecision::Superseded)
    );
}

#[test]
fn superseding_needs_the_same_file_a_successful_read_and_the_setting() {
    let other_file = [call("Read", "a.rs", WHOLE), call("Read", "b.rs", WHOLE)];
    assert_eq!(first(&other_file, &SUPERSEDED_ONLY), None);

    let mut failed = [call("Read", "a.rs", WHOLE), call("Read", "a.rs", WHOLE)];
    failed[1].failed = true;
    assert_eq!(
        first(&failed, &SUPERSEDED_ONLY),
        None,
        "the second read returned no file"
    );

    let again = [call("Read", "a.rs", WHOLE), call("Read", "a.rs", WHOLE)];
    assert_eq!(
        first(&again, &ReadPolicy::default()),
        None,
        "off unless asked for"
    );

    let mut protected = [call("Read", "a.rs", WHOLE), call("Read", "a.rs", WHOLE)];
    protected[0].protected = true;
    assert_eq!(first(&protected, &SUPERSEDED_ONLY), None);

    // The spellings findings.md #4 found colliding stay different files.
    for (read, reread) in [
        (".env", "env"),
        ("src/a.rs", "../src/a.rs"),
        ("/etc/x", "etc/x"),
    ] {
        let pair = [call("Read", read, WHOLE), call("Read", reread, WHOLE)];
        assert_eq!(first(&pair, &BOTH), None, "{read} and {reread}");
    }
}

#[test]
fn a_write_makes_the_read_before_it_stale_whatever_else_is_true() {
    // Read, edit, read again: the first is stale, not superseded.
    let between = [
        call("Read", "a.rs", WHOLE),
        call("Edit", "a.rs", None),
        call("Read", "a.rs", WHOLE),
    ];
    let decided = decide_reads(&between, &BOTH);
    assert_eq!(decided.get(&0), Some(&ReadDecision::Stale));
    assert_eq!(decided.get(&2), None, "the read after the edit is current");

    // A write that failed changes nothing: the re-read still supersedes.
    let mut failed = [
        call("Read", "a.rs", WHOLE),
        call("Edit", "a.rs", None),
        call("Read", "a.rs", WHOLE),
    ];
    failed[1].failed = true;
    assert_eq!(first(&failed, &BOTH), Some(ReadDecision::Superseded));
}

/// A read followed by `quiet` assistant turns in which nothing touches it.
fn left_alone(quiet: usize) -> Vec<LedgerMessage<'static>> {
    let mut messages = vec![call("Read", "a.rs", WHOLE)];
    messages.extend((0..quiet).map(|_| turn()));
    messages
}

#[test]
fn a_read_matures_once_its_file_has_gone_quiet() {
    assert_eq!(first(&left_alone(4), &BOTH), None);
    assert_eq!(first(&left_alone(5), &BOTH), Some(ReadDecision::Matured));

    let mut small = left_alone(9);
    small[0].bytes = 2_047;
    assert_eq!(
        first(&small, &BOTH),
        None,
        "too small to be worth a decision"
    );
    assert_eq!(
        first(&left_alone(9), &SUPERSEDED_ONLY),
        None,
        "off unless asked for"
    );

    // Only assistant turns count: tool results and user text are not time.
    let mut padded = left_alone(4);
    padded.extend((0..10).map(|_| call("Bash", "", None)));
    assert_eq!(first(&padded, &BOTH), None);
}

#[test]
fn touching_the_file_again_restarts_the_wait_until_the_hold_runs_out() {
    // Read, four turns, a partial re-read, four more turns: quiet is four.
    let mut touched = left_alone(4);
    touched.push(call("Read", "a.rs", Some((10, 20))));
    touched.extend((0..4).map(|_| turn()));
    let decided = decide_reads(&touched, &BOTH);
    assert_eq!(decided.get(&0), None, "the file was touched four turns ago");
    assert_eq!(decided.get(&5), None, "and the re-read is small and fresh");

    // One more turn and both have been quiet for five.
    touched.push(turn());
    assert_eq!(first(&touched, &BOTH), Some(ReadDecision::Matured));

    // Touched every third turn it never goes quiet, and is released
    // anyway once the read is twenty-five turns old.
    let mut busy = vec![call("Read", "a.rs", WHOLE)];
    for round in 0..8 {
        busy.extend((0..3).map(|_| turn()));
        busy.push(call("Read", "a.rs", Some((round, round + 5))));
    }
    assert_eq!(
        first(&busy, &BOTH),
        None,
        "twenty-four turns held, three quiet"
    );
    busy.push(turn());
    assert_eq!(first(&busy, &BOTH), Some(ReadDecision::Matured));
}

#[test]
fn the_stronger_decision_wins() {
    assert!(ReadDecision::Stale > ReadDecision::Superseded);
    assert!(ReadDecision::Superseded > ReadDecision::Matured);
    // Old enough to mature and contained by a later read: superseded.
    let mut both = left_alone(6);
    both.push(call("Read", "a.rs", WHOLE));
    assert_eq!(first(&both, &BOTH), Some(ReadDecision::Superseded));
}
