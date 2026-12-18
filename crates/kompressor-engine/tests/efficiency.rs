//! The engine-efficiency borrows from Headroom (docs/ENGINE-EFFICIENCY-PLAN.md),
//! driven through the public pipeline in every mode: grep hits grouped under
//! one heading per file, opaque lines a winning compressor kept being clipped
//! with their tail, and the handle gate falling back to a fold that needs no
//! handle. Each is held to the engine's invariants: never larger, deterministic,
//! every handle in the output stashed and every stashed handle in the output,
//! and a reversible fold that undoes to exactly its input.

use kompressor_engine::pipeline::compress_content;
use kompressor_engine::refs::refs_in;
use kompressor_engine::reversible::{SEARCH_HEADING, unfold};
use kompressor_engine::{Context, EngineOptions, Kind, Mode};

fn opts(mode: Mode) -> EngineOptions {
    EngineOptions {
        mode,
        ..EngineOptions::default()
    }
}

fn compress(content: &str, opts: &EngineOptions) -> (String, Option<Kind>, Vec<Kind>, Vec<String>) {
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let (out, kind) = compress_content(
        content,
        "tool",
        opts,
        None,
        &mut refs,
        &Context::for_role("tool"),
        &mut applied,
    );
    let stashed: Vec<String> = refs.pairs().iter().map(|(id, _)| id.to_string()).collect();
    (out.into_owned(), kind, applied, stashed)
}

fn check_invariants(content: &str, out: &str, stashed: &[String]) {
    assert!(
        out.chars().count() <= content.chars().count(),
        "never larger"
    );
    for id in stashed {
        assert!(
            out.contains(id.as_str()),
            "stashed {id} is named by the output"
        );
    }
    for id in refs_in(out) {
        assert!(
            stashed.iter().any(|s| *s == id.to_string()),
            "{id} in the output was stashed"
        );
    }
}

/// `files` files of `per` hits each, long enough paths that the heading pays.
fn grep(files: usize, per: usize) -> String {
    let mut out = Vec::new();
    for f in 0..files {
        for i in 0..per {
            out.push(format!(
                "crates/kompressor-engine/src/module_{f}/handler.rs:{}:    let value_{i} = state.lookup(\"key_{f}_{i}\");",
                i * 7 + 3
            ));
        }
    }
    out.join("\n") + "\n"
}

#[test]
fn a_small_grep_result_is_grouped_by_file_in_every_mode() {
    // Two files, three hits each: under the search compressor's floor, so
    // before the fold this shipped whole.
    let content = grep(2, 3);
    for mode in [Mode::Recoverable, Mode::Aggressive, Mode::Lossless] {
        let o = opts(mode);
        let (out, kind, applied, stashed) = compress(&content, &o);
        assert!(out.starts_with(SEARCH_HEADING), "{mode:?}: {out}");
        assert_eq!(kind, Some(Kind::Search), "{mode:?}");
        assert!(
            applied.contains(&Kind::Reformat),
            "{mode:?} declares the rewrite"
        );
        assert!(
            stashed.is_empty(),
            "{mode:?}: a reversible fold stores nothing"
        );
        assert_eq!(
            unfold(&out).as_deref(),
            Some(content.as_str()),
            "{mode:?} round-trips"
        );
        check_invariants(&content, &out, &stashed);
        assert_eq!(compress(&content, &o).0, out, "{mode:?} is deterministic");
    }
}

#[test]
fn the_fold_can_be_turned_off() {
    let content = grep(2, 3);
    let o = EngineOptions {
        enable_reversible_folds: false,
        ..opts(Mode::Recoverable)
    };
    let (out, kind, _, _) = compress(&content, &o);
    assert_eq!(out, content);
    assert_eq!(kind, None);
}

