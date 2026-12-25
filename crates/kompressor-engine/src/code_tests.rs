use super::imp::{probe_error_count, probe_python_clean};
use super::*;
use crate::options::EngineOptions;
use crate::text::chars_len;
use crate::types::{Context, Language, Mode};

/// Whether the grammar reads `text` without a single error node.
fn parses(text: &str, language: Language) -> bool {
    probe_error_count(text, language) == 0
}

fn options() -> EngineOptions {
    EngineOptions::default()
}

/// Giving a parse up early must not change which text is accepted: that is
/// what decides the output, and so whether a cached prefix still matches.
#[test]
fn an_abandoned_python_parse_is_one_that_would_have_been_refused() {
    #[derive(serde::Deserialize)]
    struct Golden {
        records: Vec<Record>,
    }
    #[derive(serde::Deserialize)]
    struct Record {
        content: String,
    }
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/golden.json.gz");
    let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
    let golden: Golden = serde_json::from_reader(flate2::read::GzDecoder::new(file)).unwrap();
    // The middle of every payload, and each spliced onto the one before:
    // truncated, mid-body and mixed text, as tool output is. And prefixes
    // by the line, which is what the search for a valid one parses.
    let (mut accepted, mut refused) = (0, 0);
    let mut previous = String::new();
    for record in &golden.records {
        let middle: String = record.content.chars().skip(300).take(1_500).collect();
        let lines = |n: usize| {
            let head: Vec<&str> = record.content.lines().take(n).collect();
            head.join("\n")
        };
        let spliced = format!("{previous}\n{middle}");
        for text in [spliced, middle.clone(), lines(4), lines(16), lines(40)] {
            let clean = parses(&text, Language::Python);
            assert_eq!(probe_python_clean(&text), clean, "{text}");
            *(if clean { &mut accepted } else { &mut refused }) += 1;
        }
        previous = middle;
    }
    assert!(accepted > 20 && refused > 20, "{accepted} and {refused}");
}

fn run(content: &str, language: Language) -> Option<String> {
    let opts = EngineOptions {
        code_keep_docstring_line: true,
        ..options()
    };
    let mut refs = opts.collector();
    crush_code(
        content,
        &opts,
        &Context::default(),
        &mut refs,
        Some(language),
    )
}

/// A Python function whose body is `body_lines` long, at column 0.
fn python_function(name: &str, body_lines: usize) -> String {
    let mut out = format!("def {name}(value):\n");
    for i in 0..body_lines {
        out.push_str(&format!("    value = value + {i}\n"));
    }
    out.push_str("    return value\n");
    out
}

fn c_body(lines: usize) -> String {
    (0..lines)
        .map(|i| format!("    total += {i};\n"))
        .collect::<String>()
}

#[test]
fn a_long_python_body_is_elided_and_the_result_still_parses() {
    let source = python_function("accumulate", 40);
    let out = run(&source, Language::Python).expect("a 40-line body is worth eliding");
    assert!(out.starts_with("def accumulate(value):\n"), "{out}");
    assert!(out.contains("body lines omitted from accumulate"), "{out}");
    assert!(
        out.contains("    ..."),
        "the definition keeps a body: {out}"
    );
    assert!(
        !out.contains("value = value + 39"),
        "the body is gone: {out}"
    );
    assert!(
        parses(&out, Language::Python),
        "the rewritten file must still parse: {out}"
    );
}

fn documented(doc: &str) -> String {
    let mut source = format!("def join_revisions(rows):\n    {doc}\n");
    for i in 0..40 {
        source.push_str(&format!("    total_{i} = rows[{i}] * {i}\n"));
    }
    source.push_str("    return total_0\n");
    source
}

#[test]
fn a_docstring_first_line_stays_above_the_marker() {
    let source = documented(
        "\"\"\"Merge revisions: the latest score wins per task.\n\n    Ties go to the earliest submission.\n    \"\"\"",
    );
    let out = run(&source, Language::Python).expect("elided");
    assert!(
        out.contains(
            "    \"\"\"Merge revisions: the latest score wins per task.\"\"\"\n    # [... "
        ),
        "{out}"
    );
    assert!(!out.contains("Ties go to"), "only the first line is shown");
    assert!(parses(&out, Language::Python), "still Python:\n{out}");
}

#[test]
fn a_one_line_docstring_is_shown_as_it_was() {
    let source = documented("'''Return the merged ledger.'''");
    let out = run(&source, Language::Python).expect("elided");
    assert!(
        out.contains("    '''Return the merged ledger.'''\n"),
        "{out}"
    );
    assert!(parses(&out, Language::Python));
}

