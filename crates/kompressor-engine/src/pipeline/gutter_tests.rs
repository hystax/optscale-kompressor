use super::*;
use crate::options::EngineOptions;
use crate::types::{Context, Kind, Mode};

fn opts() -> EngineOptions {
    EngineOptions {
        mode: Mode::Aggressive,
        ..Default::default()
    }
}

fn run(content: &str, opts: &EngineOptions) -> (String, Option<Kind>) {
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) = compress_content(content, "tool", opts, None, &mut refs, &ctx, &mut applied);
    (out.into_owned(), kind)
}

#[test]
fn a_fold_under_the_lift_never_claims_a_bare_repeat() {
    // Rows of an ASCII render, numbered ` 358|`, ` 359|`, … Every row is a
    // distinct line; they are byte-identical only once the column comes
    // off. A bare `[×N]` says "this exact line, N times", which against the
    // payload is false — measured on a real 43-row payload the engine kept
    // one unnumbered row and `[×5]`, and rows 359 to 362 were gone with
    // nothing pointing at them. Under the lift every fold mints a handle,
    // so the occurrences stay fetchable.
    let mut content = String::new();
    for i in 0..43 {
        let row = if i % 8 == 0 { "#....." } else { "......" };
        content.push_str(&format!(" {}|{}{}\n", 358 + i, row, ".".repeat(150)));
    }
    let opts = EngineOptions {
        mode: Mode::Recoverable,
        ..Default::default()
    };
    let (out, _) = run(&content, &opts);
    for line in out.lines() {
        let Some(at) = line.rfind(" [×") else {
            continue;
        };
        assert!(
            line[at..].contains("ref:"),
            "a fold over a stripped column must carry a handle, got {:?}",
            line[at..].to_string()
        );
    }
}

/// A numbered C source file behind a harness frame — the shape an agent's
/// file-reading tool actually produces, and the shape this exists for.
///
/// Both halves matter. Uniform generated lines read as a two-column *table*
/// (number, text) and get claimed by the tabular compressor with the column
/// still on, which would make this pass without the lift doing anything; the
/// frame breaks that column, and with it the payload classifies `text` and
/// routes to passthrough, exactly as the 85 real payloads in the corpus did.
fn numbered_source() -> String {
    let shapes = [
        "  ctx.total += measure_{n}(&ctx, {i});",
        "  if (parse_flags(argv[{i}]) < 0) {\n    report(&ctx);\n    return {i};\n  }",
        "  registry_add(\"{n}\", handler_{n});",
        "  strncpy(ctx.name, \"{n}\", sizeof ctx.name - 1);",
        "  for (int k = 0; k < {i}; ++k) {\n    ctx.total += table_{n}[k];\n  }",
        "",
    ];
    let names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet",
    ];

    let mut src = String::from(
        "#include <stdio.h>\n#include <string.h>\n#include <stdlib.h>\n\n\
             #include \"registry.h\"\n#include \"measure.h\"\n\n\
             struct context {\n  long total;\n  char name[64];\n  int flags;\n};\n\n\
             static int parse_flags(const char *s) {\n  int flags = 0;\n  while (*s) {\n\
             \x20   switch (*s++) {\n      case 'v': flags |= FLAG_VERBOSE; break;\n\
             \x20     case 'q': flags |= FLAG_QUIET; break;\n      default:\n\
             \x20       fprintf(stderr, \"unknown flag\\n\");\n        return -1;\n\
             \x20   }\n  }\n  return flags;\n}\n\n\
             static void report(struct context *ctx) {\n\
             \x20 printf(\"%s: %ld\\n\", ctx->name, ctx->total);\n}\n\n\
             int main(int argc, char **argv) {\n  struct context ctx;\n\
             \x20 memset(&ctx, 0, sizeof ctx);\n",
    );
    for i in 0..60 {
        let n = format!("{}{}", names[i % names.len()], i / names.len());
        src.push_str(
            &shapes[(i * 3) % shapes.len()]
                .replace("{n}", &n)
                .replace("{i}", &(i + 3).to_string()),
        );
        src.push('\n');
    }
    src.push_str("  report(&ctx);\n  return 0;\n}\n");

    let mut out = String::from(
        "Chunk ID: abc123\nWall time: 0.0000 seconds\nProcess exited with code 0\nOutput:\n",
    );
    for (i, line) in src.lines().enumerate() {
        out.push_str(&format!("{:6}\t{line}\n", i + 1));
    }
    out
}

// The code compressor is what reaches the body; without the grammars there
// is nothing for the lifted column to hand it to.
#[cfg(feature = "code-aware")]
#[test]
fn a_numbered_source_file_compresses_once_the_column_is_off() {
    let src = numbered_source();
    let (with_lift, kind) = run(&src, &opts());
    let (without_lift, _) = run(
        &src,
        &EngineOptions {
            enable_line_gutter: false,
            ..opts()
        },
    );
    assert!(
        with_lift.len() < without_lift.len(),
        "lifting the column should let the code compressor reach the body: \
             {} vs {}",
        with_lift.len(),
        without_lift.len()
    );
    assert!(kind.is_some());
}

