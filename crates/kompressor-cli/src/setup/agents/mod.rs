//! Durable wiring for each agent: what `setup` writes, and how it is undone.
//!
//! Every edit is computed as a whole-file change first — the file before, the
//! file after — so the plan can be shown before anything is touched and a dry
//! run is the same code path minus the write. What is needed to undo it goes
//! into the manifest ([`Record`]): for a JSON file, each key's value before
//! the first `setup` touched it; for Codex's TOML, nothing but the markers,
//! because the block and the lines it disabled are self-describing.
//!
//! The JSON edits restore a key only while it still holds the value `setup`
//! wrote. A value the user changed since is theirs, and is left alone.

mod claude;
mod codex;
mod opencode_plan;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::CliError;
use crate::wrap::{configfile, opencode};
pub(crate) use claude::{claude_settings, plan_claude, register_claude_mcp, unregister_claude_mcp};
pub(crate) use codex::{CODEX_MARKERS, plan_codex};
pub(crate) use opencode_plan::{opencode_file, plan_opencode};

/// The agents `setup` knows how to wire.
pub(crate) const AGENTS: &[&str] = &["claude", "codex", "opencode"];

/// How Claude Code is pointed at the proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ClaudeMode {
    /// `HTTPS_PROXY` at the intercept listener and its CA in
    /// `NODE_EXTRA_CA_CERTS`. The only route that also reaches Claude
    /// Desktop's Code tab, which overwrites `ANTHROPIC_BASE_URL`.
    Intercept,
    /// `ANTHROPIC_BASE_URL` at the proxy. No CA, but the CLI only.
    BaseUrl,
}

/// The addresses the agents are pointed at, taken from the service's
/// effective configuration.
#[derive(Clone, Debug)]
pub(crate) struct Endpoints {
    /// The proxy's port on loopback.
    pub port: u16,
    /// The intercept listener (`host:port`) and its CA certificate, when the
    /// configuration runs one.
    pub intercept: Option<(String, PathBuf)>,
}

/// One JSON key `setup` set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct JsonKey {
    /// The key's path, as a list of object keys.
    pub path: Vec<String>,
    /// What was there before the first `setup` run; `None` when absent.
    pub before: Option<Value>,
    /// What `setup` wrote.
    pub after: Value,
}

/// What it takes to undo one agent's wiring.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Record {
    /// The file edited.
    pub file: PathBuf,
    /// Whether the file existed before `setup` first wrote it.
    pub existed: bool,
    /// JSON keys set, for JSON files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<JsonKey>,
    /// Whether a marker-delimited TOML block was written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub block: bool,
    /// Whether the retrieval MCP server was registered with Claude Code.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mcp: bool,
    /// Claude's mode, for status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ClaudeMode>,
    /// A JSON file's text before the first `setup` run, so `remove` can put it
    /// back byte for byte — formatting included — when nothing else changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<String>,
}

/// The text to remember as the original: the first run's, kept across runs.
fn original_of(before: &Option<String>, previous: Option<&Record>) -> Option<String> {
    match previous {
        Some(record) => record.original.clone(),
        None => before.clone(),
    }
}

/// One agent's planned change.
#[derive(Debug)]
pub(crate) struct Plan {
    pub agent: &'static str,
    pub file: PathBuf,
    pub before: Option<String>,
    pub after: String,
    /// One line per decision, for the printed plan.
    pub notes: Vec<String>,
    pub record: Record,
    /// Run after the file is written: `opencode reload`, `claude mcp add`.
    pub post: Post,
}

/// What has to happen once the file is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Post {
    None,
    OpenCodeReload,
    ClaudeMcp,
    RemoveClaudeMcp,
}

impl Plan {
    /// Whether the file would change.
    pub(crate) fn changes(&self) -> bool {
        self.before.as_deref() != Some(self.after.as_str())
    }
}

/// Whether an agent's binary is on `PATH`.
pub(crate) fn installed(agent: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let names: Vec<String> = if cfg!(windows) {
        ["exe", "cmd", "bat"]
            .iter()
            .map(|ext| format!("{agent}.{ext}"))
            .collect()
    } else {
        vec![agent.to_string()]
    };
    std::env::split_paths(&path).any(|dir| names.iter().any(|name| dir.join(name).is_file()))
}

/// `<agent> --version`, first line, if it answers.
pub(crate) fn version(agent: &str) -> Option<String> {
    let output = std::process::Command::new(agent)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
}

// Removal may run from a different working directory.
fn agent_path(path: PathBuf) -> Result<PathBuf, CliError> {
    std::path::absolute(path)
        .map_err(|e| CliError::runtime("could not resolve the agent configuration path", e))
}

fn read_text(path: &Path) -> Result<Option<String>, CliError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::runtime(
            &format!("could not read {}", path.display()),
            e,
        )),
    }
}

// --- JSON key editing --------------------------------------------------------

fn get<'a>(map: &'a Map<String, Value>, path: &[String]) -> Option<&'a Value> {
    let (last, parents) = path.split_last()?;
    let mut current = map;
    for part in parents {
        current = current.get(part)?.as_object()?;
    }
    current.get(last)
}

