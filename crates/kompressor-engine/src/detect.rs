//! Ordered, bounded content classification.
//!
//! One function decides what a payload *is*, and everything downstream follows
//! from that answer. **The order is load-bearing.** Nearly every rule below
//! exists because a looser rule above it claimed payloads it then compressed
//! badly, and the fix was never to make the losing compressor cleverer — it was
//! to stop it being asked. A weak signal must not be allowed to claim a whole
//! payload.
//!
//! First confident hit wins. Detection reads at most the first million
//! characters, so a pathological payload cannot make classification unbounded.

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use crate::configs::config_flavor;
use crate::echo::{DIAGNOSTIC, echoed_line_count, quoted_source_runs};
use crate::options::EngineOptions;
use crate::preamble::split_harness_preamble;
use crate::text::{char_prefix, chars_len, is_blank, split_lines};
use crate::types::{ContentType, Detection, DetectionMeta, Language, Strategy};

/// How much of a payload classification looks at.
const SAMPLE_CHARS: usize = 1_000_000;

// ---------------------------------------------------------------------------
// patterns
// ---------------------------------------------------------------------------

static DIFF: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?m)^(?:diff --git |@@ -\d|--- a/|\+\+\+ b/)").unwrap());

static HTML: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)<(?:!doctype|html|body|div|table|script)\b").unwrap());
/// A tag named in a comment or a string does not make a payload markup. The tag
/// match alone once claimed a Python script for the comment `# remove <script>
/// tags`, and because HTML has no compressor that payload passed through at 0%
/// and was reported as `html` in analytics — while its sibling payload from the
/// same file compressed 77% as source code. Real markup shows structure: a
/// document root, or tags on a meaningful share of lines. The offending file
/// carried one tag across 9% of its lines; genuine payloads measured 21-100%.
static HTML_ROOT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)<!doctype\s+html|<html\b").unwrap());
static HTML_TAG_LINE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"</?[A-Za-z][\w:-]*(?:\s[^<>]*)?/?>").unwrap());
const HTML_RATIO: f32 = 0.2;

/// A grep hit. The path must begin with a path-like character after an optional
/// Windows drive, which deliberately excludes timestamp prefixes such as
/// `2026-01-01` that otherwise look like `path-line-content`.
static SEARCH: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:[A-Za-z]:)?(?P<path>[A-Za-z_./\\][^:\n]*?)[:\-]\d+[:\-].+").unwrap()
});
/// Grep output is grep output nearly line for line, so a handful of matching
/// lines in a mostly-unrelated payload is a false positive, not a weak signal.
/// An `apt-get install` log supplies the shape from hyphenated package versions
/// (`Unpacking cpp-14-x86-64-linux-gnu (14.2.0-19)` reads as ripgrep's
/// `file-line-text` context form), and grouping such a log "by file" invents
/// file names and saves almost nothing: 10.3% against 96.6% for the log
/// compressor.
const SEARCH_RATIO: f32 = 0.6;
/// A clock reading with whitespace in front of it makes the line a log entry,
/// not a grep hit. `SEARCH` only needs the line to start with a path-like
/// character, which glog and syslog do, so `I20260805 07:39:31.047616 13780
/// solver.cpp:239]` parsed as path `I20260805 07` and a whole training log
/// counted as grep output.
///
/// The tell is in the *path* group alone: an hour ends with whitespace then one
/// or two digits, whereas a filename does not. Testing only the path keeps a
/// genuine hit whose match text happens to carry a clock on the search path.
static CLOCK_PATH: Lazy<Regex> = Lazy::new(|| Regex::new(r"[ \t]\d{1,2}$").unwrap());

/// A timestamped or level-prefixed log line.
///
/// The date must be followed by a time separator: a bare `\d{4}-\d\d-\d\d` also
/// starts a filename like `2025-07-03_api.log`, and folding a directory of dated
/// logs as log templates destroyed 20 of 25 distinct dates on a task whose whole
/// job was date ranges. glog and syslog are listed explicitly because without
/// them the payloads freed from the search path above fall through to plain
/// text, where only byte-identical lines fold — and every line of a training log
/// differs by its iteration number, so a 95% compression becomes 0%.
static LOG: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?m)^\s*(?:\d{4}-\d\d-\d\d[T ]",
        r"|(?:TRACE|DEBUG|INFO|WARN|ERROR|FATAL)\b",
        r"|[IWEFD]\d{4,8}[ \t]+\d{1,2}:\d{2}:\d{2}",
        r"|[A-Z][a-z]{2}[ \t]+\d{1,2}[ \t]+\d{1,2}:\d{2}:\d{2})",
    ))
    .unwrap()
});

/// Command output with no timestamp and no level keyword: package managers and
/// build tools report progress with a status verb instead. `LOG` cannot claim
/// these without also claiming filename listings, so this anchors on the verb.
/// A real 27.6K apt install log compressed 14.7% as plain text against 96.6%
/// routed here, keeping every `Setting up <pkg> (<version>)` line verbatim.
///
/// The indent allowance is `[ \t]*` rather than `\s*` on purpose: under
/// multi-line mode `\s` also matches the newline, so a `\s*` prefix would let a
/// verb on one line satisfy the anchor of the line above it. pip is listed
/// separately because its vocabulary shares nothing with apt's and it indents
/// sub-steps under the package they belong to, so a column-0 anchor missed them
/// twice over — a 15K `pip install` log fell through to plain text at ~0%.
static BUILD_LINE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?m)^[ \t]*(?:Setting up |Unpacking |Selecting previously unselected",
        r"|Preparing to unpack",
        r"|Processing triggers|Reading package lists|Reading state information",
        r"|Reading database|Building dependency tree|Get:|Hit:|Fetched |Need to get",
        r"|After this operation|update-alternatives:|make(?:\[\d+\])?:|Compiling |Linking ",
        r"|Installing |Downloading |added \d+ packages|npm (?:WARN|notice|info)",
        r"|Collecting |Using cached |Requirement already satisfied",
        r"|Preparing metadata|Building wheels? |Created wheel |Stored in directory",
        r"|Successfully installed |Successfully built |Attempting uninstall",
        r"|Uninstalling )",
    ))
    .unwrap()
});
/// Lower than the timestamped floor: even a pure build log spends most of its
/// lines on compiler output, progress bars and blanks, so the status verbs are a
/// minority. Measured across 143 real payloads this claimed exactly one — the
/// install log it is meant for — so the count and the verb list carry the weight.
const BUILD_RATIO: f32 = 0.3;

static TABLE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^\s*\|.+\|\s*$").unwrap());

/// How much of a payload must be table rows before it is a table.
///
/// This rule had a count and no ratio, alone among its neighbours — `search`,
/// `log` and `listing` all require a majority, `build` a third — so three pipe
/// rows anywhere claimed the whole payload. Measured on the shipped corpus that
/// was nine payloads with **6% to 23%** of their lines matching: dataset cards
/// and READMEs with a small table in them, curl progress, rustc errors. All nine
/// were handed to a compressor that declines prose, and all nine compressed at
/// roughly nothing.
///
/// A majority, like its neighbours: a payload that *is* a table is mostly rows,
/// and the ones above top out at 23% with room to spare. A table embedded in
/// prose is the mixed segmenter's job, which is where these now go.
const TABLE_RATIO: f32 = 0.5;

