//! Offset-preserving compression of the structured spans inside a mixed body.
//!
//! An agent message is rarely one clean payload. It is a paragraph of
//! explanation, a fenced config, another paragraph, a JSON response, a shell
//! transcript. Handing the whole thing to the compressor its dominant type
//! selects makes everything else collateral damage: a diff embedded in prose
//! routed to `crush_diff`, which returned the diff and silently dropped every
//! surrounding sentence.
//!
//! So nothing here rewrites the body. It locates spans, asks the matching
//! compressor about each one, and splices the answers back in by byte offset.
//! **Every byte outside a recognised span comes through untouched** — blank
//! lines and the trailing newline included, which a rebuild-by-joining-lines
//! quietly eats: a mutation with no marker to account for it.
//!
//! Three stages run in order — fences, then embedded JSON, then plain sections
//! — and the first that produces any replacement is the answer. A body whose
//! fences compressed is not then re-scanned for loose JSON inside them.
//! Afterwards, opaque lines can be clipped within original log/search spans;
//! this pass never flattens or reclassifies the combined output.

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use crate::code::crush_code;
use crate::configs::crush_config;
use crate::crusher::crush_json;
use crate::detect::{detect_content, looks_like_log_line, looks_like_search_line};
use crate::diff::crush_diff;
use crate::listing::crush_listing;
use crate::logs::crush_log;
use crate::options::EngineOptions;
use crate::refs::{Mark, RefCollector};
use crate::search::crush_search;
use crate::tabular::crush_tabular;
use crate::text::{chars_len, is_blank, split_lines, split_lines_keepends};
use crate::types::{ContentType, Context, Kind, Language};

static FENCE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?ms)^(?P<open>```(?P<language>[A-Za-z0-9_+-]*)[^\n]*\n)(?P<body>.*?)(?P<close>^```\s*$)",
    )
    .unwrap()
});

/// A delimited row: at least three comma- or tab-separated fields, none of them
/// carrying whitespace. Deliberately narrow — prose with a comma in it must not
/// read as a CSV row.
static DELIMITED_LINE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[^\s,\t]+(?:[,\t][^\s,\t]*){2,}$").unwrap());
/// A bare path or name entry. A run of these inside compound shell output — an
/// `ls` or `find` result between `--- section ---` headers — is a listing.
static LISTING_LINE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^/?[\w.@+~-]+(?:/[\w.@+~-]+)*/?$").unwrap());
/// A machine-dump row (objdump, readelf, xxd, `strings -tx`): a hex offset at
/// the start of the line. Compound dumps interleave these runs with header
/// lines, so without a kind of their own nothing segments and the whole field is
/// blind-clipped.
static OFFSET_ROW: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*[0-9a-f]{3,16}:?\s").unwrap());
/// The row's final field names something: it carries a dot or a slash and no
/// code punctuation, which is what separates `… 2025-07-03_api.log` from
/// `… input + 0;`.
static NAMED_TAIL: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?:^|\s)[\w@+~-]*[./][\w.@+~/-]*$").unwrap());
/// `<count>` and `{value}` cells mark a template the caller wants emitted
/// verbatim.
static PLACEHOLDER: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)<[a-z_]+>|\{[a-z_]+\}").unwrap());
/// An INI or TOML section header alone on its line.
static CONFIG_SECTION: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\s*\[[A-Za-z_][\w.:-]*\]\s*$").unwrap());
/// A settings assignment: an unindented lower-case dotted key, then `:` or `=`.
///
/// Narrow on purpose, in three ways that each exclude a real false positive
/// seen while building this. The key may not be indented, which keeps the body
/// of a function out. It may not be capitalised, which keeps `Note: this
/// matters` prose and Python's `CONSTANT = 1` out. And it may not contain a
/// space, which keeps an English sentence with a colon in it out.
static CONFIG_ASSIGN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z][a-z0-9_.-]*\s*[:=](?:\s|$)").unwrap());

/// How many assignments stand in for a section header.
///
/// A region qualifies on one `[header]`, because nothing but configuration
/// writes those. Without one it needs a crowd: a handful of `key = value` lines
/// is what the top of many source files looks like, and reading those as
/// configuration would hand the segmenter a payload the code compressor
/// understands far better.
const CONFIG_MIN_ASSIGNMENTS: usize = 8;