#[test]
fn a_docstring_that_cannot_be_closed_cleanly_is_not_shown() {
    for doc in [
        "\"\"\"Ends with a backslash \\\n    continued\"\"\"",
        "r\"\"\"Raw strings are left alone.\"\"\"",
        "\"\"\"\n    Starts on the next line.\n    \"\"\"",
    ] {
        let out = run(&documented(doc), Language::Python).expect("elided");
        assert!(
            out.contains("def join_revisions(rows):\n    # [... "),
            "{doc}: {out}"
        );
        assert!(parses(&out, Language::Python));
    }
}

#[test]
fn the_docstring_line_can_be_turned_off() {
    let source = documented("\"\"\"Merge revisions.\"\"\"");
    let opts = EngineOptions {
        code_keep_docstring_line: false,
        ..options()
    };
    let mut refs = opts.collector();
    let out = crush_code(
        &source,
        &opts,
        &Context::default(),
        &mut refs,
        Some(Language::Python),
    )
    .expect("elided");
    assert!(!out.contains("Merge revisions"), "{out}");
}

#[test]
fn a_short_python_body_is_left_alone() {
    let source = python_function("small", 3);
    assert!(run(&source, Language::Python).is_none());
}

#[test]
fn a_file_with_nothing_to_elide_is_declined_rather_than_rebuilt() {
    // Rebuilding would drop the trailing newline and pass a naive
    // "shorter than the input" test with no marker to show for it.
    let source = "import os\nimport sys\n\nVALUE = os.environ.get('X', sys.argv[0])\n";
    assert!(run(source, Language::Python).is_none());
}

#[test]
fn the_harness_preamble_survives_verbatim() {
    let preamble = "Chunk ID: abc\nWall time: 1.2 seconds\nProcess exited with code 0\nOutput:\n";
    let source = format!("{preamble}{}", python_function("framed", 40));
    let out = run(&source, Language::Python).expect("the frame must not block the parse");
    assert!(out.starts_with(preamble), "{out}");
    assert!(out.contains("body lines omitted from framed"), "{out}");
}

#[test]
fn a_mid_file_indented_slice_is_compressed_rather_than_refused() {
    // what `sed -n '40,90p' app.py` hands back: every line indented, which
    // is what `ast` rejected at line 1. This grammar reads it as a module
    // whose base indent happens to be 4, so it never reaches the synthetic
    // scope — the payload is recovered either way, which is the guarantee.
    let mut source = String::from("    self.count += 1\n    total = total + 1\n\n");
    source.push_str("    def helper(self):\n");
    for i in 0..40 {
        source.push_str(&format!("        step = step + {i}\n"));
    }
    source.push_str("        return step\n");

    let out = run(&source, Language::Python).expect("an indented slice is still Python");
    assert!(out.starts_with("    self.count += 1\n"), "{out}");
    assert!(out.contains("body lines omitted from helper"), "{out}");
    // no column moved, so the marker lands one level inside the def
    assert!(out.contains("\n        # [... "), "{out}");
}

#[test]
fn a_slice_that_opens_mid_construct_is_salvaged_under_the_synthetic_scope() {
    // a chunk cut out of the middle of a module-level if/elif chain: the
    // grammar refuses a leading `elif`, and wrapping the same bytes in a
    // scope makes it parse without moving a single column
    let mut source = String::from("elif mode == \"fast\":\n    total = compute(total)\n\n\n");
    source.push_str("def helper(step):\n");
    for i in 0..40 {
        source.push_str(&format!("    step = step + {i}\n"));
    }
    source.push_str("    return step\n");

    assert!(
        !parses(&source, Language::Python),
        "the fixture must actually need the scope"
    );
    assert!(parses(&format!("if True:\n{source}"), Language::Python));

    let out = run(&source, Language::Python).expect("the scope rescues the slice");
    assert!(out.starts_with("elif mode == \"fast\":\n"), "{out}");
    assert!(out.contains("body lines omitted from helper"), "{out}");
    // the scope shifts line numbers by exactly one and nothing else: get
    // that wrong and the marker lands on the wrong line
    assert!(out.contains("\n    # [... "), "{out}");
    assert!(!out.contains("step = step + 39"), "{out}");
}

