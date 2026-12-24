//! Conservative unified-diff selection: whole files, then context inside them.
//!
//! A patch is two things at once — a list of files that changed and, per file, a
//! set of hunks with surrounding context. Both are sampled here, and both
//! omissions are announced, because a diff that quietly loses a file reads
//! exactly like a diff where that file did not change.

use std::collections::HashSet;

use crate::markers::omission_marker;
use crate::options::EngineOptions;
use crate::preamble::split_harness_preamble;
use crate::refs::RefCollector;
use crate::text::{chars_len, is_blank, join_lines, split_lines};
use crate::types::Context;

/// Below this, a patch is small enough that sampling buys nothing worth the
/// markers it costs.
const MIN_LINES: usize = 50;

/// Unchanged lines kept on each side of a change.
const CONTEXT: usize = 2;

/// A kept patch has to lose at least this share of its lines to be worth
/// shipping; a marginal shrink is churn on a cached prefix.
const MAX_KEPT_RATIO: f64 = 0.8;

/// Compress a unified diff by dropping the least-changed files and narrowing
/// the context around each surviving hunk.
pub fn crush_diff(
    content: &str,
    opts: &EngineOptions,
    ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<String> {
    // Neither dropped hunks nor narrowed context can be rebuilt from the output,
    // so lossless declines. The reference engine had no mode check here, which
    // made lossless mode silently lose diff context.
    if opts.declines_as_lossless() {
        return None;
    }

    // The harness frame is not diff content, so `reduce_context` classes it as
    // neither a header nor a changed line and trims it away — taking `Process
    // exited with code N` with it. Hold it out, as the log and code paths do.
    let (preamble, body) = split_harness_preamble(content);
    if !preamble.is_empty() {
        let crushed = crush_body(body, opts, ctx, refs)?;
        let out = format!("{preamble}{crushed}");
        return (chars_len(&out) < chars_len(content)).then_some(out);
    }
    crush_body(content, opts, ctx, refs)
}

fn crush_body(
    content: &str,
    opts: &EngineOptions,
    _ctx: &Context<'_>,
    refs: &mut RefCollector,
) -> Option<String> {
    let lines = split_lines(content);
    if lines.len() < MIN_LINES {
        return None;
    }

    let mut files: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in &lines {
        if line.starts_with("diff --git ") && !current.is_empty() {
            files.push(std::mem::take(&mut current));
        }
        current.push(line);
    }
    if !current.is_empty() {
        files.push(current);
    }
    // A single-file patch has no file to choose between, and narrowing its
    // context alone is not worth the loss.
    if files.len() <= 1 {
        return None;
    }

    // Most-changed first, but a lockfile after every other file whatever its
    // size: a regenerated `Cargo.lock` is routinely the largest hunk in a
    // patch and the one the reader needs least, and ranking by size alone
    // kept it and dropped the source change that caused it (Headroom drops
    // lockfile hunks outright, `diff_noise.rs`; here they are only ranked
    // last, so they still ship when there is room).
    // What is in a chunk but is not that file's patch: the lines before the
    // first `diff --git` (the commit, author, date and message `git show`
    // opens with) and the lines after a file's last hunk (the next commit's
    // header, in `git log -p`). They are neither headers nor changes, so they
    // went the way of context -- replaced by "N diff lines omitted of context
    // in <file>", or swallowed whole with a file that was not kept, and a log
    // of several commits read as one patch. They are held out here and written
    // back where they stood.
    let parts: Vec<Parts<'_, '_>> = files
        .iter()
        .enumerate()
        .map(|(index, chunk)| split_chunk(chunk, index == 0))
        .collect();

    // A preface is not a file: `git show` of one file is still a single-file
    // patch, with nothing to choose between.
    if parts.iter().filter(|part| !part.patch.is_empty()).count() <= 1 {
        return None;
    }

    let mut ranked: Vec<usize> = (0..files.len()).collect();
    ranked.sort_by_key(|&index| {
        (
            is_lockfile(path_of(parts[index].patch)),
            std::cmp::Reverse(changes(parts[index].patch)),
            index,
        )
    });
    let keep: HashSet<usize> = ranked.into_iter().take(opts.diff_max_files).collect();

    let mut out: Vec<String> = Vec::new();
    let mut omitted: Vec<&str> = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        out.extend(part.before.iter().map(|line| (*line).to_string()));
        let chunk = part.patch;
        if !keep.contains(&index) {
            omitted.extend(chunk.iter().copied());
            out.extend(part.after.iter().map(|line| (*line).to_string()));
            continue;
        }
        let (kept, trimmed) = reduce_context(chunk, CONTEXT);
        out.extend(kept.into_iter().map(str::to_string));
        if !trimmed.is_empty() {
            // Narrowing a hunk is an omission like any other. Only whole *files*
            // used to be marked, so context and `index <blob>..<blob>` lines
            // dropped inside a kept file left no trace — 20 context lines went
            // from one payload on a real run with nothing in the output saying
            // so. The surviving `@@` headers already misreport their lengths
            // once a hunk is narrowed, so the patch is not applicable either
            // way; what must not happen is the model being unable to tell.
            out.push(omission_marker(
                "diff",
                trimmed.len(),
                &join_lines(&trimmed),
                refs,
                &format!(" of context in {}", path_of(chunk)),
            ));
        }
        out.extend(part.after.iter().map(|line| (*line).to_string()));
    }
    if !omitted.is_empty() {
        out.push(omission_marker(
            "diff",
            omitted.len(),
            &join_lines(&omitted),
            refs,
            "",
        ));
    }

    let result = join_lines(&out);
    let kept_lines = split_lines(&result).len() as f64;
    let accept =
        kept_lines < lines.len() as f64 * MAX_KEPT_RATIO && chars_len(&result) < chars_len(content);
    accept.then_some(result)
}