const MIN_SECTION_LINES: usize = 5;
const ALIGNED_MIN_FIELDS: usize = 3;
const LISTING_UNIQUE_RATIO: f64 = 0.6;
const PLACEHOLDER_RATIO: f64 = 0.3;
/// Bound on JSON decode attempts, so brace-heavy prose cannot turn the scan
/// quadratic. A failed decode is cheap, but it is not free.
const MAX_JSON_SCAN_ATTEMPTS: usize = 256;

/// Whether `content` holds a structured span with something else around it.
///
/// A body that is *entirely* one JSON document or one log is not mixed: the
/// whole-message route compresses it better and without a second scan.
pub fn has_mixed_content(content: &str, opts: &EngineOptions) -> bool {
    if is_a_numbered_read(content) {
        return false;
    }
    if FENCE.is_match(content) {
        return true;
    }
    for (start, end) in json_spans(content, opts.min_nested_chars) {
        if !is_blank(&content[..start]) || !is_blank(&content[end..]) {
            return true;
        }
    }
    for (start, end, _) in plain_sections(content, opts) {
        if !is_blank(&content[..start]) || !is_blank(&content[end..]) {
            return true;
        }
    }
    false
}

/// Whether `content` is a file read through a line-number gutter — `cat -n`,
/// `nl`, Claude Code's `Read`.
///
/// The segmenter is not for these. Its dump-row rule reads a decimal gutter as
/// offsets, so a numbered file is one long listing to it and has rows dropped:
/// sixty Rust functions came back with seven signatures, and a README the
/// agent had just opened lost 1,831 of its lines. The agent asked for those
/// lines by number. Whole-message routing lifts the gutter, compresses the body
/// as what it is, and puts the numbers back (§7.12).
fn is_a_numbered_read(content: &str) -> bool {
    crate::gutter::split_line_gutter(content).is_some()
}