#[test]
fn a_truncated_python_file_is_salvaged_by_prefix_with_the_tail_verbatim() {
    let mut source = python_function("complete", 40);
    source.push_str("\n\ndef cut_off():\n    \"\"\"the harness stopped mid-docstring\n");
    let tail = "def cut_off():\n    \"\"\"the harness stopped mid-docstring\n";

    // neither whole-module nor the synthetic scope can read this, so only
    // the prefix rung of the ladder can recover it
    assert!(!parses(&source, Language::Python));
    assert!(!parses(&format!("if True:\n{source}"), Language::Python));
    let out = run(&source, Language::Python).expect("the head is ordinary Python");
    assert!(out.contains("body lines omitted from complete"), "{out}");
    assert!(
        out.ends_with(tail),
        "the unparsed tail comes back untouched: {out}"
    );
}

#[test]
fn a_body_after_a_middle_truncation_is_still_elided() {
    // What codex delivers when a tool result runs over its output cap: the
    // two halves spliced together inside a line, with the join marked. The
    // spliced line is unreadable, and a prefix salvage stops there — which
    // used to leave every body after it in the clear. Measured on the
    // retrieval fixture: 12 of 23 bodies and 45.5% removed, against 92.0%
    // once the splice was repaired by hand.
    let mut source = python_function("before_the_cut", 40);
    source.push_str("\n\n    step_24 = compute(x, 24, offset=264");
    source.push_str("\u{2026}1112 tokens truncated\u{2026}offset=140)\n\n");
    source.push_str(&python_function("after_the_cut", 40));

    let out = run(&source, Language::Python).expect("both halves are ordinary Python");
    assert!(
        out.contains("body lines omitted from before_the_cut"),
        "the half before the splice still compresses: {out}"
    );
    assert!(
        out.contains("body lines omitted from after_the_cut"),
        "the half after the splice is reached rather than emitted whole: {out}"
    );
    // Nothing is dropped: the line the parser could not read goes back as
    // it arrived.
    assert!(
        out.contains("\u{2026}1112 tokens truncated\u{2026}"),
        "the splice marker survives verbatim: {out}"
    );
}

#[test]
fn a_method_inside_an_elided_class_is_not_marked_twice() {
    let mut source = String::from("class Big:\n");
    source.push_str("    def method(self):\n");
    for i in 0..40 {
        source.push_str(&format!("        x = {i}\n"));
    }
    let out = run(&source, Language::Python).expect("the class body is long");
    assert_eq!(
        out.matches("body lines omitted").count(),
        1,
        "the outermost span claims the nested one: {out}"
    );
    assert!(out.contains("omitted from Big"), "{out}");
}

#[test]
fn a_c_function_body_is_elided_with_the_name_read_through_a_pointer_declarator() {
    let source = format!(
        "#include <stdlib.h>\n\nint *accumulate(int total) {{\n{}    return NULL;\n}}\n",
        c_body(40)
    );
    let out = run(&source, Language::C).expect("a 41-line body is worth eliding");
    assert!(
        out.contains("omitted from accumulate"),
        "the declarator chain must yield the name, not \"body\": {out}"
    );
    assert!(out.contains("/* [... "), "the marker is a C comment: {out}");
    assert!(
        out.contains("#include <stdlib.h>"),
        "structure survives: {out}"
    );
    assert!(!out.contains("total += 39"), "{out}");
}

#[test]
fn a_cpp_method_name_resolves_through_a_qualified_identifier() {
    let source = format!(
        "#include <vector>\n\nvoid Widget::render(int total) {{\n{}}}\n",
        c_body(40)
    );
    let out = run(&source, Language::Cpp).expect("a 41-line body is worth eliding");
    assert!(out.contains("omitted from Widget::render"), "{out}");
}

#[test]
fn a_file_that_already_fails_to_parse_keeps_its_clean_functions_elided() {
    // a line no C grammar can read, followed by a function that is fine
    let source = format!(
        "@@@ not c at all @@@\n\nint clean(int total) {{\n{}    return total;\n}}\n",
        c_body(40)
    );
    assert!(
        probe_error_count(&source, Language::C) > 0,
        "the fixture must actually defeat the grammar"
    );
    let out = run(&source, Language::C)
        .expect("pre-existing damage must not veto a provably clean subtree");
    assert!(out.contains("omitted from clean"), "{out}");
    assert!(
        out.contains("@@@ not c at all @@@"),
        "the bad line is untouched: {out}"
    );
}

#[test]
fn an_edit_that_would_add_a_parse_error_is_refused() {
    // A body whose braces the grammar cannot balance is skipped rather than
    // replaced, so the payload either comes back clean or not at all.
    let source = format!(
        "int broken(int total) {{\n{}    if (total) {{ /* unclosed\n}}\n",
        c_body(40)
    );
    if let Some(out) = run(&source, Language::C) {
        assert!(
            probe_error_count(&out, Language::C) <= probe_error_count(&source, Language::C),
            "an accepted edit never adds a parse error: {out}"
        );
    }
}

