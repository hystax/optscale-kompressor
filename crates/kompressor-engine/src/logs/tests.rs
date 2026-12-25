use super::fold::{Identity, fold};
use super::score::crush_scored;
use super::*;
use crate::options::EngineOptions;
use crate::refs::{RefCollector, refs_in};
use crate::text::{chars_len, join_lines, split_lines};
use crate::types::{Context, Mode};

pub(super) fn options(mode: Mode, keep_tail: usize) -> EngineOptions {
    EngineOptions {
        mode,
        keep_tail_lines: keep_tail,
        ..EngineOptions::default()
    }
}

pub(super) fn ctx() -> Context<'static> {
    Context::for_role("user")
}

pub(super) fn recoverable() -> RefCollector {
    RefCollector::new(1 << 20)
}

/// Every handle in the collector must be named by the output; every handle
/// in the output must be in the collector.
pub(super) fn assert_no_orphan_refs(out: &str, refs: &RefCollector) {
    for (id, _) in refs.pairs() {
        assert!(
            out.contains(&id.to_string()),
            "stashed fragment {id} is named by no marker in:\n{out}"
        );
    }
    for id in refs_in(out) {
        assert!(
            refs.pairs().iter().any(|(stashed, _)| *stashed == id),
            "marker names {id}, which nothing stashed"
        );
    }
}

#[test]
fn a_repeated_line_folds_to_a_count() {
    let content = "boot sequence starting on node 4\n\
                       retry: connection refused by upstream host\n\
                       retry: connection refused by upstream host\n\
                       retry: connection refused by upstream host\n\
                       done\n";
    let mut refs = recoverable();
    let out = crush_log(
        content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Exact,
    )
    .expect("three identical lines fold");
    assert!(
        out.contains("retry: connection refused by upstream host [×3"),
        "got {out:?}"
    );
    assert!(out.starts_with("boot sequence starting on node 4\n") && out.ends_with("done"));
}

#[test]
fn a_fold_of_identical_lines_carries_no_handle_in_any_mode() {
    // `[×3]` says the line occurred three times and the occurrences were
    // the same bytes, which is the whole fragment. Storing it anyway put
    // 241 of 275 fragments in one measured run behind markers that held 64
    // bytes each and were never once fetched.
    let line = "connection pool exhausted, queuing request";
    let content = format!("alpha\n{line}\n{line}\n{line}\nomega\n");
    for mode in [Mode::Recoverable, Mode::Aggressive] {
        let mut refs = if mode == Mode::Recoverable {
            recoverable()
        } else {
            RefCollector::disabled()
        };
        let out = crush_log(
            &content,
            &options(mode, 0),
            &ctx(),
            &mut refs,
            Identity::Exact,
        )
        .expect("folds");
        assert!(
            out.contains(&format!("{line} [×3]")),
            "{mode:?}: got {out:?}"
        );
        assert!(!out.contains("ref:"), "{mode:?}: got {out:?}");
        assert!(refs.is_empty(), "{mode:?} stored a fragment nothing needs");
    }
}

#[test]
fn a_fold_of_lines_that_differ_carries_a_handle_in_recoverable_mode() {
    // Normalization is what makes this fold possible and also what loses
    // the per-line values, so here the handle is the only way back.
    let content = "2024-03-01T10:00:00Z GET /health 200\n\
                       2024-03-01T10:00:01Z GET /health 200\n\
                       2024-03-01T10:00:02Z GET /health 200\n\
                       done\n";
    let mut refs = recoverable();
    let recovered = crush_log(
        content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Values,
    )
    .expect("folds");
    // ...and so the marker says `similar`, not a bare repeat: the three
    // timestamps differ, and a model told they repeated has no reason to
    // reach for the only copy of them.
    assert!(
        recovered.contains("[×3 similar ref:k_"),
        "got {recovered:?}"
    );
    assert_eq!(refs.len(), 1, "one fragment for the 2nd..Nth occurrences");
    assert_eq!(
        refs.pairs()[0].1,
        "2024-03-01T10:00:01Z GET /health 200\n2024-03-01T10:00:02Z GET /health 200"
    );

    // Aggressive keeps no fragments, so there is nowhere for the differing
    // values to go — and `[×3]` against one of the three timestamps would
    // say that timestamp occurred three times. It occurred once. What left
    // is described instead of counted.
    let mut none = RefCollector::disabled();
    let aggressive = crush_log(
        content,
        &options(Mode::Aggressive, 0),
        &ctx(),
        &mut none,
        Identity::Values,
    )
    .expect("folds");
    assert!(
        aggressive.contains("similar lines omitted"),
        "got {aggressive:?}"
    );
    assert!(!aggressive.contains("[×"), "got {aggressive:?}");
    assert!(!aggressive.contains("ref:"));
    assert!(none.is_empty());
}

