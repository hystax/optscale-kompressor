//! Pointing an agent at the proxy by injecting a block into the config file it
//! reads.
//!
//! [`super::settings`] handles agents configured by a JSON settings file, and
//! environment variables handle the rest. Codex is neither: it ignores
//! `OPENAI_BASE_URL` outright — measured on 0.155.1, where setting it sent
//! every request straight to the provider and the wrapped session compressed
//! nothing — and the file it does read is TOML that the user owns and comments.
//!
//! So the edit is textual rather than parsed. A block delimited by two marker
//! comments is appended, and removing it is an exact reversal: everything
//! outside the markers is preserved byte for byte, which a TOML round-trip
//! through a value tree could not promise because it would discard the
//! comments and reorder the tables.
//!
//! # Why two blocks
//!
//! Bare TOML keys belong to the table that precedes them, so a key appended
//! after the user's `[model_providers.…]` section would silently land inside
//! it. The top-level keys therefore go at the head of the file and the table we
//! define goes at the foot, each in its own marker pair, so neither span can
//! swallow the user's content between them.
//!
//! # Concurrency
//!
//! The same problem [`super::settings`] documents, and the same answer: a
//! sidecar records who currently holds the file and what it looked like before
//! the first of them arrived, a claim counts only while its owner is alive, and
//! the last session out restores the original.

use std::path::{Path, PathBuf};

use super::settings::{
    Claim, Holder, Lock, Released, clear, let_go, read_owners, sibling, sweep, write_owners,
};
use crate::error::CliError;

/// The marker opening a block this command owns.
const BEGIN: &str = "# --- kompressor wrap: managed block, removed on exit ---";
/// The marker closing it.
const END: &str = "# --- end kompressor wrap ---";

/// What a top-level key the user set for themselves is prefixed with while
/// this command holds the file.
///
/// TOML rejects a duplicate key outright, so a key the file already assigns
/// cannot simply be overridden by appending ours — the file would stop
/// parsing and take the agent down with it. Commenting theirs out for the
/// duration is the override TOML does not offer, and it is exactly reversible:
/// the prefix is removed again on release, including from a file the user
/// edited mid-session, which the plain block-stripping path cannot do.
const DISABLED: &str = "# kompressor wrap disabled this line: ";

/// The three strings that delimit and annotate a managed block.
///
/// `wrap` and `setup` each own a block of their own in the same file, and each
/// must strip and reinstate only its own: a `setup` block is durable and has to
/// survive every `wrap` session that comes and goes on top of it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Markers {
    pub begin: &'static str,
    pub end: &'static str,
    pub disabled: &'static str,
}

/// The markers of a `wrap` session's block.
const WRAP: Markers = Markers {
    begin: BEGIN,
    end: END,
    disabled: DISABLED,
};

/// The key the ownership sidecar records this file's claim under.
///
/// One key for the whole file rather than one per TOML key: the blocks are
/// written and removed together, so a partial claim could not be restored to
/// anything coherent.
const CLAIM_KEY: &str = "\u{1}config-file";

/// A config file this command injects a block into.
pub(crate) struct Target {
    /// The file itself.
    pub path: PathBuf,
    /// Keys written at the head of the file, before any table.
    pub head: Vec<(String, String)>,
    /// Whole tables written at the foot, as rendered TOML.
    pub tables: Vec<Table>,
}

/// One `[table]` this command defines.
pub(crate) struct Table {
    /// The table's dotted name, e.g. `model_providers.kompressor`.
    pub name: String,
    /// Its keys, already rendered as TOML values.
    pub entries: Vec<(String, String)>,
}

/// How a codex install authenticates.
///
/// This decides how codex is pointed at the proxy: a ChatGPT login by a flag,
/// an API key by a block in its config file. See [`Target::codex_flags`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CodexAuth {
    /// A key in `OPENAI_API_KEY`, and no login.
    ApiKey,
    /// `codex login --with-api-key`: the key is in `auth.json`.
    StoredApiKey,
    /// A ChatGPT plan. There is no API key anywhere.
    Subscription,
}

