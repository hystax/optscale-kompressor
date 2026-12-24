use super::*;

fn refs() -> RefCollector {
    RefCollector::new(1 << 20)
}

/// A directory of dated log files — the shape the log compressor destroyed.
fn dated_logs(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("/app/logs/2025-{:02}-{:02}_api.log", 1 + i / 28, 1 + i % 28))
        .collect()
}

#[test]
fn a_small_listing_goes_whole() {
    // 31 definitions is the case that broke: an agent read back the file it
    // was building and got 2 of them.
    let content = (0..31)
        .map(|i| format!("gate_{i} = configure(threshold={i})"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        crush_listing(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn a_listing_exactly_at_the_floor_still_goes_whole() {
    let content = dated_logs(MIN_SAMPLED_ENTRIES).join("\n");
    assert!(
        crush_listing(
            &content,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );
}

#[test]
fn listing_entries_are_never_normalized() {
    // Every surviving line must be byte-identical: template normalization
    // would fold these into one `<n>-<n>-<n>_api.log`, destroying the dates
    // the listing exists to report.
    let entries = dated_logs(80);
    let content = entries.join("\n");
    let out = crush_listing(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(!out.contains("<n>"), "an entry was normalized: {out}");
    for line in out.lines() {
        if line.contains("omitted") {
            continue;
        }
        assert!(
            entries.iter().any(|e| e == line),
            "rewritten entry {line:?}"
        );
    }
}

#[test]
fn the_first_and_last_entries_always_survive() {
    let entries = dated_logs(120);
    let content = entries.join("\n");
    let out = crush_listing(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(out.starts_with(&entries[0]), "got {out}");
    assert!(out.ends_with(entries.last().unwrap()), "got {out}");
}

#[test]
fn listing_counts_entries_not_frame_lines() {
    // 47 entries behind a 4-line harness frame: 51 lines in total, but the
    // floor counts entries, so the payload is sent whole.
    let body = dated_logs(47).join("\n");
    let framed = format!(
        "Chunk ID: abc\nWall time: 0.4 seconds\nProcess exited with code 0\nOutput:\n{body}"
    );
    assert!(
        crush_listing(
            &framed,
            &EngineOptions::default(),
            &Context::default(),
            &mut refs()
        )
        .is_none()
    );

    // 60 entries behind the same frame: the marker counts entries only.
    let body = dated_logs(60).join("\n");
    let framed = format!(
        "Chunk ID: abc\nWall time: 0.4 seconds\nProcess exited with code 0\nOutput:\n{body}"
    );
    let out = crush_listing(
        &framed,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(out.starts_with("Chunk ID: abc\n"), "got {out}");
    assert!(out.contains("Process exited with code 0"));
    // budget 10 -> head 6, tail 4, so 50 entries are behind the marker
    assert!(out.contains("[... 50 entries omitted"), "got {out}");
}

#[test]
fn blank_lines_are_not_entries() {
    let entries = dated_logs(60);
    let spaced = entries
        .iter()
        .flat_map(|e| [e.clone(), String::new()])
        .collect::<Vec<_>>()
        .join("\n");
    let out = crush_listing(
        &spaced,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    assert!(out.contains("[... 50 entries omitted"), "got {out}");
}

#[test]
fn a_listing_shorter_than_the_budget_is_left_alone() {
    let content = dated_logs(6).join("\n");
    let options = EngineOptions {
        max_array_items: 20,
        ..Default::default()
    };
    assert!(crush_listing(&content, &options, &Context::default(), &mut refs()).is_none());
}

#[test]
fn listing_declines_as_lossless_but_compresses_as_recoverable() {
    let content = dated_logs(120).join("\n");

    let lossless = EngineOptions {
        mode: crate::types::Mode::Lossless,
        ..Default::default()
    };
    assert!(crush_listing(&content, &lossless, &Context::default(), &mut refs()).is_none());

    let mut collector = refs();
    let out = crush_listing(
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
fn every_entry_is_either_kept_or_counted() {
    let entries = dated_logs(200);
    let content = entries.join("\n");
    let out = crush_listing(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    let kept = out.lines().filter(|l| !l.contains("omitted")).count();
    let counted: usize = out
        .lines()
        .find(|l| l.contains("omitted"))
        .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        .unwrap();
    assert_eq!(kept + counted, entries.len());
}

#[test]
fn the_same_listing_compresses_to_the_same_bytes() {
    let content = dated_logs(150).join("\n");
    let first = crush_listing(
        &content,
        &EngineOptions::default(),
        &Context::default(),
        &mut refs(),
    )
    .unwrap();
    for _ in 0..4 {
        assert_eq!(
            crush_listing(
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