#[test]
fn normalization_folds_lines_that_differ_only_in_their_timestamps() {
    let content = "2024-03-01T10:00:00Z GET /health 200\n\
                       2024-03-01T10:00:01Z GET /health 200\n\
                       2024-03-01T10:00:02Z GET /health 200\n";
    let mut refs = recoverable();
    let out = crush_log(
        content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Values,
    )
    .expect("one template, three lines");
    assert!(out.contains("[×3"), "got {out:?}");
    assert!(
        out.starts_with("2024-03-01T10:00:00Z GET /health 200"),
        "the first occurrence is kept verbatim, got {out:?}"
    );
}

#[test]
fn folding_never_crosses_a_section_separator() {
    // the invoice case: three documents in one payload, each holding the
    // same line, and the count must not move it into the first of them
    let content = "===== doc1.pdf =====\n\
                       Invoice\n\
                       Line item: widget assembly, quantity 3\n\
                       Line item: widget assembly, quantity 3\n\
                       Total 100\n\
                       ===== doc2.pdf =====\n\
                       Invoice\n\
                       Total 200\n\
                       ===== doc3.pdf =====\n\
                       Invoice\n\
                       Total 300\n";
    let mut refs = recoverable();
    let out = crush_log(
        content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Exact,
    )
    .expect("the repeated noise line folds");
    assert_eq!(
        out.matches("Invoice").count(),
        3,
        "every document keeps its own line, got {out:?}"
    );
    assert!(!out.contains("Invoice ["), "no cross-section count");
    assert!(
        out.contains("Line item: widget assembly, quantity 3 [×2"),
        "within a section it still folds, got {out:?}"
    );
}

#[test]
fn folding_never_crosses_an_icalendar_record_boundary() {
    let mut content = String::new();
    for _ in 0..3 {
        content.push_str(
            "BEGIN:VEVENT\nSUMMARY:Standup\n\
                 DESCRIPTION:daily standup for the platform team in room four\n\
                 DESCRIPTION:daily standup for the platform team in room four\n\
                 END:VEVENT\n",
        );
    }
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Exact,
    )
    .expect("the duplicated description inside a record folds");
    assert_eq!(out.matches("BEGIN:VEVENT").count(), 3, "got {out:?}");
    assert_eq!(out.matches("END:VEVENT").count(), 3, "got {out:?}");
    assert_eq!(
        out.matches("SUMMARY:Standup").count(),
        3,
        "three events keep three summaries, got {out:?}"
    );
    assert!(
        out.contains("DESCRIPTION:daily standup for the platform team in room four [×2"),
        "got {out:?}"
    );
}

#[test]
fn a_diff_header_is_content_and_does_not_reset_the_fold() {
    // `--- a/file` does not close its run of dashes, so it is not a section
    let dup = "-  let timeout = Duration::from_secs(30); // the old value";
    let content = format!("{dup}\n--- a/src/x.rs\n{dup}\ntail\n");
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Exact,
    )
    .expect("the two payload lines fold across the header");
    assert!(out.contains(&format!("{dup} [×2")), "got {out:?}");
    assert!(out.contains("--- a/src/x.rs"));
}

