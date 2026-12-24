use super::*;

fn refs() -> RefCollector {
    RefCollector::new(1 << 20)
}

/// One file's worth of patch: a header, a hunk, and `context` unchanged
/// lines trailing the single change.
fn file_chunk(path: &str, changed: usize, context: usize) -> Vec<String> {
    let mut out = vec![
        format!("diff --git a/{path} b/{path}"),
        "index 1111111..2222222 100644".to_string(),
        format!("--- a/{path}"),
        format!("+++ b/{path}"),
        format!(
            "@@ -1,{} +1,{} @@ fn thing()",
            context + changed,
            context + changed
        ),
    ];
    for i in 0..changed {
        out.push(format!("-    let removed_{i} = {i};"));
        out.push(format!("+    let added_{i} = {i} + 1;"));
    }
    for i in 0..context {
        out.push(format!("     untouched context line number {i}"));
    }
    out
}

fn patch(files: usize, changed: usize, context: usize) -> String {
    let mut lines = Vec::new();
    for i in 0..files {
        lines.extend(file_chunk(&format!("src/module_{i}.rs"), changed, context));
    }
    lines.join("\n")
}

#[test]
fn a_short_patch_is_left_alone() {
    let content = patch(2, 2, 2);
    assert!(split_lines(&content).len() < MIN_LINES);
    assert!(
        crush_diff(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn a_single_file_patch_is_left_alone() {
    // There is no file to choose between, and narrowing the only hunk is not
    // worth the loss on its own.
    let content = patch(1, 20, 30);
    assert!(split_lines(&content).len() >= MIN_LINES);
    assert!(
        crush_diff(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn diff_context_trim_is_counted() {
    // 20 context lines once left a payload with nothing in the output saying
    // so; a narrowed hunk must name its own loss and its file.
    let content = patch(2, 3, 20);
    let out = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(out.contains("of context in src/module_0.rs"), "got {out}");
    assert!(out.contains("diff lines omitted"), "got {out}");
}

#[test]
fn dropped_files_are_counted_in_one_marker() {
    let options = EngineOptions {
        diff_max_files: 2,
        ..Default::default()
    };
    let content = patch(6, 3, 2);
    let out = crush_diff(&content, &options, &Context::default(), &mut refs()).unwrap();
    // four files leave; none of their headers may remain
    assert!(
        !out.contains("src/module_5.rs"),
        "a dropped file leaked: {out}"
    );
    assert!(out.contains("diff lines omitted"), "got {out}");
}

#[test]
fn diff_keeps_the_harness_frame() {
    let body = patch(4, 3, 12);
    let content = format!(
        "Chunk ID: abc\nWall time: 1.2 seconds\nProcess exited with code 1\nOutput:\n{body}"
    );
    let out = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(out.starts_with("Chunk ID: abc\n"), "got {out}");
    assert!(
        out.contains("Process exited with code 1"),
        "the outcome line is the most load-bearing line in the payload: {out}"
    );
}

#[test]
fn the_context_around_every_change_survives() {
    let content = patch(3, 2, 25);
    let out = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(
        out.contains("+    let added_0 = 0 + 1;"),
        "a change was lost: {out}"
    );
    assert!(
        out.contains("     untouched context line number 0"),
        "the line adjacent to a change is context, not filler: {out}"
    );
    assert!(
        !out.contains("untouched context line number 20"),
        "distant context should be gone: {out}"
    );
}

#[test]
fn headers_are_kept_even_with_no_change_beside_them() {
    let content = patch(3, 2, 25);
    let out = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(out.contains("diff --git a/src/module_0.rs b/src/module_0.rs"));
    assert!(out.contains("--- a/src/module_0.rs"));
    assert!(out.contains("+++ b/src/module_0.rs"));
    assert!(out.contains("@@ -1,27 +1,27 @@ fn thing()"));
}

#[test]
fn a_patch_that_barely_shrinks_is_refused() {
    // All context already inside the window: there is nothing to narrow, and
    // every file is kept, so the output would differ only in its newline.
    let content = patch(5, 6, 1);
    assert!(split_lines(&content).len() >= MIN_LINES);
    assert!(
        crush_diff(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn the_marker_names_the_file_from_its_own_header() {
    let chunk: Vec<&str> = vec![
        "diff --git a/x/y.rs b/x/y.rs",
        "--- a/x/y.rs",
        "+++ b/x/y.rs",
    ];
    assert_eq!(path_of(&chunk), "x/y.rs");
    assert_eq!(path_of(&["+++ b/only.rs"]), "only.rs");
    assert_eq!(path_of(&["+++ /dev/null"]), "/dev/null");
    assert_eq!(path_of(&["@@ -1 +1 @@"]), "the patch");
}

#[test]
fn diff_declines_as_lossless_but_compresses_as_recoverable() {
    let content = patch(6, 3, 20);

    let lossless = EngineOptions {
        mode: crate::types::Mode::Lossless,
        ..Default::default()
    };
    assert!(crush_diff(&content, &lossless, &Context::default(), &mut refs()).is_none());

    let mut collector = refs();
    let out = crush_diff(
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
}

#[test]
fn the_least_changed_files_are_the_ones_that_leave() {
    let mut lines = file_chunk("src/busy.rs", 10, 2);
    lines.extend(file_chunk("src/quiet.rs", 1, 12));
    lines.extend(file_chunk("src/also_quiet.rs", 1, 12));
    let content = lines.join("\n");
    let options = EngineOptions {
        diff_max_files: 1,
        ..Default::default()
    };
    let out = crush_diff(&content, &options, &Context::default(), &mut refs()).unwrap();
    assert!(out.contains("src/busy.rs"), "got {out}");
    assert!(!out.contains("src/quiet.rs"), "got {out}");
}

#[test]
fn the_same_patch_compresses_to_the_same_bytes() {
    let content = patch(6, 4, 15);
    let first = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    for _ in 0..4 {
        assert_eq!(
            crush_diff(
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

#[test]
fn a_lockfile_ranks_below_a_smaller_source_change() {
    let mut patch = String::from(
        "diff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1,60 +1,60 @@\n",
    );
    for i in 0..60 {
        patch.push_str(&format!("-version = \"0.{i}.0\"\n+version = \"0.{i}.1\"\n"));
    }
    patch.push_str(
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,3 @@\n fn a() {}\n-fn b() { old() }\n+fn b() { new() }\n",
    );
    let opts = EngineOptions {
        diff_max_files: 1,
        ..EngineOptions::default()
    };
    let mut refs = RefCollector::new(1 << 20);
    let out = crush_diff(&patch, &opts, &Context::for_role("tool"), &mut refs).expect("compressed");
    assert!(
        out.contains("+fn b() { new() }"),
        "the source change ships:\n{out}"
    );
    assert!(
        !out.contains("version = \"0.3.1\""),
        "the lockfile is the one dropped"
    );
}

#[test]
fn lockfiles_are_recognised_by_their_last_segment_only() {
    assert!(is_lockfile("Cargo.lock"));
    assert!(is_lockfile("web/package-lock.json"));
    assert!(!is_lockfile("src/Cargo.lock.rs"));
    assert!(!is_lockfile("docs/yarn.lock.md"));
}

/// What `git log -p` prints: each commit's header, then its files. The header
/// is neither a file header nor a change, so it went as context -- the first
/// into a marker "of context in" the first file, every later one into the tail
/// of the file before it, and with a file that was not kept, out of the output
/// altogether. Two commits read as one patch.
#[test]
fn commit_headers_survive_between_the_files_they_introduce() {
    let commit = |hash: &str, subject: &str| {
        vec![
            format!("commit {hash}"),
            "Author: A Developer <dev@example.com>".to_string(),
            "Date:   Tue Dec 1 10:00:00 2026 +0000".to_string(),
            String::new(),
            format!("    {subject}"),
            String::new(),
        ]
    };
    let mut lines = commit("1111111111111111", "first change");
    lines.extend(file_chunk("src/a.rs", 3, 30));
    lines.extend(commit("2222222222222222", "second change"));
    lines.extend(file_chunk("src/b.rs", 3, 30));
    lines.extend(file_chunk("src/c.rs", 1, 30));
    let content = lines.join("\n");

    for max_files in [20, 1] {
        let opts = EngineOptions {
            diff_max_files: max_files,
            ..EngineOptions::default()
        };
        let out = crush_diff(&content, &opts, &Context::default(), &mut refs())
            .unwrap_or_else(|| panic!("declined at {max_files} files"));
        let kept: Vec<&str> = out.lines().collect();
        let at = |needle: &str| {
            kept.iter()
                .position(|line| *line == needle)
                .unwrap_or_else(|| panic!("{needle:?} is gone at {max_files} files:\n{out}"))
        };
        let first = at("commit 1111111111111111");
        let second = at("commit 2222222222222222");
        assert_eq!(first, 0);
        assert!(at("    first change") < second);
        assert!(at("Author: A Developer <dev@example.com>") < second);
        assert!(second < at("    second change"));
        if max_files > 1 {
            assert!(at("diff --git a/src/a.rs b/src/a.rs") < second);
            assert!(second < at("diff --git a/src/b.rs b/src/b.rs"));
        }
        assert!(out.contains("omitted"), "context was still narrowed: {out}");
    }
}

/// A file that was only renamed is its extended header and nothing else. It
/// was cut to the `diff --git` line, with a marker in place of three lines.
#[test]
fn a_files_extended_header_is_kept_and_its_blob_ids_are_not() {
    let mut lines = file_chunk("src/a.rs", 3, 40);
    lines.extend(
        [
            "diff --git a/old/name.rs b/new/name.rs",
            "similarity index 100%",
            "rename from old/name.rs",
            "rename to new/name.rs",
            "diff --git a/logo.png b/logo.png",
            "new file mode 100644",
            "index 0000000..3333333",
            "Binary files /dev/null and b/logo.png differ",
        ]
        .map(str::to_string),
    );
    lines.extend(file_chunk("src/b.rs", 3, 40));
    let content = lines.join("\n");
    let out = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .expect("compressed");
    for line in [
        "similarity index 100%",
        "rename from old/name.rs",
        "rename to new/name.rs",
        "new file mode 100644",
        "Binary files /dev/null and b/logo.png differ",
    ] {
        assert!(
            out.lines().any(|kept| kept == line),
            "{line:?} is gone:\n{out}"
        );
    }
    assert!(
        !out.lines().any(|kept| kept.starts_with("index ")),
        "blob ids are still dropped:\n{out}"
    );
}

/// `git show` of one file is a preface and a file: still a single-file patch.
#[test]
fn a_preface_does_not_make_a_single_file_patch_two() {
    let mut lines = vec![
        "commit 1111111111111111".to_string(),
        "Author: A Developer <dev@example.com>".to_string(),
        String::new(),
        "    the only change".to_string(),
        String::new(),
    ];
    lines.extend(file_chunk("src/a.rs", 20, 30));
    let content = lines.join("\n");
    assert!(
        crush_diff(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

/// `\ No newline at end of file` closes the hunk it follows. Neither hunk
/// length counts it, so it was taken for text after the patch and emitted
/// below the omission marker, away from the line it describes.
#[test]
fn the_no_newline_note_stays_with_the_line_it_is_about() {
    let mut lines = file_chunk("src/a.rs", 2, 40);
    lines.extend(file_chunk("src/b.rs", 2, 40));
    // The last hunk of the payload ends in a change with no newline.
    let header = lines
        .iter()
        .rposition(|line| line.starts_with("@@"))
        .unwrap();
    lines[header] = "@@ -1,42 +1,43 @@ fn thing()".to_string();
    lines.push("+last line".to_string());
    lines.push("\\ No newline at end of file".to_string());
    let content = lines.join("\n");

    let out = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .expect("two files with wide context compress");
    let kept: Vec<&str> = out.lines().collect();
    let note = kept
        .iter()
        .position(|line| line.starts_with('\\'))
        .unwrap_or_else(|| panic!("the note is gone:\n{out}"));
    assert_eq!(kept[note - 1], "+last line", "{out}");
}

/// A binary patch is its header; the base85 body under it is not.
#[test]
fn a_binary_patch_keeps_its_header_and_not_its_body() {
    let mut lines = file_chunk("src/a.rs", 2, 40);
    lines.extend([
        "diff --git a/logo.png b/logo.png".to_string(),
        "new file mode 100644".to_string(),
        "index 0000000..3333333".to_string(),
        "GIT binary patch".to_string(),
        "literal 4096".to_string(),
    ]);
    lines.extend(
        (0..60)
            .map(|i| format!("zcmV{i:04}base85base85base85base85base85base85base85base85base85")),
    );
    let content = lines.join("\n");

    let out = crush_diff(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .expect("compresses");
    assert!(out.contains("new file mode 100644"), "{out}");
    assert!(out.contains("GIT binary patch"), "{out}");
    assert!(!out.contains("zcmV0030"), "{out}");
}