/// Set, or with `None` remove, the value at `path`, pruning objects a removal
/// leaves empty.
fn set(map: &mut Map<String, Value>, path: &[String], value: Option<Value>) {
    let [head, rest @ ..] = path else { return };
    if rest.is_empty() {
        match value {
            Some(value) => {
                map.insert(head.clone(), value);
            }
            None => {
                map.remove(head);
            }
        }
        return;
    }
    if value.is_none() && !map.contains_key(head) {
        return;
    }
    let child = map
        .entry(head.clone())
        .or_insert_with(|| Value::Object(Map::new()));
    if !child.is_object() {
        if value.is_none() {
            return;
        }
        *child = Value::Object(Map::new());
    }
    if let Some(inner) = child.as_object_mut() {
        set(inner, rest, value);
        if inner.is_empty() {
            map.remove(head);
        }
    }
}

fn path_of(dotted: &str) -> Vec<String> {
    dotted.split('.').map(str::to_owned).collect()
}

fn render_json(map: &Map<String, Value>) -> Result<String, CliError> {
    serde_json::to_string_pretty(&Value::Object(map.clone()))
        .map(|text| text + "\n")
        .map_err(|e| CliError::runtime("could not render JSON", e))
}

/// A key belongs to setup only while it still holds the value we wrote.
/// A forced replacement of a user edit must restore that edit on removal.
fn owned_key<'a>(
    map: &Map<String, Value>,
    path: &[String],
    previous: Option<&'a Record>,
) -> Option<&'a JsonKey> {
    let current = get(map, path)?;
    previous?
        .keys
        .iter()
        .find(|key| key.path == path && key.after == *current)
}

/// A leaf-only undo record cannot reconstruct a scalar replaced by an object.
fn check_parents(map: &Map<String, Value>, path: &[String]) -> Result<(), CliError> {
    let mut current = map;
    for (index, part) in path.iter().enumerate().take(path.len().saturating_sub(1)) {
        let Some(value) = current.get(part) else {
            break;
        };
        current = value.as_object().ok_or_else(|| {
            CliError::Usage(format!(
                "{} is not a JSON object; left alone",
                path[..=index].join(".")
            ))
        })?;
    }
    Ok(())
}

fn set_keys(
    map: &mut Map<String, Value>,
    wanted: Vec<(Vec<String>, Value)>,
    previous: Option<&Record>,
) -> Vec<JsonKey> {
    wanted
        .into_iter()
        .map(|(path, after)| {
            let before = owned_key(map, &path, previous)
                .map(|key| key.before.clone())
                .unwrap_or_else(|| get(map, &path).cloned());
            set(map, &path, Some(after.clone()));
            JsonKey {
                path,
                before,
                after,
            }
        })
        .collect()
}

/// Undo [`set_keys`]: each key still holding what `setup` wrote goes back to
/// what it held before. Returns the keys left alone because they changed.
fn restore_keys(map: &mut Map<String, Value>, keys: &[JsonKey]) -> Vec<String> {
    let mut changed = Vec::new();
    for key in keys {
        if get(map, &key.path) == Some(&key.after) {
            set(map, &key.path, key.before.clone());
        } else {
            changed.push(key.path.join("."));
        }
    }
    changed
}

/// A previous run's keys this run no longer sets (a mode switched from
/// intercept to base URL, say), put back before the new ones go in.
fn drop_stale(map: &mut Map<String, Value>, previous: Option<&Record>, keep: &[Vec<String>]) {
    if let Some(previous) = previous {
        let stale: Vec<JsonKey> = previous
            .keys
            .iter()
            .filter(|key| !keep.contains(&key.path))
            .cloned()
            .collect();
        restore_keys(map, &stale);
    }
}

/// Whether every key of `want`, at any depth, is in `have` with the same value.
fn contains(have: &toml::Table, want: &toml::Table) -> bool {
    want.iter()
        .all(|(key, value)| match (have.get(key), value) {
            (Some(toml::Value::Table(have)), toml::Value::Table(want)) => contains(have, want),
            (Some(have), want) => have == want,
            (None, _) => false,
        })
}

/// Whether the first `x.y.z` in `text` is below `floor`. Unparseable text is
/// not reported as old.
fn older_than(text: &str, floor: (u32, u32, u32)) -> bool {
    let digits = text.trim_start_matches(|c: char| !c.is_ascii_digit());
    let mut parts = digits
        .split(|c: char| !c.is_ascii_digit())
        .take(3)
        .map(|part| part.parse::<u32>().ok());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Some(a)), Some(Some(b)), Some(Some(c))) => (a, b, c) < floor,
        _ => false,
    }
}

// --- Writing and undoing -----------------------------------------------------

/// Whether the file still reads as it did when `plan` was made.
pub(crate) fn is_current(plan: &Plan) -> Result<bool, CliError> {
    Ok(read_text(&plan.file)? == plan.before)
}

