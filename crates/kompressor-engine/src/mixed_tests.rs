use super::*;

fn opts() -> EngineOptions {
    EngineOptions::default()
}

fn ctx() -> Context<'static> {
    Context::for_role("user")
}

fn refs() -> RefCollector {
    EngineOptions::default().collector()
}

/// An INI body of `count` settings, with the commentary a real one carries.
fn config_block(count: usize) -> String {
    let mut out = String::from("[mailman]\n");
    for i in 0..count {
        out.push_str(&format!(
            "# Explains what setting {i} is for, at the length these files\n\
                 # actually run to, which is several lines of prose per key.\n\
                 setting_{i}: value-{i}\n\n"
        ));
    }
    out
}

/// A source file: top-level constants and a few functions.
fn python_block() -> String {
    let mut out = String::from("import os\nimport sys\n\nDOMAIN = \"local\"\n\n");
    for i in 0..6 {
        out.push_str(&format!(
            "def handler_{i}(request):\n    \"\"\"Handle request {i}.\"\"\"\n\
                 {}    return None\n\n",
            "    value = request.get('x')\n".repeat(8)
        ));
    }
    out
}

/// A tool result holding a source file and then a configuration file, with
/// nothing between them saying where one ends.
///
/// Measured on the payload this came from — `cat eval.py; ls …; cat
/// mailman.cfg` in one shell call, 19,141 characters — the whole message
/// compressed by **0.0%**. Each half alone compressed: the Python by 55%,
/// the configuration by 74%. Neither reading shipped, because the segmenter
/// had no kind for either half and whole-message routing handed all 19 KB
/// to the Python compressor, which declined.
#[test]
fn a_config_file_after_a_source_file_is_found_and_compressed() {
    let content = format!("{}{}", python_block(), config_block(30));
    let mut refs = refs();
    let (out, kinds) =
        crush_mixed(&content, &opts(), &ctx(), &mut refs).expect("the configuration half");
    assert!(kinds.contains(&Kind::Config), "kinds were {kinds:?}");
    assert!(
        chars_len(&out) * 2 < chars_len(&content),
        "{} -> {}, expected the configuration half to go",
        chars_len(&content),
        chars_len(&out)
    );
    // The source half is outside every recognised span, so it is still
    // there byte for byte. That is the segmenter's contract, not an
    // oversight: whole-message routing is the reading that compresses code.
    assert!(out.contains("def handler_0(request):"));
}

/// The section header is the one `[`-leading line that is not JSON, and it
/// is what a configuration region qualifies on.
#[test]
fn a_section_header_is_not_mistaken_for_a_json_array() {
    let lines = split_lines_keepends("[mailman]\n");
    assert_eq!(line_kinds(&lines, &opts())[0], Some(LineKind::Config));
    let lines = split_lines_keepends("[1, 2, 3]\n");
    assert_eq!(line_kinds(&lines, &opts())[0], None);
}

/// Without a header a region needs a crowd, because the top of a source
/// file looks like this and the code compressor reads it far better.
#[test]
fn a_few_assignments_in_a_source_file_are_not_configuration() {
    let content = format!(
        "{}\n{}",
        "retries = 3\ntimeout = 30\nverbose = False\nprefix = '/tmp'\nlimit = 10\n",
        python_block()
    );
    let lines = split_lines_keepends(&content);
    let kinds = line_kinds(&lines, &opts());
    assert!(
        kinds.iter().all(|kind| *kind != Some(LineKind::Config)),
        "five assignments formed a configuration section"
    );
}

/// The kill switch returns the pre-feature answer.
#[test]
fn config_sections_can_be_switched_off() {
    let content = format!("{}{}", python_block(), config_block(30));
    let off = EngineOptions {
        enable_config_sections: false,
        ..EngineOptions::default()
    };
    assert!(crush_mixed(&content, &off, &ctx(), &mut refs()).is_none());
}

/// 60 timestamped lines, which the log compressor folds into a template.
fn log_block() -> String {
    (0..60)
        .map(|i| {
            format!(
                "2026-01-01T09:{:02}:00 INFO worker handled request {i}\n",
                i % 60
            )
        })
        .collect()
}

/// An `ls -la` body: 9 whitespace-separated fields, last one a filename.
fn ls_rows(count: usize) -> String {
    (0..count)
        .map(|i| {
            format!(
                "-rw-r--r--  1 vlad vlad   {:5} Jan  1 09:00 report_{i:03}.csv\n",
                1024 + i
            )
        })
        .collect()
}

