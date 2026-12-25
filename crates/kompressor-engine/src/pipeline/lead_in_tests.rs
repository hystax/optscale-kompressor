use super::*;
use crate::options::EngineOptions;
use crate::refs::RefCollector;
use crate::types::{Context, Kind, Mode};

fn compress(content: &str, opts: &EngineOptions) -> (String, RefCollector) {
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, _) = compress_content(content, "tool", opts, None, &mut refs, &ctx, &mut applied);
    (out.into_owned(), refs)
}

fn recoverable(enable_code_aware: bool) -> EngineOptions {
    EngineOptions {
        mode: Mode::Recoverable,
        enable_code_aware,
        ..Default::default()
    }
}

/// `objdump -d` as it prints by default: address, raw bytes, instruction.
/// `per_function` matters: the segmenter samples only a long run of rows,
/// and a function of a few dozen instructions is what it used to take.
fn objdump(functions: usize, per_function: usize) -> String {
    let insns = [
        ("f3 0f 1e fa", "endbr64"),
        ("48 83 ec 78", "sub    rsp,0x78"),
        ("f3 0f 10 54 24 60", "movss  xmm2,DWORD PTR [rsp+0x60]"),
        ("0f 28 c2", "movaps xmm0,xmm2"),
        ("f3 0f 59 c2", "mulss  xmm0,xmm2"),
        ("66 0f ef db", "pxor   xmm3,xmm3"),
        ("0f 2f d9", "comiss xmm3,xmm1"),
        ("e8 4b 00 00 00", "call   402020 <vector_dot>"),
        ("48 83 c4 78", "add    rsp,0x78"),
        ("c3", "ret"),
    ];
    let mut out = vec![
        "vec:     file format elf64-x86-64".to_string(),
        String::new(),
        "Disassembly of section .text:".to_string(),
    ];
    let mut addr = 0x401090;
    for f in 0..functions {
        out.push(String::new());
        out.push(format!("{addr:016x} <fn_{f}>:"));
        for (bytes, insn) in insns.iter().cycle().take(per_function) {
            out.push(format!("  {addr:x}:\t{bytes:<21}\t{insn}"));
            addr += 4;
        }
    }
    out.join("\n")
}

/// The fixed run's remaining failure: disassembly the detector named
/// correctly, sampled anyway by the segmenter, whose dump-row rule reads
/// `401090:` as an offset. Four fetches of one function in one task.
#[test]
fn a_disassembly_with_addresses_ships_whole_through_every_route() {
    let dump = objdump(2, 120);
    for enable_code_aware in [true, false] {
        let opts = recoverable(enable_code_aware);
        let (out, refs) = compress(&dump, &opts);
        assert_eq!(out, dump, "whole, code-aware {enable_code_aware}");
        assert!(refs.is_empty());

        // numbered, the way `cat -n dis.txt` or Claude Code's Read shows it
        let numbered: String = dump
            .lines()
            .enumerate()
            .map(|(n, line)| format!("{:6}\t{line}\n", n + 294))
            .collect();
        let (out, _) = compress(&numbered, &opts);
        assert_eq!(out, numbered, "numbered, code-aware {enable_code_aware}");
    }
}

#[test]
fn a_disassembly_inside_compound_output_keeps_every_instruction() {
    // `file x; objdump -d x; ls /usr/lib` in one call: the listing may be
    // sampled, the instructions may not.
    let names: String = (0..400)
        .map(|i| format!("libmodule_{i:03}.so.1\n"))
        .collect();
    let dump = objdump(1, 90);
    let content = format!(
        "Checking the binary first, then its neighbours.\n\n{dump}\n\nThe libraries next to it:\n{names}"
    );
    let (out, _) = compress(&content, &recoverable(false));
    for line in dump.lines().filter(|l| l.contains(":\t")) {
        assert!(out.contains(line), "instruction dropped: {line:?}");
    }
    assert!(
        out.len() < content.len(),
        "the listing beside it still compresses"
    );
}

#[test]
fn a_numbered_file_read_is_never_row_sampled() {
    // Claude Code's Read of a README: the agent asked for these lines by
    // number, and the segmenter used to drop 1,831 of them.
    // Prose of varied shape, which the whole-message route reads as text
    // and keeps in place; the list inside it is the section the segmenter
    // sampled.
    let prose = [
        "This directory contains a number of test programs demonstrating various features.",
        "Each program prints its result, and the expected output sits beside it.",
        "Run them with the interpreter; a mismatch is reported as FAIL with a diff.",
        "Tail calls must not grow the stack.",
        "Some programs read from standard input, so pipe the matching .in file to them.",
        "Errors are expected in a few cases and are part of the output that is compared.",
        "Numbers print in their shortest exact form.",
        "Strings print without quotes unless written with write rather than display.",
    ];
    let mut body = String::from("# Scheme Interpreter Test Suite\n\n");
    for i in 0..96 {
        body.push_str(prose[i % prose.len()]);
        body.push_str(if i % 4 == 3 { "\n\n" } else { "\n" });
    }
    body.push_str("The programs:\n");
    for i in 0..80 {
        body.push_str(&format!("test/{i:02}-case-{i}.scm\n"));
    }
    let numbered: String = body
        .lines()
        .enumerate()
        .map(|(n, line)| format!("{:6}\t{line}\n", n + 1))
        .collect();
    let (out, _) = compress(&numbered, &recoverable(false));
    assert!(
        !out.contains("entries omitted"),
        "rows were sampled out of a file read"
    );
    // What may still happen is the in-place fold: a run of consecutive
    // lines differing only in a number keeps its first line and a handle,
    // where it stood. Every line of prose stays.
    for line in body
        .lines()
        .filter(|l| l.ends_with('.') || l.starts_with('#'))
    {
        assert!(
            out.contains(line),
            "prose dropped from a file read: {line:?}"
        );
    }
}