/// A path or name entry. The leading `/?` matters: the first character class
/// excludes `/`, so an *absolute* path never matched and `find /app …` — the
/// command agents reach for most — fell through to plain text. One 2.6K payload
/// of 79 absolute paths scored 0% where the listing sampler gives 88%.
static LISTING_LINE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^/?[\w.@+~-]+(?:/[\w.@+~-]+)*/?$").unwrap());
const LISTING_RATIO: f32 = 0.6;
/// A machine dump row: a hex offset at line start. `objdump`, `readelf`, `nm`,
/// `xxd` and `strings -tx` all emit these, and every row is addressable data —
/// so they are sampled verbatim like a listing, never normalised, because a
/// folded address is useless to an agent reversing a binary.
static OFFSET_ROW: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*[0-9a-f]{3,16}:?\s").unwrap());

/// One line of disassembly or assembler source, with whatever a tool puts in
/// front of the instruction taken off first: gdb's `=>` cursor, an address
/// (`401744:`, `0x401136 <+4>:`) and the raw bytes `objdump` prints after it by
/// default, as byte pairs on x86 and as one 32-bit word on MIPS and ARM. Operands
/// count MIPS register names without their `$` (`move v0,t4`), as `objdump`
/// prints them; `at` and `zero` are left out, being English as often as not.
/// Bytes only after an address: a row of numbers that merely opens with
/// two hex digits is data, not an encoding.
/// What is left must be a lowercase mnemonic and operands built only from what
/// operands are built from.
static ASM_PREFIX: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(?:=>\s*)?(?:(?:0x)?[0-9a-f]+(?:\s*<[^>]*>)?:\s+(?:(?:(?:[0-9a-f]{2}){1,4}\s)+\s*)?)?")
        .unwrap()
});
static ASM_INSTRUCTION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:(?:lock|rep[a-z]*|bnd|notrack|data16|cs|ds)\s+)*([a-z][a-z0-9]{1,11}(?:\.[a-z0-9]{1,4})*)(?:\s+([\w%$#\[\]()+\-*,.:<>@!{} ]+?))?\s*(?:[#;].*)?$")
        .unwrap()
});
/// Operands that only an instruction has: a register, an immediate, a memory
/// reference or a branch target.
static ASM_OPERAND: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"%[a-z]|\$-?(?:0x)?[0-9a-f]+\b|\$(?:[a-z]{1,2}\d?|\d{1,2})\b|\bPTR\b|\[|#-?(?:0x)?[0-9a-f]+|\b[0-9a-f]+ <|\b(?:[re]?[abcd]x|[re]?[sd]i|[re]?[sb]p|r(?:[89]|1[0-5])[dwb]?|[xyz]mm\d{1,2}|[abcd][lh]|[xwqdsv]\d{1,2}|sp|lr|pc|fp|v[01]|a[0-3]|t\d|s[0-8]|k[01]|gp|ra)\b")
        .unwrap()
});
/// Instructions that take no operands, which the operand test cannot see.
const ASM_NULLARY: &[&str] = &[
    "ret",
    "retq",
    "retl",
    "leave",
    "leaveq",
    "endbr64",
    "endbr32",
    "nop",
    "nopw",
    "nopl",
    "cltq",
    "cqto",
    "cltd",
    "cdq",
    "cdqe",
    "cqo",
    "cwtl",
    "cbw",
    "cwde",
    "syscall",
    "sysenter",
    "hlt",
    "int3",
    "ud2",
    "pause",
    "lfence",
    "mfence",
    "sfence",
    "cpuid",
    "rdtsc",
    "eret",
    "wfi",
    "vzeroupper",
    "fldz",
    "fld1",
    "fchs",
    "fabs",
    "fsqrt",
    "fwait",
];
/// A function header (`0000000000401fd0 <vector_create>:`), a label
/// (`main:`, `$L2:`, `.LBB0_3:`), a directive (`.frame $sp,72,$31`) or the
/// banner `objdump` opens with. Part of a listing, not evidence of one.
static ASM_FRAME: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(?:[0-9a-f]{4,16} <[^>]+>:|[\w.$@]+:|\.[a-z_]\w*(?:\s.*)?|Disassembly of section .*|.*file format \S+|Dump of assembler code.*|End of assembler dump\.?)\s*$")
        .unwrap()
});
/// Lines a payload must have before it can be called a listing of instructions.
const ASM_MIN_LINES: usize = 12;
/// Of its non-blank lines, the share that must be instructions...
const ASM_INSTRUCTION_RATIO: f32 = 0.5;
/// ...and the share that must be instructions or their frame.
const ASM_RATIO: f32 = 0.8;

/// `rg` without `-n` emits `path:matching text`, which `SEARCH` cannot claim for
/// want of a line number — and those lines all share the path, so they read as
/// one template with a varying tail. They are not: they are the matches an agent
/// asked for. A real file path in grep output carries an extension, which is what
/// separates it from the `checking cst:` shape the uniform-stream rule is for.
static PATHLESS_GREP: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[\w./+@~-]*[\w/+@~-]\.[A-Za-z]\w*:.").unwrap());
const PATHLESS_GREP_RATIO: f32 = 0.6;

/// Consecutive lines sharing a long literal prefix: a proof checker naming
/// constants, a build naming targets, a migration naming tables. Every line is
/// *unique*, so neither exact nor template folding reaches them, and none is a
/// path, so the listing rules miss them too — the largest untouched payloads in
/// the corpus were this shape (13,786 lines of `checking cst:compcert.…`,
/// compressed 0%).
const UNIFORM_PREFIX_MIN: usize = 12;
/// The shared part has to carry real content. Source code shares indentation
/// freely, and a run of twelve spaces is not a template — it is a nested block.
const UNIFORM_PREFIX_MIN_VISIBLE: usize = 8;
const UNIFORM_RATIO: f32 = 0.6;
/// Mirrors the listing compressor's own floor: below that it hands the payload
/// back whole, so claiming a shorter one only takes it away from duplicate
/// folding and returns it at 0%.
const UNIFORM_MIN_LINES: usize = 50;
/// Below this the varying part is so short that the lines are near-duplicates,
/// which folding already handles better — it keeps one line verbatim instead of
/// sampling.
const UNIFORM_MIN_SUFFIX: usize = 3;
/// The share of a uniform stream's lines that may carry error signal before the
/// signal is read as part of the template rather than as an event.
///
/// A crash is rare by nature: three lines in six thousand. A column named
/// `error=` is on every line, and diverting such a stream to the scored path
/// buys nothing — it would keep an arbitrary hundred of them and lose the head
/// and tail that make a progress log readable. A word on more than a tenth of
/// the lines belongs to the template.
const UNIFORM_ERROR_MAX_RATIO: f32 = 0.1;

