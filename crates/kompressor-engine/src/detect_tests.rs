use super::*;

/// A uniform progress stream, optionally interrupted at step 3000.
fn training_log(interruption: &[&str]) -> String {
    let mut lines: Vec<String> = vec!["Loading dataset /data/train.jsonl".to_string()];
    for step in 1..=6000 {
        lines.push(format!(
            "epoch 1 step {step}/6000 loss=1.8520 lr=0.000300 tok/s=50000"
        ));
        if step == 3000 {
            lines.extend(interruption.iter().map(|line| (*line).to_string()));
        }
    }
    lines.push("Training complete".to_string());
    lines.join("\n")
}

fn routed(content: &str) -> (Detection, Strategy) {
    let opts = EngineOptions::default();
    let detection = detect_result(content, "tool", &opts);
    let strategy = strategy_for(&detection, &opts);
    (detection, strategy)
}

/// A GenBank `ORIGIN` block: six ten-base words per line behind a position
/// counter, in perfectly fixed columns.
fn genbank_origin(rows: usize, counter: bool) -> String {
    let mut state: u32 = 0x2545_f491;
    let mut base = || {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        b"acgt"[(state >> 16) as usize % 4] as char
    };
    let mut out = String::from("ORIGIN\n");
    for row in 0..rows {
        let words: Vec<String> = (0..6).map(|_| (0..10).map(|_| base()).collect()).collect();
        if counter {
            out += &format!("{:>9} {}\n", row * 60 + 1, words.join(" "));
        } else {
            out += &format!("{}\n", words.join(" "));
        }
    }
    out + "//\n"
}

/// Fixed-width wrapped text has every shared offset a column test looks for,
/// and sampling it drops lines that are fragments of one record rather than
/// records of their own. On a Harbor run the 89 lines sampled away from a
/// GenBank file were fetched back in every trial that read it.
#[test]
fn wrapped_sequence_is_not_a_listing() {
    for counter in [true, false] {
        let found = detect_content(&genbank_origin(45, counter));
        assert_ne!(
            found.content_type,
            ContentType::Listing,
            "counter={counter}: wrapped bases are one record, not entries"
        );
    }
}

/// The guard on [`looks_aligned`] must not cost a real columnar listing its
/// claim: each of these carries a digit or a name's punctuation per row.
#[test]
fn columnar_listings_still_claim_listing() {
    let ls_l: String = (0..30)
        .map(|i| {
            format!(
                "-rw-r--r-- 1 root root {:>8} Dec 13 12:{:02} file_{i:03}.log\n",
                1000 + i * 37,
                i % 60
            )
        })
        .collect();
    let ps: String = (0..30)
        .map(|i| {
            format!(
                "root     {:>6}  0.{}  1.{} /usr/bin/worker-{i}\n",
                100 + i,
                i % 10,
                (i * 3) % 10
            )
        })
        .collect();
    for (name, payload) in [("ls -l", ls_l), ("ps", ps)] {
        assert!(
            looks_aligned(&payload.lines().collect::<Vec<_>>()),
            "{name} rows are records"
        );
    }
    assert!(row_is_record("-rw-r--r-- 1 root root 42 Dec 13 a.txt"));
    assert!(!row_is_record("     2581 gacacggaaa tgttgaatac tcatactctt"));
    assert!(
        !row_is_record("the end of a sentence. And another, here;"),
        "sentence punctuation is not a separator inside a name"
    );
}

