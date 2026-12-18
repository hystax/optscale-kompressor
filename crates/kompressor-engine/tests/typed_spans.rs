//! Mixed clipping must use original type boundaries, including declined spans.
use kompressor_engine::mixed::crush_mixed;
use kompressor_engine::pipeline::compress_content;
use kompressor_engine::{Context, EngineOptions, Kind, Mode, RefCollector, TokenGuard, refs_in};

fn options() -> EngineOptions {
    EngineOptions {
        max_field_chars: 100_000,
        keep_tail_lines: 100,
        enable_reversible_folds: false,
        enable_fold_fallback: false,
        ..Default::default()
    }
}

fn search(n: usize) -> String {
    (0..n)
        .map(|i| format!("src/module_{i}.rs:1:payload_{}={}", i, "界".repeat(3000)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn logs() -> String {
    (0..6)
        .map(|i| format!("INFO worker_{i} payload={}", "z".repeat(3000)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn structures() -> Vec<String> {
    let blob = "q".repeat(1800);
    vec![
        format!("```python\npayload = \"{blob}\"\n```"),
        format!("```json\n{{\"payload\":\"{blob}\"}}\n```"),
        format!("```text\n| name | value |\n| --- | --- |\n| payload | {blob} |\n```"),
        format!(
            "```diff\ndiff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+{blob}\n```"
        ),
    ]
}

fn assert_refs(out: &str, refs: &RefCollector) {
    for id in refs_in(out) {
        assert!(refs.pairs().iter().any(|(stored, _)| *stored == id));
    }
    for (id, _) in refs.pairs() {
        assert!(out.contains(&id.to_string()), "unreferenced fragment {id}");
    }
}

fn mixed(content: &str, opts: &EngineOptions) -> (String, RefCollector) {
    let mut refs = opts.collector();
    let out = crush_mixed(content, opts, &Context::for_role("tool"), &mut refs)
        .map(|(out, _)| out)
        .unwrap_or_else(|| content.to_string());
    assert!(out.chars().count() <= content.chars().count());
    assert_refs(&out, &refs);
    (out, refs)
}

#[test]
fn public_pipeline_clips_logs_and_search_but_preserves_all_structures() {
    let protected = structures();
    let content = format!(
        "Inspect these results:\n{}\n```log\n{}\n```\n```search\n{}\n```\nEnd of results.\n",
        protected.join("\n"),
        logs(),
        search(6)
    );
    for mode in [Mode::Recoverable, Mode::Aggressive, Mode::Lossless] {
        let opts = EngineOptions { mode, ..options() };
        let mut refs = opts.collector();
        let (out, kind) = compress_content(
            &content,
            "tool",
            &opts,
            None,
            &mut refs,
            &Context::for_role("tool"),
            &mut Vec::new(),
        );
        for structure in &protected {
            assert!(
                out.contains(structure),
                "{mode:?}: structured bytes changed"
            );
        }
        assert_refs(&out, &refs);
        if mode == Mode::Lossless {
            assert!(out.contains(&logs()));
            assert!(out.contains(&search(6)));
        } else {
            assert_eq!(kind, Some(Kind::Mixed));
            assert!(!out.contains(&"z".repeat(3000)));
            assert!(!out.contains(&"界".repeat(3000)));
            assert!(out.len() < content.len());
        }
        assert_eq!(mixed(&content, &opts).0, out, "deterministic segmentation");
    }
}

#[test]
fn plain_search_is_clipped_even_when_a_json_fence_won_first() {
    let rows: Vec<_> = (0..60)
        .map(|i| serde_json::json!({"id": i, "value": i * 3}))
        .collect();
    let content = format!(
        "Response:\n```json\n{}\n```\nMatches:\n{}\n\nDone.\n",
        serde_json::to_string_pretty(&rows).unwrap(),
        search(6)
    );
    let (out, refs) = mixed(&content, &options());
    assert!(!out.contains(&"界".repeat(3000)));
    assert!(out.ends_with("\n\nDone.\n"));
    let json = out
        .split("```json\n")
        .nth(1)
        .unwrap()
        .split("\n```")
        .next()
        .unwrap();
    serde_json::from_str::<serde_json::Value>(json).expect("JSON still parses");
    assert!(!refs.pairs().is_empty());
}

#[test]
fn clipping_keeps_sampling_handles_visible_and_restores_unicode_middles() {
    let opts = EngineOptions {
        search_max_files: 2,
        long_line_tail_chars: 80,
        ..options()
    };
    let content = format!("Matches:\n```search\n{}\n```\nDone.\n", search(20));
    let (out, refs) = mixed(&content, &opts);
    assert!(out.contains("omitted"), "search sampling still runs");
    assert!(out.contains("…[+"), "kept hits are clipped afterwards");
    for line in out.lines().filter(|line| line.contains("…[+")) {
        let (head, marker_tail) = line.split_once("…[+").unwrap();
        let (_, tail) = marker_tail.split_once("]…").unwrap();
        let id = refs_in(line)[0];
        let (_, fragment) = refs
            .pairs()
            .iter()
            .find(|(stored, _)| *stored == id)
            .unwrap();
        assert!(content.contains(&format!("{head}{fragment}{tail}")));
        assert_eq!(refs.kind_of(&id), Kind::Search);
    }
}

#[test]
fn disabled_or_unretainable_clips_leave_the_original_and_no_fragments() {
    let content = format!("Matches:\n```search\n{}\n```\nDone.\n", search(6));
    for opts in [
        EngineOptions {
            max_line_chars: 0,
            ..options()
        },
        EngineOptions {
            max_ref_bytes: 32,
            ..options()
        },
        EngineOptions {
            mode: Mode::Lossless,
            ..options()
        },
    ] {
        let (out, refs) = mixed(&content, &opts);
        assert_eq!(out, content);
        assert!(refs.pairs().is_empty());
        assert_eq!(refs.oversized_attempts(), 0);
    }
}

#[test]
fn a_failed_clip_keeps_an_existing_sampling_win() {
    let opts = EngineOptions {
        search_max_files: 1,
        max_ref_bytes: 1000,
        ..options()
    };
    let mut hits = vec![format!("src/a.rs:1:ERROR {}", "x".repeat(3000))];
    hits.extend((2..10).map(|i| format!("src/b.rs:{i}:a short match")));
    let content = format!("Matches:\n```search\n{}\n```\nDone.\n", hits.join("\n"));
    let (out, refs) = mixed(&content, &opts);
    assert!(out.contains("omitted"));
    assert!(
        out.contains(&"x".repeat(3000)),
        "oversized clip was rolled back"
    );
    assert!(
        !refs.pairs().is_empty(),
        "sampling fragments survive rollback"
    );
    assert_eq!(refs.oversized_attempts(), 0);
}

#[test]
fn marker_bearing_lines_and_token_guard_are_preserved() {
    let input = format!(
        "Matches:\n```search\n{}\n```\nDone.\n",
        (0..6)
            .map(|i| format!("src/a.rs:{i}:{}{}", "x".repeat(120), " ".repeat(500)))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let opts = EngineOptions {
        token_guard: TokenGuard::Tokens,
        ..options()
    };
    assert_eq!(mixed(&input, &opts).0, input);

    let marked = format!("src/a.rs:1:{} [... 3 lines omitted]", "x".repeat(3000));
    let content = format!("Matches:\n```search\n{marked}\n{}\n```\n", search(5));
    let (out, _) = mixed(&content, &options());
    assert!(out.contains(&marked));
    assert!(out.len() < content.len());
}

#[test]
fn code_literals_that_look_like_logs_are_not_plain_sections() {
    for language in ["python", "javascript", "rust", "json", "diff", "csv"] {
        let content = format!("Example:\n```{language}\n{}\n```\nEnd.\n", search(6));
        let (out, refs) = mixed(&content, &options());
        assert_eq!(
            out, content,
            "{language}: no clipping inside a protected fence"
        );
        assert!(refs.pairs().is_empty());
    }
}

#[test]
fn longer_tilde_indented_and_unfinished_code_fences_are_protected() {
    for (opening, closing) in [
        ("````python", "````"),
        ("~~~python", "~~~"),
        ("  ```python", "  ```"),
        ("```python", ""),
        ("````python\n```search", "```\n````"),
    ] {
        let content = format!("Example:\n{opening}\n{}\n{closing}", search(6));
        assert_eq!(mixed(&content, &options()).0, content);
    }
}

#[test]
fn unfenced_structures_and_surrounding_prose_are_preserved() {
    let protected = structures()
        .into_iter()
        .map(|fence| {
            fence
                .split_once('\n')
                .unwrap()
                .1
                .strip_suffix("\n```")
                .unwrap()
                .to_string()
        })
        .collect::<Vec<_>>();
    let content = format!(
        "α Before.\n{}\n\nMatches:\n{}\n\nω After.\n",
        protected.join("\n\nNext structure:\n"),
        search(6)
    );
    let (out, _) = mixed(&content, &options());
    for structure in protected {
        assert!(out.contains(&structure));
    }
    assert!(out.starts_with("α Before.\n"));
    assert!(out.ends_with("\n\nω After.\n"));
    assert!(!out.contains(&"界".repeat(3000)));
}