fn json_blob(items: usize) -> String {
    let body: Vec<String> = (0..items)
        .map(|i| {
            format!("{{\"id\": {i}, \"name\": \"service-alpha-{i:03}\", \"state\": \"running\"}}")
        })
        .collect();
    format!("{{\"items\": [{}]}}", body.join(", "))
}

#[test]
fn prose_around_a_compressed_span_survives_byte_for_byte() {
    let head = "Here is what the worker did overnight.\n\n";
    let tail = "\n\nAll 60 requests completed without an error.\n";
    let content = format!("{head}{}{tail}", log_block().trim_end_matches('\n'));
    let (out, _) = crush_mixed(&content, &opts(), &ctx(), &mut refs()).expect("a log section");
    assert!(
        out.starts_with(head),
        "leading prose was rewritten: {out:?}"
    );
    assert!(out.ends_with(tail), "trailing prose was rewritten: {out:?}");
}

#[test]
fn a_fenced_python_block_is_compressed_and_its_fence_is_left_intact() {
    let mut body = String::from("def collect(rows):\n    total = 0\n");
    for i in 0..40 {
        body.push_str(&format!("    total += rows[{i}] * {i}\n"));
    }
    body.push_str("    return total\n");
    let content = format!("The helper is this:\n\n```python\n{body}```\n\nIt sums the rows.\n");
    let result = crush_mixed(&content, &opts(), &ctx(), &mut refs());

    #[cfg(feature = "code-aware")]
    {
        let (out, kinds) = result.expect("a python fence is routed to the code compressor");
        assert_eq!(kinds, vec![Kind::SourceCode]);
        assert!(
            out.contains("```python\n"),
            "the opening fence moved: {out:?}"
        );
        assert!(out.contains("\n```\n"), "the closing fence moved: {out:?}");
        assert!(out.starts_with("The helper is this:\n\n"));
        assert!(out.ends_with("\n\nIt sums the rows.\n"));
    }
    #[cfg(not(feature = "code-aware"))]
    {
        // no grammar pack: the block declines and the body is untouched
        assert!(result.is_none(), "without a grammar this must fail open");
    }
}

#[test]
fn a_json_blob_followed_by_one_more_sentence_is_still_found() {
    // the case the old prefaced-JSON rule could not reach: it required the
    // blob to be the entire trailing suffix
    let content = format!(
        "The API answered:\n{}\nEverything above is the raw response.\n",
        json_blob(30)
    );
    let spans = json_spans(&content, opts().min_nested_chars);
    assert_eq!(spans.len(), 1, "expected exactly one blob: {spans:?}");
    let (start, end) = spans[0];
    assert!(content[start..end].starts_with("{\"items\""));
    assert!(content[start..end].ends_with("]}"));
    assert!(has_mixed_content(&content, &opts()));
}

#[test]
fn a_json_span_is_compressed_in_place_with_its_prose_intact() {
    let head = "The API answered:\n";
    let tail = "\nEverything above is the raw response.\n";
    let content = format!("{head}{}{tail}", json_blob(30));
    let (out, kinds) = crush_mixed(&content, &opts(), &ctx(), &mut refs()).expect("a blob");
    assert_eq!(kinds, vec![Kind::Json]);
    assert!(
        out.starts_with(head),
        "leading prose was rewritten: {out:?}"
    );
    assert!(out.ends_with(tail), "trailing prose was rewritten: {out:?}");
}

#[test]
fn two_json_blobs_in_one_message_are_both_found() {
    let content = format!(
        "First call:\n{}\nSecond call:\n{}\nBoth succeeded.\n",
        json_blob(30),
        json_blob(25)
    );
    let spans = json_spans(&content, opts().min_nested_chars);
    assert_eq!(spans.len(), 2, "both blobs must be segmented: {spans:?}");
    assert!(spans[0].1 <= spans[1].0, "spans must not overlap");
}

#[test]
fn a_small_inline_object_stays_below_the_threshold() {
    let content = "Retry policy is {\"retries\": 3, \"backoff\": \"exponential\"} for now.";
    assert!(json_spans(content, opts().min_nested_chars).is_empty());
    assert!(!has_mixed_content(content, &opts()));
}

#[test]
fn the_json_scan_is_bounded_on_brace_heavy_prose() {
    let content = "{ not json at all ".repeat(1000);
    // the bound is on decode attempts, so this returns rather than grinding
    assert!(json_spans(&content, 512).is_empty());
}