#[test]
fn nothing_folded_returns_none() {
    // rebuilding from splitlines would drop the trailing newline and the
    // blank line and pass a naive shorter-than test with no marker to show
    let content = "alpha\n\nbeta\ngamma\n";
    let mut refs = recoverable();
    assert!(
        crush_log(
            content,
            &options(Mode::Recoverable, 0),
            &ctx(),
            &mut refs,
            Identity::Exact
        )
        .is_none()
    );
    assert!(refs.is_empty(), "and nothing was stashed on the way out");
}

#[test]
fn keep_tail_lines_of_zero_still_compresses() {
    // a negative slice would make the tail the entire payload here
    let line = "GET /api/v1/widgets 200 in 12ms from 10.0.0.7";
    let content = format!("{line}\n{line}\n{line}\n{line}\n");
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Exact,
    )
    .expect("keep_tail 0 folds everything");
    assert!(out.contains(&format!("{line} [×4")), "got {out:?}");
}

#[test]
fn the_tail_is_kept_verbatim() {
    let line = "GET /api/v1/widgets 200 in 12ms from 10.0.0.7";
    let content = format!("{line}\n{line}\n{line}\n{line}\n{line}\n");
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 2),
        &ctx(),
        &mut refs,
        Identity::Exact,
    )
    .expect("the body folds even though the tail does not");
    assert!(out.ends_with(&format!("{line}\n{line}")), "got {out:?}");
    assert!(out.contains(&format!("{line} [×3")), "got {out:?}");
}

#[test]
fn a_payload_shorter_than_the_tail_is_left_alone() {
    let content = "one\ntwo\n";
    let mut refs = recoverable();
    assert!(
        crush_log(
            content,
            &options(Mode::Recoverable, 20),
            &ctx(),
            &mut refs,
            Identity::Exact
        )
        .is_none()
    );
}

/// Lossless narrows an adjacent reading to byte-identical lines; it must
/// not also widen it to the whole payload. A `[×N]` count can say how many
/// times a line occurred, never where, so a line repeated far apart has to
/// keep every occurrence where it stood — as it does in the other modes.
#[test]
fn lossless_keeps_an_adjacent_reading_adjacent() {
    let content = "     gene            88..567\n\
                       /gene=\"folA\"\n\
                       CDS             88..567\n\
                       /gene=\"folA\"\n\
                       /codon_start=1\n\
                       pad\n\
                       pad\n\
                       pad\n\
                       CDS             complement(1744..2604)\n\
                       /codon_start=1\n";
    for identity in [Identity::AdjacentExact, Identity::AdjacentValues] {
        let mut refs = RefCollector::disabled();
        let out = crush_log(
            content,
            &options(Mode::Lossless, 0),
            &ctx(),
            &mut refs,
            identity,
        )
        .expect("the adjacent run of identical lines still folds");
        assert_eq!(
            out.matches("/gene=\"folA\"").count(),
            2,
            "{identity:?}: each feature keeps its own qualifier, got {out:?}"
        );
        assert_eq!(
            out.matches("/codon_start=1").count(),
            2,
            "{identity:?}: a repeat five rows away is not pulled up, got {out:?}"
        );
        assert!(out.contains("pad [×3]"), "{identity:?}: got {out:?}");
    }
}

#[test]
fn strict_folds_preserve_order_blanks_and_line_endings() {
    let input = "repeating line\n\nrepeating line\nnext\nrepeating line\nsteady\nsteady\nsteady\n";
    let opts = options(Mode::Lossless, 0);
    for fold in [crush_log, fold_log] {
        for identity in [Identity::Values, Identity::AdjacentValues, Identity::Exact] {
            let mut refs = RefCollector::disabled();
            let out = fold(input, &opts, &ctx(), &mut refs, identity).unwrap();
            assert_eq!(out.replace("steady [×3]", "steady\nsteady\nsteady"), input);
            assert!(
                fold(
                    &input.replace('\n', "\r\n"),
                    &opts,
                    &ctx(),
                    &mut refs,
                    identity
                )
                .is_none()
            );
        }
    }
}

