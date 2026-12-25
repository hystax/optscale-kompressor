use super::arbitrate::{accounted, arbitrate_config, clip_after_win, shrank};
use super::*;
use crate::markers::whitespace_only;
use crate::options::{EngineOptions, TokenGuard};
use crate::refs::RefCollector;
use crate::text::chars_len;
use crate::tokens::estimate_tokens;
use crate::types::{Context, ForcedType, Kind, Mode};
use std::borrow::Cow;

fn run<'a>(
    content: &'a str,
    opts: &EngineOptions,
) -> (Cow<'a, str>, Option<Kind>, RefCollector, Vec<Kind>) {
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) = compress_content(content, "tool", opts, None, &mut refs, &ctx, &mut applied);
    (out, kind, refs, applied)
}

#[test]
fn strict_lossless_preserves_distinct_line_numbers_on_repeated_text() {
    let opts = EngineOptions {
        mode: Mode::Lossless,
        keep_tail_lines: 0,
        ..EngineOptions::default()
    };
    let content: String = (1..=60)
        .map(|n| {
            format!(
                "{}\tidentical text on each line of the numbered file\n",
                n * 3
            )
        })
        .collect();
    let (out, _, _, _) = run(&content, &opts);
    assert_eq!(out, content);
}

#[test]
fn strict_lossless_groups_grep_hits_with_their_original_numbers() {
    let mut opts = EngineOptions {
        mode: Mode::Lossless,
        keep_tail_lines: 2,
        ..EngineOptions::default()
    };
    let frame = "Chunk ID: abc\nWall time: 1.2 seconds\nOutput:\n";
    let hits: String = (1..=100)
        .map(|i| format!("{:04}:same: 日本語 text with a comma, and a colon\n", i * 3))
        .collect();
    let original = format!("{frame}{hits}");
    for content in [original.as_str(), original.trim_end()] {
        let (out, kind, refs, _) = run(content, &opts);
        assert_eq!(kind, Some(Kind::Reformat));
        assert!(refs.is_empty());
        assert!(out.contains("0003,0006,0009,"));
        assert!(out.ends_with(&content[content.find("0297:").unwrap()..]));
        assert_eq!(crate::reversible::unfold(&out).as_deref(), Some(content));
    }
    opts.enable_reversible_folds = false;
    assert_eq!(run(&original, &opts).0, original);
}

#[test]
fn fragments_are_stamped_with_the_route_that_elided_them() {
    let opts = EngineOptions::default();
    let content = three_fold_groups();
    let (_, kind, refs, _) = run(&content, &opts);
    let kind = kind.expect("the payload is claimed");
    assert!(!refs.is_empty(), "the fold retained fragments");
    for (id, _) in refs.pairs() {
        assert_eq!(refs.kind_of(id), kind, "not the Text default");
    }
    assert_ne!(kind, Kind::Text, "a log is not reported as text");
}

/// Three templates folded independently, sized so that exactly one of the
/// three fragments is over a 20,000-byte `max_ref_bytes`.
///
/// The lines within a group differ, so the fold cannot be reversed from a
/// bare `[\u{d7}N]` count and each group needs a handle of its own — which is
/// what makes one group refusable while the others are not.
fn three_fold_groups() -> String {
    let mut lines: Vec<String> = Vec::new();
    for i in 0..900 {
        lines.push(format!(
            "worker alpha processed batch {i} in {}ms queue={i}",
            10 + i % 7
        ));
    }
    for i in 0..90 {
        lines.push(format!(
            "cache bravo evicted key k{i} age={i}s size={}",
            100 + i
        ));
    }
    for i in 0..90 {
        lines.push(format!(
            "sync delta pushed shard {i} rev={} bytes={}",
            1000 + i,
            i * 13
        ));
    }
    lines.join("\n")
}