/// `class X {` is JavaScript as often as Java in agent traffic, and the
/// wrong grammar finds no methods to elide.
#[test]
fn a_javascript_class_is_not_routed_to_the_java_grammar() {
    let methods: String = (0..12)
        .map(|n| format!("  op{n}(rs, rt) {{\n    const v = this.regs[rs] + {n};\n    this.regs[rt] = v;\n  }}\n"))
        .collect();
    let js = format!(
        "const fs = require('fs');\n\nclass MIPSVM {{\n{methods}}}\n\nmodule.exports = MIPSVM;\n"
    );
    assert_eq!(routed(&js).0.meta.language, Some(Language::JavaScript));
    let methods: String = (0..12)
        .map(|n| format!("  public void op{n}(int rs) {{\n    pc += {n};\n    System.out.println(pc);\n  }}\n"))
        .collect();
    let java = format!("package vm;\n\npublic class Machine {{\n  private int pc;\n{methods}}}\n");
    assert_eq!(routed(&java).0.meta.language, Some(Language::Java));
}

/// A C file read from its middle has no `#include` to settle it, and
/// `struct` at line start is Rust's signature too.
#[test]
fn c_read_from_its_middle_is_not_routed_to_the_rust_grammar() {
    let functions: String = (0..12)
        .map(|n| format!("static void mark_slice_{n}(intnat work)\n{{\n  while (work > {n}) {{ work--; }}\n}}\n\n"))
        .collect();
    let c = format!(
        "typedef unsigned int sizeclass;\n\nstruct global_heap_state caml_global_heap_state = {{\n  0 << HEADER_COLOR_SHIFT,\n}};\n\n{functions}"
    );
    assert_eq!(routed(&c).0.meta.language, Some(Language::C));
    let functions: String = (0..12)
        .map(|n| format!("    fn mark_{n}(&mut self) {{\n        let mut work = {n};\n        work += 1;\n    }}\n"))
        .collect();
    let rust = format!("struct Heap {{\n    colour: u8,\n}}\n\nimpl Heap {{\n{functions}}}\n");
    assert_eq!(routed(&rust).0.meta.language, Some(Language::Rust));
}

#[test]
fn code_is_found_behind_a_listing_and_only_behind_a_short_one() {
    let lead_in = "interp.py\ntest\nREADME.md\n";
    let source = "#!/usr/bin/env python3\nimport sys\n\ndef main():\n    return 0\n";
    let both = format!("{lead_in}{source}");
    assert_eq!(code_starts_at(&both), Some(lead_in.len()));
    assert_eq!(
        code_starts_at(source),
        None,
        "code on the first line has no lead-in"
    );
    let long_lead = format!("{}{source}", "name.txt\n".repeat(20));
    assert_eq!(
        code_starts_at(&long_lead),
        None,
        "a listing longer than the code is not a lead-in"
    );
    assert_eq!(code_starts_at("a\nb\nc\n"), None, "nothing opens");
}

#[test]
fn files_concatenated_by_cat_are_split_where_they_join() {
    let python = "import math\n\ndef risk(w):\n    return math.sqrt(sum(w))\n\nprint(risk([1]))";
    let c = "/*\n * extension\n */\n#include <math.h>\nstatic double risk(double w) {\n    return sqrt(w);\n}\n";
    let wrapper = "\"\"\"wrapper\"\"\"\n\ndef call(w):\n    return risk(w)\n";
    // `cat a.py b.c c.py`: the first file has no trailing newline, so the C
    // comment is glued to its last line; the third starts on a fresh line.
    let joined = format!("{python}{c}{wrapper}");
    assert_eq!(code_starts_at(python), None);
    assert_eq!(
        file_joins(&joined),
        vec![python.len(), python.len() + c.len()],
        "one glued join, one change of language"
    );

    let two_pythons = format!("{wrapper}import os\n\ndef other():\n    return os.sep\n");
    assert!(
        file_joins(&two_pythons).is_empty(),
        "same language on a newline: not split"
    );
    let cpp = "#include <vector>\nclass Foo : public Bar {\n  int x;\n};\n";
    assert!(
        file_joins(cpp).is_empty(),
        "C++ `class X : Base` is not Python"
    );
    let quoted = "#include <stdio.h>\nconst char *s = \"x\";\nputs('import os');\n";
    assert!(
        file_joins(quoted).is_empty(),
        "an opener inside a string is not a join"
    );
}