#[test]
fn a_body_that_is_nothing_but_one_blob_is_not_mixed() {
    let blob = json_blob(30);
    assert!(
        !has_mixed_content(&blob, &opts()),
        "the whole-message route owns this"
    );
    assert!(!has_mixed_content(&format!("\n{blob}\n  "), &opts()));
}

#[test]
fn a_diff_embedded_in_prose_forms_one_region_and_the_prose_survives() {
    let content = "\
I changed the retry handling:

diff --git a/app/worker.py b/app/worker.py
index 1234567..89abcde 100644
--- a/app/worker.py
+++ b/app/worker.py
@@ -10,7 +10,7 @@ def run(job):
     attempts = 0
-    while attempts < 3:
+    while attempts < MAX_ATTEMPTS:
         attempts += 1
     return job.result

Let me know if the bound should be configurable.
";
    let sections = plain_sections(content, &opts());
    assert_eq!(
        sections.len(),
        1,
        "the diff must be one region: {sections:?}"
    );
    let (start, end, kind) = sections[0];
    assert_eq!(kind, LineKind::Diff);
    assert!(content[..start].starts_with("I changed the retry handling:"));
    assert!(content[start..end].starts_with("diff --git "));
    assert!(
        content[start..end].ends_with("return job.result"),
        "a blank line ends the region: {:?}",
        &content[start..end]
    );
    assert!(content[end..].contains("Let me know if the bound"));
}

#[test]
fn an_ls_block_inside_a_terminal_pane_is_promoted_to_a_listing() {
    let content = format!(
        "$ cd /srv/app\n$ ls -la\ntotal 6132\n{}$ echo done\ndone\n",
        ls_rows(60)
    );
    let sections = plain_sections(&content, &opts());
    assert_eq!(sections.len(), 1, "one listing, not one pane: {sections:?}");
    let (start, end, kind) = sections[0];
    assert_eq!(kind, LineKind::Listing);
    assert!(
        content[..start].ends_with("total 6132\n"),
        "the header has the wrong field count and stays outside"
    );
    assert!(content[end..].starts_with("\n$ echo done"));

    let (out, kinds) = crush_mixed(&content, &opts(), &ctx(), &mut refs()).expect("sampled");
    assert_eq!(kinds, vec![Kind::Listing]);
    for prompt in [
        "$ cd /srv/app\n",
        "$ ls -la\n",
        "total 6132\n",
        "$ echo done\n",
    ] {
        assert!(out.contains(prompt), "the shell pane lost {prompt:?}");
    }
}

#[test]
fn uniformly_generated_source_is_not_promoted_to_a_listing() {
    let content: String = (0..30)
        .map(|i| format!("const value_{i}: number = input + {i};\n"))
        .collect();
    assert!(
        plain_sections(&content, &opts()).is_empty(),
        "field count alone must not hand a code file to the entry sampler"
    );
}

#[test]
fn a_csv_template_carrying_placeholder_cells_is_never_sampled() {
    let rows: String = (0..40)
        .map(|i| format!("<period_{i}>,<start_date>,<end_date>,{{count}}\n"))
        .collect();
    assert!(!worth_sampling(&rows, &opts()));
    let content = format!("Fill in one row per reporting period:\n\n{rows}\nThen save it.\n");
    let sections = plain_sections(&content, &opts());
    assert_eq!(sections.len(), 1, "it is still recognised as a table");
    assert_eq!(sections[0].2, LineKind::Tabular);
    assert!(
        crush_mixed(&content, &opts(), &ctx(), &mut refs()).is_none(),
        "a specification is emitted verbatim; the prize for sampling it was 245 chars"
    );
}

#[test]
fn a_short_table_is_not_worth_sampling() {
    let rows: String = (0..15).map(|i| format!("row-{i},alpha,{i},ok\n")).collect();
    assert!(
        !worth_sampling(&rows, &opts()),
        "15 rows against a 10-row budget saves 5 lines"
    );
    let mut wide = rows.clone();
    wide.push_str(
        &(15..40)
            .map(|i| format!("row-{i},alpha,{i},ok\n"))
            .collect::<String>(),
    );
    assert!(worth_sampling(&wide, &opts()), "40 rows clears the floor");
}