fn log_payload(lines: usize) -> String {
    (0..lines)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker heartbeat seq={i}",
                i % 60
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_payload_below_the_size_gate_is_left_alone() {
    let opts = EngineOptions::default();
    let (out, kind, refs, _) = run("short output", &opts);
    assert_eq!(out, "short output");
    assert_eq!(kind, None);
    assert!(refs.is_empty());
}

#[test]
fn a_declined_payload_comes_back_byte_identical() {
    let opts = EngineOptions::default();
    let prose = "Some ordinary prose that no compressor claims. ".repeat(30);
    let (out, kind, _, _) = run(&prose, &opts);
    if kind.is_none() {
        assert_eq!(out, prose);
    }
}

#[test]
fn compression_is_never_longer_than_its_input() {
    let opts = EngineOptions::default();
    for payload in [log_payload(200), "x".repeat(2000), log_payload(4)] {
        let (out, _, _, _) = run(&payload, &opts);
        assert!(out.chars().count() <= payload.chars().count());
    }
}

#[test]
fn compression_is_deterministic() {
    let opts = EngineOptions::default();
    let payload = log_payload(200);
    let (first, first_kind, first_refs, _) = run(&payload, &opts);
    let (second, second_kind, second_refs, _) = run(&payload, &opts);
    assert_eq!(first, second);
    assert_eq!(first_kind, second_kind);
    assert_eq!(first_refs.len(), second_refs.len());
}

#[test]
fn every_retained_fragment_is_pointed_at_by_the_output() {
    let opts = EngineOptions::default();
    let payload = log_payload(300);
    let (out, _, refs, _) = run(&payload, &opts);
    for (handle, fragment) in refs.pairs() {
        assert!(!fragment.is_empty());
        assert!(
            out.contains(&format!("ref:{handle}")),
            "handle {handle} is stored but unreachable"
        );
    }
}

#[test]
fn aggressive_mode_mints_no_handles() {
    let opts = EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    };
    let payload = log_payload(300);
    let (out, kind, refs, _) = run(&payload, &opts);
    assert!(refs.is_empty(), "no collector means no retained fragments");
    if kind.is_some() {
        assert!(!out.contains("ref:k_"), "no handle without a fragment");
    }
}

#[test]
fn a_marker_less_shrink_that_changed_content_is_refused() {
    // whitespace_only is the discriminator; a changed value is not layout
    assert!(!whitespace_only("{\"a\": 1e5}", "{\"a\":100000.0}"));
    assert!(whitespace_only("{\n  \"a\": 1\n}", "{\"a\":1}"));
}

#[test]
fn a_trivial_reformat_is_not_worth_the_cache_churn() {
    let mut applied = Vec::new();
    let opts = EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    };
    // one character of whitespace out of a hundred is under the 2% floor
    let content = format!("{}\n", "a b".repeat(50));
    let out = content.replace('\n', "");
    assert!(accounted(&content, out, Kind::Text, &opts, &mut applied).is_none());
    assert!(applied.is_empty());
}

#[test]
fn a_real_reformat_is_kept_and_declared() {
    let mut applied = Vec::new();
    let opts = EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    };
    let content = "{\n    \"alpha\": 1,\n    \"beta\": 2,\n    \"gamma\": 3\n}";
    let out = "{\"alpha\":1,\"beta\":2,\"gamma\":3}".to_string();
    let result = accounted(content, out, Kind::Json, &opts, &mut applied);
    assert!(result.is_some());
    assert_eq!(applied, vec![Kind::Reformat]);
}

#[test]
fn a_columnar_envelope_is_accepted_as_a_declared_transform() {
    let mut applied = Vec::new();
    let opts = EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    };
    let content = r#"[{"a":1,"b":2},{"a":3,"b":4},{"a":5,"b":6}]"#;
    let out = r#"{"__cols__":["a","b"],"__rows__":[[1,2],[3,4],[5,6]]}"#.to_string();
    assert!(accounted(content, out, Kind::Json, &opts, &mut applied).is_some());
    assert_eq!(applied, vec![Kind::Factored]);
}