/// Read the auth mode out of codex's `auth.json`.
///
/// Only the `auth_mode` field is read, and nothing else in that file is
/// touched, logged or copied — it holds the credential itself.
///
/// An unreadable or unfamiliar file is reported as [`CodexAuth::ApiKey`],
/// because that is the mode whose block is inert when it is wrong: a
/// subscription session that is handed the API-key block fails loudly at
/// startup, which is recoverable, while the reverse would route a key-holder's
/// traffic past the proxy in silence.
pub(crate) fn codex_auth(home: &Path) -> CodexAuth {
    let Ok(text) = std::fs::read_to_string(home.join("auth.json")) else {
        return CodexAuth::ApiKey;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return CodexAuth::ApiKey;
    };
    match value.get("auth_mode").and_then(serde_json::Value::as_str) {
        Some("chatgpt") => CodexAuth::Subscription,
        Some("apikey") => CodexAuth::StoredApiKey,
        _ => CodexAuth::ApiKey,
    }
}

impl Target {
    /// Codex's `config.toml`, honouring `CODEX_HOME`.
    pub(crate) fn codex(port: u16) -> Target {
        let home = codex_home();
        Target::codex_for(port, &home, codex_auth(&home))
    }

    /// The codex target in a given home: the block for an API-key login.
    ///
    /// A custom provider, because it is the only place
    /// `supports_websockets = false` can be set. That keeps the session on
    /// HTTP, where the proxy counts its tokens; a relayed WebSocket goes
    /// uncounted, which an API key, billed per token, cannot afford. A ChatGPT
    /// login is never given
    /// this block: `model_provider` is honoured under a plan, and the
    /// `env_key` it declares makes codex refuse the session with `Missing
    /// environment variable: OPENAI_API_KEY`. Measured on codex 0.155.1.
    ///
    /// `env_key` reads only the environment and `requires_openai_auth` only
    /// the stored login; given both, `env_key` wins. Measured on codex 0.164.0.
    pub(crate) fn codex_for(port: u16, home: &Path, auth: CodexAuth) -> Target {
        let base = proxy_base(port);
        let key = match auth {
            CodexAuth::StoredApiKey => ("requires_openai_auth".into(), "true".into()),
            CodexAuth::ApiKey | CodexAuth::Subscription => {
                ("env_key".into(), quoted("OPENAI_API_KEY"))
            }
        };
        Target {
            path: home.join("config.toml"),
            head: vec![
                ("model_provider".into(), quoted("kompressor")),
                ("openai_base_url".into(), quoted(&base)),
            ],
            tables: vec![Table {
                name: "model_providers.kompressor".into(),
                entries: vec![
                    ("name".into(), quoted("OpenAI via kompressor")),
                    ("base_url".into(), quoted(&base)),
                    ("wire_api".into(), quoted("responses")),
                    key,
                    ("supports_websockets".into(), "false".into()),
                ],
            }],
        }
    }

    /// Flags that point codex at the proxy instead of a block in this file,
    /// for a ChatGPT login; `None` under an API key, which keeps the file.
    ///
    /// Measured on codex 0.164.0 with a ChatGPT login: `openai_base_url` set
    /// in the config file makes codex send an API key (`sk-…`) of its own in
    /// place of the plan's token, and api.openai.com refuses that key for the
    /// Responses API — `401 … Missing scopes: api.responses.write`. The same
    /// key given as `-c` keeps the plan's token and `chatgpt-account-id`,
    /// which the proxy routes to chatgpt.com. A flag also leaves the file
    /// alone, so the Codex desktop app, which reads it too, is not redirected.
    pub(crate) fn codex_flags(port: u16) -> Option<Vec<String>> {
        codex_flags_for(port, codex_auth(&codex_home()))
    }

    fn owners_path(&self) -> PathBuf {
        sibling(&self.path, ".kompressor-wrap.json")
    }

    fn lock_path(&self) -> PathBuf {
        sibling(&self.path, ".kompressor-wrap.lock")
    }

    /// The text of the two blocks, head first, with `eol` ending each line.
    fn render_with(&self, eol: &str, markers: &Markers) -> (String, String) {
        let mut head = String::new();
        if !self.head.is_empty() {
            head.push_str(markers.begin);
            head.push_str(eol);
            for (key, value) in &self.head {
                head.push_str(&format!("{key} = {value}{eol}"));
            }
            head.push_str(markers.end);
            head.push_str(eol);
        }

        let mut foot = String::new();
        if !self.tables.is_empty() {
            foot.push_str(markers.begin);
            foot.push_str(eol);
            for table in &self.tables {
                foot.push_str(&format!("[{}]{eol}", table.name));
                for (key, value) in &table.entries {
                    foot.push_str(&format!("{key} = {value}{eol}"));
                }
            }
            foot.push_str(markers.end);
            foot.push_str(eol);
        }
        (head, foot)
    }