/// Write a planned file, creating its directory. Refused when the file has
/// changed since the plan was made: `after` is the whole file, and would take
/// the change with it.
pub(crate) fn write(plan: &Plan) -> Result<(), CliError> {
    if !is_current(plan)? {
        return Err(CliError::Runtime(format!(
            "{} changed while setup was running; left alone, run setup again",
            plan.file.display()
        )));
    }
    if let Some(dir) = plan.file.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| CliError::runtime(&format!("could not create {}", dir.display()), e))?;
    }
    crate::wrap::paths::replace(&plan.file, &plan.after)
        .map_err(|e| CliError::runtime(&format!("could not write {}", plan.file.display()), e))
}

/// What undoing one agent's wiring would write.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Undo {
    /// Write this text back.
    Write(String),
    /// The file was created by `setup` and holds nothing else: remove it.
    Delete,
    /// Nothing of ours is left in it.
    Nothing,
}

/// Compute the undo for `record`, and the keys left alone because the user
/// changed them since.
pub(crate) fn undo(record: &Record) -> Result<(Undo, Vec<String>), CliError> {
    // A file setup adopted rather than edited (Codex already pointing at the
    // proxy in the user's own words) holds nothing of ours. Without this, a
    // TOML file fell through to the JSON branch and failed the whole remove.
    if !record.block && record.keys.is_empty() {
        return Ok((Undo::Nothing, Vec::new()));
    }
    let Some(current) = read_text(&record.file)? else {
        return Ok((Undo::Nothing, Vec::new()));
    };
    let (next, changed) = if record.block {
        (configfile::clean_with(&current, &CODEX_MARKERS), Vec::new())
    } else {
        let mut map = match serde_json::from_str::<Value>(&current) {
            Ok(Value::Object(map)) => map,
            _ => {
                return Err(CliError::Runtime(format!(
                    "{} is no longer a JSON object; undo it by hand: {}",
                    record.file.display(),
                    record
                        .keys
                        .iter()
                        .map(|key| key.path.join("."))
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        };
        let changed = restore_keys(&mut map, &record.keys);
        if !record.existed && map.is_empty() {
            return Ok((Undo::Delete, changed));
        }
        let as_it_was = record.original.as_ref().filter(|original| {
            serde_json::from_str::<Value>(original).ok() == Some(Value::Object(map.clone()))
        });
        match as_it_was {
            Some(original) => (original.clone(), changed),
            None => (render_json(&map)?, changed),
        }
    };
    if record.block && !record.existed && next.trim().is_empty() {
        return Ok((Undo::Delete, changed));
    }
    if next == current {
        return Ok((Undo::Nothing, changed));
    }
    Ok((Undo::Write(next), changed))
}

// --- Status --------------------------------------------------------------------

/// Whether an agent's files point at this proxy right now, read off the files
/// themselves rather than the manifest: a user edit or a `wrap` session in
/// progress shows up as it is.
pub(crate) fn wired(agent: &str, endpoints: &Endpoints) -> Option<String> {
    match agent {
        "claude" => {
            let map = crate::wrap::settings::read_json(&claude_settings()).ok()?;
            let env = |name: &str| {
                get(&map, &["env".to_string(), name.to_string()])
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            if let Some((listen, _)) = &endpoints.intercept
                && env("HTTPS_PROXY").as_deref() == Some(&format!("http://{listen}"))
            {
                return Some(format!("intercept via HTTPS_PROXY=http://{listen}"));
            }
            let base = format!("http://127.0.0.1:{}", endpoints.port);
            env("ANTHROPIC_BASE_URL")
                .filter(|url| url.trim_end_matches('/') == base)
                .map(|url| format!("ANTHROPIC_BASE_URL={url}"))
        }
        "codex" => {
            let path = configfile::codex_home().join("config.toml");
            let table: toml::Table = std::fs::read_to_string(&path).ok()?.parse().ok()?;
            let url = table.get("openai_base_url")?.as_str()?.to_owned();
            url.starts_with(&format!("http://127.0.0.1:{}/", endpoints.port))
                .then(|| format!("openai_base_url={url}"))
        }
        "opencode" => {
            let text = std::fs::read_to_string(opencode_file()).ok()?;
            let map = opencode::parse_lenient(&text)?;
            let routed: Vec<&str> = opencode::PROVIDERS
                .iter()
                .filter(|(id, path)| {
                    get(&map, &path_of(&opencode::setting(id, "baseURL"))).and_then(Value::as_str)
                        == Some(opencode::base_url(endpoints.port, path).as_str())
                })
                .map(|(id, _)| *id)
                .collect();
            (!routed.is_empty()).then(|| format!("providers {}", routed.join(", ")))
        }
        _ => None,
    }
}

/// The upstream mounts an agent's traffic lands on, for the traffic column.
pub(crate) fn mounts(agent: &str) -> &'static [&'static str] {
    match agent {
        "claude" => &["anthropic", "anthropic-api"],
        "codex" => &["codex-desktop-chatgpt", "openai", "chatgpt-rest"],
        "opencode" => &["opencode-zen"],
        _ => &[],
    }
}

/// Group a list of records by agent, as the manifest keeps them.
pub(crate) type Records = BTreeMap<String, Record>;

#[cfg(test)]
mod tests;