#[test]
fn a_crash_inside_a_uniform_stream_goes_to_the_scored_path() {
    // The sampler keeps a fixed head and tail and scores nothing, so a
    // crash two thirds of the way through is elided with the routine lines
    // and the marker gives no hint it is in there.
    let (detection, strategy) = routed(&training_log(&[
        "Segmentation fault (core dumped)",
        "Received signal 11 SIGSEGV, address not mapped to object",
        "Restarting worker 3 from checkpoint step-2999",
    ]));
    assert!(detection.meta.uniform_stream, "still a uniform stream");
    assert!(detection.meta.error_signal, "and it carries a crash");
    assert_eq!(strategy, Strategy::Log, "so the scorer gets it");
}

#[test]
fn a_clean_uniform_stream_still_goes_to_the_sampler() {
    // The diversion must not cost a clean progress log its head and tail.
    let (detection, strategy) = routed(&training_log(&[]));
    assert!(detection.meta.uniform_stream);
    assert!(!detection.meta.error_signal, "nothing went wrong in it");
    assert_eq!(strategy, Strategy::Listing);
}

#[test]
fn a_metric_named_error_is_part_of_the_template_not_an_event() {
    // `error=` on every line is a column, not a crash. Diverting such a
    // stream buys nothing and loses the head and tail that make it
    // readable, so the rarity gate must hold it on the sampler.
    let mut lines: Vec<String> = Vec::new();
    for step in 1..=6000 {
        lines.push(format!(
            "epoch 1 step {step}/6000 loss=1.8520 error=0.0031 tok/s=50000"
        ));
    }
    let (detection, strategy) = routed(&lines.join("\n"));
    assert!(detection.meta.uniform_stream);
    assert!(
        !detection.meta.error_signal,
        "a word on every line belongs to the template"
    );
    assert_eq!(strategy, Strategy::Listing);
}

#[test]
fn a_summary_reporting_no_failures_is_not_an_error() {
    // `0 tests failed` carries error vocabulary while announcing the
    // absence of errors. Counting it diverted a clean test log.
    let (detection, strategy) = routed(&training_log(&[
        "0 tests failed",
        "0 tests not started (parent test skipped or failed)",
    ]));
    assert!(
        !detection.meta.error_signal,
        "a summary of absence is not an event"
    );
    assert_eq!(strategy, Strategy::Listing);
}

/// A function body the way `objdump -d -M intel --no-show-raw-insn`
/// prints it, with `address` choosing whether each row keeps its address.
fn disassembly(address: bool) -> String {
    let body = [
        "endbr64",
        "sub    rsp,0x78",
        "mov    rax,rdi",
        "movss  xmm2,DWORD PTR [rsp+0x8c]",
        "movq   QWORD PTR [rsp+0x60],xmm0",
        "movss  xmm10,DWORD PTR [rsp+0x90]",
        "movaps xmm12,xmm2",
        "mulss  xmm0,xmm10",
        "subss  xmm3,xmm5",
        "addss  xmm12,xmm0",
        "pxor   xmm3,xmm3",
        "comiss xmm3,xmm1",
        "ja     4023a0 <sphere_intersect+0x200>",
        "call   402020 <vector_dot>",
        "add    rsp,0x78",
        "ret",
    ];
    let mut out = vec!["00000000004021a0 <sphere_intersect>:".to_string()];
    for (i, insn) in body.iter().enumerate() {
        out.push(if address {
            format!("  {:x}:\t{insn}", 0x4021a0 + 4 * i)
        } else {
            insn.to_string()
        });
    }
    out.join("\n")
}

#[test]
fn disassembly_is_code_with_or_without_its_addresses() {
    for address in [false, true] {
        let found = detect_content(&disassembly(address));
        assert_eq!(
            found.content_type,
            ContentType::SourceCode,
            "address {address}"
        );
        assert!(found.meta.assembly);
        assert_eq!(found.meta.language, None, "no grammar parses it");
    }
}