static CPP_INCLUDE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?m)^\s*#\s*include\s*[<"]"#).unwrap());
/// Which of the two C grammars to hand it to. Both parse a plain C file, but only
/// the C++ one reads templates, classes and `::`-qualified definitions — and the C
/// grammar turns those into error nodes, so the per-function gate skips every body
/// inside them. Measured over 297 `#include` payloads: the 48 matching this gain
/// 11,470 characters on the C++ grammar while the other 249 *lose* 3,318 on it, so
/// the choice has to be conditional rather than "prefer cpp".
static CPP_ONLY: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?m)^\s*(?:template\s*<|using namespace |namespace\s+\w+|public:|private:|protected:)",
        r"|::|#\s*include\s*<(?:iostream|vector|string|map|set|memory|algorithm|sstream|utility)>",
    ))
    .unwrap()
});
static CLASS_BRACE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^\s*class\s+\w+.*\{").unwrap());
/// JavaScript's own idiom, which Java has no spelling of. `class X {` sent the
/// MIPS VM an agent `cat`ted 53 times in one task to the Java grammar, which
/// found no methods in it and returned all 4,786 characters.
static JS_ONLY: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"\brequire\(|\bmodule\.exports\b|\bconsole\.log\(|=>",
        r"|(?m)^\s*(?:const|let)\s+[\w{\[]",
        r"|(?m)^\s*(?:async\s+)?function\b",
    ))
    .unwrap()
});
/// Java's, so a JavaScript marker inside a Java file does not move it.
static JAVA_ONLY: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?m)^\s*(?:public|private|protected)\s|^import java|\bSystem\.out\b").unwrap()
});
/// Syntax only Rust has here. A C file read from its middle shows no
/// `#include`, and `struct ` at line start then sent it to the Rust grammar: the
/// OCaml runtime's 10,950-character `major_gc.c` came back whole.
static RUST_ONLY: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?m)^\s*(?:pub(?:\([^)]*\))?\s|fn\s|impl\b|mod\s|use\s+\w+::|#!?\[)",
        r"|\blet\s+(?:mut\s+)?\w+\s*[:=]",
    ))
    .unwrap()
});
/// C declarations Rust cannot spell.
static C_DECLARATION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?m)^\s*(?:typedef\s|extern\s|#\s*define\s)",
        r"|^\s*(?:static\s+|const\s+)*(?:unsigned\s+|signed\s+)?",
        r"(?:void|int|char|long|short|double|float|size_t|u?int\d+_t|struct\s+\w+)\s*\**\s*\w+\s*[\[(=;]",
    ))
    .unwrap()
});
/// A line that opens source whatever the language: a shebang, a block
/// comment, a docstring, a `'use strict'`, an include.
static CODE_OPENER: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"^\s*(?:#!|/\*|"""|'use strict'|#\s*include\b)"#).unwrap());
static VAR_NS_USING: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b(?:var|namespace|using)\b").unwrap());

/// Language signatures, scanned in order.
///
/// C and C++ come before the languages whose keywords they share, and that
/// ordering is the whole fix for a real mis-routing: `struct ` at line start sent
/// C to the Rust grammar, `namespace `/`using ` sent C++ to C#, and `class ` sent
/// JavaScript to Java. Each then parsed under a grammar that found no functions,
/// so the payload came back whole.
///
/// Only the unambiguous markers are promoted. `#include` and `#ifndef` exist in
/// no other language here; `#define`, `#endif` and `#pragma` are C# too, so they
/// stay in the weak tier at the bottom where C# keeps first refusal.
static CODE_TABLE: Lazy<Vec<(Language, Regex)>> = Lazy::new(|| {
    vec![
        (
            Language::Python,
            Regex::new(r"(?m)^(?:def |class |import |from .+ import )").unwrap(),
        ),
        (
            Language::TypeScript,
            Regex::new(r"(?m)^(?:export |interface |(?:async )?function |const .+=>)").unwrap(),
        ),
        (
            // `package name` with nothing after it but a comment: Java's
            // `package vm;` matched the bare prefix and went to the Go grammar.
            Language::Go,
            Regex::new(r"(?m)^(?:package \w+[ \t]*(?://.*)?$|func |import \()").unwrap(),
        ),
        (
            Language::Cpp,
            Regex::new(r"(?m)^\s*(?:template\s*<|using namespace |#\s*include\s*<c?[a-z_]+>)")
                .unwrap(),
        ),
        (
            Language::C,
            Regex::new(r"(?m)^\s*#\s*(?:include|ifndef)\b").unwrap(),
        ),
        (
            // `pub ` matters more than it looks: a library file declares almost
            // everything public, so a crate's own source opened with `pub fn`
            // on every definition and matched none of the bare forms. It fell
            // through the language table entirely and was claimed by the
            // listing rule — 15 KB of Rust routed to the listing sampler
            // instead of the code compressor.
            Language::Rust,
            Regex::new(r"(?m)^(?:pub(?:\([^)]*\))? )?(?:fn |struct |enum |trait |impl |use |mod )")
                .unwrap(),
        ),
        (
            Language::Java,
            Regex::new(r"(?m)^(?:public |private |class |package )").unwrap(),
        ),
        (
            Language::CSharp,
            Regex::new(r"(?m)^(?:namespace |public class |using )").unwrap(),
        ),
        // The weak C tier. Left as text these reached duplicate folding, and a
        // repeated `#endif` is structure, not redundancy: a real header came back
        // with `#endif [x37]` and its include guards merged.
        (
            Language::C,
            Regex::new(r"(?m)^#\s*(?:ifdef|define|endif|pragma)\b").unwrap(),
        ),
    ]
});

static FIELD: Lazy<Regex> = Lazy::new(|| Regex::new(r"\S+").unwrap());
const DELIMITED_RATIO: f32 = 0.6;
const ALIGNED_MIN_FIELDS: usize = 3;
const LISTING_UNIQUE_RATIO: f32 = 0.6;
/// How wide an all-decimal offset has to be before it reads as an address rather
/// than a line number: `nl`/`cat -n`/`awk` number source in 3-6 columns, while
/// `xxd` and `objdump` zero-pad to 8 or 16.
const ADDRESS_MIN_WIDTH: usize = 7;
/// A two-field row's tail, when the row is data rather than prose.
static PAIR_NUMBER: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[+-]?\d[\d.,]*(?:[KMGTPEi]*B|[KMGT]|%|m?s)?$").unwrap());
/// Mirrors the listing compressor's floor, for the same reason as the uniform
/// rule: claiming a shorter payload can only lose.
const PAIR_MIN_ROWS: usize = 50;

// ---------------------------------------------------------------------------
// shared line predicates
// ---------------------------------------------------------------------------

/// Whether `line` opens with a timestamp or a level word.
pub fn looks_like_log_line(line: &str) -> bool {
    LOG.is_match(line)
}