/// One `diff --git` chunk, split into the file's patch and what merely
/// surrounds it.
struct Parts<'c, 'a> {
    /// Before the first `diff --git`; only the first chunk has any.
    before: &'c [&'a str],
    patch: &'c [&'a str],
    /// After the last hunk, when the hunks could be counted out.
    after: &'c [&'a str],
}

fn split_chunk<'c, 'a>(chunk: &'c [&'a str], first: bool) -> Parts<'c, 'a> {
    // The first chunk is whatever precedes the second `diff --git`: a file,
    // a preface and a file, or -- when the payload does not open with a file
    // -- a preface alone, unless it carries a hunk of its own.
    let start = if first {
        chunk
            .iter()
            .position(|line| line.starts_with("diff --git "))
            .unwrap_or_else(|| {
                if chunk.iter().any(|line| line.starts_with("@@")) {
                    0
                } else {
                    chunk.len()
                }
            })
    } else {
        0
    };
    let (before, rest) = chunk.split_at(start);
    // Where the last hunk ends is only known when every hunk declared its
    // lengths; one that did not may run to the end of the chunk, and then
    // nothing after it can be told from its context.
    let counted = rest
        .iter()
        .filter(|line| line.starts_with("@@"))
        .all(|line| hunk_lengths(line).is_some());
    let end = match hunk_mask(rest).iter().rposition(|inside| *inside) {
        Some(last) if counted => last + 1,
        _ => rest.len(),
    };
    let (patch, after) = rest.split_at(end);
    if after.iter().all(|line| is_blank(line)) {
        // Trailing blank lines are the patch's own, as they always were.
        return Parts {
            before,
            patch: rest,
            after: &[],
        };
    }
    Parts {
        before,
        patch,
        after,
    }
}

/// Which of `lines` are inside a hunk, by the lengths each `@@ -a,b +c,d @@`
/// header declares.
///
/// Position is the only thing that tells a file header from a change. Inside a
/// hunk `+++counter;` adds the line `++counter;` and `--- old` removes the
/// line `-- old`; before the first hunk the same prefixes name the two files.
/// Counting the hunk out is what `patch` does, and it is exact: a header the
/// counts cannot be read from opens no hunk, and its lines fall back to the
/// prefix rule in [`change_mask`].
fn hunk_mask(lines: &[&str]) -> Vec<bool> {
    let mut mask = vec![false; lines.len()];
    let (mut old_left, mut new_left) = (0usize, 0usize);
    for (index, line) in lines.iter().enumerate() {
        if old_left == 0 && new_left == 0 {
            if let Some((old, new)) = hunk_lengths(line) {
                old_left = old;
                new_left = new;
            } else if line.starts_with('\\') && index > 0 && mask[index - 1] {
                // "\ No newline at end of file" after the hunk's last line is
                // counted by neither length and is still the hunk's. Left out,
                // it read as text after the patch and was emitted on its own,
                // away from the line it is about.
                mask[index] = true;
            }
            continue;
        }
        mask[index] = true;
        match line.as_bytes().first() {
            Some(b'+') => new_left = new_left.saturating_sub(1),
            Some(b'-') => old_left = old_left.saturating_sub(1),
            // "\ No newline at end of file" belongs to the line before it.
            Some(b'\\') => {}
            // Context, including a blank line whose leading space an editor or
            // a paste has stripped.
            _ => {
                old_left = old_left.saturating_sub(1);
                new_left = new_left.saturating_sub(1);
            }
        }
    }
    mask
}