/// Compress only the structured spans of `content`.
///
/// Returns the rewritten body and the sorted distinct kinds actually shrunk, so
/// analytics can unfold one `mixed` message into the real types it contained
/// (`[diff, json, log]` rather than the opaque `mixed`). `None` means nothing
/// was compressed and the caller keeps the payload byte for byte.
pub fn crush_mixed(
    content: &str,
    opts: &EngineOptions,
    ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<(String, Vec<Kind>)> {
    // Checked here as well as in `has_mixed_content`: a JSON string field
    // reaches this directly, and a numbered read inside one is still a read.
    if is_a_numbered_read(content) {
        return None;
    }
    let entry = refs.mark();
    let mut rewrite = Rewrite::default();

    for caps in FENCE.captures_iter(content) {
        let body_match = caps
            .name("body")
            .expect("the pattern always captures a body");
        let body = body_match.as_str();
        let language = caps
            .name("language")
            .map(|m| m.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mark = refs.mark();
        let (compressed, kind) = match language.as_str() {
            "py" | "python" => (
                crush_code(body, opts, ctx, refs, Some(Language::Python)),
                Some(Kind::SourceCode),
            ),
            "yaml" | "yml" | "toml" | "ini" => {
                (crush_config(body, opts, ctx, refs), Some(Kind::Config))
            }
            // An info string we have no mapping for says nothing reliable about
            // the body, so the body is detected on its own terms. The fence
            // itself is never normalized: only the span between the two ``` runs
            // is ever replaced.
            _ => crush_section(body, opts, ctx, refs),
        };
        rewrite.record(body_match.range(), body, compressed, kind, refs, mark);
    }

    if rewrite.is_empty() {
        for (start, end) in json_spans(content, opts.min_nested_chars) {
            let body = &content[start..end];
            let mark = refs.mark();
            let compressed = crush_json(body, opts, ctx, refs);
            rewrite.record(start..end, body, compressed, Some(Kind::Json), refs, mark);
        }
    }

    if rewrite.is_empty() {
        // A configuration span inside a body the detector *already* calls
        // configuration is not a second reading of the payload — it is the same
        // compressor, run on slightly fewer bytes. Fifteen recorded payloads
        // are a harness frame (`Chunk ID:`, `Wall time:`, `Output:`) wrapping a
        // `.cfg`: whole-message routing has always handled those, and letting
        // the segmenter claim them changed nothing but the name in the
        // analytics. Computed once, and only for a body that has such a span.
        let mut whole_is_config: Option<bool> = None;
        for (start, end, kind) in plain_sections(content, opts) {
            if kind == LineKind::Config
                && *whole_is_config.get_or_insert_with(|| {
                    detect_content(content).content_type == ContentType::Config
                })
            {
                continue;
            }
            let body = &content[start..end];
            let mark = refs.mark();
            let (compressed, applied) = crush_section_as(kind, body, opts, ctx, refs);
            rewrite.record(start..end, body, compressed, applied, refs, mark);
        }
    }

    clip_typed_spans(content, opts, refs, &mut rewrite);

    if rewrite.is_empty() {
        refs.rollback(entry);
        return None;
    }

    let out = rewrite.apply(content);
    if chars_len(&out) >= chars_len(content) {
        refs.rollback(entry);
        return None;
    }
    Some((out, rewrite.kinds()))
}

/// The spans accepted so far, and the kinds they were accepted as.
#[derive(Default)]
struct Rewrite {
    replacements: Vec<(usize, usize, String)>,
    applied: BTreeSet<Kind>,
}

impl Rewrite {
    fn is_empty(&self) -> bool {
        self.replacements.is_empty()
    }

    /// Accept `compressed` for `span` when it is genuinely shorter, and
    /// otherwise undo whatever its compressor stashed on the way there.
    ///
    /// The rollback has to be per span. A rejected span keeps its original
    /// bytes, so the fragments behind it have no marker pointing at them, and
    /// the caller's whole-message rollback cannot clean that up: it fires only
    /// when *no* span shrank, and here another span may have.
    fn record(
        &mut self,
        span: Range<usize>,
        body: &str,
        compressed: Option<String>,
        kind: Option<Kind>,
        refs: &mut RefCollector,
        mark: Mark,
    ) {
        // A span that ends its line must still end it once replaced. A fenced
        // block's body runs up to and including the newline before the closing
        // fence, and most compressors return text with no trailing newline:
        // spliced in as it was, the fence landed on the end of the body's last
        // line, where it closes nothing.
        let compressed = compressed.map(|mut out| {
            if body.ends_with('\n') && !out.ends_with('\n') {
                out.push('\n');
            }
            out
        });
        match compressed {
            Some(out) if chars_len(&out) < chars_len(body) => {
                self.replacements.push((span.start, span.end, out));
                if let Some(kind) = kind {
                    self.applied.insert(kind);
                }
            }
            _ => refs.rollback(mark),
        }
    }

    /// Splice every accepted span into a copy of `content`.
    ///
    /// Descending order, so each splice leaves the offsets of the ones still to
    /// come exactly where they were measured.
    fn apply(&self, content: &str) -> String {
        let mut out = content.to_string();
        for (start, end, replacement) in self.replacements.iter().rev() {
            out.replace_range(*start..*end, replacement);
        }
        out
    }

    /// The analytics vocabulary, in a stable alphabetical order.
    fn kinds(self) -> Vec<Kind> {
        let mut kinds: Vec<Kind> = self.applied.into_iter().collect();
        kinds.sort_by_key(|kind| kind.as_str());
        kinds
    }

    /// Clip only a known log/search span, using its already-compressed output
    /// when present. Original offsets remain authoritative: overlapping JSON
    /// or other structured rewrites must never be reinterpreted as text.
    fn clip(
        &mut self,
        span: Range<usize>,
        content: &str,
        kind: Kind,
        opts: &EngineOptions,
        refs: &mut RefCollector,
    ) {
        let existing = self
            .replacements
            .iter()
            .position(|(start, end, _)| *start == span.start && *end == span.end);
        if existing.is_none()
            && self
                .replacements
                .iter()
                .any(|(start, end, _)| *start < span.end && span.start < *end)
        {
            return;
        }
        let body = existing
            .map(|i| self.replacements[i].2.as_str())
            .unwrap_or(&content[span.clone()]);
        refs.set_kind(kind);
        let clipped = crate::pipeline::clip_after_win(body.to_string(), kind, opts, refs);
        if clipped == body {
            return;
        }
        match existing {
            Some(i) => self.replacements[i].2 = clipped,
            None => self.replacements.push((span.start, span.end, clipped)),
        }
        self.applied.insert(kind);
    }
}

/// A second, span-scoped pass can clip logs/search even when an unrelated
/// fence or JSON value won the normal segmentation stage. Never scan inside
/// fences or complete JSON values as plain sections, including structures
/// whose own compressor declined them.
fn clip_typed_spans(
    content: &str,
    opts: &EngineOptions,
    refs: &mut RefCollector,
    rewrite: &mut Rewrite,
) {
    if opts.mode == crate::types::Mode::Lossless || opts.max_line_chars == 0 {
        return;
    }
    let mut protected = Vec::new();
    for fence in clipping_fences(content) {
        protected.push(fence.span);
        let Some(body) = fence.body else { continue };
        let language = fence.language.to_ascii_lowercase();
        // A declared programming/data language is not terminal output even
        // when a string literal contains lines resembling grep or a log.
        if !matches!(
            language.as_str(),
            "" | "text"
                | "plaintext"
                | "log"
                | "logs"
                | "console"
                | "output"
                | "search"
                | "grep"
                | "rg"
        ) {
            continue;
        }
        let kind = match detect_content(&content[body.clone()]).content_type {
            ContentType::BuildOutput => Kind::Log,
            ContentType::SearchResults => Kind::Search,
            _ => continue,
        };
        rewrite.clip(body, content, kind, opts, refs);
    }
    protected.extend(
        json_spans(content, 0)
            .into_iter()
            .map(|(start, end)| start..end),
    );
    for (start, end, kind) in plain_sections(content, opts) {
        let kind = match kind {
            LineKind::Build => Kind::Log,
            LineKind::Search => Kind::Search,
            _ => continue,
        };
        if protected
            .iter()
            .any(|span| span.start < end && start < span.end)
        {
            continue;
        }
        rewrite.clip(start..end, content, kind, opts, refs);
    }
    rewrite.replacements.sort_by_key(|(start, _, _)| *start);
}

struct ClippingFence<'a> {
    span: Range<usize>,
    body: Option<Range<usize>>,
    language: &'a str,
}

/// Protect tilde, longer, indented, and unfinished fences as well as the
/// triple-backtick form the normal segmenter understands. A shorter fence
/// inside a longer one is content, not a new output block.
fn clipping_fences(content: &str) -> Vec<ClippingFence<'_>> {
    let mut fences = Vec::new();
    let mut open: Option<(usize, usize, u8, usize, &str)> = None;
    let mut offset = 0;
    for line in split_lines_keepends(content) {
        let trimmed = line.trim_start();
        let marker = trimmed.as_bytes().first().copied().unwrap_or(0);
        let width = trimmed.bytes().take_while(|b| *b == marker).count();
        if matches!(marker, b'`' | b'~') && width >= 3 {
            let rest = trimmed[width..].trim();
            match open {
                Some((start, body_start, opening, length, language))
                    if marker == opening && width >= length && rest.is_empty() =>
                {
                    fences.push(ClippingFence {
                        span: start..offset + line.len(),
                        body: Some(body_start..offset),
                        language,
                    });
                    open = None;
                }
                None => {
                    open = Some((
                        offset,
                        offset + line.len(),
                        marker,
                        width,
                        rest.split_whitespace().next().unwrap_or(""),
                    ));
                }
                _ => {}
            }
        }
        offset += line.len();
    }
    if let Some((start, _, _, _, language)) = open {
        fences.push(ClippingFence {
            span: start..content.len(),
            body: None,
            language,
        });
    }
    fences
}