/// Whether `line` is a grep hit rather than a log entry.
///
/// A log line wins outright. Levels and locations coexist happily — `ERROR
/// src/app/main.py:42: connection refused` is both a level-prefixed log entry
/// and, to the search pattern, a `path:line:text` hit — and the clock guard
/// cannot separate them because there is no clock. Deciding it here means the
/// detector and the mixed segmenter cannot disagree about the same line, which
/// they previously could. The cost is a grep hit in a file named `ERROR.md`,
/// which routes to the log crusher instead: compressed differently, never
/// silently emptied.
pub fn looks_like_search_line(line: &str) -> bool {
    if looks_like_log_line(line) {
        return false;
    }
    match SEARCH.captures(line) {
        Some(caps) => !CLOCK_PATH.is_match(caps.name("path").map(|m| m.as_str()).unwrap_or("")),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// the chain
// ---------------------------------------------------------------------------

/// Classify `content`. First confident hit wins; see the module docs on order.
pub fn detect_content(content: &str) -> Detection {
    detect_content_with(content, true, true)
}

/// As [`detect_content`], with the gutter-aware step under a flag.
///
/// The flag exists because the recorded vectors were captured before this step
/// existed, and pinning it off there keeps them a check on everything else.
pub fn detect_content_with(content: &str, gutter_aware: bool, tabular_ratio: bool) -> Detection {
    let sample = char_prefix(content, SAMPLE_CHARS);
    let truncated = sample.len() < content.len();

    // Lift the line-number column first, because it defeats every rule below
    // it: they are regexes anchored at the start of a line, and a gutter puts
    // `    75\t` in front of every one. This used to sit in the *config* branch
    // alone, so it only ever rescued payloads that already looked like config.
    //
    // What that cost, measured: `cat -n` source -- which is what Claude Code's
    // `Read` returns -- was claimed by the tabular rule, because `N\tcontent`
    // is two columns. It then went to the listing sampler and had arbitrary
    // *rows dropped*, reporting 70.9% saved against 29.4% for the same file
    // unnumbered. A better ratio and the wrong kind of lossy: eliding a
    // function body behind a retrievable handle preserves the structure the
    // agent is about to reason about, and dropping every third line does not.
    //
    // Safe to run this early because the predicate is narrow -- strictly
    // increasing numbers over at least 80% of non-blank lines, separated by
    // `:`, `-`, `|`, tab or an arrow, none of which a CSV's comma matches --
    // and because `reattach` puts the numbers back on the lines that survived,
    // which is what makes lifting honest rather than a silent renumbering.
    if gutter_aware && let Some(gutter) = crate::gutter::split_line_gutter(content) {
        // One level, never more. The stripped body can itself open with
        // increasing numbers — `1:1:1:…x` strips one prefix per call — and
        // passing the flag through made the depth the line length: a frame and
        // a copy of the body per level, ending in a stack overflow, which is
        // an abort and not something the fail-open guard can catch.
        return detect_content_with(&gutter.body, false, tabular_ratio);
    }

    if let Some(found) = try_json(content, sample, truncated) {
        return found;
    }
    // The same test again, with the harness frame held out.
    //
    // Every other rule below is a ratio over lines, and a few extra lines only
    // nudge one. The JSON test is a *parse*: it does not degrade with a frame in
    // front of it, it fails outright, and `try_json` gives up on the first byte
    // because a payload that opens `Chunk ID:` does not open `[`. So a complete,
    // valid JSON array from any harness that stamps a frame — which is every one
    // of them — was classified as plain text. Measured on a live codex session,
    // a 29 KB array detected as `text`, and as `json_array` the moment the five
    // frame lines came off.
    //
    // Narrow on purpose. `enable_preamble_aware_detection` re-runs the *whole*
    // chain on the body and loses 0.30pp of corpus coverage doing it, because
    // reclassifying is not the same as compressing better. This moves only the
    // one rule that cannot be argued with.
    let (preamble, body) = split_harness_preamble(content);
    if !preamble.is_empty() && !body.is_empty() {
        let body_sample = char_prefix(body, SAMPLE_CHARS);
        if let Some(found) = try_json(body, body_sample, body_sample.len() < body.len()) {
            return found;
        }
    }
    if DIFF.is_match(sample) {
        return Detection::new(ContentType::GitDiff, 0.95);
    }
    if HTML.is_match(sample) && looks_like_html(sample) {
        return Detection::new(ContentType::Html, 0.95);
    }

    let lines = split_lines(sample);

    // Before everything that reads lines as rows or as a log. An instruction
    // stream is code whose order is its meaning: the listing sampler drops its
    // middle and the plain-text fold merges every `movss` into the first, and
    // either leaves an agent reversing a binary with nothing it can read. On a
    // measured run it paged a folded `objdump` through `sed -n` instead of
    // fetching it, 40 steps against 12 uncompressed. No grammar parses it, so
    // as source with no language it is declined and shipped whole.
    if looks_like_assembly(&lines) {
        let meta = DetectionMeta {
            assembly: true,
            ..Default::default()
        };
        return Detection::with_meta(ContentType::SourceCode, 0.8, meta);
    }
    // Disassembly inside something else — `objdump … ; … | sort | uniq -c` in
    // one call — is not the whole payload, but it is enough to say the payload
    // is not *one* table or listing either: claimed as one, it is sampled
    // through the instructions as readily as through the rows beside them. On
    // the replay corpus a MIPS function followed by an opcode count went from
    // 922 characters to 269 that way. As prose, the segmenter takes the rows it
    // recognises and leaves every instruction where it stood.
    if has_disassembly_run(&lines) {
        return Detection::new(ContentType::PlainText, 0.1);
    }

    let diagnostics = DIAGNOSTIC.find_iter(sample).count();
    if diagnostics >= 3 {
        return build(0.9, true, false);
    }
    if diagnostics >= 1 {
        // Three exists so a stray `foo.py:4: error:` quoted inside prose cannot
        // claim a payload, and it is the right floor while the diagnostic line is
        // the only evidence. A compiler that echoes the offending source and
        // points a caret at it corroborates itself, and two warnings out of one
        // gcc invocation are build output however few they are — a real
        // 2,334-character payload had exactly two and passed through at 0%.
        if echoed_line_count(&quoted_source_runs(&lines)) >= 2 {
            return build(0.85, true, false);
        }
    }

    let line_count = lines.len().max(1) as f32;

    let search_lines = lines.iter().filter(|l| looks_like_search_line(l)).count();
    let search_ratio = search_lines as f32 / line_count;
    if search_lines >= 3 && search_ratio >= SEARCH_RATIO {
        return Detection::new(ContentType::SearchResults, search_ratio.min(1.0));
    }

    let log_lines = LOG.find_iter(sample).count();
    if log_lines >= 5 && log_lines as f32 / line_count >= 0.6 {
        return build(0.85, false, false);
    }

    let build_lines = BUILD_LINE.find_iter(sample).count();
    if build_lines >= 5 && build_lines as f32 / line_count >= BUILD_RATIO {
        return build(0.8, false, true);
    }

    let table_lines = TABLE.find_iter(sample).count();
    let mostly_rows = !tabular_ratio || table_lines as f32 / line_count >= TABLE_RATIO;
    if (table_lines >= 3 && mostly_rows) || looks_delimited(sample) {
        return Detection::new(ContentType::Tabular, 0.8);
    }

    if CPP_INCLUDE.is_match(sample) {
        // Decided before the `class X {` heuristic and before the language table,
        // both of which hand a C++ translation unit to C#: the former picks C#
        // when the sample merely contains the word `using` or `namespace`, the
        // latter orders C# ahead of the C rule. `#include` is exclusive to C and
        // C++ — C# has `#if`/`#define`/`#region` but no `#include`, and Java has
        // no preprocessor — so it settles the question outright.
        let language = if CPP_ONLY.is_match(sample) {
            Language::Cpp
        } else {
            Language::C
        };
        return code(0.7, language);
    }
    if CLASS_BRACE.is_match(sample) {
        let language = if JS_ONLY.is_match(sample) && !JAVA_ONLY.is_match(sample) {
            Language::JavaScript
        } else if VAR_NS_USING.is_match(sample) {
            Language::CSharp
        } else {
            Language::Java
        };
        return code(0.8, language);
    }
    for (language, pattern) in CODE_TABLE.iter() {
        if pattern.is_match(sample) {
            let language = if *language == Language::Rust
                && !RUST_ONLY.is_match(sample)
                && C_DECLARATION.is_match(sample)
            {
                Language::C
            } else {
                *language
            };
            return code(0.7, language);
        }
    }

    let body_lines: Vec<&str> = lines.iter().copied().filter(|l| !is_blank(l)).collect();
    // After source code, never before: a file of similar declarations shares
    // prefixes too, and it belongs to the grammar-aware compressor. What reaches
    // here is machine-generated progress output, sampled verbatim for the same
    // reason a listing is — the varying tail is the entire content of the line.
    if looks_uniform_stream(&body_lines) {
        // …unless something in the stream went wrong. The sampler keeps a fixed
        // head and tail and scores nothing, so a crash two thirds of the way
        // through a training log is elided with the routine lines and the
        // marker gives no hint it is in there. That is the head/tail failure
        // mode the log path's scored selection exists to avoid, so hand it over
        // — it costs about a kilobyte on a payload of this shape.
        // Summaries are subtracted: `0 tests failed` carries error vocabulary
        // while reporting that there were none, and counting it diverted a
        // clean test log. A crash says `Segmentation fault`, not `0 failed`.
        let errors = body_lines
            .iter()
            .filter(|line| crate::logs::is_error_line(line) && !crate::logs::is_summary_line(line))
            .count();
        let error_signal =
            errors > 0 && (errors as f32 / body_lines.len() as f32) <= UNIFORM_ERROR_MAX_RATIO;
        let meta = DetectionMeta {
            uniform_stream: true,
            error_signal,
            ..Default::default()
        };
        return Detection::with_meta(ContentType::Listing, 0.8, meta);
    }
    // Last resort before prose: a listing claim is weak, so anything more
    // specific must get the chance to claim first.
    if looks_like_listing(&lines) {
        return Detection::new(ContentType::Listing, 0.75);
    }
    // After listing, not before: a `readelf` symbol table reads as YAML to the
    // config classifier (its header and its rows both match the mapping
    // pattern), and those rows are addressable data that must be sampled
    // verbatim rather than have their "comments" elided.
    if let Some(flavor) = config_flavor(sample) {
        // …and a line-number gutter reads as YAML for the same reason: `27:` is
        // a mapping key to this classifier, so `grep -n` over a C file is
        // "yaml" with 0.80 confidence. The config compressor then finds no
        // config and declines, and because routing already happened the gutter
        // lift never gets a turn either. Measured across seven Harbor runs: 33
        // payloads, 213 KB, returned whole.
        //
        // Classifying the *stripped* body puts it back on the route its content
        // deserves. One level only, and it cannot recurse: `split_line_gutter`
        // requires strictly increasing numbers, and the body it returns has
        // none left to strip.
        let meta = DetectionMeta {
            flavor: Some(flavor),
            ..Default::default()
        };
        return Detection::with_meta(ContentType::Config, 0.8, meta);
    }

    Detection::new(ContentType::PlainText, 0.1)
}

fn build(confidence: f32, diagnostics: bool, untimestamped: bool) -> Detection {
    let meta = DetectionMeta {
        diagnostics,
        untimestamped,
        ..Default::default()
    };
    Detection::with_meta(ContentType::BuildOutput, confidence, meta)
}

/// Where source code opens in `content`, as a byte offset, when something that
/// is not code comes first.
///
/// Agents read files with compound commands — `ls && cat a.py`, `find . ;
/// cat x` — and the listing in front makes the grammar fail on the first line,
/// so the whole payload ships at 0%. On the Claude Code replay corpus that was
/// the largest single loss: a 621-line interpreter behind 36 file names, sent
/// 30 times, compressed from 17,577 to 3,223 characters once the names were set
/// aside.
///
/// The opener is the first line any language signature matches, or a shebang
/// or a block comment. `None` when code opens on the first line, when nothing
/// opens it, or when the lead-in is more than half the payload — at that point
/// it is not a lead-in.
pub(crate) fn code_starts_at(content: &str) -> Option<usize> {
    let opens = |line: &str| {
        CODE_OPENER.is_match(line)
            || CLASS_BRACE.is_match(line)
            || CODE_TABLE.iter().any(|(_, pattern)| pattern.is_match(line))
    };
    let total = content.lines().count();
    let mut offset = 0;
    for (lines, line) in content.split_inclusive('\n').enumerate() {
        if opens(line.trim_end_matches(['\r', '\n'])) {
            return (lines > 0 && lines * 2 <= total).then_some(offset);
        }
        offset += line.len();
    }
    None
}

/// Which kind of file an opening line belongs to, for telling files apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileFamily {
    Python,
    CLike,
}

/// Lines only a Python file opens with. `class` needs its colon: C++ writes
/// `class Foo : public Bar {` and is not Python.
static PY_FILE_LINE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"^(?:"""|import \w|from [\w.]+ import |def \w+\(|class \w+(?:\([^)]*\))?:\s*$)"#)
        .unwrap()
});
/// Lines only a C-family file opens with.
static C_FILE_LINE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:#\s*(?:include|define)\b|/\*|typedef\s|static\s+\w|package [\w.]+;)").unwrap()
});
/// A file opener glued to the end of the previous file, which is what `cat`
/// produces when a file has no trailing newline: `print(risk)/*`,
/// `}"""`, `]import numpy`. Quotes are not closers here, so `'import os'` in a
/// string literal is not a join.
static GLUED_FILE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"[)\]};](?P<opener>/\*|"""|#!|#\s*include\b|import \w|from [\w.]+ import |def \w+\(|class \w)"#,
    )
    .unwrap()
});