/// A marker the input already carried does not account for a shrink. Before
/// the guard asked whether the marker was *new*, a payload quoting
/// `[... 3 lines omitted]` let a compressor drop lines without a word.
#[test]
fn a_marker_already_in_the_input_accounts_for_nothing() {
    let mut applied = Vec::new();
    let opts = EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    };
    let content = "header\n[... 3 lines omitted]\nalpha\nbeta\ngamma\ndelta\n";
    // lines dropped, no marker of its own: only the quoted one survives
    let out = "header\n[... 3 lines omitted]\nalpha\n".to_string();
    assert!(accounted(content, out, Kind::Text, &opts, &mut applied).is_none());
    let spoofed_handle = "x ref:k_AAAAAAAAAAAA\none\ntwo\nthree\nfour\n";
    let out = "x ref:k_AAAAAAAAAAAA\none\n".to_string();
    assert!(accounted(spoofed_handle, out, Kind::Text, &opts, &mut applied).is_none());
}

/// The same input compressed honestly is still accepted, even when the
/// compressor folded the quoted markers away and the literal count fell.
#[test]
fn a_new_marker_on_marker_bearing_input_is_accepted() {
    let mut applied = Vec::new();
    let opts = EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    };
    let content = "a [×2]\nb [×2]\nc [×2]\nd\ne\n";
    let out = "a [×2]\n[... 4 log lines omitted]".to_string();
    assert!(accounted(content, out, Kind::Log, &opts, &mut applied).is_some());
}

#[test]
fn an_envelope_already_in_the_input_accounts_for_nothing() {
    let mut applied = Vec::new();
    let opts = EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    };
    let content = r#"{"__cols__":["a"],"__rows__":[[1],[2],[3],[4]]}"#;
    let out = r#"{"__cols__":["a"],"__rows__":[[1]]}"#.to_string();
    assert!(accounted(content, out, Kind::Json, &opts, &mut applied).is_none());
}

#[test]
fn post_clipping_respects_the_token_guard_and_rolls_back_refs() {
    let out = format!("{}{}", "x".repeat(120), " ".repeat(500));
    let opts = EngineOptions {
        token_guard: TokenGuard::Tokens,
        ..Default::default()
    };
    let mut refs = opts.collector();
    let clipped = clip_after_win(out.clone(), Kind::Log, &opts, &mut refs);
    assert_eq!(
        clipped, out,
        "a marker costs more tokens than the spaces it removes"
    );
    assert!(
        refs.pairs().is_empty(),
        "the rejected clip must not leave a fragment"
    );
}

#[test]
fn lossless_mode_is_exempt_from_the_marker_requirement() {
    let mut applied = Vec::new();
    let opts = EngineOptions {
        mode: Mode::Lossless,
        ..Default::default()
    };
    let out = "anything at all".to_string();
    assert!(accounted("a longer input here", out, Kind::Json, &opts, &mut applied).is_some());
}

#[test]
fn a_panicking_compressor_declines_rather_than_propagating() {
    let result: Option<u8> = guarded(|| panic!("grammar exploded"));
    assert_eq!(result, None);
}

#[test]
fn the_token_guard_refuses_a_shrink_that_costs_no_tokens() {
    let chars = EngineOptions {
        token_guard: TokenGuard::Chars,
        ..Default::default()
    };
    let tokens = EngineOptions {
        token_guard: TokenGuard::Tokens,
        ..Default::default()
    };
    // stripping cheap letters and spaces while keeping the expensive id
    let before = "INFO starting the service now with identifier 9f3a7c2b8e1d4a6f";
    let after = "9f3a7c2b8e1d4a6f";
    assert!(shrank(before, after, &chars));
    assert!(
        shrank(before, after, &tokens),
        "this one does fall in both measures"
    );
    // The case the guard exists for: twenty cheap letters replaced by eight
    // expensive digits is 60% shorter and costs exactly as many tokens, so
    // the character measure reports a saving that was never real.
    let dense_before = "a".repeat(20);
    let dense_after = "12345678";
    assert_eq!(
        estimate_tokens(&dense_before, ""),
        estimate_tokens(dense_after, "")
    );
    assert!(shrank(&dense_before, dense_after, &chars));
    assert!(!shrank(&dense_before, dense_after, &tokens));
}