    /// What we would write that the file already defines for itself: its own
    /// top-level keys, and its own copy of a table we append.
    fn collisions(&self, content: &str) -> Vec<String> {
        let outside = strip_blocks(content);
        let keys = self
            .head
            .iter()
            .map(|(key, _)| key)
            .filter(|key| declares_key(&outside, key))
            .cloned();
        let tables = self
            .tables
            .iter()
            .filter(|table| declares_table(&outside, &table.name))
            .map(|table| format!("[{}]", table.name));
        keys.chain(tables).collect()
    }

    /// Comment out the user's own definition of anything we are about to write.
    ///
    /// A top-level key is only looked for before the first table header, for
    /// the same reason [`declares_key`] only reads there: a key of the same
    /// name inside a table is a different key. A table we append is commented
    /// out whole, header to the next header, because TOML rejects a table
    /// defined twice just as it rejects a key.
    ///
    /// Whole statements are disabled, not lines: a multi-line string or array
    /// commented out on its first line only leaves the rest of the value
    /// standing on its own, which is a file codex will not load.
    fn disable_collisions_with(&self, body: &str, markers: &Markers) -> String {
        let keys: Vec<&str> = self.head.iter().map(|(key, _)| key.as_str()).collect();
        let tables: Vec<&str> = self
            .tables
            .iter()
            .map(|table| table.name.as_str())
            .collect();
        if keys.is_empty() && tables.is_empty() {
            return body.to_string();
        }
        // Each physical line keeps its own ending, so a CRLF file stays CRLF;
        // `statements` reads the text without them.
        let physical: Vec<&str> = body.split_inclusive('\n').collect();
        let lines: Vec<&str> = physical
            .iter()
            .map(|line| line.trim_end_matches('\n').trim_end_matches('\r'))
            .collect();
        let mut out = String::with_capacity(body.len());
        let mut in_tables = false;
        let mut in_ours = false;
        for (start, end) in statements(&lines) {
            let first = lines[start].trim_start();
            // Any header ends the top level, `[[array]]` included; only a
            // plain `[table]` can be one of ours.
            let disable = if first.starts_with('[') {
                in_tables = true;
                in_ours = table_header(first).is_some_and(|name| tables.contains(&name.as_str()));
                in_ours
            } else if in_tables {
                in_ours
            } else {
                keys.iter().any(|key| assigns(first, key))
            };
            for line in &physical[start..end] {
                if disable {
                    out.push_str(markers.disabled);
                }
                out.push_str(line);
            }
        }
        out
    }
}

/// [`Target::codex_flags`] for a given auth mode.
fn codex_flags_for(port: u16, auth: CodexAuth) -> Option<Vec<String>> {
    (auth == CodexAuth::Subscription).then(|| {
        vec![
            "-c".into(),
            format!("openai_base_url={}", quoted(&proxy_base(port))),
        ]
    })
}

/// The proxy's OpenAI-style base URL, which codex appends `/responses` to.
fn proxy_base(port: u16) -> String {
    super::agents::Endpoint::V1.url(port)
}

/// Codex's configuration directory.
pub(crate) fn codex_home() -> PathBuf {
    codex_home_in(|name| std::env::var_os(name))
}

/// [`codex_home`] against a given environment, so a test can pass one without
/// mutating the process's own.
///
/// The home directory is found the way Codex finds it: `HOME` on Unix, the
/// user profile on Windows. PowerShell and cmd do not set `HOME` at all, and
/// reading only that sent `wrap codex` to `.\.codex\config.toml` in whatever
/// directory it was run from — a file Codex never reads, so the session
/// compressed nothing while reporting that the config pointed at the proxy.
/// Where Git Bash does set `HOME`, it names the profile anyway.
fn codex_home_in(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    if let Some(explicit) = set("CODEX_HOME") {
        return PathBuf::from(explicit);
    }
    let home = if cfg!(windows) {
        set("USERPROFILE").or_else(|| set("HOME"))
    } else {
        set("HOME")
    };
    home.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
}

