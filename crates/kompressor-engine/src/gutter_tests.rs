use super::*;

#[test]
fn an_agent_file_reader_numbers_with_an_arrow() {
    // claude-code's `Read`. The arrow was in neither separator set, so the
    // column stayed on and the payload routed to text/passthrough.
    let content = "   1\u{2192}fn main() {\n   2\u{2192}    body();\n   3\u{2192}    more();\n                       \u{20}  4\u{2192}}\n   5\u{2192}// end\n";
    let g = split_line_gutter(content).expect("an arrow gutter");
    assert_eq!(g.body, "fn main() {\n    body();\n    more();\n}\n// end\n");
    assert_eq!(g.reattach(&g.body), content, "the column goes back on");
}

#[test]
fn a_sparse_arrow_column_is_still_a_column() {
    // The shape that actually arrives: a landmark every tenth line rather
    // than a number on each one. Measured at a share near 0.1 over 3,001
    // payloads, which the 0.8 bar refused — and the stray numbers went on
    // breaking detection for the lines that carried them.
    let mut content = String::new();
    for i in 0..70 {
        if i % 10 == 0 {
            content.push_str(&format!("{}→value_{i}\tb\tc\n", i + 1));
        } else {
            content.push_str(&format!("value_{i}\tb\tc\n"));
        }
    }
    let g = split_line_gutter(&content).expect("a sparse arrow gutter");
    assert!(
        !g.body.contains('→'),
        "every landmark comes off: {:?}",
        &g.body[..60]
    );
    assert_eq!(g.reattach(&g.body), content, "and goes back on");
}

#[test]
fn a_sparse_column_is_refused_for_the_ambiguous_separators() {
    // The low bar is the arrow's alone. A colon on one line in ten is what
    // ordinary prose looks like, and lifting it would strip real content.
    let mut content = String::new();
    for i in 0..70 {
        if i % 10 == 0 {
            content.push_str(&format!("{}: value_{i}\n", i + 1));
        } else {
            content.push_str(&format!("value_{i}\n"));
        }
    }
    assert!(split_line_gutter(&content).is_none());
}

#[test]
fn one_stray_arrow_does_not_lift_a_whole_payload() {
    let mut content = String::from("1→first line\n");
    for i in 0..60 {
        content.push_str(&format!("ordinary line {i}\n"));
    }
    assert!(split_line_gutter(&content).is_none());
}

#[test]
fn cat_n_output_is_recognised() {
    let content =
        "    1\tfn main() {\n    2\t    body();\n    3\t    more();\n    4\t}\n    5\t// end\n";
    let g = split_line_gutter(content).expect("a gutter");
    assert_eq!(g.body, "fn main() {\n    body();\n    more();\n}\n// end\n");
}

#[test]
fn grep_n_output_is_recognised() {
    let content = "12:hit one\n48:hit two\n99:hit three\n120:hit four\n200:hit five\n";
    let g = split_line_gutter(content).expect("a gutter");
    assert_eq!(g.body, "hit one\nhit two\nhit three\nhit four\nhit five\n");
}

#[test]
fn grep_context_lines_are_the_same_gutter_with_a_different_separator() {
    // `grep -C` marks matches with `:` and context with `-`, mixed in one
    // payload. Rejecting `-` left every `grep -C` result classified as plain
    // text: 16 payloads and 40,070 characters on a real corpus.
    let content =
        "457-    let a = 1;\n458-    let b = 2;\n462:  fn hit() {\n463-    body();\n464-  }\n";
    let g = split_line_gutter(content).expect("a gutter");
    assert_eq!(
        g.body,
        "    let a = 1;\n    let b = 2;\n  fn hit() {\n    body();\n  }\n"
    );
    assert_eq!(g.reattach(&g.body), content, "round trip stays exact");
}

#[test]
fn a_range_table_is_lifted_but_reattaches_exactly() {
    // `0-10` parses as a gutter and the numbers are ordered, so this *is*
    // lifted. That is acceptable precisely because re-attachment is exact
    // and the lift is arbitrated: a misread costs a second routing attempt,
    // never a byte.
    let content = "0-10 apples\n11-20 pears\n21-30 plums\n31-40 figs\n41-50 dates\n";
    let g = split_line_gutter(content).expect("ordered, so it parses");
    assert_eq!(
        g.reattach(&g.body),
        content,
        "whatever it decided, the bytes must come back"
    );
}