#[test]
fn lossless_folds_only_byte_identical_lines_and_keeps_blank_lines() {
    let content = "2024-03-01T10:00:00Z tick\n\
                       2024-03-01T10:00:01Z tick\n\
                       \n\
                       steady\n\
                       steady\n\
                       steady\n";
    let mut refs = RefCollector::disabled();
    // normalize is asked for and lossless must refuse it
    let out = crush_log(
        content,
        &options(Mode::Lossless, 0),
        &ctx(),
        &mut refs,
        Identity::Values,
    )
    .expect("the identical lines still fold");
    assert!(
        out.contains("2024-03-01T10:00:00Z tick\n2024-03-01T10:00:01Z tick"),
        "the two stamps differ byte-wise and must both survive, got {out:?}"
    );
    assert!(out.contains("steady [×3]"), "got {out:?}");
    assert!(
        out.contains("tick\n\nsteady"),
        "the blank line stays in place"
    );
}

#[test]
fn the_harness_frame_is_re_attached_verbatim() {
    let line = "npm ERR! network request to registry.example failed";
    let content = format!(
        "Chunk ID: abc\nProcess exited with code 1\nOutput:\n{line}\n{line}\n{line}\n{line}\n"
    );
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::Exact,
    )
    .expect("the body folds");
    assert!(
        out.starts_with("Chunk ID: abc\nProcess exited with code 1\nOutput:\n"),
        "got {out:?}"
    );
    assert!(out.contains(&format!("{line} [×4")), "got {out:?}");
}

#[test]
fn a_framed_payload_whose_body_does_not_shrink_is_declined() {
    let content = "Chunk ID: abc\nOutput:\nalpha\nbeta\ngamma\n";
    let mut refs = recoverable();
    assert!(
        crush_log(
            content,
            &options(Mode::Recoverable, 0),
            &ctx(),
            &mut refs,
            Identity::Exact
        )
        .is_none()
    );
    assert!(refs.is_empty());
}

/// gcc echoing twelve distinct source lines: folding cannot touch them, so
/// one marker per run is the smaller reading.
fn distinct_diagnostics() -> String {
    let names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima",
    ];
    let mut content = String::new();
    for (index, name) in names.iter().enumerate() {
        content.push_str(&format!(
            "src/{name}.c:{}:5: error: '{name}_handle' undeclared here\n",
            index + 7
        ));
        content.push_str(&format!(
            "   {} |     {name}_handle = open_{name}(config, timeout_ms, retries);\n",
            index + 7
        ));
        content.push_str(&format!("      |     ^{}\n", "~".repeat(name.len())));
    }
    content
}

#[test]
fn the_diagnostic_echo_is_elided_when_that_is_the_smaller_reading() {
    let content = distinct_diagnostics();
    let opts = options(Mode::Recoverable, 0);
    let mut refs = recoverable();
    let out =
        crush_log(&content, &opts, &ctx(), &mut refs, Identity::Values).expect("the echo goes");
    assert!(out.contains("quoted source omitted"), "got {out:?}");
    assert!(
        out.contains("src/alpha.c:7:5: error:") && out.contains("src/lima.c:18:5: error:"),
        "every diagnostic itself survives, got {out:?}"
    );
    assert!(chars_len(&out) < chars_len(&content));
    assert_no_orphan_refs(&out, &refs);
}

#[test]
fn the_arbitration_keeps_the_plain_fold_when_it_is_smaller_and_restashes_its_refs() {
    // identical echo lines under every diagnostic: normalization folds the
    // whole payload to a handful of lines, far below twelve echo markers
    let mut content = String::new();
    for index in 0..12 {
        content.push_str(&format!(
            "src/main.c:{}:5: warning: unused variable 'x' [-Wunused-variable]\n",
            index + 7
        ));
        content.push_str(&format!("   {} |     int x = {index};\n", index + 10));
        content.push_str("      |         ^~\n");
    }
    let opts = options(Mode::Recoverable, 0);
    let mut refs = recoverable();
    let out =
        crush_log(&content, &opts, &ctx(), &mut refs, Identity::Values).expect("the payload folds");
    assert!(
        !out.contains("quoted source omitted"),
        "the elided reading was larger and must lose, got {out:?}"
    );
    assert!(out.contains("[×12"), "got {out:?}");
    assert_no_orphan_refs(&out, &refs);
}