#[test]
fn a_rejected_span_rolls_back_its_own_fragments() {
    let mut refs = refs();
    refs.stash("a fragment an accepted span is using");
    let kept = refs.len();
    let mut rewrite = Rewrite::default();

    let mark = refs.mark();
    refs.stash("a fragment the rejected span stashed");
    rewrite.record(
        0..4,
        "body",
        Some("a compressed form that is longer".to_string()),
        Some(Kind::Listing),
        &mut refs,
        mark,
    );
    assert!(
        rewrite.is_empty(),
        "a longer candidate is not a replacement"
    );
    assert_eq!(refs.len(), kept, "the rejected span left a fragment behind");
    assert!(rewrite.kinds().is_empty(), "a rejected span claims no kind");
}

#[test]
fn no_handle_outlives_the_marker_that_names_it() {
    let content = format!(
        "Deploy log:\n\n{}\n\nAnd the files it wrote:\n\n{}\nDone.\n",
        log_block().trim_end_matches('\n'),
        ls_rows(60)
    );
    let mut refs = refs();
    let (out, _) = crush_mixed(&content, &opts(), &ctx(), &mut refs).expect("a section shrank");
    for (id, _) in refs.pairs() {
        assert!(
            out.contains(&id.to_string()),
            "the store holds {id} but no marker names it"
        );
    }
}

#[test]
fn the_returned_kinds_are_the_unfolded_real_types() {
    let content = format!("Overnight run:\n\n{}", log_block());
    let (_, kinds) = crush_mixed(&content, &opts(), &ctx(), &mut refs()).expect("a log");
    // `build` is the detector's word; analytics says `log`, the same word a
    // whole message of the same content reports.
    assert_eq!(
        kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        vec!["log"]
    );
    assert!(!kinds.contains(&Kind::Mixed), "mixed never reports itself");
}

#[test]
fn a_body_with_nothing_structured_returns_none() {
    let content = "Just a paragraph of ordinary prose, with a comma, and a\n\
                       second line that says nothing a compressor could shorten.\n";
    assert!(!has_mixed_content(content, &opts()));
    assert!(crush_mixed(content, &opts(), &ctx(), &mut refs()).is_none());
}

#[test]
fn the_output_is_never_longer_than_the_input() {
    for content in [
        format!("Log:\n\n{}", log_block()),
        format!("$ ls -la\ntotal 4\n{}$ exit\n", ls_rows(60)),
        "nothing structured here at all\n".to_string(),
    ] {
        if let Some((out, _)) = crush_mixed(&content, &opts(), &ctx(), &mut refs()) {
            assert!(
                chars_len(&out) < chars_len(&content),
                "a replacement that does not shrink is not a replacement"
            );
        }
    }
}

#[test]
fn rewriting_by_offset_preserves_blank_lines_and_the_trailing_newline() {
    let head = "Report\n\n\nlines follow:\n\n";
    let tail = "\n\n\nend of report\n";
    let content = format!("{head}{}{tail}", log_block().trim_end_matches('\n'));
    let (out, _) = crush_mixed(&content, &opts(), &ctx(), &mut refs()).expect("a log section");
    assert!(out.starts_with(head), "blank lines before the span moved");
    assert!(
        out.ends_with(tail),
        "the blank run and the trailing newline after the span moved: {:?}",
        &out[out.len().saturating_sub(24)..]
    );
}

#[test]
fn a_run_shorter_than_five_lines_is_not_a_section() {
    let content = "intro\n\
                       2026-01-01T09:00:00 INFO one\n\
                       2026-01-01T09:00:01 INFO two\n\
                       2026-01-01T09:00:02 INFO three\n\
                       2026-01-01T09:00:03 INFO four\n\
                       outro\n";
    assert!(
        plain_sections(content, &opts()).is_empty(),
        "four lines is not a run"
    );
}

#[test]
fn a_section_span_ends_at_its_last_non_blank_byte() {
    let content = format!("intro\n{}\n\n\noutro\n", log_block().trim_end_matches('\n'));
    let (_, end, _) = plain_sections(&content, &opts())[0];
    assert_eq!(&content[end..end + 4], "\n\n\no");
}

#[test]
fn a_handle_is_only_minted_for_a_span_that_shrank() {
    // the short-table gate declines, so nothing is stashed at all
    let rows: String = (0..15).map(|i| format!("row-{i},alpha,{i},ok\n")).collect();
    let mut refs = refs();
    assert!(crush_mixed(&format!("Table:\n\n{rows}"), &opts(), &ctx(), &mut refs).is_none());
    assert!(
        refs.is_empty(),
        "a declined body must leave the store empty"
    );
}