fn file_family(line: &str) -> Option<FileFamily> {
    if line.starts_with("#!") {
        return line.contains("python").then_some(FileFamily::Python);
    }
    if PY_FILE_LINE.is_match(line) {
        Some(FileFamily::Python)
    } else if C_FILE_LINE.is_match(line) {
        Some(FileFamily::CLike)
    } else {
        None
    }
}

/// Byte offsets where one file of a `cat a.py b.c c.py` ends and the next
/// begins. Empty for a single file.
///
/// `cat` writes the files back to back with nothing between them, so the
/// joins have to be read off the content. Two kinds are found: an opener glued
/// to the previous file's last byte, and an opening line whose language family
/// differs from the file before it — the moment a Python file gives way to C.
/// Two Python files joined on a newline are deliberately not split: they
/// usually still parse as one, and splitting what parses costs nothing but
/// risk. A shebang always starts a file.
///
/// Measured on a Claude Code task that `cat`s five files — Python, C, Python,
/// Python, Python, three of them glued mid-line — and re-sends the result on
/// every turn: the C grammar parsed none of it and all 9,871 characters
/// shipped.
pub(crate) fn file_joins(content: &str) -> Vec<usize> {
    let mut joins = Vec::new();
    let mut family: Option<FileFamily> = None;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        if let Some(glued) = GLUED_FILE
            .captures(text)
            .and_then(|found| found.name("opener"))
        {
            // The text before the join stays with the file it ends.
            joins.push(offset + glued.start());
            family = file_family(glued.as_str()).or(family);
        } else if offset > 0 && text.starts_with("#!") {
            joins.push(offset);
            family = file_family(text);
        } else if let Some(this) = file_family(text) {
            if family.is_some_and(|current| current != this) && offset > 0 {
                joins.push(offset);
            }
            family = Some(this);
        }
        offset += line.len();
    }
    joins.dedup();
    joins
}