#[test]
fn the_arbitration_never_returns_more_than_the_plain_fold_would() {
    for content in [
        distinct_diagnostics(),
        "src/a.c:1:1: error: bad\n  1 | int x;\n    | ^\nsrc/a.c:2:1: error: worse\n  2 | int y;\n    | ^\n"
            .to_string(),
    ] {
        let opts = options(Mode::Recoverable, 0);
        let mut arbitrated = recoverable();
        let out = crush_log(&content, &opts, &ctx(), &mut arbitrated, Identity::Values);

        let mut plain_refs = recoverable();
        let lines = split_lines(&content);
        let plain = fold(&lines, &opts, Identity::Values, &mut plain_refs, 0);
        let plain_len = chars_len(plain.as_deref().unwrap_or(&content));

        let arbitrated_len = chars_len(out.as_deref().unwrap_or(&content));
        assert!(
            arbitrated_len <= plain_len,
            "arbitration returned {arbitrated_len} chars where the plain fold gives {plain_len}"
        );
    }
}

/// 60 lines of mostly uninteresting output with a few errors and warnings.
pub(super) fn scored_payload() -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for index in 0..60 {
        lines.push(match index {
            8 => "ERROR unable to reach cache node 4".to_string(),
            9 => "  at cache::connect(cache.rs)".to_string(),
            30 => "WARNING: retry attempt 1 for job 77".to_string(),
            31 => "WARNING: retry attempt 2 for job 78".to_string(),
            _ => format!("INFO scanning widget number {index} of the shelf inventory"),
        });
    }
    lines
}

#[test]
fn a_payload_with_no_error_or_summary_word_falls_through_to_template_folding() {
    let lines: Vec<String> = (0..60)
        .map(|index| format!("tick {index} of the shelf inventory"))
        .collect();
    let content = join_lines(&lines);
    let mut refs = recoverable();
    let mut scored_refs = recoverable();
    assert!(
        crush_scored(
            &lines.iter().map(String::as_str).collect::<Vec<_>>(),
            &options(Mode::Recoverable, 5),
            &mut scored_refs
        )
        .is_none(),
        "nothing to score by"
    );
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 5),
        &ctx(),
        &mut refs,
        Identity::Values,
    )
    .expect("normalization folds `tick <n> …` into one line");
    assert!(out.contains("[×"), "got {out:?}");
    assert!(!out.contains("log lines omitted"));
}

/// The shape that made this necessary: one apt line per package, differing
/// in a name rather than a number.
fn apt_transcript(packages: &[&str]) -> String {
    let mut out = String::from("Reading package lists...\nBuilding dependency tree...\n");
    for (n, package) in packages.iter().enumerate() {
        out.push_str(&format!(
            "Selecting previously unselected package {package}.\n\
                 Preparing to unpack .../{n:02}-{package}_1.0.0-1build1_amd64.deb ...\n\
                 Unpacking {package}:amd64 (1.0.0-1build1) ...\n\
                 Setting up {package}:amd64 (1.0.0-1build1) ...\n"
        ));
    }
    out
}

/// Names with no digits in them, so the value identity has nothing to
/// normalise and the test isolates the one dimension it is about.
fn many_packages() -> Vec<String> {
    const WORDS: [&str; 20] = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra",
        "tango",
    ];
    WORDS
        .iter()
        .flat_map(|w| [format!("lib{w}-dev"), format!("lib{w}-common")])
        .collect()
}

