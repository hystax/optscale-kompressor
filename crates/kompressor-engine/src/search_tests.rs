use super::*;

fn refs() -> RefCollector {
    RefCollector::new(1 << 20)
}

fn opts() -> EngineOptions {
    EngineOptions::default()
}

/// `n` hits in `path`, long enough that dropping one is a real saving.
fn hits(path: &str, n: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            format!(
                "{path}:{}:    some ordinary matching line of source {i}",
                i + 1
            )
        })
        .collect()
}

#[test]
fn search_groups_by_the_real_path() {
    // The colon form must not stop at a hyphen inside the filename, and the
    // hyphen form must take the last `-<digits>-`, not the first.
    assert_eq!(
        match_path("/app/logs/2025-07-03_api.log:12:ERROR connection refused"),
        Some("/app/logs/2025-07-03_api.log")
    );
    assert_eq!(
        match_path("/app/logs/2025-07-03_api.log-11-    prior context line"),
        Some("/app/logs/2025-07-03_api.log")
    );
    assert_eq!(
        match_path(r"C:\src\main.rs:4:let x = 1;"),
        Some(r"C:\src\main.rs")
    );
    assert_eq!(match_path("Searching 41 files for ERROR"), None);
}

#[test]
fn dated_log_files_stay_distinct_end_to_end() {
    // The failure this guards against collapsed 41 dated files into one
    // pseudo-file, which would leave nothing for the cut marker to count.
    let mut lines = Vec::new();
    for day in 3..9 {
        lines.extend(hits(&format!("/app/logs/2025-07-0{day}_api.log"), 6));
    }
    let content = lines.join("\n");
    let options = EngineOptions {
        search_max_files: 2,
        ..opts()
    };
    let out = crush_search(&content, &options, &Context::default(), &mut refs()).unwrap();
    assert!(
        out.contains("across 4 further files"),
        "six dated files must rank as six, got {out}"
    );
}

#[test]
fn search_never_drops_a_file_silently() {
    let mut lines = Vec::new();
    for i in 0..25 {
        lines.extend(hits(&format!("src/module_{i}.rs"), 3));
    }
    let content = lines.join("\n");
    let out = crush_search(&content, &opts(), &Context::default(), &mut refs()).unwrap();
    // 25 files, 8 kept: the other 17 and their 51 hits must be counted.
    assert!(out.contains("across 17 further files"), "got {out}");
    assert!(out.contains("[... 51 matches omitted"), "got {out}");
}

#[test]
fn regrouping_alone_is_not_compression() {
    // One file, eight hits: the budget covers every one of them, so the only
    // change would be hoisting the banner and losing the trailing newline.
    let mut lines = hits("src/app.rs", 8);
    lines.insert(4, "Searching src for TODO".to_string());
    let content = format!("{}\n", lines.join("\n"));
    assert!(crush_search(&content, &opts(), &Context::default(), &mut refs()).is_none());
}

#[test]
fn a_handful_of_matches_is_left_alone() {
    let content = hits("src/app.rs", MIN_MATCHES - 1).join("\n");
    assert!(crush_search(&content, &opts(), &Context::default(), &mut refs()).is_none());
}

#[test]
fn a_payload_with_no_matches_at_all_is_left_alone() {
    let content = "just\nsome\nprose\nwith\nno\ngrep\nhits\nin\nit\n";
    assert!(crush_search(content, &opts(), &Context::default(), &mut refs()).is_none());
}

#[test]
fn every_kept_file_keeps_its_first_and_last_match() {
    let mut lines = Vec::new();
    for i in 0..12 {
        lines.extend(hits(&format!("src/module_{i}.rs"), 20));
    }
    let content = lines.join("\n");
    let out = crush_search(&content, &opts(), &Context::default(), &mut refs()).unwrap();
    for line in out.lines() {
        if let Some(path) = match_path(line) {
            let file_lines: Vec<&str> = content
                .lines()
                .filter(|l| match_path(l) == Some(path))
                .collect();
            assert!(out.contains(file_lines[0]), "first hit of {path} lost");
            assert!(
                out.contains(file_lines[file_lines.len() - 1]),
                "last hit of {path} lost"
            );
        }
    }
}

#[test]
fn a_signal_line_outranks_a_quiet_one() {
    assert!(score("src/a.rs:3: log.error(\"boom\")") > score("src/a.rs:4: pass"));
    assert!(score("a.rs:1: // TODO: revisit") > score("a.rs:2: let x = 1;"));
    // the boundary is a real word boundary: `RuntimeError` is a symbol name,
    // not a report that something failed
    assert_eq!(
        score("src/a.rs:3: raise RuntimeError(x)"),
        score("src/a.rs:4: pass")
    );
}