#[test]
fn listing_sampling_off_reaches_the_segmenter_too() {
    let names: String = (0..400)
        .map(|i| format!("src/module_{i:03}/mod.rs\n"))
        .collect();
    let compound = format!("Here is what the repository holds:\n{names}\nand that is all of it.\n");
    let whole = names.clone();
    let on = recoverable(false);
    let off = EngineOptions {
        enable_listing_compressor: false,
        ..recoverable(false)
    };
    for (name, content) in [("compound", &compound), ("whole", &whole)] {
        let (sampled, _) = compress(content, &on);
        assert!(
            sampled.contains("entries omitted"),
            "{name}: the fixture must sample when on"
        );
        let (kept, refs) = compress(content, &off);
        assert!(
            !kept.contains("entries omitted"),
            "{name}: sampled with the switch off"
        );
        assert!(refs.is_empty() || !kept.contains("ref:k_"), "{name}");
    }
}

fn names(n: usize) -> String {
    (0..n)
        .map(|i| format!("src/module_{i:03}/mod.rs\n"))
        .collect()
}

fn gated(min_elision_saving_chars: usize) -> EngineOptions {
    EngineOptions {
        min_elision_saving_chars,
        ..recoverable(false)
    }
}

#[test]
fn an_elision_worth_less_than_the_gate_ships_whole() {
    let small = names(60);
    let (sampled, refs) = compress(&small, &gated(0));
    let saved = small.len() - sampled.len();
    assert!(
        sampled.contains("ref:k_") && !refs.is_empty() && saved < 4000,
        "the fixture must elide with a handle and save under the gate: saved {saved}"
    );
    let (kept, refs) = compress(&small, &gated(4000));
    assert_eq!(kept, small, "shipped whole");
    assert!(refs.is_empty(), "and retained nothing to fetch");
}

#[test]
fn an_elision_worth_more_than_the_gate_still_happens() {
    let large = names(400);
    let (sampled, refs) = compress(&large, &gated(4000));
    assert!(large.len() - sampled.len() >= 4000);
    assert!(sampled.contains("entries omitted") && !refs.is_empty());
    assert_eq!(
        sampled,
        compress(&large, &gated(0)).0,
        "and is unchanged by it"
    );
}

#[test]
fn the_gate_leaves_compression_without_a_handle_alone() {
    // Nothing can be fetched through a marker without a handle, so it
    // invites no round and a small saving from one is still a saving.
    let lossless = EngineOptions {
        mode: Mode::Lossless,
        ..gated(4000)
    };
    let small = names(60);
    let (out, _) = compress(&small, &lossless);
    let (ungated, _) = compress(
        &small,
        &EngineOptions {
            mode: Mode::Lossless,
            ..gated(0)
        },
    );
    assert_eq!(out, ungated);
    let repeated = "connection refused\n".repeat(60);
    let (folded, refs) = compress(&repeated, &gated(4000));
    assert!(
        folded.len() < repeated.len() && !folded.contains("ref:k_") && refs.is_empty(),
        "the fixture must fold without a handle: {folded}"
    );
    assert_eq!(folded, compress(&repeated, &gated(0)).0);
}

/// The 89-task run's failure: a disassembly reached the plain-text fold,
/// came back as `movss xmm10,DWORD PTR [rsp+0x90] [×46 similar …]`, and the
/// agent paged the listing by hand instead. It ships whole now, with code
/// elision on or off.
#[test]
fn a_disassembly_ships_whole() {
    let registers = [
        "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7",
    ];
    let mut lines = vec!["00000000004021a0 <sphere_intersect>:".to_string()];
    for i in 0..120 {
        let reg = registers[i % registers.len()];
        lines.push(match i % 5 {
            0 => format!("movss  {reg},DWORD PTR [rsp+0x{:x}]", 0x60 + 4 * i),
            1 => format!("mulss  {reg},xmm{}", (i + 3) % 8),
            2 => format!("addss  xmm{},{reg}", (i + 5) % 8),
            3 => "pxor   xmm3,xmm3".to_string(),
            _ => format!("movaps xmm{},{reg}", (i + 1) % 8),
        });
    }
    lines.push("ret".to_string());
    let content = lines.join("\n");
    for enable_code_aware in [true, false] {
        let opts = EngineOptions {
            mode: Mode::Recoverable,
            enable_code_aware,
            ..Default::default()
        };
        let mut refs = opts.collector();
        let mut applied = Vec::new();
        let ctx = Context::for_role("tool");
        let (out, _) =
            compress_content(&content, "tool", &opts, None, &mut refs, &ctx, &mut applied);
        assert_eq!(out, content, "code-aware {enable_code_aware}");
        assert!(refs.is_empty());
    }
}