/// The regression that `-` introduced: `2026-01-01T00:00:00Z INFO …` parses
/// as the number 2026 plus a `-` separator on every line, so a timestamped
/// log read as a fully numbered payload, lost its year, and routed as
/// whatever the remainder resembled.
#[test]
fn a_timestamped_log_is_not_a_line_number_gutter() {
    let content = "2026-01-01T00:00:00Z INFO worker heartbeat ok\n".repeat(200);
    assert!(
        split_line_gutter(&content).is_none(),
        "a repeated year is not a line-number column"
    );
}

#[test]
fn a_date_that_rolls_over_is_still_not_a_gutter() {
    // Different days, same year: still a repeat, still rejected.
    let content = "2026-01-01 ok\n2026-01-02 ok\n2026-01-03 ok\n2026-01-04 ok\n2026-01-05 ok\n";
    assert!(split_line_gutter(content).is_none());
}

#[test]
fn a_repeated_line_number_is_not_a_gutter_either() {
    let content = "5:a\n5:b\n5:c\n5:d\n5:e\n";
    assert!(
        split_line_gutter(content).is_none(),
        "a line number never repeats"
    );
}

#[test]
fn an_unordered_numeric_column_is_data_not_a_gutter() {
    // a `sort | uniq -c`-shaped tally: numeric, aligned, and meaningless to
    // strip
    let content = "413:alpha\n12:beta\n900:gamma\n7:delta\n55:epsilon\n";
    assert!(split_line_gutter(content).is_none());
}

#[test]
fn a_numbered_prose_list_is_not_a_gutter() {
    // separated by a space, which is deliberately not a gutter separator
    let content = "1. first\n2. second\n3. third\n4. fourth\n5. fifth\n";
    assert!(split_line_gutter(content).is_none());
}

#[test]
fn a_timestamp_is_not_a_line_number() {
    // `20260914:` parses as a number but is nine digits wide
    let content = "202609140:a\n202609141:b\n202609142:c\n202609143:d\n202609144:e\n";
    assert!(split_line_gutter(content).is_none());
}

#[test]
fn reattachment_restores_the_numbers_of_surviving_lines() {
    let content =
        "    1\tkeep me\n    2\tdrop me\n    3\tdrop me too\n    4\tkeep me also\n    5\tlast\n";
    let g = split_line_gutter(content).unwrap();
    let compressed = "keep me\n[… 2 lines omitted …]\nkeep me also\nlast\n";
    assert_eq!(
        g.reattach(compressed),
        "    1\tkeep me\n[… 2 lines omitted …]\n    4\tkeep me also\n    5\tlast\n"
    );
}

#[test]
fn reattaching_an_untouched_body_reproduces_the_input() {
    for content in [
        "    1\tfn a() {}\n    2\tfn b() {}\n    3\tfn c() {}\n    4\tfn d() {}\n    5\tfn e() {}\n",
        "1:x\n2:y\n3:z\n4:w\n5:v",
        "  10|a\n  11|b\n  12|c\n  13|d\n  14|e\n",
    ] {
        let g = split_line_gutter(content).expect("a gutter");
        assert_eq!(g.reattach(&g.body), content, "round trip must be exact");
    }
}

#[test]
fn a_duplicated_line_never_takes_a_number_twice() {
    // both output copies must map to *different* input lines, in order
    let content = "  1\tsame\n  2\tsame\n  3\tsame\n  4\tsame\n  5\tsame\n";
    let g = split_line_gutter(content).unwrap();
    assert_eq!(g.reattach("same\nsame\n"), "  1\tsame\n  2\tsame\n");
}

#[test]
fn blank_lines_do_not_need_the_prefix() {
    let content = "  1\talpha\n\n  3\tbeta\n\n  5\tgamma\n  6\tdelta\n  7\tepsilon\n";
    let g = split_line_gutter(content).expect("blanks are not counted against it");
    assert_eq!(g.reattach(&g.body), content);
}

#[test]
fn the_width_is_what_the_column_costs() {
    let content = "  1\ta\n  2\tb\n  3\tc\n  4\td\n  5\te\n";
    let g = split_line_gutter(content).unwrap();
    assert_eq!(g.width(), 20, "five lines of four characters each");
}