/// Whether one line is a machine instruction, after any cursor, address and
/// raw bytes in front of it.
pub(crate) fn is_instruction_line(line: &str) -> bool {
    let rest = &line[ASM_PREFIX.find(line).map_or(0, |m| m.end())..];
    let Some(caps) = ASM_INSTRUCTION.captures(rest) else {
        return false;
    };
    let operands = caps.get(2).map_or("", |m| m.as_str());
    (operands.is_empty() && ASM_NULLARY.contains(&&caps[1])) || ASM_OPERAND.is_match(operands)
}

/// A disassembler's function header, `0000000000401fd0 <vector_create>:`.
static ASM_FUNCTION: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\s*(?:0x)?[0-9a-f]{4,16} <[^>]+>:\s*$").unwrap());

/// Whether one line belongs to a disassembly: an instruction or a function
/// header. Labels and directives are left out on purpose: alone on a line,
/// `name:` is as likely YAML as assembler, and only the payload-wide test can
/// tell them apart.
pub(crate) fn is_disassembly_line(line: &str) -> bool {
    is_instruction_line(line) || ASM_FUNCTION.is_match(line)
}

/// Whether a payload holds a run of at least [`ASM_MIN_LINES`] consecutive
/// disassembly lines, most of them instructions (blank lines and `--`
/// separators do not break a run). A run of function headers alone is a
/// symbol listing, `grep '>:'` over a dump, and stays one.
fn has_disassembly_run(lines: &[&str]) -> bool {
    let (mut run, mut instructions) = (0, 0);
    for line in lines {
        if is_blank(line) || line.trim() == "--" {
            continue;
        }
        if is_disassembly_line(line) {
            run += 1;
            instructions += usize::from(is_instruction_line(line));
            if run >= ASM_MIN_LINES && instructions * 2 >= run {
                return true;
            }
        } else {
            (run, instructions) = (0, 0);
        }
    }
    false
}

/// Whether a payload is disassembly or assembler source.
fn looks_like_assembly(lines: &[&str]) -> bool {
    let body: Vec<&str> = lines.iter().copied().filter(|l| !is_blank(l)).collect();
    if body.len() < ASM_MIN_LINES {
        return false;
    }
    let mut instructions = 0;
    let mut framing = 0;
    for line in &body {
        if is_instruction_line(line) {
            instructions += 1;
        } else if ASM_FRAME.is_match(line) {
            framing += 1;
        }
    }
    let lines = body.len() as f32;
    instructions as f32 / lines >= ASM_INSTRUCTION_RATIO
        && (instructions + framing) as f32 / lines >= ASM_RATIO
}

fn code(confidence: f32, language: Language) -> Detection {
    let meta = DetectionMeta {
        language: Some(language),
        ..Default::default()
    };
    Detection::with_meta(ContentType::SourceCode, confidence, meta)
}

fn try_json(content: &str, sample: &str, truncated: bool) -> Option<Detection> {
    if !matches!(
        sample.trim_start().as_bytes().first(),
        Some(b'[') | Some(b'{')
    ) {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(sample) {
        let meta = DetectionMeta {
            item_count: Some(match &value {
                Value::Array(items) => items.len(),
                _ => 1,
            }),
            ..Default::default()
        };
        return Some(Detection::with_meta(ContentType::JsonArray, 1.0, meta));
    }
    let lines: Vec<&str> = split_lines(sample)
        .into_iter()
        .filter(|l| !is_blank(l))
        .collect();
    if lines.len() > 1
        && lines
            .iter()
            .all(|l| serde_json::from_str::<Value>(l).is_ok())
    {
        let meta = DetectionMeta {
            concatenated_json: true,
            item_count: Some(lines.len()),
            ..Default::default()
        };
        return Some(Detection::with_meta(ContentType::JsonArray, 0.9, meta));
    }
    // A compact document larger than the sample window cannot parse from a
    // prefix, so the failure above says nothing about its validity — and it used
    // to drop such payloads all the way through to plain text and compress them
    // 0%, on exactly the biggest tool results. Match brackets instead of parsing
    // megabytes here; the crusher does the authoritative parse and hands the
    // content back untouched if it really is malformed.
    if truncated
        && matches!(
            content.trim_end().chars().next_back(),
            Some(']') | Some('}')
        )
    {
        let meta = DetectionMeta {
            sample_truncated: true,
            ..Default::default()
        };
        return Some(Detection::with_meta(ContentType::JsonArray, 0.6, meta));
    }
    None
}

/// Whether a tag match is structure or just a mention inside code.
fn looks_like_html(sample: &str) -> bool {
    if HTML_ROOT.is_match(sample) {
        return true;
    }
    let lines: Vec<&str> = split_lines(sample)
        .into_iter()
        .filter(|l| !is_blank(l))
        .collect();
    if lines.is_empty() {
        return false;
    }
    let tagged = lines.iter().filter(|l| HTML_TAG_LINE.is_match(l)).count();
    tagged as f32 / lines.len() as f32 >= HTML_RATIO
}

/// CSV/TSV: most sampled lines must share the first line's field count.
///
/// Three matching lines anywhere used to be enough, so a prose task prompt whose
/// first line happened to hold two commas — with about 23% of lines matching —
/// was called tabular for the whole message. Requiring a majority keeps real
/// delimited data (nearly 100% consistent) while leaving prose alone; an
/// embedded CSV block is picked up by the mixed segmenter instead.
fn looks_delimited(content: &str) -> bool {
    let lines: Vec<&str> = split_lines(content)
        .into_iter()
        .take(100)
        .filter(|l| !is_blank(l))
        .collect();
    if lines.len() < 3 {
        return false;
    }
    let delimiter = if lines[0].contains('\t') { '\t' } else { ',' };
    let columns = field_separators(lines[0], delimiter);
    if columns < 1 {
        return false;
    }
    let matching = lines
        .iter()
        .filter(|l| field_separators(l, delimiter) == columns)
        .count();
    matching >= 3 && matching as f32 / lines.len() as f32 >= DELIMITED_RATIO
}

/// Delimiters that actually separate fields: outside quotes, and outside any
/// bracket pair.
///
/// Counting every delimiter made the rule claim source code. An argument list
/// has a fixed arity, so `step_11 = compute(entries, 11, offset=154)` repeated
/// down a file is perfectly consistent in comma count — 91 of 100 lines
/// matching — and the payload was called `tabular` and handed to a compressor
/// that declines it. Measured on a live codex result: the half of a Python file
/// after a truncation marker declined at 0.00% for exactly this reason, where
/// the code compressor takes 91% of the other half.
///
/// A comma inside `(…)` is an argument separator, not a column separator. A
/// real row keeps its delimiters at depth zero, and a field that contains a
/// bracket keeps it balanced, so this leaves genuine data alone — including the
/// quoted fields the CSV dialect allows to contain the delimiter itself.
fn field_separators(line: &str, delimiter: char) -> usize {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut count = 0usize;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            c if c == delimiter && depth == 0 => count += 1,
            _ => {}
        }
    }
    count
}