#[test]
fn a_build_transcript_folds_lines_that_differ_only_in_a_package_name() {
    let names = many_packages();
    let content = apt_transcript(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let opts = options(Mode::Recoverable, 0);
    let mut refs = opts.collector();
    let out = crush_log(&content, &opts, &ctx(), &mut refs, Identity::ValuesAndNames)
        .expect("an apt transcript folds");
    assert!(
        chars_len(&out) * 3 < chars_len(&content),
        "expected the four line shapes to collapse, got {} from {}",
        chars_len(&out),
        chars_len(&content)
    );
    assert!(out.contains("Selecting previously unselected package libalpha-dev."));
    assert!(out.contains("[×"), "the fold has to say how many it took");
    assert_no_orphan_refs(&out, &refs);
}

/// The same payload under the identity every other log gets: the names keep
/// the lines apart, so there is nothing to fold and nothing is claimed.
#[test]
fn value_identity_leaves_the_same_transcript_alone() {
    let names = many_packages();
    let content = apt_transcript(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let opts = options(Mode::Recoverable, 0);
    let mut refs = opts.collector();
    let folded = crush_log(&content, &opts, &ctx(), &mut refs, Identity::Values);
    let shrunk = folded.map_or(0, |out| chars_len(&content) - chars_len(&out));
    assert!(
        shrunk * 3 < chars_len(&content),
        "value identity should not be able to collapse names"
    );
}

/// Name folding may never merge two diagnostics: the file name is the field
/// it erases, and it is the whole content of the message.
#[test]
fn two_errors_in_different_files_never_fold_into_one() {
    let mut content = String::new();
    for n in 0..60 {
        content.push_str(&format!("Setting up libthing{n}:amd64 (1.0-1) ...\n"));
    }
    content.push_str("src/alpha.c:7:5: error: 'alpha_handle' undeclared here\n");
    content.push_str("src/bravo.c:8:5: error: 'bravo_handle' undeclared here\n");
    let opts = options(Mode::Recoverable, 0);
    let mut refs = opts.collector();
    let out = crush_log(&content, &opts, &ctx(), &mut refs, Identity::ValuesAndNames)
        .expect("the bookkeeping still folds");
    assert!(out.contains("alpha_handle"), "first error survives: {out}");
    assert!(out.contains("bravo_handle"), "second error survives: {out}");
}

/// Two markers differing only in their handle share a template once names
/// are folded, and folding one away would leave its fragment unreachable.
#[test]
fn lines_carrying_a_handle_are_never_folded_together() {
    let mut content = String::new();
    for n in 0..60 {
        content.push_str(&format!(
            "[... {n} quoted source omitted [ref:k_AbCdEfGhIjK{}]]\n",
            char::from(b'a' + (n % 26) as u8)
        ));
    }
    let opts = options(Mode::Recoverable, 0);
    let mut refs = opts.collector();
    let folded = crush_log(&content, &opts, &ctx(), &mut refs, Identity::ValuesAndNames);
    if let Some(out) = folded {
        assert_no_orphan_refs(&out, &refs);
        for n in 0..60 {
            assert!(
                out.contains(&format!(
                    "k_AbCdEfGhIjK{}",
                    char::from(b'a' + (n % 26) as u8)
                )),
                "handle {n} disappeared from {out}"
            );
        }
    }
}

#[test]
fn crush_log_output_is_never_longer_than_its_input() {
    let scored = join_lines(&scored_payload());
    let payloads = [
        "boot\nretry\nretry\nretry\ndone\n".to_string(),
        "alpha\n\nbeta\ngamma\n".to_string(),
        "===== a =====\nx\nx\n===== b =====\nx\n".to_string(),
        distinct_diagnostics(),
        scored,
        "Chunk ID: abc\nOutput:\nsame\nsame\nsame\n".to_string(),
        "".to_string(),
        "\n\n\n".to_string(),
        "single line".to_string(),
    ];
    for content in payloads {
        for mode in [Mode::Recoverable, Mode::Aggressive, Mode::Lossless] {
            for identity in [Identity::Exact, Identity::Values, Identity::ValuesAndNames] {
                for keep_tail in [0usize, 2, 20] {
                    let opts = options(mode, keep_tail);
                    let mut refs = opts.collector();
                    if let Some(out) = crush_log(&content, &opts, &ctx(), &mut refs, identity) {
                        assert!(
                            chars_len(&out) < chars_len(&content),
                            "{mode:?}/{identity:?}/{keep_tail} grew {content:?} into {out:?}"
                        );
                        assert_no_orphan_refs(&out, &refs);
                    } else {
                        assert!(
                            refs.is_empty(),
                            "a declined payload must leave nothing stashed"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn the_adjacent_reading_folds_a_run_and_nothing_across_it() {
    let mut lines = vec!["fetching shards".to_string()];
    for shard in 0..12 {
        lines.push(format!(
            "shard {shard} of 12 downloaded in {}ms",
            100 + shard
        ));
    }
    // the same template again, far from its first run: the second run
    // folds on its own and does not join the first
    lines.push("verifying checksums".to_string());
    for shard in 0..6 {
        lines.push(format!(
            "shard {shard} of 12 downloaded in {}ms",
            900 + shard
        ));
    }
    lines.push("done".to_string());
    let content = lines.join("\n");
    let mut refs = recoverable();
    let out = crush_log(
        &content,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::AdjacentValues,
    )
    .expect("a run of twelve folds");
    let folded: Vec<&str> = out.lines().collect();
    assert_eq!(
        folded.len(),
        5,
        "two runs, each folded where it stood: {out}"
    );
    assert!(folded[1].starts_with("shard 0 of 12 downloaded in 100ms [×12"));
    assert_eq!(folded[2], "verifying checksums");
    assert!(folded[3].starts_with("shard 0 of 12 downloaded in 900ms [×6"));
    assert_no_orphan_refs(&out, &refs);
}

#[test]
fn the_adjacent_reading_keeps_a_short_run_of_similar_lines() {
    // Three similar lines in a row are what code looks like:
    // `this.registers[rd] = …` three times over is three statements.
    let content = "add(rs, rt, rd) {\n\
                       this.registers[1] = this.registers[2] + this.registers[3];\n\
                       this.registers[4] = this.registers[5] + this.registers[6];\n\
                       this.registers[7] = this.registers[8] + this.registers[9];\n\
                       }\n";
    let mut refs = recoverable();
    assert_eq!(
        crush_log(
            content,
            &options(Mode::Recoverable, 0),
            &ctx(),
            &mut refs,
            Identity::AdjacentValues,
        ),
        None
    );
    assert!(refs.is_empty());
}

#[test]
fn the_adjacent_exact_reading_keeps_a_line_repeated_far_apart() {
    let content = "int left(int x) {\n    return x >> 16;\n}\n\
                       int right(int x) {\n    return x & 0xffff;\n}\n\
                       int both(int x) {\n    return left(x) + right(x);\n}\n";
    let mut refs = recoverable();
    assert_eq!(
        crush_log(
            content,
            &options(Mode::Recoverable, 0),
            &ctx(),
            &mut refs,
            Identity::AdjacentExact,
        ),
        None,
        "every closing brace stays where it closes"
    );
    let repeated = "build ok\nretry\nretry\nretry\nbuild ok\n";
    let out = crush_log(
        repeated,
        &options(Mode::Recoverable, 0),
        &ctx(),
        &mut refs,
        Identity::AdjacentExact,
    )
    .expect("a run of identical lines still folds");
    assert_eq!(out, "build ok\nretry [×3]\nbuild ok");
}

// -- Headroom borrows: level weights, both ends of an error cascade, and
//    markers that name what they hide.

pub(super) fn scored(content: &str) -> String {
    let lines = split_lines(content);
    let mut refs = recoverable();
    let out = crush_scored(&lines, &options(Mode::Recoverable, 5), &mut refs)
        .expect("there is signal to score by");
    assert_no_orphan_refs(&out, &refs);
    out
}