/// `(old lines, new lines)` of `@@ -a,b +c,d @@`; a count left out is one.
fn hunk_lengths(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let length = |range: &str| -> Option<usize> {
        match range.split_once(',') {
            Some((start, count)) => {
                start.parse::<usize>().ok()?;
                count.parse().ok()
            }
            None => range.parse::<usize>().ok().map(|_| 1),
        }
    };
    Some((length(old)?, length(new)?))
}

/// Which of `lines` are added or removed lines rather than headers or context.
fn change_mask(lines: &[&str]) -> Vec<bool> {
    let in_hunk = hunk_mask(lines);
    lines
        .iter()
        .zip(in_hunk)
        .map(|(line, in_hunk)| {
            let signed = line.starts_with('+') || line.starts_with('-');
            // Outside a counted hunk the prefix is all there is to go on.
            signed && (in_hunk || !(line.starts_with("+++") || line.starts_with("---")))
        })
        .collect()
}

fn changes(lines: &[&str]) -> usize {
    change_mask(lines)
        .into_iter()
        .filter(|change| *change)
        .count()
}

/// Package-manager lockfiles: generated, large, and rarely what a diff is about.
const LOCKFILES: [&str; 12] = [
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "go.sum",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
    "Gemfile.lock",
    "composer.lock",
    "bun.lock",
];

/// Whether `path` names a lockfile, matched on its last path segment.
fn is_lockfile(path: &str) -> bool {
    let name = path.trim().rsplit('/').next().unwrap_or(path);
    LOCKFILES.contains(&name)
}

/// The path a chunk is about, for the marker that narrows its context.
fn path_of<'a>(chunk: &[&'a str]) -> &'a str {
    for line in chunk {
        if let Some(rest) = line.strip_prefix("+++ ") {
            return rest.strip_prefix("b/").unwrap_or(rest);
        }
        if line.starts_with("diff --git ") {
            return match line.rfind(" b/") {
                Some(at) => &line[at + 3..],
                None => line,
            };
        }
    }
    "the patch"
}

/// Keep headers and changed lines plus `limit` lines of context around each
/// change, returning `(kept, dropped)` so the caller can account for the loss.
///
/// Blank lines are left out of `dropped`: they carry nothing to retrieve, and
/// counting them would inflate every marker with whitespace.
fn reduce_context<'a>(lines: &[&'a str], limit: usize) -> (Vec<&'a str>, Vec<&'a str>) {
    let changed = change_mask(lines);
    // Everything above the first hunk is the file's header, and says things
    // no hunk does: `rename from`, `new file mode`, `Binary files differ`. A
    // file that was only renamed is nothing else, and was cut down to its
    // `diff --git` line with a marker longer than what it replaced. The blob
    // ids on the `index` line are the one part nobody reads.
    // A binary patch's base85 body is under the header and is not part of
    // it: the header ends where the body is announced.
    let first_hunk = lines
        .iter()
        .position(|line| line.starts_with("@@") || line.starts_with("GIT binary patch"))
        .map(|at| at + usize::from(lines[at].starts_with("GIT binary patch")))
        .unwrap_or(lines.len());
    let mut keep: HashSet<usize> = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| {
            line.starts_with("diff --git ")
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
                || line.starts_with("@@ ")
                || (*index < first_hunk && !line.starts_with("index "))
        })
        .map(|(index, _)| index)
        .collect();
    for (index, _) in changed.iter().enumerate().filter(|(_, change)| **change) {
        for around in index.saturating_sub(limit)..(index + limit + 1).min(lines.len()) {
            keep.insert(around);
        }
    }
    let kept = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| keep.contains(index))
        .map(|(_, line)| *line)
        .collect();
    let dropped = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| !keep.contains(index) && !is_blank(line))
        .map(|(_, line)| *line)
        .collect();
    (kept, dropped)
}

#[cfg(test)]
#[path = "diff_tests.rs"]
mod tests;
