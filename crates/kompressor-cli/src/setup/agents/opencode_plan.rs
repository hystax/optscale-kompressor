//! opencode.

use std::path::PathBuf;

use serde_json::Value;

use super::{
    Endpoints, Plan, Post, Record, agent_path, check_parents, drop_stale, get, older_than,
    original_of, owned_key, path_of, render_json, set_keys, version,
};
use crate::error::CliError;
use crate::wrap::opencode;

// --- opencode ----------------------------------------------------------------

/// The global opencode config `setup` edits: `opencode.jsonc` when it exists
/// (opencode reads it second, so it wins), else `opencode.json`.
pub(crate) fn opencode_file() -> PathBuf {
    let dir = opencode::config_dir();
    let jsonc = dir.join("opencode.jsonc");
    if jsonc.is_file() {
        jsonc
    } else {
        dir.join("opencode.json")
    }
}

pub(crate) fn plan_opencode(
    endpoints: &Endpoints,
    previous: Option<&Record>,
) -> Result<Plan, CliError> {
    let file = agent_path(opencode_file())?;
    let (before, mut map) = opencode::read_for_edit(&file)?;
    let mut notes = Vec::new();
    let mut wanted = Vec::new();
    for (id, path) in opencode::PROVIDERS {
        let dotted = opencode::setting(id, "baseURL");
        let key = path_of(&dotted);
        check_parents(&map, &key)?;
        let ours = owned_key(&map, &key, previous).is_some();
        let url = opencode::base_url(endpoints.port, path);
        if let Some(current) = get(&map, &key).and_then(Value::as_str)
            && !ours
            && current != url
        {
            notes.push(format!("{id}: left alone, already routed to {current}"));
            continue;
        }
        notes.push(format!("{id}: baseURL = {url}"));
        wanted.push((key, Value::String(url)));
        if *id == "openai" {
            let transport = path_of(&opencode::setting(id, "transport"));
            let mine = owned_key(&map, &transport, previous).is_some();
            if mine || get(&map, &transport).is_none() {
                wanted.push((transport, Value::String(opencode::OPENAI_TRANSPORT.into())));
            }
        }
    }
    let keep: Vec<Vec<String>> = wanted.iter().map(|(path, _)| path.clone()).collect();
    drop_stale(&mut map, previous, &keep);
    let keys = set_keys(&mut map, wanted, previous);
    if let Some(version) = version("opencode")
        && older_than(&version, (2, 2, 4))
    {
        notes.push(format!(
            "opencode {version} is older than 2.2.4, which does not reliably honour baseURL \
             (docs/OPENCODE.md)"
        ));
    }
    Ok(Plan {
        agent: "opencode",
        after: render_json(&map)?,
        record: Record {
            file: file.clone(),
            existed: previous.map_or(before.is_some(), |record| record.existed),
            keys,
            original: original_of(&before, previous),
            ..Record::default()
        },
        file,
        before,
        notes,
        post: Post::OpenCodeReload,
    })
}