#[test]
fn every_brace_language_elides_its_own_function_shape() {
    let cases: [(Language, String); 4] = [
        (
            Language::Go,
            format!(
                "package main\n\nfunc Accumulate(total int) int {{\n{}\treturn total\n}}\n",
                (0..40)
                    .map(|i| format!("\ttotal += {i}\n"))
                    .collect::<String>()
            ),
        ),
        (
            Language::Rust,
            format!(
                "pub fn accumulate(mut total: i64) -> i64 {{\n{}    total\n}}\n",
                (0..40)
                    .map(|i| format!("    total += {i};\n"))
                    .collect::<String>()
            ),
        ),
        (
            Language::Java,
            format!(
                "class A {{\n  int accumulate(int total) {{\n{}    return total;\n  }}\n}}\n",
                (0..40)
                    .map(|i| format!("    total += {i};\n"))
                    .collect::<String>()
            ),
        ),
        (
            Language::JavaScript,
            format!(
                "function accumulate(total) {{\n{}  return total;\n}}\n",
                (0..40)
                    .map(|i| format!("  total += {i};\n"))
                    .collect::<String>()
            ),
        ),
    ];
    for (language, source) in cases {
        let out =
            run(&source, language).unwrap_or_else(|| panic!("{} should elide", language.as_str()));
        assert!(
            out.contains("omitted from accumulate") || out.contains("omitted from Accumulate"),
            "{}: {out}",
            language.as_str()
        );
    }
}

#[test]
fn a_language_with_no_grammar_is_left_alone() {
    let opts = options();
    let mut refs = opts.collector();
    let source = python_function("accumulate", 40);
    assert!(crush_code(&source, &opts, &Context::default(), &mut refs, None).is_none());
}

#[test]
fn lossless_mode_declines_rather_than_dropping_a_body() {
    let mut opts = options();
    opts.mode = Mode::Lossless;
    let mut refs = opts.collector();
    let source = python_function("accumulate", 40);
    assert!(
        crush_code(
            &source,
            &opts,
            &Context::default(),
            &mut refs,
            Some(Language::Python)
        )
        .is_none(),
        "the one mode that promises to drop nothing must drop nothing"
    );

    // …and with the check switched off bodies are elided again, which is
    // the behaviour the recorded vectors were captured with.
    opts.strict_lossless = false;
    let mut refs = opts.collector();
    assert!(
        crush_code(
            &source,
            &opts,
            &Context::default(),
            &mut refs,
            Some(Language::Python)
        )
        .is_some()
    );
}

#[test]
fn a_payload_over_the_byte_cap_is_declined() {
    let mut opts = options();
    opts.max_code_bytes = 64;
    let mut refs = opts.collector();
    let source = python_function("accumulate", 40);
    assert!(
        crush_code(
            &source,
            &opts,
            &Context::default(),
            &mut refs,
            Some(Language::Python)
        )
        .is_none()
    );
}

#[test]
fn a_recoverable_run_mints_a_handle_and_an_aggressive_one_does_not() {
    let source = python_function("accumulate", 40);
    let out = run(&source, Language::Python).unwrap();
    assert!(out.contains("; retrieve: ref:k_"), "{out}");

    let mut opts = options();
    opts.mode = Mode::Aggressive;
    let mut refs = opts.collector();
    let out = crush_code(
        &source,
        &opts,
        &Context::default(),
        &mut refs,
        Some(Language::Python),
    )
    .unwrap();
    assert!(
        !out.contains("ref:"),
        "a disabled collector mints nothing: {out}"
    );
    assert!(out.contains("body lines omitted from accumulate"), "{out}");
}

#[test]
fn the_output_is_never_longer_than_the_input() {
    let c = format!("int f(int t) {{\n{}    return t;\n}}\n", c_body(40));
    let payloads: [(Language, String); 4] = [
        (Language::Python, python_function("accumulate", 40)),
        (Language::Python, python_function("tiny", 1)),
        (Language::C, c),
        (Language::C, "int f(void) { return 0; }\n".to_string()),
    ];
    for (language, source) in payloads {
        if let Some(out) = run(&source, language) {
            assert!(
                chars_len(&out) < chars_len(&source),
                "{}: {} >= {}",
                language.as_str(),
                chars_len(&out),
                chars_len(&source)
            );
        }
    }
}