/// A TOML string literal.
///
/// The values here are URLs and identifiers this command builds, so the escape
/// set is small — but a path from `CODEX_HOME` can reach a base URL, and an
/// unescaped quote there would produce a file Codex cannot read.
pub(crate) fn quoted(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Whether `content` assigns `key` at the top level.
///
/// Only the region before the first table header counts: `model_provider`
/// inside `[some.table]` is a different key that happens to share a name.
fn declares_key(content: &str, key: &str) -> bool {
    let lines: Vec<&str> = content.lines().collect();
    statements(&lines)
        .into_iter()
        .map(|(start, _)| lines[start].trim_start())
        .take_while(|line| !line.starts_with('['))
        .any(|line| assigns(line, key))
}

/// Whether `content` opens a `[name]` table of its own.
fn declares_table(content: &str, name: &str) -> bool {
    let lines: Vec<&str> = content.lines().collect();
    statements(&lines)
        .into_iter()
        .filter_map(|(start, _)| table_header(lines[start].trim_start()))
        .any(|header| header == name)
}

/// Whether one line assigns `key`, in any of the three spellings TOML allows
/// for a key: bare, `"basic"` or `'literal'`.
///
/// A line already carrying the [`DISABLED`] prefix is a comment and assigns
/// nothing, which is what makes claiming the file twice idempotent.
fn assigns(line: &str, key: &str) -> bool {
    [key.to_string(), format!("\"{key}\""), format!("'{key}'")]
        .iter()
        .any(|spelling| {
            line.strip_prefix(spelling.as_str())
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        })
}

/// The dotted name a `[table]` header line opens, normalised the way TOML
/// reads it: `[ a . "b" ]` is `a.b`. `None` for anything that is not a plain
/// table header, array-of-tables headers included.
fn table_header(line: &str) -> Option<String> {
    if !line.starts_with('[') || line.starts_with("[[") {
        return None;
    }
    let mut table = line.parse::<toml::Table>().ok()?;
    let mut name = Vec::new();
    loop {
        let mut entries = table.into_iter();
        let (key, value) = entries.next()?;
        if entries.next().is_some() {
            return None;
        }
        name.push(key);
        match value {
            toml::Value::Table(inner) if inner.is_empty() => return Some(name.join(".")),
            toml::Value::Table(inner) => table = inner,
            _ => return None,
        }
    }
}

/// The file as statements, each the `[start, end)` range of lines it spans.
///
/// A value can run over several lines — a multi-line string, an array — and
/// a line inside one is neither an assignment nor a table header, whatever it
/// starts with. A statement is grown a line at a time until it parses on its
/// own; one that never does is left a single line, so a file that is already
/// broken is read as it was before this existed.
fn statements(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let mut end = start + 1;
        let first = lines[start].trim_start();
        let opens_a_value = !first.starts_with('#')
            && !first.starts_with('[')
            && first.contains('=')
            && first.parse::<toml::Table>().is_err();
        if opens_a_value {
            let mut text = lines[start].to_string();
            let mut grown = end;
            while grown < lines.len() {
                text.push('\n');
                text.push_str(lines[grown]);
                grown += 1;
                if text.parse::<toml::Table>().is_ok() {
                    end = grown;
                    break;
                }
            }
        }
        spans.push((start, end));
        start = end;
    }
    spans
}

/// Undo [`Target::disable_collisions_with`], whatever else happened to the file.
fn reinstate(content: &str) -> String {
    reinstate_with(content, &WRAP)
}

/// [`reinstate`] for any owner's markers.
fn reinstate_with(content: &str, markers: &Markers) -> String {
    if !content.contains(markers.disabled) {
        return content.to_string();
    }
    let mut out = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        out.push_str(line.strip_prefix(markers.disabled).unwrap_or(line));
    }
    out
}

/// The line ending `content` uses: CRLF if it has any, as a file saved on
/// Windows does, else LF. Our blocks are written with it, so the file does
/// not end up with two.
fn line_ending(content: &str) -> &'static str {
    if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Remove every block this command owns, leaving the rest untouched.
///
/// Unmatched markers are left alone: a file holding only a `BEGIN` is one a
/// user edited by hand, and guessing where the block ended could delete their
/// content.
fn strip_blocks(content: &str) -> String {
    strip_blocks_with(content, &WRAP)
}