fn shared_prefix(left: &str, right: &str) -> usize {
    left.chars()
        .zip(right.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum()
}

/// Whether most consecutive lines are one template with a varying tail.
fn looks_uniform_stream(lines: &[&str]) -> bool {
    if lines.len() < UNIFORM_MIN_LINES {
        return false;
    }
    let grep_hits = lines.iter().filter(|l| PATHLESS_GREP.is_match(l)).count();
    if grep_hits as f32 / lines.len() as f32 >= PATHLESS_GREP_RATIO {
        return false;
    }
    let mut uniform = 0usize;
    for pair in lines.windows(2) {
        let (previous, line) = (pair[0], pair[1]);
        // measured against the PREVIOUS line rather than the whole payload:
        // these streams walk through a namespace, so the global common prefix
        // collapses to almost nothing while each neighbouring pair still shares
        // most of its text
        let shared = shared_prefix(previous, line);
        if chars_len(&line[..shared]) < UNIFORM_PREFIX_MIN {
            continue;
        }
        if line[..shared].trim().chars().count() < UNIFORM_PREFIX_MIN_VISIBLE {
            continue;
        }
        if chars_len(&line[shared..]) < UNIFORM_MIN_SUFFIX {
            continue;
        }
        // Repeating sentence openings can also meet the prefix threshold.
        // Apply the same evidence test as aligned multi-column rows.
        if line.split_whitespace().nth(2).is_some() && !row_is_record(line) {
            continue;
        }
        uniform += 1;
    }
    uniform as f32 / (lines.len() - 1) as f32 >= UNIFORM_RATIO
}

/// A listing: bare path/name entries, or whitespace-aligned columns.
fn looks_like_listing(all_lines: &[&str]) -> bool {
    let lines: Vec<&str> = all_lines.iter().copied().filter(|l| !is_blank(l)).collect();
    if lines.len() < 5 {
        return false;
    }
    // A listing is DISTINCT entries — that is what makes each line payload. A
    // block of repeated lines is not a listing whatever its shape, and duplicate
    // folding serves it far better than sampling would.
    let distinct: std::collections::HashSet<&&str> = lines.iter().collect();
    if (distinct.len() as f32 / lines.len() as f32) < LISTING_UNIQUE_RATIO {
        return false;
    }
    let entries = lines.iter().filter(|l| LISTING_LINE.is_match(l)).count();
    if entries >= 5 && entries as f32 / lines.len() as f32 >= LISTING_RATIO {
        return true;
    }
    let offset_rows: Vec<&&str> = lines.iter().filter(|l| OFFSET_ROW.is_match(l)).collect();
    if offset_rows.len() >= 5
        && offset_rows.len() as f32 / lines.len() as f32 >= LISTING_RATIO
        && offsets_are_addresses(&offset_rows)
    {
        return true;
    }
    looks_aligned(&lines) || looks_aligned_pairs(&lines)
}

/// Whether offset-prefixed rows are a machine dump rather than numbered text.
///
/// `nl`, `cat -n`, `awk NR>=x` and `grep -n` produce the same `digits:` shape
/// over source code, and sampling those drops the very lines an agent asked for
/// by range: on a real run five payloads lost 31-89 lines of C at 74-88%
/// "savings", so each read had to be repeated. Addresses are hexadecimal, so
/// across dozens of rows they sweep through `a-f`; failing that they are
/// zero-padded wide. Decimal line numbers are neither.
fn offsets_are_addresses(rows: &[&&str]) -> bool {
    let mut widths = Vec::new();
    for row in rows {
        let digits: String = row
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if digits.is_empty() {
            continue;
        }
        if digits.chars().any(|c| ('a'..='f').contains(&c)) {
            return true;
        }
        widths.push(digits.len());
    }
    !widths.is_empty() && widths.iter().min().copied().unwrap_or(0) >= ADDRESS_MIN_WIDTH
}

/// Whether most lines share at least three field start offsets — real column
/// alignment. A paragraph's words start at arbitrary offsets, whereas columns
/// repeat the same ones, so requiring shared *offsets* (not merely a matching
/// field count) keeps uniform prose and indented code out.
///
/// Shared offsets alone are not enough, though: text wrapped into fixed-width
/// blocks has them too, perfectly. A GenBank record's `ORIGIN` section is six
/// ten-letter words per line behind a position counter, and it was claimed
/// here and sampled — 89 of its lines dropped from a 98-line file. On a
/// Harbor run the model fetched that fragment back in every one of the three
/// trials that read it, once in full, so the elision bought an extra upstream
/// round and saved nothing. Rows of a listing are records, so most of them
/// also have to carry a field that only a record has: see [`row_is_record`].
fn looks_aligned(lines: &[&str]) -> bool {
    let sample = &lines[..lines.len().min(100)];
    let mut offsets: std::collections::HashMap<usize, usize> = Default::default();
    let mut widths: std::collections::HashMap<usize, usize> = Default::default();
    let mut columnar = 0usize;
    let mut records = 0usize;
    for line in sample {
        let starts: Vec<usize> = FIELD.find_iter(line).map(|m| m.start()).collect();
        if starts.len() < ALIGNED_MIN_FIELDS {
            continue;
        }
        columnar += 1;
        if row_is_record(line) {
            records += 1;
        }
        *widths.entry(starts.len()).or_default() += 1;
        for start in starts {
            *offsets.entry(start).or_default() += 1;
        }
    }
    if columnar == 0 || (columnar as f32 / sample.len() as f32) < LISTING_RATIO {
        return false;
    }
    if (records as f32 / columnar as f32) < LISTING_RATIO {
        return false;
    }
    // one field count must dominate: `ls -l` rows all have the same shape, while
    // a paragraph's lines each hold a different number of words
    let dominant = widths.values().max().copied().unwrap_or(0);
    if (dominant as f32 / columnar as f32) < LISTING_RATIO {
        return false;
    }
    let threshold = columnar as f32 * LISTING_RATIO;
    offsets.values().filter(|&&c| c as f32 >= threshold).count() >= ALIGNED_MIN_FIELDS
}

/// Whether a columnar row carries a field that says it is a record rather than
/// a line of wrapped text: one holding a digit or the punctuation names, paths,
/// sizes, dates, permissions and addresses are built from (`/ . _ - @ ~ = :`).
///
/// `ls -l`, `ps`, `df`, `nm` and every table of quantities pass on almost every
/// row. Wrapped words do not — sequence data, prose, a word list — with two
/// allowances so they cannot pass by accident: a leading all-digit field is a
/// position counter or line gutter and says nothing about what follows it (the
/// GenBank `ORIGIN` row has one), and sentence punctuation at a word's end is
/// not a separator inside a name.
fn row_is_record(line: &str) -> bool {
    let mut fields = line.split_whitespace().peekable();
    if fields
        .peek()
        .is_some_and(|f| f.bytes().all(|b| b.is_ascii_digit()))
    {
        fields.next();
    }
    fields.any(|field| {
        let field = field.trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
        // A hyphen inside ordinary words is weak evidence. Keep permissions,
        // options and names with digits or other separators as record signals.
        if field.contains('-')
            && field
                .split('-')
                .all(|part| !part.is_empty() && part.chars().all(char::is_alphabetic))
        {
            return false;
        }
        field
            .bytes()
            .any(|b| b.is_ascii_digit() || b"/._-@~=:".contains(&b))
    })
}

fn pair_tail_is_data(field: &str) -> bool {
    LISTING_LINE.is_match(field) || PAIR_NUMBER.is_match(field)
}

/// Two-field data rows: `wc -l *`, `du -sh */`, `sort | uniq -c`.
///
/// Consulted only after `looks_aligned` declines, and deliberately *not* folded
/// into it by lowering the minimum field count. That shortcut looks equivalent
/// and is not: counting two-field rows as columnar changes the dominant
/// field-count vote inside `looks_aligned`, so payloads that are already clean
/// three-field listings stop qualifying. Measured on the corpus that dropped 13
/// of them out of `listing` (95% saved) and into `text` (8%) — one went from 611
/// to 23,895 characters.
///
/// Two fields is also the shape of ordinary prose, so the shared-offset evidence
/// that carries three-field rows is not enough on its own here: the tail has to
/// say the row is data — a name, a path, or a quantity.
fn looks_aligned_pairs(lines: &[&str]) -> bool {
    let sample = &lines[..lines.len().min(100)];
    let mut pairs = 0usize;
    let mut offsets: std::collections::HashMap<usize, usize> = Default::default();
    for line in sample {
        let starts: Vec<usize> = FIELD.find_iter(line).map(|m| m.start()).collect();
        if starts.len() != 2 {
            continue;
        }
        let last = line.split_whitespace().next_back().unwrap_or("");
        if !pair_tail_is_data(last) {
            continue;
        }
        pairs += 1;
        for start in starts {
            *offsets.entry(start).or_default() += 1;
        }
    }
    if pairs < PAIR_MIN_ROWS || (pairs as f32 / sample.len() as f32) < LISTING_RATIO {
        return false;
    }
    let threshold = pairs as f32 * LISTING_RATIO;
    offsets.values().any(|&c| c as f32 >= threshold)
}

// ---------------------------------------------------------------------------
// routing
// ---------------------------------------------------------------------------

/// Detection with the size gate applied: below `min_compress_chars` the engine's
/// answer is "leave it alone", and nothing downstream should have to re-ask.
pub fn detect_result(content: &str, _role: &str, opts: &EngineOptions) -> Detection {
    if chars_len(content) < opts.min_compress_chars {
        let meta = DetectionMeta {
            skipped_size: true,
            ..Default::default()
        };
        return Detection::with_meta(ContentType::PlainText, 0.0, meta);
    }
    // The size gate is deliberately applied to the whole payload while the
    // classification looks only at the body: the question "is this worth
    // touching" is about what the caller is paying for, and the question "what
    // is this" is about the output the command produced.
    let gutter_aware = opts.enable_gutter_aware_detection;
    let tabular_ratio = opts.enable_tabular_ratio;
    if opts.enable_preamble_aware_detection {
        let (preamble, body) = crate::preamble::split_harness_preamble(content);
        if !preamble.is_empty() && !body.is_empty() {
            return detect_content_with(body, gutter_aware, tabular_ratio);
        }
    }
    detect_content_with(content, gutter_aware, tabular_ratio)
}

/// Which compressor a detected type routes to, honouring the enable flags.
pub fn strategy_for(detection: &Detection, opts: &EngineOptions) -> Strategy {
    match detection.content_type {
        ContentType::JsonArray if opts.enable_smart_crusher => Strategy::SmartCrusher,
        ContentType::SearchResults if opts.enable_search_compressor => Strategy::Search,
        ContentType::BuildOutput if opts.enable_log_compressor => Strategy::Log,
        ContentType::GitDiff if opts.enable_diff_compressor => Strategy::Diff,
        ContentType::Tabular if opts.enable_tabular_compressor => Strategy::Tabular,
        // before the sampler, and only for a uniform stream that carries error
        // signal: the type is still a listing, but the compressor that can see
        // the error has to be the one that gets it
        ContentType::Listing if detection.meta.error_signal && opts.enable_log_compressor => {
            Strategy::Log
        }
        ContentType::Listing if opts.enable_listing_compressor => Strategy::Listing,
        ContentType::SourceCode if opts.enable_code_aware => Strategy::CodeAware,
        ContentType::Config if opts.enable_config_compressor => Strategy::Config,
        // No HTML parser: generated markup repeats one element with a number
        // changed, which the log fold already handles. See the option's docs
        // for what that does and does not claim.
        ContentType::Html if opts.enable_html_compressor => Strategy::Log,
        _ => Strategy::Passthrough,
    }
}

#[cfg(test)]
mod tests {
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
        let java =
            format!("package vm;\n\npublic class Machine {{\n  private int pc;\n{methods}}}\n");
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
        let python =
            "import math\n\ndef risk(w):\n    return math.sqrt(sum(w))\n\nprint(risk([1]))";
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
}