#[test]
fn scoring_does_not_read_the_question_that_prompted_the_search() {
    // Query-dependent output rewrites bytes the provider is caching, which
    // costs more than any selection win.
    let mut lines = Vec::new();
    for i in 0..20 {
        lines.extend(hits(&format!("src/module_{i}.rs"), 5));
    }
    let content = lines.join("\n");
    let asking_about_five = Context {
        preceding_user_text: "what happens in module_5 exactly",
        ..Default::default()
    };
    let asking_about_nine = Context {
        preceding_user_text: "what happens in module_9 exactly",
        ..Default::default()
    };
    assert_eq!(
        crush_search(&content, &opts(), &asking_about_five, &mut refs()),
        crush_search(&content, &opts(), &asking_about_nine, &mut refs()),
    );
}

#[test]
fn search_declines_as_lossless_but_compresses_as_recoverable() {
    let mut lines = Vec::new();
    for i in 0..20 {
        lines.extend(hits(&format!("src/module_{i}.rs"), 5));
    }
    let content = lines.join("\n");

    let lossless = EngineOptions {
        mode: crate::types::Mode::Lossless,
        ..opts()
    };
    assert!(crush_search(&content, &lossless, &Context::default(), &mut refs()).is_none());

    let mut collector = refs();
    let out = crush_search(&content, &opts(), &Context::default(), &mut collector).unwrap();
    assert!(chars_len(&out) < chars_len(&content));
    assert!(
        !collector.is_empty(),
        "recoverable mode must retain what it drops"
    );
    assert!(out.contains("ref:k_"), "got {out}");
}

#[test]
fn a_flat_listing_of_deeply_similar_paths_is_what_production_sends_most() {
    // Distilled from real traffic rather than imagined. Across the two
    // 2026-09-29 Harbor runs, `search` is 18% of everything the proxy
    // elided into handles — 104 of 589 fragments — and the bench corpus
    // carries exactly ONE compressible sample of it, so the quality floor
    // for the second-largest real category rests on n=1.
    //
    // The real shape is not grep output. There is no `path:line:match`:
    // it is a flat list of long paths sharing a deep prefix, which is what
    // `find` and `ls -R` produce over an experiment tree. One measured
    // payload went 35,770 chars -> 3,300 (90.8%) behind a single handle.
    let mut lines = Vec::new();
    for shards in [10, 32] {
        for mult in ["1", "5p0"] {
            for seed in 0..12 {
                lines.push(format!(
                    "./exp_data/models/cc_v4_rw_v2_bff_minngram20_{shards}shards_shard3_\
                         OH_eli5_vs_bigram_200k_train_0.1-open_lm_1b_swiglutorch-warm=5000-\
                         lr=0p003-wd=0p033-cd=3e-05-bs=256-mult={mult}-seed={seed}-\
                         tokens=143979520000.json"
                ));
            }
        }
    }
    let content = lines.join("\n");

    let mut collector = refs();
    let out = crush_search(&content, &opts(), &Context::default(), &mut collector)
        .expect("a long flat path listing is compressible");
    assert!(
        chars_len(&out) < chars_len(&content) / 2,
        "the shared prefix is most of the bytes: {} of {}",
        chars_len(&out),
        chars_len(&content)
    );
    assert!(
        !collector.is_empty() && out.contains("ref:k_"),
        "what is dropped must stay retrievable: {out}"
    );
}

#[test]
fn the_output_is_never_larger_than_the_input() {
    let mut lines = Vec::new();
    for i in 0..20 {
        // one-character hits: every marker costs more than the line it hides
        lines.push(format!("f{i}.rs:1:x"));
        lines.push(format!("f{i}.rs:2:y"));
        lines.push(format!("f{i}.rs:3:z"));
    }
    let content = lines.join("\n");
    if let Some(out) = crush_search(&content, &opts(), &Context::default(), &mut refs()) {
        assert!(chars_len(&out) < chars_len(&content));
    }
}

#[test]
fn the_same_payload_compresses_to_the_same_bytes() {
    let mut lines = Vec::new();
    for i in 0..15 {
        lines.extend(hits(&format!("src/module_{i}.rs"), 7));
    }
    let content = lines.join("\n");
    let first = crush_search(&content, &opts(), &Context::default(), &mut refs()).unwrap();
    for _ in 0..4 {
        assert_eq!(
            crush_search(&content, &opts(), &Context::default(), &mut refs()).unwrap(),
            first
        );
    }
}

#[test]
fn pythons_half_to_even_rounding_is_preserved() {
    assert_eq!(round_half_even(2.5), 2.0);
    assert_eq!(round_half_even(3.5), 4.0);
    assert_eq!(round_half_even(2.4), 2.0);
    assert_eq!(round_half_even(2.6), 3.0);
}