/// [`strip_blocks`] for any owner's markers.
fn strip_blocks_with(content: &str, markers: &Markers) -> String {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(start) = rest.find(markers.begin) {
        let Some(end_rel) = rest[start..].find(markers.end) else {
            break;
        };
        let end = start + end_rel + markers.end.len();
        out.push_str(&rest[..start]);
        let after = &rest[end..];
        rest = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
    }
    out.push_str(rest);
    out
}

/// What [`claim`] decided to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Claimed {
    /// The block was written.
    Injected,
    /// An identical block was already there, from this session or another.
    AlreadyCurrent,
}

/// Inject the block, recording this process as an owner.
pub(crate) fn claim(target: &Target) -> Result<Claimed, CliError> {
    let _lock = Lock::acquire(target.lock_path())?;
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);

    let mut claim = owners.keys.remove(CLAIM_KEY).unwrap_or_default();
    let had_holders = !claim.holders.is_empty();
    sweep(&mut claim, &owners_path);
    if had_holders && claim.holders.is_empty() {
        restore(target, &claim)?;
    }
    let current = match std::fs::read_to_string(&target.path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(CliError::runtime("could not read configuration", error)),
    };
    let existed = target.path.exists();
    // The edit is textual, so it is checked the one way that matters: a file
    // codex could load before must still load after. A shape the override
    // does not understand is refused with the file untouched, rather than
    // written in a form that stops the session before it starts.
    let next = injected_content(target, &current);
    if current.parse::<toml::Table>().is_ok()
        && let Err(error) = next.parse::<toml::Table>()
    {
        return Err(CliError::Runtime(format!(
            "{} defines something this command cannot override safely ({}); it was left \
             untouched. Remove or rename that definition and run this again",
            target.path.display(),
            error.message()
        )));
    }

    // A key the file already sets is commented out for the duration rather
    // than refused. Refusing was the first answer and it was the wrong one: it
    // stopped the session dead over a line the user is perfectly happy for us
    // to override, and the only way forward was to hand-edit the file and
    // remember to put it back. Say what was done, and undo it on release.
    let collisions = target.collisions(&current);
    if !collisions.is_empty() {
        say!(
            "kompressor: {} already sets {} — commented out for this session, \
             restored on exit",
            target.path.display(),
            collisions.join(" and "),
        );
    }

    // Recorded once, by the first live claimant: a later session must restore
    // what was there before any of us, not the injected state it walked in on.
    if claim.holders.is_empty() {
        claim.original = existed.then(|| reinstate(&strip_blocks(&current)));
    }
    claim.holders.retain(|h| h.pid != std::process::id());
    claim.holders.push(Holder::me(&target.path));

    // The record first: an edit nothing recorded is one nothing can undo.
    owners.keys.insert(CLAIM_KEY.to_string(), claim);
    write_owners(&owners_path, &owners)?;

    let changed = next != current;
    if changed {
        if let Some(dir) = target.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                CliError::runtime(&format!("could not create {}", dir.display()), e)
            })?;
        }
        super::paths::replace(&target.path, &next).map_err(|e| {
            CliError::runtime(&format!("could not write {}", target.path.display()), e)
        })?;
    }
    Ok(if changed {
        Claimed::Injected
    } else {
        Claimed::AlreadyCurrent
    })
}

/// Give up this session's claim, restoring the file if it was the last holder.
///
/// `force` is `unwrap`: every claim is dropped and the file restored whoever
/// else is running, because the user is asking for their config back.
pub(crate) fn release(target: &Target, force: bool) -> Result<Released, CliError> {
    release_as(
        target,
        if force {
            Release::Unwrap
        } else {
            Release::Session
        },
    )
}

/// Remove a block that no live session holds, and leave one that is held.
///
/// For a ChatGPT login, which is pointed at the proxy with a flag and so never
/// claims the file: a block left there by a session that was killed still
/// points codex, and the Codex app, at a port nothing listens on, and a file
/// key is what makes a ChatGPT login send an API key in the first place.
pub(crate) fn clear_stale(target: &Target) -> Result<Released, CliError> {
    release_as(target, Release::Stale)
}

/// Whose claims a release drops.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Release {
    /// This session's, as it ends.
    Session,
    /// Everyone's, and a block no claim records: `unwrap`.
    Unwrap,
    /// Only the dead's, and a block no claim records.
    Stale,
}

