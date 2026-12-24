use super::*;
use crate::options::EngineOptions;
use crate::types::{Context, Kind, Mode};

fn opts() -> EngineOptions {
    EngineOptions {
        mode: Mode::Recoverable,
        ..Default::default()
    }
}

fn run(content: &str, opts: &EngineOptions) -> (String, Option<Kind>, usize) {
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) = compress_content(content, "tool", opts, None, &mut refs, &ctx, &mut applied);
    let retained = refs.pairs().len();
    (out.into_owned(), kind, retained)
}

#[test]
fn a_payload_that_is_one_enormous_line_is_clipped_at_last() {
    // Nothing else can touch this: there is one line, so there is nothing to
    // fold, group or select from.
    let content = format!("Chunk ID: a\nOutput:\n{}\n", "x".repeat(20_000));
    let (out, kind, _) = run(&content, &opts());
    assert!(out.len() < content.len() / 4, "the bulk has to go");
    assert_eq!(kind, Some(Kind::Text));
    assert!(out.contains("ref:k_"), "and it is retrievable");
}

/// The bug this guard exists for: `clip_long_lines` mints a handle per
/// clipped line before it can know the finished result is shorter, so a
/// refusal used to leave fragments behind that no marker referenced. On the
/// replay corpus that was 14 `orphaned_ref` / `refs_without_marker`
/// violations.
#[test]
fn a_refused_clip_leaves_no_orphaned_fragment() {
    // A limit of 1 makes every line "over the limit", and the markers cost
    // far more than the content, so the clip is refused after minting.
    let tiny = EngineOptions {
        mode: Mode::Recoverable,
        max_line_chars: 1,
        ..Default::default()
    };
    let content = format!("{}\n", "ab\n".repeat(400));
    let (out, kind, retained) = run(&content, &tiny);
    if kind.is_none() {
        assert_eq!(out, content, "a decline returns the input byte for byte");
        assert_eq!(
            retained, 0,
            "and retains nothing: a stored fragment no marker points at is a \
                 write nothing can ever read"
        );
    }
}

#[test]
fn the_clip_never_takes_a_payload_a_compressor_understood() {
    // A JSON array with one long field: the crusher claims it, so the
    // last-resort clip must never see it. If it did, the output would carry
    // a line clip instead of the crusher's field clip.
    let items: Vec<String> = (0..40)
        .map(|i| format!(r#"{{"id":{i},"note":"{}"}}"#, "n".repeat(50)))
        .collect();
    let content = format!("[{}]", items.join(","));
    let (_, kind, _) = run(&content, &opts());
    assert_eq!(kind, Some(Kind::Json), "the crusher keeps its payload");
}
