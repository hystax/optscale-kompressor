//! Routing: a payload that reads as one type is only offered to compressors
//! that keep what matters in it.

mod common;

use common::{collector, recoverable_text};
use kompressor_engine::{Context, EngineOptions};

/// Commit history as an MCP git server prints it: every line `Key: value`, so
/// it is detected as YAML, and a few messages carry error vocabulary.
fn mcp_git_log() -> String {
    let mut out = String::from("Commit history:\n");
    for n in (0..140).rev() {
        out.push_str(&format!(
            "Commit: {n:040x}\nAuthor: Dev {}\nDate: 2026-11-{:02} 10:00:00+00:00\n",
            n % 3,
            1 + n % 28
        ));
        if n == 90 {
            out.push_str("Message: Count events lost to a failed commit as dropped\n\n");
            out.push_str("The retry failed with an error when the pool was full.\n\n");
        } else {
            out.push_str(&format!("Message: change number {n}\n\n"));
        }
    }
    out
}

/// Config arbitration offered this payload to the whole log compressor, whose
/// error scorer kept the commit that said `failed`, the oldest commits as the
/// "tail", and put the newest behind one marker at the end — so a week-old
/// commit read as the latest. The fold that arbitration is meant to compare
/// against keeps the first of each shape, which is the head.
#[test]
fn a_commit_history_that_reads_as_config_keeps_its_newest_commit_first() {
    use kompressor_engine::pipeline::compress_content;
    let content = mcp_git_log();
    let opts = EngineOptions::default();
    let mut refs = collector(&opts);
    let ctx = Context::for_role("tool");
    let mut applied = Vec::new();
    let (out, kind) =
        compress_content(&content, "tool", &opts, None, &mut refs, &ctx, &mut applied);

    assert!(kind.is_some(), "the payload should compress");
    let newest = format!("Commit: {:040x}", 139);
    let first_commit = out.lines().find(|line| line.starts_with("Commit: "));
    assert!(
        first_commit.is_some_and(|line| line.starts_with(&newest)),
        "the newest commit must come first, got {out}"
    );
    let all = recoverable_text(&out, &refs);
    for line in content.lines().filter(|line| !line.is_empty()) {
        assert!(all.contains(line), "{line:?} was lost");
    }
}

/// What `./mystery` printed in the 2026-12-16 path-tracing-reverse trials: a
/// directory listing, an error, a header, then a progress meter drawn with
/// carriage returns, then the result lines. The meter's `frames` are joined by
/// `\r` (a redraw) or by `\n` (a meter written to a log).
fn render_output(frames: usize, meter_separator: &str) -> String {
    let frames: Vec<String> = (0..frames)
        .map(|n| format!("Progress: {:.1}%", n as f32 * 100.0 / frames as f32))
        .collect();
    format!(
        "total 780\n\
         drwxr-xr-x 1 root root   4096 Oct 28  2025 .\n\
         drwxr-xr-x 1 root root   4096 Dec 16 08:53 ..\n\
         -rwxr-xr-x 1 root root 790376 Oct 28  2025 mystery\n\
         /bin/bash: line 1: file: command not found\n\
         Creating high-resolution image: 800x600\n\
         This will be downsampled with ffmpeg after rendering\n\
         Rendering high-resolution image...\n\
         {}\n\
         Rendering complete\n\
         Wrote image to image.ppm\n\
         Done.\n\
         d41d8cd98f00b204e9800998ecf8427e  -\n",
        frames.join(meter_separator)
    )
}

/// The lines of `render_output` the agent ran the command to see.
const RENDER_FACTS: [&str; 6] = [
    "-rwxr-xr-x 1 root root 790376 Oct 28  2025 mystery",
    "/bin/bash: line 1: file: command not found",
    "Creating high-resolution image: 800x600",
    "Rendering high-resolution image...",
    "Rendering complete",
    "d41d8cd98f00b204e9800998ecf8427e  -",
];

fn compress_tool(content: &str) -> (String, kompressor_engine::RefCollector) {
    use kompressor_engine::pipeline::compress_content;
    let opts = EngineOptions::default();
    let mut refs = collector(&opts);
    let ctx = Context::for_role("tool");
    let mut applied = Vec::new();
    let (out, kind) = compress_content(content, "tool", &opts, None, &mut refs, &ctx, &mut applied);
    assert!(kind.is_some(), "the payload should compress");
    (out.into_owned(), refs)
}

/// The redraw fold resolved the meter to its last frame and kept every other
/// line, and lost the arbitration anyway: the plain reading, which saw 600
/// `Progress: n%` "lines", read the payload as YAML, folded it as a log and
/// kept only the last 20 lines — a few hundred characters shorter, and missing
/// the listing, the error and the header. Every agent re-ran the command.
#[test]
fn a_progress_meter_does_not_cost_the_lines_around_it() {
    let content = render_output(600, "\r");
    let (out, refs) = compress_tool(&content);
    for fact in RENDER_FACTS {
        assert!(out.contains(fact), "{fact:?} went behind a handle:\n{out}");
    }
    assert!(
        out.contains("overwritten progress line"),
        "the meter is folded:\n{out}"
    );
    assert!(recoverable_text(&out, &refs).contains("Progress: 0.0%\rProgress: 0.2%"));
}

/// The re-run: the same output, then `md5sum`, `objdump | wc -l` and an `nm`
/// listing. The plain reading took it as a listing and put the header, the
/// checksum and the line count inside `[... 653 entries omitted]` with the
/// meter frames.
#[test]
fn a_progress_meter_does_not_drag_answers_into_a_listing_omission() {
    let mut content = render_output(600, "\r");
    content.push_str("e866fa2c851f4a9da736b4ed3ba3912e  image.ppm\n127206\n");
    for n in 0..50 {
        content.push_str(&format!(
            "{:016x} T symbol_number_{n}\n",
            0x401000 + n * 0x40
        ));
    }
    let (out, _) = compress_tool(&content);
    for fact in RENDER_FACTS
        .iter()
        .copied()
        .chain(["e866fa2c851f4a9da736b4ed3ba3912e  image.ppm", "127206"])
    {
        assert!(out.contains(fact), "{fact:?} went behind a handle:\n{out}");
    }
}

/// Without carriage returns there is no redraw to resolve, and the meter
/// really is 1,800 `key: value` lines — enough of the payload that it is
/// detected as YAML, as the real run's output was. The config compressor declines them and
/// the fold fallback takes over — which must be the template fold the config
/// arbitration above already uses, not the log scorer that keeps the tail.
#[test]
fn a_declined_config_reading_keeps_its_head() {
    let content = render_output(1800, "\n");
    assert_eq!(
        kompressor_engine::detect::detect_content(&content).content_type,
        kompressor_engine::ContentType::Config,
        "the test is about the config route"
    );
    let (out, refs) = compress_tool(&content);
    for fact in RENDER_FACTS {
        assert!(out.contains(fact), "{fact:?} went behind a handle:\n{out}");
    }
    let all = recoverable_text(&out, &refs);
    for line in content.lines() {
        assert!(all.contains(line), "{line:?} was lost");
    }
}