fn release_as(target: &Target, how: Release) -> Result<Released, CliError> {
    let _lock = Lock::acquire(target.lock_path())?;
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);
    if how != Release::Stale {
        // This process's claim ends here whichever way the release goes,
        // including when an `unwrap` has already dropped it.
        let_go(&target.path);
    }
    let Some(mut claim) = owners.keys.remove(CLAIM_KEY) else {
        // No claim recorded, but a block may still be there from a session
        // that was killed. Removing it is the repair `unwrap` exists for.
        return strip_orphan(target, how != Release::Session);
    };
    sweep(&mut claim, &owners_path);
    match how {
        Release::Session => claim.holders.retain(|h| h.pid != std::process::id()),
        Release::Unwrap => clear(&mut claim),
        Release::Stale => {}
    }
    if !claim.holders.is_empty() {
        owners.keys.insert(CLAIM_KEY.to_string(), claim);
        write_owners(&owners_path, &owners)?;
        return Ok(Released::StillInUse);
    }

    restore(target, &claim)?;
    write_owners(&owners_path, &owners)?;
    Ok(Released::Restored)
}

fn injected_content(target: &Target, current: &str) -> String {
    inject_with(target, current, &WRAP)
}

/// The file with `markers`' blocks rewritten for `target`: any earlier block of
/// the same owner replaced, and the user's own definitions of what the block
/// sets commented out with `markers.disabled`. Pure; writes nothing.
pub(crate) fn inject_with(target: &Target, current: &str, markers: &Markers) -> String {
    let eol = line_ending(current);
    let (head, foot) = target.render_with(eol, markers);
    let body = target.disable_collisions_with(&strip_blocks_with(current, markers), markers);
    // Nothing outside the markers is changed: no blank line trimmed after the
    // head, none added before the foot. `strip_blocks` removes exactly what is
    // between the markers, so whatever is added out here stays behind whenever
    // a file is cleaned without the original to hand: after a crash, under
    // `unwrap`, or once the user has edited the file mid-session. The `BEGIN`
    // comment already sets each block apart.
    let mut next = String::new();
    next.push_str(&head);
    if !body.trim().is_empty() {
        next.push_str(&body);
        // The one exception: a file with no final newline gets one, or the
        // foot's `BEGIN` would land on the user's last line.
        if !foot.is_empty() && !next.ends_with('\n') {
            next.push_str(eol);
        }
    }
    next.push_str(&foot);

    next
}

/// The file with `markers`' blocks removed and every line they disabled
/// reinstated: the exact reversal of [`inject_with`], whatever else the user
/// edited in between. Pure; writes nothing.
pub(crate) fn clean_with(current: &str, markers: &Markers) -> String {
    reinstate_with(&strip_blocks_with(current, markers), markers)
}

/// Remove our settings while preserving edits made during the session.
fn restore(target: &Target, claim: &Claim) -> Result<(), CliError> {
    let current = match std::fs::read_to_string(&target.path) {
        Ok(current) => current,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(CliError::runtime(
                "could not read configuration for cleanup",
                error,
            ));
        }
    };
    let original = claim.original.as_deref().unwrap_or_default();
    let unchanged = current == injected_content(target, original);
    let cleaned = if unchanged {
        original.to_owned()
    } else {
        // The user edited the file while we held it, so their edits are kept
        // and only our changes undone — which has to include un-commenting
        // what `disable_collisions` turned off, or the key stays dead after we
        // are gone.
        reinstate(&strip_blocks(&current))
    };
    if claim.original.is_none() && unchanged {
        std::fs::remove_file(&target.path)
            .map_err(|e| CliError::runtime("could not remove managed configuration", e))
    } else {
        super::paths::replace(&target.path, &cleaned)
            .map_err(|e| CliError::runtime("could not clean managed configuration", e))
    }
}

/// Strip a block left behind by a session that never got to clean up.
fn strip_orphan(target: &Target, orphans: bool) -> Result<Released, CliError> {
    if !orphans {
        return Ok(Released::NotOurs);
    }
    let Ok(current) = std::fs::read_to_string(&target.path) else {
        return Ok(Released::NotOurs);
    };
    if !current.contains(BEGIN) && !current.contains(DISABLED) {
        return Ok(Released::NotOurs);
    }
    let stripped = reinstate(&strip_blocks(&current));
    super::paths::replace(&target.path, &stripped)
        .map_err(|e| CliError::runtime(&format!("could not write {}", target.path.display()), e))?;
    Ok(Released::Restored)
}

#[cfg(test)]
#[path = "configfile_tests.rs"]
mod tests;
