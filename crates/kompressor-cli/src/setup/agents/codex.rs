//! Codex.

use std::path::Path;

use super::{Endpoints, Plan, Post, Record, agent_path, contains, read_text};
use crate::error::CliError;
use crate::wrap::configfile;
use crate::wrap::configfile::{CodexAuth, Markers, Target};

/// Codex's block, distinct from `wrap`'s so neither strips the other's.
pub(crate) const CODEX_MARKERS: Markers = Markers {
    begin: "# --- kompressor setup: managed block, removed by `kompressor setup remove` ---",
    end: "# --- end kompressor setup ---",
    disabled: "# kompressor setup disabled this line: ",
};

// --- Codex -----------------------------------------------------------------------

/// The proxy URL Codex is given on a ChatGPT plan: the mount Codex Desktop
/// calls, which forwards to chatgpt.com with the plan's token.
pub(super) fn codex_subscription_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/backend-api/codex")
}

/// The block for this install's login.
pub(super) fn codex_target(port: u16, home: &Path, auth: CodexAuth) -> Target {
    match auth {
        // Observed on codex 0.166.0 with a ChatGPT login: `openai_base_url` in
        // config.toml pointed at the `/backend-api/codex` mount keeps the
        // plan's token, and the traffic reaches chatgpt.com through the proxy
        // (the desktop app reads the same file). The `/v1` mount in the file
        // is what made 0.164.0 send an API key instead.
        CodexAuth::Subscription => Target {
            path: home.join("config.toml"),
            head: vec![(
                "openai_base_url".into(),
                configfile::quoted(&codex_subscription_url(port)),
            )],
            tables: Vec::new(),
        },
        CodexAuth::ApiKey | CodexAuth::StoredApiKey => Target::codex_for(port, home, auth),
    }
}

pub(crate) fn plan_codex(
    endpoints: &Endpoints,
    previous: Option<&Record>,
) -> Result<Plan, CliError> {
    let home = agent_path(configfile::codex_home())?;
    let auth = configfile::codex_auth(&home);
    let target = codex_target(endpoints.port, &home, auth);
    let before = read_text(&target.path)?;
    let current = before.clone().unwrap_or_default();
    // A file that already says, in the user's own words, exactly what the
    // block would is left as it is: there is nothing for setup to own, and so
    // nothing for `remove` to take away from them.
    let outside = configfile::clean_with(&current, &CODEX_MARKERS);
    let wanted = configfile::inject_with(&target, "", &CODEX_MARKERS);
    if let (Ok(have), Ok(want)) = (
        outside.parse::<toml::Table>(),
        wanted.parse::<toml::Table>(),
    ) && contains(&have, &want)
    {
        return Ok(Plan {
            agent: "codex",
            record: Record {
                file: target.path.clone(),
                existed: true,
                block: false,
                ..Record::default()
            },
            file: target.path,
            before,
            after: outside,
            notes: vec!["already points at the proxy in your own settings; left as it is".into()],
            post: Post::None,
        });
    }
    let after = configfile::inject_with(&target, &current, &CODEX_MARKERS);
    if after.parse::<toml::Table>().is_err() {
        return Err(CliError::Usage(format!(
            "{} would not be valid TOML after the edit (is it valid now?); left alone",
            target.path.display()
        )));
    }
    let mut notes = vec![format!(
        "login: {}",
        match auth {
            CodexAuth::Subscription => "ChatGPT plan",
            CodexAuth::StoredApiKey => "API key stored by `codex login`",
            CodexAuth::ApiKey => "API key in OPENAI_API_KEY",
        }
    )];
    for (key, value) in &target.head {
        notes.push(format!("{key} = {value}"));
    }
    for table in &target.tables {
        notes.push(format!("[{}]", table.name));
    }
    if current.contains("openai_base_url") && !current.contains(CODEX_MARKERS.begin) {
        notes.push(
            "your own top-level settings of the same keys are commented out, and come back \
             on `setup remove`"
                .into(),
        );
    }
    Ok(Plan {
        agent: "codex",
        record: Record {
            file: target.path.clone(),
            existed: previous.map_or(before.is_some(), |record| record.existed),
            block: true,
            ..Record::default()
        },
        file: target.path,
        before,
        after,
        notes,
        post: Post::None,
    })
}