#[test]
fn a_line_number_column_does_not_change_what_survives() {
    // The property that matters, stated directly: numbering a file must not
    // change which of its lines come back. The lift is arbitrated on output
    // size, and for source that picks the wrong answer -- a numbered file is
    // two columns, so a row sampler claims it, keeps the head and tail and
    // drops the middle, while the lifted copy keeps every signature and
    // elides the bodies behind handles. Both are retrievable, so size cannot
    // tell them apart; an agent reading source can act on a file of
    // signatures and cannot act on its first and last twenty lines.
    //
    // Measured on 400 numbered lines of this crate's own `crusher.rs`:
    // 5,491 bytes as a row sample against 13,197 as code, so size chose the
    // sampler and `Read` output -- how Claude Code delivers every file it
    // opens -- was routed to row-dropping. Afterwards the numbered file
    // returns 30.0% against the bare file's 29.4%, with its original line
    // numbers intact.
    //
    // Asserted as a comparison rather than an absolute count because what
    // the code compressor keeps depends on the source; what it must not do
    // is keep *less* because someone numbered the lines.
    let mut plain = String::new();
    for i in 0..60 {
        let (j, k) = (i * 7 % 43, i * 13 % 97);
        plain.push_str(&format!(
            "/// Handle case {i}: reconcile ledger {i} against snapshot {j}.\n\
                 ///\n\
                 /// Entry {i} is settled when its weight exceeds {j} and the run at\n\
                 /// offset {k} has been acknowledged by peer {i}, which the caller\n\
                 /// establishes before it calls this. Case {j} is the exception.\n\
                 pub fn handler_{i}(payload: &Payload) -> usize {{\n\
                 \x20   let mut total = 0;\n\
                 \x20   for row in payload.rows.iter() {{\n\
                 \x20       total += row.weight * {i};\n\
                 \x20       if row.flagged {{\n\
                 \x20           total += row.penalty;\n\
                 \x20       }}\n\
                 \x20   }}\n\
                 \x20   total\n\
                 }}\n\n"
        ));
    }
    let numbered: String = crate::text::split_lines(&plain)
        .into_iter()
        .enumerate()
        .map(|(n, line)| format!("{:6}\t{line}\n", n + 1))
        .collect();

    let signatures = |text: &str| {
        crate::text::split_lines(text)
            .into_iter()
            .filter(|line| line.contains("fn handler_"))
            .count()
    };
    let (bare_out, _) = run(&plain, &opts());
    let (numbered_out, _) = run(&numbered, &opts());

    assert!(
        signatures(&bare_out) > 1,
        "the bare file has to keep signatures for this to compare anything: {}",
        signatures(&bare_out)
    );
    assert_eq!(
        signatures(&numbered_out),
        signatures(&bare_out),
        "numbering a file must not change what survives: {} signatures kept \
             numbered against {} bare",
        signatures(&numbered_out),
        signatures(&bare_out)
    );
}

#[test]
fn the_surviving_lines_keep_their_original_numbers() {
    let src = numbered_source();
    let (out, _) = run(&src, &opts());

    // Only lines whose text occurs once can be checked, because a line that
    // repeats has no single right number and re-attachment is free to pick
    // either occurrence as long as it picks them in order.
    let mut seen: std::collections::HashMap<&str, Option<&str>> = std::collections::HashMap::new();
    for line in crate::text::split_lines(&src) {
        if let Some((number, rest)) = line.split_once('\t') {
            seen.entry(rest)
                .and_modify(|e| *e = None)
                .or_insert(Some(number));
        }
    }

    let mut checked = 0;
    for line in crate::text::split_lines(&out) {
        let Some((number, rest)) = line.split_once('\t') else {
            continue; // a marker, which is allowed to carry no number
        };
        if let Some(Some(expected)) = seen.get(rest) {
            assert_eq!(&number, expected, "line {rest:?} was renumbered");
            checked += 1;
        }
    }
    assert!(checked > 0, "nothing survived to check");
}

/// The case that forced arbitration: `grep -n` output is *better* with its
/// numbers on, because the search compressor reads them.
#[test]
fn grep_output_is_not_taken_away_from_the_search_compressor() {
    let mut hits = String::new();
    for i in 0..80 {
        hits.push_str(&format!(
            "src/module_{}.rs:{}:    let handler = Handler::new(config_{i});\n",
            i % 7,
            i * 13 + 4
        ));
    }
    let (with_lift, _) = run(&hits, &opts());
    let (without_lift, _) = run(
        &hits,
        &EngineOptions {
            enable_line_gutter: false,
            ..opts()
        },
    );
    assert!(
        with_lift.len() <= without_lift.len(),
        "arbitration must never ship the worse of the two readings"
    );
}

#[test]
fn the_lift_never_ships_a_result_that_is_not_smaller() {
    // A column on content nothing can compress: the numbers would be
    // re-attached for no gain, rewriting cached bytes for nothing.
    let mut content = String::new();
    for i in 0..40 {
        content.push_str(&format!("{i:5}\tunique prose line {i} about {i} things\n"));
    }
    let (out, _) = run(&content, &opts());
    assert!(out.len() <= content.len(), "invariant: never larger");
}