/// `ls && cat interp.py`: the listing used to make the grammar fail on the
/// first line and the whole payload ship at 0%.
#[test]
fn source_behind_a_listing_is_compressed_and_the_listing_kept_verbatim() {
    let lead_in = "interp.py\ntest\n01-factorial.scm\n02-fibonacci.scm\nREADME.md\n";
    let mut source = String::from("#!/usr/bin/env python3\nimport sys\n\n");
    for f in 0..12 {
        source.push_str(&format!("def handler_{f}(env, args):\n"));
        for line in 0..30 {
            source.push_str(&format!(
                "    value_{line} = env.lookup(args[{line}]) + {f}\n"
            ));
        }
        source.push_str("    return value_0\n\n");
    }
    let content = format!("{lead_in}{source}");
    let opts = EngineOptions {
        mode: Mode::Recoverable,
        ..Default::default()
    };
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) =
        compress_content(&content, "tool", &opts, None, &mut refs, &ctx, &mut applied);
    assert_eq!(kind, Some(Kind::SourceCode));
    assert!(out.starts_with(lead_in), "the listing is untouched");
    assert!(
        out.len() < content.len() / 2,
        "the bodies go: {}",
        out.len()
    );
    assert!(
        out.contains("def handler_11(env, args):"),
        "every signature stays"
    );
    assert!(!refs.is_empty(), "and what left is retrievable");
}

/// Turning code-aware compression off turns it off on every path that
/// reaches the code compressor, not only whole-payload routing.
#[test]
fn code_elision_off_means_off_behind_a_listing_and_across_files() {
    let mut source = String::from("#!/usr/bin/env python3\nimport sys\n\n");
    for f in 0..6 {
        source.push_str(&format!("def handler_{f}(env, args):\n"));
        for line in 0..30 {
            source.push_str(&format!(
                "    value_{line} = env.lookup(args[{line}]) + {f}\n"
            ));
        }
        source.push_str("    return value_0\n\n");
    }
    let content = format!("interp.py\nREADME.md\n{source}");
    let opts = EngineOptions {
        mode: Mode::Recoverable,
        enable_code_aware: false,
        ..Default::default()
    };
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, _) = compress_content(&content, "tool", &opts, None, &mut refs, &ctx, &mut applied);
    assert!(
        !out.contains("body lines omitted"),
        "no body is elided: {}",
        &out[..out.len().min(300)]
    );
}

/// `cat baseline.py ext.c wrapper.py`: each file goes to its own grammar,
/// and a file that cannot be compressed is kept byte for byte.
#[test]
fn concatenated_files_are_compressed_one_grammar_at_a_time() {
    let body = |name: &str| -> String {
        let mut out = format!("def {name}(weights, cov):\n");
        for line in 0..30 {
            out.push_str(&format!(
                "    total_{line} = {name}_weights[{line}] * cov[{line}][{line}]\n"
            ));
        }
        out.push_str("    return total_0\n\n");
        out
    };
    let baseline = format!(
        "import math\n\n{}{}print(risk_a([1], [[1]]))",
        body("risk_a"),
        body("risk_b")
    );
    let ext = "/*\n * extension\n */\n#include <math.h>\nstatic double half(double w) {\n    return w / 2;\n}\n";
    let wrapper = format!(
        "\"\"\"wrapper\"\"\"\n\n{}{}",
        body("call_a"),
        body("call_b")
    );
    let content = format!("{baseline}{ext}{wrapper}");
    let opts = EngineOptions {
        mode: Mode::Recoverable,
        ..Default::default()
    };
    let mut refs = opts.collector();
    let mut applied = Vec::new();
    let ctx = Context::for_role("tool");
    let (out, kind) =
        compress_content(&content, "tool", &opts, None, &mut refs, &ctx, &mut applied);
    assert_eq!(kind, Some(Kind::SourceCode));
    assert!(
        out.contains(ext),
        "the file that did not compress is untouched"
    );
    for name in ["def risk_a(", "def risk_b(", "def call_a(", "def call_b("] {
        assert!(out.contains(name), "every signature stays: {name}");
    }
    assert!(
        out.len() < content.len() / 2,
        "the Python bodies go: {}",
        out.len()
    );
    assert_eq!(refs.len(), 4, "one retrievable fragment per elided body");
}