#[test]
fn disassembly_in_other_dialects_is_code_too() {
    let att = (0..16)
        .map(|i| {
            format!(
                "  {:x}:\t48 89 7d f8          \tmov    %rdi,-0x{:x}(%rbp)",
                0x1b4d + 4 * i,
                8 + i
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let gdb = (0..16)
        .map(|i| format!("   0x0000000000401136 <+{i}>:\tpush   %rbp"))
        .collect::<Vec<_>>()
        .join("\n");
    let mips = ["main:", "\t.frame\t$sp,72,$31", "\t.mask\t0x80010000,-4"]
        .iter()
        .map(|l| l.to_string())
        .chain((0..14).map(|i| format!("\tsw\t$31,{}($sp)", 4 * i)))
        .collect::<Vec<_>>()
        .join("\n");
    let numbered = disassembly(true)
        .lines()
        .enumerate()
        .map(|(i, line)| format!("{}: {line}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    for (name, payload) in [
        ("att", att),
        ("gdb", gdb),
        ("mips", mips),
        ("numbered", numbered),
    ] {
        assert!(detect_content(&payload).meta.assembly, "{name}");
    }
}

#[test]
fn a_table_of_numbers_with_register_shaped_words_is_not_disassembly() {
    // `48 ` reads as a raw byte and `cx` as a register; neither may make a
    // row of measurements into an instruction.
    let rows = (0..20)
        .map(|i| {
            format!(
                "{} bbox 859 316 45 18 bottom 333 area 469 cx 883.{i}",
                40 + i
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!detect_content(&rows).meta.assembly);
    let symbols = (0..20)
        .map(|i| format!("0000000000{:x} T handler_{i}", 0x401000 + 16 * i))
        .collect::<Vec<_>>()
        .join("\n");
    let found = detect_content(&symbols);
    assert!(
        !found.meta.assembly,
        "an `nm` table lists, it does not execute"
    );
}

#[test]
fn disassembly_beside_a_table_keeps_the_payload_off_the_table_route() {
    // `objdump -d | grep -A40 '<fopen>'; … | sort | uniq -c` in one call.
    let mut text: Vec<String> = (0..40)
        .map(|i| format!("  {:x}:\t01801025 \tmove\tv0,t{}", 0x43a744 + 4 * i, i % 10))
        .collect();
    text.push(String::new());
    text.extend((0..80).map(|i| format!("{:>7} op{i}", 2000 - 20 * i)));
    let found = detect_content(&text.join("\n"));
    assert_eq!(found.content_type, ContentType::PlainText);

    // Function headers alone are a symbol listing, not disassembly.
    let headers: String = (0..60)
        .map(|i| format!("{:08x} <fn_{i}>:\n", 0x406db4 + 0x40 * i))
        .collect();
    assert_ne!(
        detect_content(&headers).content_type,
        ContentType::PlainText
    );
}

#[test]
fn single_lines_are_read_as_instructions_only_when_they_are() {
    for line in [
        "  401090:\t48 83 ec 08          \tsub    rsp,0x8",
        "    16c4:\tendbr64",
        "movss  xmm10,DWORD PTR [rsp+0x90]",
        "   0x0000000000401136 <+4>:\tpush   %rbp",
        "ret",
        "0000000000401fd0 <vector_create>:",
        "  43a758:\t01801025 \tmove\tv0,t4",
        "  43a774:\t0000000c \tsyscall",
        "  400110:\t27bdffe8 \taddiu\tsp,sp,-24",
    ] {
        assert!(is_disassembly_line(line), "{line:?}");
    }
    for line in [
        "libmodule_001.so.1",
        "src/module_001/mod.rs",
        "40 bbox 859 316 45 18 bottom 333 area 469 cx 883.5",
        "0000000000401000 T _init",
        "name: kompressor",
        "Successfully built pyknotid",
    ] {
        assert!(!is_disassembly_line(line), "{line:?}");
    }
}
