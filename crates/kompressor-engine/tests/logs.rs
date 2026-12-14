//! Log compression: what the scorer drops is announced where it was dropped.

mod common;

use common::{collector, recoverable_text};
use kompressor_engine::{Context, EngineOptions};

/// The scorer's dropped lines are announced where they stood. With one marker
/// at the end, a gap at the top of the payload was invisible.
#[test]
fn scored_log_gaps_are_marked_where_they_were() {
    use kompressor_engine::logs::{Identity, crush_log};
    let mut lines: Vec<String> = (0..120)
        .map(|n| format!("INFO step {n} processed batch of widgets"))
        .collect();
    lines[60] = "ERROR worker 7 failed: connection refused".to_string();
    let content = lines.join("\n");
    let opts = EngineOptions::default();
    let mut refs = collector(&opts);
    let out = crush_log(
        &content,
        &opts,
        &Context::default(),
        &mut refs,
        Identity::Values,
    )
    .expect("a long log with one error scores");

    let out_lines: Vec<&str> = out.lines().collect();
    let error_at = out_lines
        .iter()
        .position(|line| line.contains("ERROR worker 7"))
        .expect("the error is kept");
    assert!(
        out_lines[..error_at]
            .iter()
            .any(|line| line.contains("log lines omitted")),
        "the gap before the error must be marked before it: {out}"
    );
    assert!(
        !out_lines.last().unwrap().contains("omitted"),
        "the kept tail ends the output: {out}"
    );
    let all = recoverable_text(&out, &refs);
    for line in &lines {
        assert!(all.contains(line.as_str()), "{line:?} was lost");
    }
}

const MODES: [kompressor_engine::Mode; 3] = [
    kompressor_engine::Mode::Lossless,
    kompressor_engine::Mode::Recoverable,
    kompressor_engine::Mode::Aggressive,
];

fn pipeline(
    input: &str,
    mode: kompressor_engine::Mode,
) -> (String, kompressor_engine::RefCollector) {
    let opts = EngineOptions {
        mode,
        keep_tail_lines: 0,
        ..Default::default()
    };
    let mut refs = collector(&opts);
    let mut applied = Vec::new();
    let (output, kind) = kompressor_engine::pipeline::compress_content(
        input,
        "tool",
        &opts,
        None,
        &mut refs,
        &Context::for_role("tool"),
        &mut applied,
    );
    assert_eq!(kind.is_some(), output != input);
    for (id, fragment) in refs.pairs() {
        assert!(output.contains(&format!("ref:{id}")));
        assert!(!fragment.is_empty());
    }
    (output.into_owned(), refs)
}

#[test]
fn ambiguous_aligned_text_is_not_sampled_in_any_mode() {
    for pattern in [
        "{word}   bronze   green   yellow",
        "The well-known {word} moves along the river.",
    ] {
        let input: String = (0..75u8)
            .map(|i| {
                let word = format!(
                    "bird{}{}",
                    char::from(b'a' + i / 26),
                    char::from(b'a' + i % 26)
                );
                pattern.replace("{word}", &word) + "\n"
            })
            .collect();
        for mode in MODES {
            let (out, refs) = pipeline(&input, mode);
            assert_eq!(out, input, "{mode}");
            assert!(refs.is_empty());
        }
    }
}

#[test]
fn framed_folds_preserve_the_frame_and_strict_folds_round_trip() {
    let frame = "Chunk ID: alpha\nWall time: 0.1 seconds\nProcess exited with code 1\nOutput:\n";
    let line = "waiting indefinitely for a response from the service";
    for ending in ["", "\n"] {
        let input = format!("{frame}{}{ending}", vec![line; 18].join("\n"));
        for mode in MODES {
            let (out, refs) = pipeline(&input, mode);
            assert!(refs.is_empty());
            assert_eq!(
                out.trim_end_matches('\n'),
                format!("{frame}{line} [×18]"),
                "{mode}"
            );
            if mode == kompressor_engine::Mode::Lossless {
                assert_eq!(
                    out.replace(&format!("{line} [×18]"), &vec![line; 18].join("\n")),
                    input
                );
            }
        }
    }
    for prefix in ["literal count [×3]\n", "mixed\r\n", "mixed\u{2028}"] {
        let input = format!("{frame}{prefix}{}", format!("{line}\n").repeat(18));
        for mode in MODES {
            let (out, refs) = pipeline(&input, mode);
            assert!(refs.is_empty());
            if mode == kompressor_engine::Mode::Lossless {
                assert_eq!(out, input);
            } else {
                assert!(out.starts_with(frame));
                assert!(out.contains(&format!("{line} [×18]")));
                if prefix.starts_with("literal") {
                    assert!(out.contains(prefix));
                }
            }
        }
    }
}

#[test]
fn harness_with_changing_values_retains_only_recoverable_variants() {
    let frame = "Script completed\nWall time 0.1 seconds\nOutput:\n";
    let lines: Vec<_> = (0..30)
        .map(|i| format!("2024-03-01T10:00:{i:02}Z INFO waiting for the next queued item"))
        .collect();
    let input = format!("{frame}{}", lines.join("\n"));
    for mode in MODES {
        let (out, refs) = pipeline(&input, mode);
        if mode == kompressor_engine::Mode::Recoverable {
            assert!(
                out.starts_with(&format!("{frame}{} [×30", lines[0])),
                "{out}"
            );
            assert_eq!(refs.len(), 1);
            assert_eq!(refs.pairs()[0].1, lines[1..].join("\n"));
        } else if mode == kompressor_engine::Mode::Aggressive {
            assert!(refs.is_empty());
            assert_eq!(
                out,
                format!("{frame}{} [... 29 similar lines omitted]", lines[0])
            );
        } else {
            assert!(refs.is_empty());
            assert_eq!(out, input);
        }
    }
}