#[test]
fn a_sampled_grep_result_is_grouped_as_well() {
    let content = grep(3, 30);
    let o = opts(Mode::Recoverable);
    let (out, kind, _, stashed) = compress(&content, &o);
    assert_eq!(kind, Some(Kind::Search));
    assert!(out.starts_with(SEARCH_HEADING), "{out}");
    assert!(!stashed.is_empty(), "sampling still elides behind handles");
    check_invariants(&content, &out, &stashed);
    let o_off = EngineOptions {
        enable_reversible_folds: false,
        ..o
    };
    let (plain, _, _, _) = compress(&content, &o_off);
    assert!(
        out.len() < plain.len(),
        "the heading saves on top of sampling"
    );
    assert_eq!(
        unfold(&out).as_deref(),
        Some(plain.as_str()),
        "and undoes to it"
    );
}

#[test]
fn the_handle_gate_falls_back_to_the_fold() {
    // Sampling saves less than the gate asks of a handle, so the payload used
    // to ship whole; the fold needs no handle and still applies.
    let content = grep(2, 12);
    let o = EngineOptions {
        min_elision_saving_chars: 1_000_000,
        ..opts(Mode::Recoverable)
    };
    let (out, kind, _, stashed) = compress(&content, &o);
    assert!(out.starts_with(SEARCH_HEADING), "{out}");
    assert_eq!(kind, Some(Kind::Search));
    assert!(stashed.is_empty());
    assert_eq!(unfold(&out).as_deref(), Some(content.as_str()));
}

#[test]
fn a_minified_line_inside_a_grep_win_is_clipped_and_can_keep_its_tail() {
    let bundle: String = (0..6000)
        .map(|i| (b'a' + (i * 7 % 26) as u8) as char)
        .collect();
    let mut lines: Vec<String> = grep(2, 12).lines().map(str::to_string).collect();
    lines.insert(
        0,
        format!(
            "dist/app.min.js:1:!function(e){{{bundle}}}(window);//# sourceMappingURL=app.js.map"
        ),
    );
    let content = lines.join("\n") + "\n";
    let o = EngineOptions {
        long_line_tail_chars: 80,
        ..opts(Mode::Recoverable)
    };
    let (out, _, _, stashed) = compress(&content, &o);
    check_invariants(&content, &out, &stashed);
    assert!(!out.contains(&bundle), "the bundle does not ship whole");
    assert!(
        out.contains("//# sourceMappingURL=app.js.map"),
        "its tail does:\n{}",
        &out[..out.len().min(2000)]
    );
}

#[test]
fn input_that_quotes_a_marker_is_not_shrunk_without_one() {
    // A log quoting the engine's own markers: whatever compresses it must
    // announce its own elision, not lean on the quoted one.
    let mut content = String::new();
    for i in 0..200 {
        content.push_str(&format!(
            "doc line {i}: a marker looks like [... 3 lines omitted] here\n"
        ));
    }
    for mode in [Mode::Recoverable, Mode::Aggressive] {
        let o = opts(mode);
        let (out, kind, _, stashed) = compress(&content, &o);
        check_invariants(&content, &out, &stashed);
        if kind.is_some() && out != content {
            let quoted = content.matches(" omitted").count();
            let shipped = out.matches(" omitted").count() + out.matches("[×").count();
            assert!(
                shipped > 0 && (out.lines().any(|l| !content.contains(l)) || shipped > quoted),
                "{mode:?}: a shrink with a marker of its own:\n{out}"
            );
        }
    }
}

#[test]
fn a_mixed_code_result_keeps_its_long_string_literal() {
    let literal = format!("payload = \"{}\"", "x".repeat(15000));
    let rows: Vec<_> = (0..40).map(|i| serde_json::json!({"id": i, "description": format!("unique item number {i}"), "active": true})).collect();
    let content = format!(
        "Response:\n```json\n{}\n```\nSource:\n```python\n{literal}\n```\nInspect before editing.\n",
        serde_json::to_string_pretty(&rows).unwrap()
    );
    let o = EngineOptions {
        enable_code_aware: false,
        enable_fold_fallback: false,
        ..opts(Mode::Recoverable)
    };
    let (out, kind, _, stashed) = compress(&content, &o);
    assert_eq!(kind, Some(Kind::Mixed));
    assert!(
        out.contains(&literal),
        "the retained string must remain valid Python"
    );
    check_invariants(&content, &out, &stashed);
}
