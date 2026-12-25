use super::*;

fn refs() -> RefCollector {
    RefCollector::new(1 << 20)
}

fn csv_table(rows: usize) -> String {
    let mut out = vec!["id,region,status,amount,updated_at".to_string()];
    for i in 0..rows {
        out.push(format!(
            "{i},eu-west-{},active,{},2025-07-03T00:00:00Z",
            i % 4,
            i * 37
        ));
    }
    out.join("\n")
}

fn markdown_table(rows: usize) -> String {
    let mut out = vec![
        "| id | region | status |".to_string(),
        "| --- | --- | --- |".to_string(),
    ];
    for i in 0..rows {
        out.push(format!("| {i} | eu-west-{} | active |", i % 4));
    }
    out.join("\n")
}

#[test]
fn a_table_no_longer_than_the_budget_is_left_alone() {
    let content = csv_table(8);
    assert!(
        crush_tabular(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn csv_keeps_its_header_and_its_last_row() {
    let content = csv_table(60);
    let out = crush_tabular(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(
        out.starts_with("id,region,status,amount,updated_at\n"),
        "got {out}"
    );
    assert!(
        out.contains("59,eu-west-3,active,2183,"),
        "the last row reports where the table ends: {out}"
    );
    assert!(out.contains("rows omitted"), "got {out}");
    assert!(chars_len(&out) < chars_len(&content));
}

#[test]
fn a_ragged_payload_is_not_a_table() {
    // Prose that happens to hold commas: eliding its "rows" would remove
    // arbitrary lines of text.
    let mut lines = vec!["a,b,c".to_string()];
    for i in 0..40 {
        lines.push(format!("line {i}, with a comma, and, sometimes, more"));
    }
    let content = lines.join("\n");
    assert!(
        crush_tabular(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn a_tsv_is_recognised_from_its_first_line() {
    let mut lines = vec!["id\tregion\tstatus".to_string()];
    for i in 0..50 {
        lines.push(format!("{i}\teu-west-{}\tactive and well described", i % 4));
    }
    let content = lines.join("\n");
    let out = crush_tabular(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(out.starts_with("id\tregion\tstatus\n"), "got {out}");
    assert!(out.contains("rows omitted"), "got {out}");
}

#[test]
fn a_blank_line_makes_it_not_a_table() {
    // A blank row is a zero-width row: the payload is not uniform, and the
    // line-based selection below would otherwise count it as an entry.
    let mut lines = vec!["id,region,status".to_string()];
    for i in 0..40 {
        lines.push(format!("{i},eu-west-{},active", i % 4));
        if i == 20 {
            lines.push(String::new());
        }
    }
    let content = lines.join("\n");
    assert!(
        crush_tabular(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn a_quoted_cell_holding_the_delimiter_is_still_one_cell() {
    // Counting delimiters instead of parsing would call this ragged.
    let mut lines = vec!["id,note,status".to_string()];
    for i in 0..40 {
        lines.push(format!("{i},\"a note, with a comma\",active"));
    }
    let content = lines.join("\n");
    assert!(
        crush_tabular(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_some()
    );
}

#[test]
fn markdown_keeps_its_header_and_its_rule() {
    let content = markdown_table(60);
    let out = crush_tabular(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    let kept: Vec<&str> = out.lines().collect();
    assert_eq!(kept[0], "| id | region | status |");
    assert_eq!(
        kept[1], "| --- | --- | --- |",
        "the rule is what makes it a table"
    );
    assert!(out.contains("| 59 | eu-west-3 | active |"), "got {out}");
    assert!(out.contains("rows omitted"), "got {out}");
}

#[test]
fn text_with_neither_a_delimiter_nor_pipes_is_left_alone() {
    let mut lines = Vec::new();
    for i in 0..40 {
        lines.push(format!("plain line number {i} with no separators at all"));
    }
    let content = lines.join("\n");
    assert!(
        crush_tabular(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn selection_keeps_the_ends_and_omits_the_middle() {
    let rows: Vec<String> = (0..40).map(|i| format!("row {i} of the body")).collect();
    let body: Vec<&str> = rows.iter().map(|s| s.as_str()).collect();
    let (kept, omitted) = select(&body, &EngineOptions::default());
    assert_eq!(kept[0], "row 0 of the body");
    assert_eq!(kept[1], "row 1 of the body");
    assert_eq!(*kept.last().unwrap(), "row 39 of the body");
    assert_eq!(
        kept.len() + omitted.len(),
        rows.len(),
        "every row is accounted for"
    );
    assert!(!omitted.is_empty());
}

#[test]
fn selection_of_a_single_row_keeps_it() {
    let (kept, omitted) = select(&["only row"], &EngineOptions::default());
    assert_eq!(kept, vec!["only row"]);
    assert!(omitted.is_empty());
}

#[test]
fn tabular_declines_as_lossless_but_compresses_as_recoverable() {
    let content = csv_table(60);

    let lossless = EngineOptions {
        mode: crate::types::Mode::Lossless,
        ..Default::default()
    };
    assert!(crush_tabular(&content, &lossless, &Context::default(), &mut refs()).is_none());

    let mut collector = refs();
    let out = crush_tabular(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut collector,
    )
    .unwrap();
    assert!(chars_len(&out) < chars_len(&content));
    assert!(
        !collector.is_empty(),
        "recoverable mode must retain what it drops"
    );
    assert!(out.contains("ref:k_"), "got {out}");
}

#[test]
fn the_same_table_compresses_to_the_same_bytes() {
    let content = csv_table(80);
    let first = crush_tabular(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    for _ in 0..4 {
        assert_eq!(
            crush_tabular(
                &content,
                &EngineOptions::default(),
                &Context::default(),
                &mut refs()
            )
            .unwrap(),
            first
        );
    }
}

/// The omitted rows lie between the kept run and the last row, and the marker
/// has to stand there. After the last row it read as a gap trailing the
/// table, with the last row adjacent to the ninth.
#[test]
fn the_marker_stands_where_the_omitted_rows_were() {
    let markdown = {
        let mut lines = vec![
            "| id | region | status |".to_string(),
            "| --- | --- | --- |".to_string(),
        ];
        lines.extend((0..60).map(|i| format!("| {i} | eu-west-{} | active |", i % 4)));
        lines.join("\n")
    };
    for content in [csv_table(60), markdown] {
        let out = crush_tabular(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs(),
        )
        .unwrap();
        let lines: Vec<&str> = out.lines().collect();
        let marker = lines
            .iter()
            .position(|line| line.contains("rows omitted"))
            .expect("a marker");
        assert_eq!(marker, lines.len() - 2, "one row follows it: {out}");
        assert_eq!(
            lines.last(),
            content.lines().last().as_ref(),
            "and it is the table's last: {out}"
        );
        // Every kept row before the marker is a row of the original, in order
        // and from its front.
        let original: Vec<&str> = content.lines().collect();
        assert_eq!(lines[..marker], original[..marker], "{out}");
    }
}
