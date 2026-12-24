//! Config bodies: classifying them, and eliding the comment and blank lines a
//! model does not need.
//!
//! A config read is dense with whole-line comments and spacing that carry no
//! information the model is going to act on, so dropping them is a high ratio
//! for a small risk — and in recoverable mode the dropped lines come back
//! through one handle, in their original order. The elision is not reversible
//! by construction, though, so lossless mode passes config bodies through.
//!
//! The risk that is not small is mistaking a comment for data. Three constructs
//! make `#` meaningful content rather than a remark, and each gets its own
//! guard below: a YAML block scalar, a TOML multi-line string, and an INI value
//! continued across indented lines.

use once_cell::sync::Lazy;
use regex::Regex;

use crate::markers::omission_marker;
use crate::options::EngineOptions;
use crate::refs::RefCollector;
use crate::text::{chars_len, is_blank, join_lines, nonblank_lines, split_lines};
use crate::types::{ConfigFlavor, Context};

/// `[section]`, and TOML's `[[array of tables]]`.
static SECTION: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*\[\[?[^\[\]\n]+\]\]?\s*$").unwrap());
/// `key = value`, the INI/TOML assignment.
static ASSIGN: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*[A-Za-z0-9_.\-]+\s*=\s*\S").unwrap());
/// `key: value` or a bare `key:`.
///
/// The colon has to be followed by whitespace and content, or end the line.
/// Without that, every `Note: something` in prose and every line holding a bare
/// `http://…` URL counts as a YAML mapping, and a wall of links reads as config.
static YAML_KEY: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\s*[A-Za-z0-9_.\-]+:(?:\s+\S.*)?\s*$").unwrap());
/// `- item`.
static YAML_LIST: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*-\s+\S").unwrap());
static COMMENT: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*[#;]").unwrap());

static HASH_COMMENT: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*#").unwrap());

/// `key: |`, `key: >-`, `key: |2`, and — YAML 1.2 allows the chomping and
/// indentation indicators in either order — both `|2-` and `|-2`.
///
/// A match means "do not elide anything in this payload", so the digits are
/// deliberately looser than the spec's single 1-9: over-matching costs one
/// uncompressed payload, while under-matching strips `#` lines that were text
/// inside the scalar.
///
/// The indicator need not follow a key. A sequence entry opens a scalar with
/// `- |`, which is how every CI file writes a multi-line script; a tag or an
/// anchor may sit in front of it (`key: !!str |`, `key: &run |`); and a comment
/// may follow it (`key: | # why`). Each of those used to slip through, and the
/// `#` lines of a shell script inside the scalar were then elided as comments.
static YAML_BLOCK_SCALAR: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?m)(?::|^\s*-)[ \t]*(?:[!&]\S+[ \t]+)*[|>][+-]?\d*[+-]?[ \t]*(?:#.*)?\r?$")
        .unwrap()
});

/// Below this the marker costs about as much as the lines it replaces, and the
/// payload is churned for nothing.
const MIN_ELIDED_LINES: usize = 3;

/// Lines sampled for classification, and the floor for deciding at all.
const CLASSIFY_LINES: usize = 200;
const MIN_CLASSIFY_LINES: usize = 5;
/// Share of sampled lines that must be structural before a body is config.
const STRUCTURAL_RATIO: f64 = 0.8;

/// Classify a config body as YAML / TOML / INI — or nothing.
///
/// Deliberately conservative, because markdown reads as config from a distance:
/// its headings match the comment pattern and its bullets match the YAML list
/// pattern. So the structural-line ratio has to be high *and* the primary
/// signal — assignments under a `[section]`, or `key: value` mappings — has to
/// dominate. Getting this wrong is not a missed ratio, it is `#` lines stripped
/// out of a document where they were the content.
pub fn config_flavor(content: &str) -> Option<ConfigFlavor> {
    let lines: Vec<&str> = nonblank_lines(content)
        .into_iter()
        .take(CLASSIFY_LINES)
        .collect();
    if lines.len() < MIN_CLASSIFY_LINES {
        return None;
    }
    let count = |re: &Regex| lines.iter().filter(|l| re.is_match(l)).count();
    let sections = count(&SECTION);
    let assigns = count(&ASSIGN);
    let yaml_keys = count(&YAML_KEY);
    let yaml_lists = count(&YAML_LIST);
    let comments = count(&COMMENT);
    let total = lines.len() as f64;

    if sections > 0
        && assigns >= 2
        && (sections + assigns + comments) as f64 / total >= STRUCTURAL_RATIO
    {
        // `;` is the INI comment character; TOML has only `#`. The distinction
        // is not cosmetic here — it decides whether indented comment lines are
        // elidable or are the continuation of a value.
        let semi = lines.iter().any(|l| l.trim_start().starts_with(';'));
        return Some(if semi {
            ConfigFlavor::Ini
        } else {
            ConfigFlavor::Toml
        });
    }
    if yaml_keys >= 3
        && yaml_keys >= yaml_lists
        && (yaml_keys + yaml_lists + comments) as f64 / total >= STRUCTURAL_RATIO
    {
        return Some(ConfigFlavor::Yaml);
    }
    None
}

/// Elide the comment and blank lines of a config body.
///
/// `None` is a decline: the caller keeps the payload byte for byte.
pub fn crush_config(
    content: &str,
    opts: &EngineOptions,
    _ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<String> {
    // Taken for a uniform compressor signature; nothing about a config body is
    // decided by where in the conversation it arrived.
    if opts.is_lossless() {
        return None;
    }
    let flavor = config_flavor(content)?;
    if !elision_safe(content, flavor) {
        return None;
    }

    let mut kept: Vec<&str> = Vec::new();
    let mut omitted: Vec<&str> = Vec::new();
    for line in split_lines(content) {
        if elidable(line, flavor) {
            omitted.push(line);
        } else {
            kept.push(line);
        }
    }
    if omitted.len() < MIN_ELIDED_LINES {
        return None;
    }

    let marker = omission_marker("config", omitted.len(), &join_lines(&omitted), refs, "");
    let mut result = join_lines(&kept);
    if !kept.is_empty() {
        result.push('\n');
    }
    result.push_str(&marker);
    // The never-larger invariant: a body that is mostly one long comment can
    // come out longer once the handle is spelled in.
    (chars_len(&result) < chars_len(content)).then_some(result)
}

/// Whether comments in this body are remarks rather than data.
fn elision_safe(content: &str, flavor: ConfigFlavor) -> bool {
    match flavor {
        // Everything indented under `key: |` is literal text, `#` lines
        // included. There is no cheap way to find where the scalar ends, so the
        // whole payload is left alone.
        ConfigFlavor::Yaml => !YAML_BLOCK_SCALAR.is_match(content),
        // Same argument for TOML's `'''`/`"""` multi-line strings.
        ConfigFlavor::Toml => !content.contains("'''") && !content.contains("\"\"\""),
        ConfigFlavor::Ini => true,
    }
}

/// Whether one line can be dropped.
fn elidable(line: &str, flavor: ConfigFlavor) -> bool {
    match flavor {
        // An INI value may continue onto indented lines that hold anything at
        // all, blank lines and `#`/`;` among it, so only a comment starting in
        // column 0 is safely a comment — and blanks are kept, since a blank can
        // be part of such a value.
        ConfigFlavor::Ini => line.starts_with(['#', ';']),
        _ => is_blank(line) || HASH_COMMENT.is_match(line),
    }
}

#[cfg(test)]
#[path = "configs_tests.rs"]
mod tests;