// ---------------------------------------------------------------------------
// routing
// ---------------------------------------------------------------------------

/// Route a fenced body by what it *is*, not by what its fence claims.
///
/// `None` for the kind means the content has no compressor here — HTML, a
/// listing, free text — and is left byte for byte.
fn crush_section(
    body: &str,
    opts: &EngineOptions,
    ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> (Option<String>, Option<Kind>) {
    let detection = detect_content(body);
    let kind = Some(detection.content_type.kind());
    match detection.content_type {
        ContentType::JsonArray => (crush_json(body, opts, ctx, refs), kind),
        ContentType::SearchResults => (crush_search(body, opts, ctx, refs), kind),
        ContentType::BuildOutput => (
            crush_log(body, opts, ctx, refs, crate::logs::build_identity(opts)),
            kind,
        ),
        ContentType::GitDiff => (crush_diff(body, opts, ctx, refs), kind),
        ContentType::Tabular => (crush_tabular(body, opts, ctx, refs), kind),
        ContentType::Config => (crush_config(body, opts, ctx, refs), kind),
        ContentType::SourceCode => (
            crush_code(body, opts, ctx, refs, detection.meta.language),
            kind,
        ),
        // Listing is absent on purpose: a *fenced* block the detector reads as
        // a listing is left alone. Only the section path below samples listings,
        // and only behind `worth_sampling`.
        ContentType::Listing | ContentType::Html | ContentType::PlainText => (None, None),
    }
}

/// Compress a plain (unfenced) section whose kind the segmenter already knows.
fn crush_section_as(
    kind: LineKind,
    body: &str,
    opts: &EngineOptions,
    ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> (Option<String>, Option<Kind>) {
    match kind {
        LineKind::Search => (crush_search(body, opts, ctx, refs), Some(Kind::Search)),
        LineKind::Build => (
            crush_log(body, opts, ctx, refs, crate::logs::build_identity(opts)),
            Some(Kind::Log),
        ),
        LineKind::Diff => (crush_diff(body, opts, ctx, refs), Some(Kind::Diff)),
        LineKind::Config => (crush_config(body, opts, ctx, refs), Some(Kind::Config)),
        LineKind::Tabular | LineKind::Listing if !worth_sampling(body, opts) => (None, None),
        LineKind::Tabular => (crush_tabular(body, opts, ctx, refs), Some(Kind::Tabular)),
        LineKind::Listing => (crush_listing(body, opts, ctx, refs), Some(Kind::Listing)),
    }
}

/// Whether dropping rows from this section can be justified.
///
/// Sampling is the one destructive thing the segmenter does to an *embedded*
/// span, and two shapes must never suffer it:
///
/// * a **specification** — a delimited block inside an instruction, marked by
///   `<placeholder>` or `{placeholder}` cells. On one benchmark run a task
///   prompt's 15-row CSV template lost 11 rows, the agent had to guess the
///   period definitions, and the trial failed with correct structure and wrong
///   counts. The prize for that risk was 245 characters.
/// * a **short block**, where there is little redundancy to exploit anyway:
///   sampling 15 rows down to a 10-row budget saves 5 lines. Requiring several
///   times the budget means we only cut where cutting pays.
fn worth_sampling(body: &str, opts: &EngineOptions) -> bool {
    let lines: Vec<&str> = split_lines(body)
        .into_iter()
        .filter(|line| !is_blank(line))
        .collect();
    if lines.len() < MIN_SECTION_LINES.max(3 * opts.max_array_items) {
        return false;
    }
    let placeholders = lines
        .iter()
        .filter(|line| PLACEHOLDER.is_match(line))
        .count();
    (placeholders as f64) / (lines.len() as f64) < PLACEHOLDER_RATIO
}

// ---------------------------------------------------------------------------
// embedded JSON
// ---------------------------------------------------------------------------

/// Byte offsets of every complete JSON value in `content` at least `min_chars`
/// code points long, non-overlapping and in source order.
///
/// This replaced a prefaced-JSON rule that fired only when the blob was the
/// entire trailing suffix *and* no brace appeared before it — so `prose + blob +
/// one more sentence`, and any message carrying two blobs, compressed not at
/// all: 0% measured, against ~97% once the body is segmented. Small inline
/// objects (`{"retries": 3}` in a sentence) stay below `min_chars` and are left
/// alone.
fn json_spans(content: &str, min_chars: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = content.as_bytes();
    let mut index = 0usize;
    let mut attempts = 0usize;
    while index < bytes.len() && attempts < MAX_JSON_SCAN_ATTEMPTS {
        // Stepping a byte at a time is safe because neither brace can appear
        // inside a multi-byte code point, so every candidate is a boundary.
        if bytes[index] != b'[' && bytes[index] != b'{' {
            index += 1;
            continue;
        }
        attempts += 1;
        match value_len(&content[index..]) {
            Some(len) if chars_len(&content[index..index + len]) >= min_chars => {
                spans.push((index, index + len));
                index += len;
            }
            _ => index += 1,
        }
    }
    spans
}

/// Length in bytes of the JSON value `tail` opens with, or `None` if it does not
/// open with one.
fn value_len(tail: &str) -> Option<usize> {
    let mut stream = serde_json::Deserializer::from_str(tail).into_iter::<Value>();
    match stream.next() {
        Some(Ok(_)) => Some(stream.byte_offset()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// plain sections
// ---------------------------------------------------------------------------

/// What a line, read in the context of its neighbours, belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LineKind {
    Diff,
    Build,
    Search,
    Tabular,
    Listing,
    Config,
}

/// Contiguous runs of at least [`MIN_SECTION_LINES`] lines sharing one kind,
/// as byte ranges into `content` — everything between them is prose and is
/// never touched.
fn plain_sections(content: &str, opts: &EngineOptions) -> Vec<(usize, usize, LineKind)> {
    let lines = split_lines_keepends(content);
    let kinds = line_kinds(&lines, opts);
    let mut sections: Vec<(usize, usize, LineKind)> = Vec::new();
    let mut offset = 0usize;
    let mut run_start = 0usize;
    let mut run_end = 0usize;
    let mut run_kind: Option<LineKind> = None;

    for (line, kind) in lines.iter().zip(kinds.iter()) {
        if kind.is_some() && *kind == run_kind {
            run_end = offset + line.len();
        } else {
            flush(content, run_start, run_end, run_kind, &mut sections);
            run_kind = *kind;
            run_start = offset;
            run_end = offset + line.len();
        }
        offset += line.len();
    }
    flush(content, run_start, run_end, run_kind, &mut sections);
    sections
}

fn flush(
    content: &str,
    start: usize,
    end: usize,
    kind: Option<LineKind>,
    sections: &mut Vec<(usize, usize, LineKind)>,
) {
    let Some(kind) = kind else { return };
    if end <= start || line_count(&content[start..end]) < MIN_SECTION_LINES {
        return;
    }
    // Trailing blank lines belong to the prose that follows, not to the section:
    // leaving them inside would hand the compressor a span whose end it is free
    // to move.
    sections.push((start, trim_trailing_whitespace(content, start, end), kind));
}

fn line_count(value: &str) -> usize {
    split_lines(value).len()
}

fn trim_trailing_whitespace(content: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        let last = content[start..end]
            .chars()
            .next_back()
            .expect("the range is non-empty");
        if !last.is_whitespace() {
            break;
        }
        end -= last.len_utf8();
    }
    end
}

/// Per-line kinds, with diff-region awareness and aligned-run promotion.
///
/// Logs and search results classify line by line — every line of the run matches
/// on its own. A unified diff cannot: its hunk bodies are arbitrary text and
/// match nothing, so a diff embedded in prose used to break into 4-line header
/// fragments, never form a section, and fall through to whole-message
/// `crush_diff`, which dropped the surrounding prose. A diff is tracked as a
/// *region* instead: it opens on a header line and absorbs hunk-body and
/// extended-header lines until something unrelated ends it.
fn line_kinds(lines: &[&str], opts: &EngineOptions) -> Vec<Option<LineKind>> {
    let mut kinds: Vec<Option<LineKind>> = Vec::with_capacity(lines.len());
    let mut in_diff = false;
    for line in lines {
        let kind = line_kind(line, opts);
        if kind == Some(LineKind::Diff) {
            in_diff = true;
            kinds.push(Some(LineKind::Diff));
        } else if in_diff && continues_diff(line) {
            kinds.push(Some(LineKind::Diff));
        } else {
            in_diff = false;
            kinds.push(kind);
        }
    }
    mark_aligned_runs(lines, &mut kinds);
    if opts.enable_config_sections {
        mark_config_regions(lines, &mut kinds);
    }
    kinds
}

fn line_kind(line: &str, opts: &EngineOptions) -> Option<LineKind> {
    // Ahead of the `[` guard below, not after it. That guard is there to keep
    // the opening bracket of a JSON array from classifying as anything, and it
    // returns on every line starting with `[` — an INI section header
    // included, which is the one such line that is not JSON at all. Tested
    // first, the whole of a `.cfg` was invisible to the segmenter: every
    // `[section]` came back unclassified, the runs between them never reached
    // the assignment count that stands in for a header, and a 12 KB file
    // compressed by nothing. The pattern is narrow enough to tell the two
    // apart: `[1, 2]` does not start with an identifier.
    if opts.enable_config_sections && CONFIG_SECTION.is_match(line.trim_end()) {
        return Some(LineKind::Config);
    }
    let lstripped = line.trim_start();
    if lstripped.starts_with('{') || lstripped.starts_with('[') {
        return None;
    }
    if line.starts_with("diff --git ")
        || line.starts_with("@@ ")
        || line.starts_with("--- a/")
        || line.starts_with("+++ b/")
    {
        return Some(LineKind::Diff);
    }
    // An instruction is not a row. `objdump` prints an address in front of
    // every one, which reads as a dump offset, and `ret` or `endbr64` alone is
    // a bare name to the listing test; either way a function got sampled, and
    // an agent reversing a binary fetched it back four times in one task. Left
    // unclassified, the lines stay where they are, whatever surrounds them.
    if crate::detect::is_disassembly_line(line.strip_suffix('\n').unwrap_or(line)) {
        return None;
    }
    // Both tests live in the detector: a line must not be able to read as a log
    // to `detect_content` and as a grep hit to the segmenter.
    if looks_like_log_line(line) {
        return Some(LineKind::Build);
    }
    if looks_like_search_line(line) {
        return Some(LineKind::Search);
    }
    // After the log and grep tests and before the shape ones. A log line that
    // happens to read `level: info` is a log, and a `[section]` header matches
    // neither of the shape patterns below, so the order costs nothing and the
    // precedence is the one that keeps whole-payload logs whole.
    if opts.enable_config_sections && CONFIG_ASSIGN.is_match(line) {
        return Some(LineKind::Config);
    }
    // These two patterns end in `$`, which anchors at the very end of the
    // haystack — a trailing newline would be part of the match and defeat them,
    // so the terminator has to come off first.
    let body = line.strip_suffix('\n').unwrap_or(line);
    if DELIMITED_LINE.is_match(body) {
        return Some(LineKind::Tabular);
    }
    if LISTING_LINE.is_match(body) {
        return Some(LineKind::Listing);
    }
    if OFFSET_ROW.is_match(line) {
        return Some(LineKind::Listing);
    }
    None
}

/// Extended git diff header lines, which sit between `diff --git` and the hunk.
const DIFF_META: [&str; 13] = [
    "index ",
    "old mode ",
    "new mode ",
    "new file mode ",
    "deleted file mode ",
    "copy from ",
    "copy to ",
    "rename from ",
    "rename to ",
    "similarity index ",
    "dissimilarity index ",
    "Binary files ",
    "GIT binary patch",
];

/// Whether `line` extends an already-open diff region: a hunk-body line
/// (context, addition, deletion, no-newline marker) or an extended header.
///
/// A blank line matches nothing here, which ends the region — and a diff is
/// conventionally separated from the prose after it by exactly that, so the
/// trailing prose stays outside.
fn continues_diff(line: &str) -> bool {
    matches!(line.as_bytes().first(), Some(b' ' | b'+' | b'-' | b'\\'))
        || DIFF_META.iter().any(|meta| line.starts_with(meta))
}

/// Promote runs of aligned columnar rows (`ls -l`, `ps aux`) to a listing.
///
/// [`line_kind`] classifies one line at a time, and an aligned row is only
/// recognisable *relative to its neighbours* — which is why a terminal pane
/// (shell prompts, an `ls -la` block, a CSV result) used to form no listing
/// section at all: the rows contain spaces, so the bare-name pattern missed
/// them, the whole pane was then sampled as one listing, its head budget went on
/// shell startup noise and the CSV result was buried in a ref.
///
/// Only lines matching the run's *dominant* field count are promoted, so the
/// surrounding prompts and the `total 6132` header stay outside the section and
/// survive verbatim.
fn mark_aligned_runs(lines: &[&str], kinds: &mut [Option<LineKind>]) {
    for (start, end) in unclassified_runs(kinds) {
        let counts: Vec<usize> = lines[start..end]
            .iter()
            .map(|line| line.split_whitespace().count())
            .collect();
        let eligible: Vec<usize> = counts
            .iter()
            .copied()
            .filter(|count| *count >= ALIGNED_MIN_FIELDS)
            .collect();
        if eligible.len() < MIN_SECTION_LINES {
            continue;
        }
        let dominant = dominant_count(&eligible);
        let mut block_start: Option<usize> = None;
        // `offset` indexes the per-run counts and `index` the lines themselves;
        // the extra step past the end is what closes a block that runs to it
        #[allow(clippy::needless_range_loop)]
        for offset in 0..=(end - start) {
            let index = start + offset;
            let matches = offset < end - start && counts[offset] == dominant;
            if matches {
                block_start.get_or_insert(index);
            } else if let Some(block) = block_start.take() {
                promote(lines, kinds, block, index);
            }
        }
    }
}

/// The most frequent field count, ties going to the narrower row.
fn dominant_count(eligible: &[usize]) -> usize {
    let mut distinct: Vec<usize> = eligible.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    distinct
        .into_iter()
        .max_by_key(|candidate| eligible.iter().filter(|c| *c == candidate).count())
        .expect("the caller checked the run is non-empty")
}

/// Mark `[start, end)` as a listing when it is long enough and names things.
fn promote(lines: &[&str], kinds: &mut [Option<LineKind>], start: usize, end: usize) {
    let block: Vec<&str> = lines[start..end]
        .iter()
        .map(|line| line.trim_end_matches('\n'))
        .collect();
    if block.len() < MIN_SECTION_LINES {
        return;
    }
    let distinct: HashSet<&str> = block.iter().copied().collect();
    if (distinct.len() as f64) / (block.len() as f64) < LISTING_UNIQUE_RATIO {
        // repeated lines belong to duplicate folding, not to sampling
        return;
    }
    // A listing's rows NAME things: the last field is a path or a filename.
    // Field count alone is not enough — uniformly generated source (`const
    // value_0: number = input + 0;`) is just as regular, and promoting that
    // hands a code file to the entry sampler. The detector avoids this by
    // checking listings last, after the code patterns; the segmenter has no such
    // ordering, so it needs the stronger signal.
    let named = block
        .iter()
        .filter(|line| NAMED_TAIL.is_match(line))
        .count();
    if (named as f64) / (block.len() as f64) < LISTING_UNIQUE_RATIO {
        return;
    }
    for kind in &mut kinds[start..end] {
        *kind = Some(LineKind::Listing);
    }
}

/// Grow each run of configuration anchors over the commentary around it.
///
/// A `.cfg` is mostly comments. `[mailman]` and `site_owner: x` classify on
/// their own; the twenty lines of explanation between them classify as nothing,
/// and without absorbing those a 278-line file breaks into two-line runs, never
/// reaches [`MIN_SECTION_LINES`], and forms no section at all. This is the same
/// shape as the diff-region rule above and exists for the same reason.
///
/// Only lines no other kind claimed are absorbed, so a log that happens to
/// carry `key: value` rows stays a log, and the backward walk stops at the
/// first line belonging to something else — which is what keeps the region from
/// eating the tail of the file in front of it.
fn mark_config_regions(lines: &[&str], kinds: &mut [Option<LineKind>]) {
    let mut index = 0usize;
    while index < lines.len() {
        if kinds[index] != Some(LineKind::Config) {
            index += 1;
            continue;
        }
        let mut cursor = index;
        let mut last_anchor = index;
        let mut headers = 0usize;
        let mut assignments = 0usize;
        while cursor < lines.len() {
            match kinds[cursor] {
                Some(LineKind::Config) => {
                    if CONFIG_SECTION.is_match(lines[cursor].trim_end()) {
                        headers += 1;
                    } else {
                        assignments += 1;
                    }
                    last_anchor = cursor;
                    cursor += 1;
                }
                None if is_commentary(lines[cursor]) => cursor += 1,
                _ => break,
            }
        }
        // The commentary after the last setting is claimed too, symmetrically
        // with the backward walk below. Leaving it out looks tidier — a comment
        // at the end reads just as well as the preamble of whatever follows —
        // and it is wrong, because a file that is *nothing but* configuration
        // then has its closing comments outside the only section, which is
        // exactly the test `has_mixed_content` uses to decide a body is
        // heterogeneous. Sixty recorded vectors moved: whole `.cfg` payloads
        // stopped going to the config compressor and were segmented instead,
        // one of them 173 characters worse for it.
        let end = cursor.saturating_sub(1);
        let mut start = index;
        while start > 0 && kinds[start - 1].is_none() && is_commentary(lines[start - 1]) {
            start -= 1;
        }
        if headers > 0 || assignments >= CONFIG_MIN_ASSIGNMENTS {
            for kind in &mut kinds[start..=end] {
                *kind = Some(LineKind::Config);
            }
        } else {
            // Not configuration after all. Give the anchors back, so a couple of
            // `key = value` lines in a source file cannot form a five-line run
            // on their own.
            for kind in &mut kinds[index..=last_anchor] {
                if *kind == Some(LineKind::Config) {
                    *kind = None;
                }
            }
        }
        index = cursor.max(index + 1);
    }
}

/// A line that carries no setting but belongs to the file holding them.
fn is_commentary(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';')
}

fn unclassified_runs(kinds: &[Option<LineKind>]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for (index, kind) in kinds.iter().enumerate() {
        match (kind, start) {
            (None, None) => start = Some(index),
            (Some(_), Some(open)) => {
                runs.push((open, index));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(open) = start {
        runs.push((open, kinds.len()));
    }
    runs
}

#[cfg(test)]
#[path = "mixed_tests.rs"]
mod tests;
