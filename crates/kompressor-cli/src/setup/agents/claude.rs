//! Claude Code.

use std::path::{Path, PathBuf};

use super::{
    ClaudeMode, Endpoints, Plan, Post, Record, agent_path, check_parents, drop_stale, get,
    original_of, owned_key, read_text, render_json, set_keys,
};
use crate::error::CliError;
use serde_json::Value;

// --- Claude Code ---------------------------------------------------------------

/// Claude Code's user settings: `$CLAUDE_CONFIG_DIR/settings.json`, else
/// `~/.claude/settings.json`.
pub(crate) fn claude_settings() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| super::super::service::home().join(".claude"))
        .join("settings.json")
}

/// The `env` entries Claude Code is given in `mode`.
pub(super) fn claude_env(
    mode: ClaudeMode,
    endpoints: &Endpoints,
) -> Result<Vec<(&'static str, String)>, String> {
    match mode {
        ClaudeMode::Intercept => {
            let (listen, ca) = endpoints.intercept.as_ref().ok_or(
                "the service runs no intercept listener ([proxy.intercept] listen); use \
                 --claude-mode base-url, or name an address there",
            )?;
            Ok(vec![
                ("HTTPS_PROXY", format!("http://{listen}")),
                ("NODE_EXTRA_CA_CERTS", ca.display().to_string()),
            ])
        }
        ClaudeMode::BaseUrl => Ok(vec![
            (
                "ANTHROPIC_BASE_URL",
                format!("http://127.0.0.1:{}", endpoints.port),
            ),
            // A custom base URL turns off Claude Code's deferred tool loading;
            // this asks for it back (see wrap's catalogue entry for claude).
            ("ENABLE_TOOL_SEARCH", "true".into()),
        ]),
    }
}

pub(crate) fn plan_claude(
    mode: ClaudeMode,
    with_mcp: bool,
    force: bool,
    endpoints: &Endpoints,
    previous: Option<&Record>,
) -> Result<Plan, CliError> {
    let file = agent_path(claude_settings())?;
    let before = read_text(&file)?;
    let mut map = crate::wrap::settings::read_json(&file)?;
    let env = claude_env(mode, endpoints).map_err(CliError::Usage)?;
    let mut notes = Vec::new();

    let keep: Vec<Vec<String>> = env
        .iter()
        .map(|(name, _)| vec!["env".to_string(), name.to_string()])
        .collect();
    drop_stale(&mut map, previous, &keep);

    for (name, value) in &env {
        let path = vec!["env".to_string(), name.to_string()];
        check_parents(&map, &path)?;
        let ours = owned_key(&map, &path, previous).is_some();
        if let Some(current) = get(&map, &path).and_then(Value::as_str)
            && current != value
            && !ours
            && !force
        {
            return Err(CliError::Usage(format!(
                "{} already sets env.{name} = {current:?}. Claude Code takes one value, and \
                 replacing it could cut off a proxy or CA you rely on. Remove it, or pass \
                 --force to replace it (the old value comes back on `setup remove`).",
                file.display()
            )));
        }
    }
    if mode == ClaudeMode::BaseUrl {
        notes.push(
            "base-url mode reaches the CLI only: Claude Desktop's Code tab overrides \
             ANTHROPIC_BASE_URL"
                .into(),
        );
    } else {
        notes.push(
            "HTTPS_PROXY also reaches every command Claude runs; hosts other than \
             api.anthropic.com are tunnelled unread, but stop the service only after \
             `setup remove`"
                .into(),
        );
    }
    let wanted = env
        .into_iter()
        .map(|(name, value)| {
            notes.push(format!("env.{name} = {value}"));
            (
                vec!["env".to_string(), name.to_string()],
                Value::String(value),
            )
        })
        .collect();
    let keys = set_keys(&mut map, wanted, previous);
    let remove_mcp = !with_mcp && previous.is_some_and(|record| record.mcp);
    if remove_mcp {
        notes.push(format!(
            "unregister MCP server `{}`",
            crate::wrap::mcp::SERVER_NAME
        ));
    }
    if with_mcp {
        notes.push(format!(
            "register MCP server `{}` (user scope) for ref:k_… retrieval outside the proxy",
            crate::wrap::mcp::SERVER_NAME
        ));
    }
    Ok(Plan {
        agent: "claude",
        after: render_json(&map)?,
        record: Record {
            file: file.clone(),
            existed: previous.map_or(before.is_some(), |record| record.existed),
            keys,
            block: false,
            mcp: with_mcp,
            mode: Some(mode),
            original: original_of(&before, previous),
        },
        file,
        before,
        notes,
        post: if with_mcp {
            Post::ClaudeMcp
        } else if remove_mcp {
            Post::RemoveClaudeMcp
        } else {
            Post::None
        },
    })
}

/// `claude mcp add --scope user` for the retrieval tools, replacing any
/// earlier registration of the same name.
pub(crate) fn register_claude_mcp(config: &Path) -> Result<(), String> {
    let binary = std::env::current_exe().map_err(|e| e.to_string())?;
    let _ = claude(&[
        "mcp",
        "remove",
        "--scope",
        "user",
        crate::wrap::mcp::SERVER_NAME,
    ]);
    claude(&[
        "mcp",
        "add",
        "--scope",
        "user",
        crate::wrap::mcp::SERVER_NAME,
        "--",
        &binary.display().to_string(),
        "mcp",
        "serve",
        "--config",
        &config.display().to_string(),
    ])
}

/// Take the retrieval tools back out of Claude Code's user configuration.
///
/// One that is not there any more is what was asked for. Claude Code fails the
/// removal, and taken as a failure it stopped every later `setup remove` too:
/// the entry the retry was waiting on could never go.
pub(crate) fn unregister_claude_mcp() -> Result<(), String> {
    let removed = claude(&[
        "mcp",
        "remove",
        "--scope",
        "user",
        crate::wrap::mcp::SERVER_NAME,
    ]);
    match removed {
        Err(_) if claude_mcp_registered() == Some(false) => Ok(()),
        // The file may be somewhere this does not know to look.
        Err(why) if why.contains("No MCP server named") => Ok(()),
        other => other,
    }
}

/// Whether Claude Code's user configuration names our server, or `None` when
/// it cannot be read. Read from the file, so an uninstalled `claude` answers
/// too.
fn claude_mcp_registered() -> Option<bool> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(super::super::service::home, PathBuf::from);
    let text = std::fs::read_to_string(dir.join(".claude.json")).ok()?;
    let config: Value = serde_json::from_str(&text).ok()?;
    Some(
        config
            .get("mcpServers")
            .and_then(|servers| servers.get(crate::wrap::mcp::SERVER_NAME))
            .is_some(),
    )
}

fn claude(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("claude")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("could not run claude: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let said = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "`claude {}` failed: {}",
            args.join(" "),
            said.lines().next().unwrap_or("").trim()
        ))
    }
}