#[test]
fn config_arbitration_discards_fragments_from_the_losing_candidate() {
    let content = log_payload(300);
    let opts = EngineOptions::default();
    let mut refs = opts.collector();
    let mark = refs.mark();
    let claimed_id = refs.stash("fragment from the config candidate").unwrap();
    let claimed = content[..content.len() - 1].to_string();
    let output = arbitrate_config(
        &content,
        Some(claimed),
        &opts,
        &Context::for_role("tool"),
        &mut refs,
        mark,
    )
    .expect("the fold wins");
    assert!(output.len() < content.len() / 2);
    assert!(!refs.pairs().iter().any(|(id, _)| *id == claimed_id));
    for (id, _) in refs.pairs() {
        assert!(output.contains(&format!("ref:{id}")));
    }
}

/// One region whose elision cannot be retained must not discard the others.
///
/// The whole-message reading of such a payload is *short* — the elision
/// happened, only the fragment behind it was refused — so it used to win
/// the size arbitration, get adopted, and then trip the oversized guard,
/// which returns the payload untouched. Everything another reading had
/// legitimately compressed went with it. Measured on a 1.1 MB log: 0.00%,
/// discarding 21 KB the segmenter had already removed.
///
/// `max_ref_bytes` is set small here so the same arithmetic runs on a
/// payload a test can hold.
#[test]
fn a_region_that_cannot_retain_its_elision_does_not_discard_the_others() {
    let opts = EngineOptions {
        max_ref_bytes: 3_000,
        ..EngineOptions::default()
    };
    // Two fenced blocks. The first elides far more than the cap allows and
    // so can never ship; the second folds well within it.
    let bulky = (0..200)
        .map(|i| format!("epoch 1 step {i}/200 loss=1.8520 lr=0.000300 tok/s=5000{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let foldable = (0..40)
        .map(|i| {
            format!(
                "src/mod.c:{}:5: warning: unused variable `t{i}` [-Wall]",
                10 + i
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let content =
        format!("Training run:\n\n```\n{bulky}\n```\n\nBuild warnings:\n\n```\n{foldable}\n```\n");

    let (out, kind, refs, _) = run(&content, &opts);

    assert!(
        kind.is_some(),
        "the retainable region must still ship; got the payload back untouched"
    );
    assert!(
        chars_len(&out) < chars_len(&content),
        "{} -> {}, nothing was removed",
        chars_len(&content),
        chars_len(&out)
    );
    // The unretainable region keeps its bytes rather than carrying a marker
    // nothing can honour.
    assert!(
        out.contains("epoch 1 step 100/200"),
        "a line from the region that could not be retained must survive verbatim"
    );
    // Every handle that did ship is honoured by the output.
    for (id, _) in refs.pairs() {
        assert!(
            out.contains(&id.to_string()),
            "stashed fragment {id} is named by no marker"
        );
    }
}
/// Within one reading: a fold group over the cap must not discard the
/// groups under it.
///
/// `fold_suffix` already declines a group whose fragment cannot be
/// retained, keeping every occurrence — nothing unfetchable ships. But the
/// refusal was still counted, and the pipeline guard vetoes on the count,
/// so a payload whose other groups folded perfectly came back whole.
/// Measured with three groups and one over the cap: 0.00% against the
/// 13.18% the two retainable groups are worth.
/// Recoverable means every elision has a handle behind it, or the payload
/// is returned whole. An arbitration that sets a candidate aside, tries a
/// rival, and then takes the first one back used to forget that the first
/// had been refused a fragment — so its clip shipped with no handle.
///
/// Here the plain route clips a 300-character line it cannot store (the
/// cap is 100 bytes), the redraw fold then loses to it on size, and the
/// plain reading is reinstated.
#[test]
fn a_reinstated_reading_that_could_not_store_its_elision_ships_whole() {
    let opts = EngineOptions {
        max_ref_bytes: 100,
        max_line_chars: 64,
        ..EngineOptions::default()
    };
    let content = format!(
        "{}\n{}\r{}\n",
        "a".repeat(300),
        "X".repeat(130),
        "Y".repeat(130)
    );
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) =
        compress_content(&content, "tool", &opts, None, &mut refs, &ctx, &mut applied);
    assert_eq!(
        (out.as_ref(), kind),
        (content.as_str(), None),
        "an elision with nothing behind it must not ship in recoverable mode"
    );
    assert!(refs.is_empty(), "and nothing is left in the collector");
}

/// The same payload with room to store the clipped line does compress, and
/// what it removed is behind a handle: the test above is the cap biting,
/// not the payload being incompressible.
#[test]
fn the_same_reading_ships_when_its_elision_fits() {
    let opts = EngineOptions {
        max_line_chars: 64,
        ..EngineOptions::default()
    };
    let content = format!(
        "{}\n{}\r{}\n",
        "a".repeat(300),
        "X".repeat(130),
        "Y".repeat(130)
    );
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) =
        compress_content(&content, "tool", &opts, None, &mut refs, &ctx, &mut applied);
    assert!(kind.is_some());
    assert!(chars_len(&out) < chars_len(&content));
    assert!(!refs.is_empty());
    for (id, _) in refs.pairs() {
        assert!(
            out.contains(&id.to_string()),
            "{id} is stored but not referenced"
        );
    }
}

/// A refusal is reported once. The whole-payload reading's count used to
/// be absorbed before the arbitration *and* added again when that reading
/// was adopted.
#[test]
fn a_refused_fragment_is_counted_once() {
    let opts = EngineOptions {
        max_ref_bytes: 20_000,
        ..EngineOptions::default()
    };
    let content = three_fold_groups();
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (_, kind) = compress_content(
        &content,
        "tool",
        &opts,
        Some(ForcedType::Log),
        &mut refs,
        &ctx,
        &mut applied,
    );
    assert!(kind.is_some());
    assert_eq!(refs.oversized_refusals(), 1, "one group was over the cap");
}

#[test]
fn a_fold_group_over_the_cap_does_not_discard_the_groups_under_it() {
    let opts = EngineOptions {
        max_ref_bytes: 20_000,
        ..EngineOptions::default()
    };
    let content = three_fold_groups();
    // Forced, because this payload's *detected* type is `listing` and the
    // sampler mints one fragment rather than one per template. The defect
    // is in how several fragments from a single reading interact, so the
    // test drives the reading that produces several.
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) = compress_content(
        &content,
        "tool",
        &opts,
        Some(ForcedType::Log),
        &mut refs,
        &ctx,
        &mut applied,
    );

    assert!(kind.is_some(), "the retainable groups must still fold");
    assert!(
        chars_len(&out) < chars_len(&content),
        "{} -> {}, nothing was removed",
        chars_len(&content),
        chars_len(&out)
    );
    // The group whose fragment was refused keeps every occurrence: a bare
    // `[×N]` there would assert a repeat of lines that differ.
    assert_eq!(
        out.lines()
            .filter(|l| l.starts_with("worker alpha"))
            .count(),
        900,
        "every occurrence of the refused group must survive"
    );
    // …while the two that fit are folded behind handles.
    assert!(
        out.lines()
            .any(|l| l.contains("cache bravo") && l.contains("[\u{d7}")),
        "the bravo group must fold, got:\n{out}"
    );
    assert!(
        out.lines()
            .any(|l| l.contains("sync delta") && l.contains("[\u{d7}")),
        "the delta group must fold, got:\n{out}"
    );
    assert_eq!(
        refs.pairs().len(),
        2,
        "exactly the two retainable fragments"
    );
    for (id, _) in refs.pairs() {
        assert!(
            out.contains(&id.to_string()),
            "stashed fragment {id} is named by no marker"
        );
    }
}
