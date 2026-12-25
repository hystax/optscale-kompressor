use super::agents::Agent;
use super::inject::AttachedSettings;
use super::session::{batch_on_path, shell_quote};
use super::signals::exit_of;
use super::*;
use crate::error::CliError;
use kompressor_core::config::Config;

#[cfg(unix)]
fn status_of(script: &str) -> std::process::ExitStatus {
    std::process::Command::new("sh")
        .args(["-c", script])
        .status()
        .expect("sh runs")
}

/// `wrap` is transparent: the agent's status is the command's status. It
/// used to be 1 for every failure, and 0 for an agent a signal killed.
#[cfg(unix)]
#[test]
fn the_agents_exit_status_becomes_ours() {
    assert!(exit_of(status_of("exit 0")).is_ok());
    for code in [1, 2, 7, 42, 127, 255] {
        let error = exit_of(status_of(&format!("exit {code}"))).unwrap_err();
        assert!(
            matches!(error, CliError::AgentExit(c) if c == code),
            "{code}"
        );
        assert_eq!(error.code(), code);
    }
}

#[cfg(unix)]
#[test]
fn an_agent_killed_by_a_signal_is_not_a_success() {
    let killed = exit_of(status_of("kill -9 $$")).unwrap_err();
    assert_eq!(killed.code(), 137, "128 + SIGKILL");
    let terminated = exit_of(status_of("kill -15 $$")).unwrap_err();
    assert_eq!(terminated.code(), 143, "128 + SIGTERM");
}

/// Whatever the agent returned, the code handed to the shell is never 0
/// for a failure and never outside one byte.
#[test]
fn an_agent_exit_code_stays_a_failure_the_shell_can_report() {
    assert_eq!(CliError::AgentExit(3).code(), 3);
    assert_eq!(
        CliError::AgentExit(256).code(),
        1,
        "256 would wrap to success"
    );
    assert_eq!(CliError::AgentExit(-1).code(), 255);
    assert_eq!(CliError::AgentExit(0x1_02).code(), 2);
}

fn args() -> WrapArgs {
    WrapArgs {
        agent: None,
        args: Vec::new(),
        port: None,
        config: None,
        mode: None,
        no_proxy: false,
        attach: false,
        print: false,
        env: Vec::new(),
        list: false,
    }
}

#[tokio::test]
async fn cancelling_an_attachment_restores_every_claimed_setting() {
    let directory = tempfile::tempdir().unwrap();
    let target = settings::Target::claude_code(directory.path());
    let path = target.settings.clone();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = serde_json::json!({"env": {"ANTHROPIC_BASE_URL": "https://original"}});
    std::fs::write(&path, original.to_string()).unwrap();
    let (ready, started) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut attached = AttachedSettings {
            target,
            keys: Vec::new(),
        };
        attached
            .claim("ANTHROPIC_BASE_URL", "http://127.0.0.1:8817")
            .unwrap();
        attached.claim("ENABLE_TOOL_SEARCH", "false").unwrap();
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
        drop(attached);
    });
    started.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let restored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(restored, original);
}

#[test]
fn windows_batch_lookup_preserves_path_order_and_spaces() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first bin");
    let second = directory.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    std::fs::write(first.join("agent.cmd"), "@echo first").unwrap();
    std::fs::write(second.join("agent.cmd"), "@echo second").unwrap();
    let path = Some(std::env::join_paths([&first, &second]).unwrap());
    assert_eq!(
        batch_on_path("agent", path.clone()),
        Some(first.join("agent.cmd"))
    );
    assert_eq!(batch_on_path("missing-agent", path.clone()), None);
    assert_eq!(batch_on_path("agent.exe", path), None);
    assert_eq!(
        batch_on_path(first.join("agent").to_str().unwrap(), None),
        Some(first.join("agent.cmd"))
    );
}

/// A launcher planted in the working directory -- a cloned repository's
/// own `codex.cmd` -- is never picked for a bare agent name, with or
/// without a match on `PATH`.
#[test]
fn windows_batch_lookup_never_searches_the_working_directory() {
    let name = format!("kompressor-planted-{}", std::process::id());
    let planted = std::env::current_dir().unwrap().join(format!("{name}.cmd"));
    std::fs::write(&planted, "@echo planted").unwrap();
    let installed = tempfile::tempdir().unwrap();
    let path = Some(std::env::join_paths([installed.path()]).unwrap());
    let without = batch_on_path(&name, path.clone());
    std::fs::write(installed.path().join(format!("{name}.cmd")), "@echo ok").unwrap();
    let with = batch_on_path(&name, path);
    let _ = std::fs::remove_file(&planted);
    assert_eq!(without, None, "the working directory's launcher was picked");
    assert_eq!(with, Some(installed.path().join(format!("{name}.cmd"))));
}

#[test]
fn printed_values_survive_the_shell() {
    assert_eq!(
        shell_quote("http://127.0.0.1:8817/v1"),
        "http://127.0.0.1:8817/v1"
    );
    // opencode's overlay is JSON: unquoted, the shell strips its quotes.
    assert_eq!(shell_quote(r#"{"a":"b"}"#), r#"'{"a":"b"}'"#);
    assert_eq!(shell_quote("it's"), r#"'it'\''s'"#);
    assert_eq!(shell_quote(""), "''");
}

#[test]
fn the_port_comes_from_the_flag_then_the_config() {
    let config = Config::default();
    assert_eq!(resolve_port(&args(), &config).unwrap(), 8817);

    let mut explicit = args();
    explicit.port = Some(9000);
    assert_eq!(resolve_port(&explicit, &config).unwrap(), 9000);

    let mut moved = Config::default();
    moved.server.listen = "127.0.0.1:9999".into();
    assert_eq!(
        resolve_port(&args(), &moved).unwrap(),
        9999,
        "a configured listener is where a user expects the proxy"
    );
}

#[test]
fn an_agents_variables_are_resolved_against_the_port() {
    let claude = Agent::find("claude").unwrap();
    let env = resolve_env(Some(claude), &[], 8817, |_| false).unwrap();
    assert_eq!(
        env,
        vec![
            (
                "ANTHROPIC_BASE_URL".to_string(),
                "http://127.0.0.1:8817".to_string()
            ),
            // Not a URL, and set for a different reason: see `fixed_env`.
            ("ENABLE_TOOL_SEARCH".to_string(), "true".to_string()),
        ]
    );
}

#[test]
fn an_override_replaces_a_catalogue_entry_rather_than_duplicating_it() {
    let claude = Agent::find("claude").unwrap();
    let env = resolve_env(
        Some(claude),
        &["ANTHROPIC_BASE_URL=v1".to_string()],
        8817,
        |_| false,
    )
    .unwrap();
    let urls: Vec<_> = env
        .iter()
        .filter(|(name, _)| name == "ANTHROPIC_BASE_URL")
        .collect();
    assert_eq!(urls.len(), 1, "one base URL, not two conflicting ones");
    assert_eq!(urls[0].1, "http://127.0.0.1:8817/v1");
}

#[test]
fn a_fixed_variable_is_set_but_never_overrides_the_users_own() {
    let claude = Agent::find("claude").unwrap();

    // Absent: the wrap supplies it, because Claude Code inlines every tool
    // schema without it once the base URL is custom.
    let supplied = fixed_env_to_set(Some(claude), |_| false);
    assert_eq!(
        supplied,
        vec![("ENABLE_TOOL_SEARCH".to_string(), "true".to_string())]
    );

    // Present: the user decided, and the wrap does not argue.
    let deferred = fixed_env_to_set(Some(claude), |_| true);
    assert!(
        deferred.is_empty(),
        "a value the user chose must survive the wrap: {deferred:?}"
    );
}

#[test]
fn wrapping_nothing_at_all_is_refused_with_advice() {
    let error = resolve_env(None, &[], 8817, |_| false).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("--env"),
        "the error has to say how to wrap an unlisted tool: {message}"
    );
}

#[test]
fn an_unlisted_tool_can_still_be_wrapped_by_naming_its_variable() {
    let env = resolve_env(None, &["LLM_BASE_URL=v1".to_string()], 9000, |_| false).unwrap();
    assert_eq!(
        env,
        vec![(
            "LLM_BASE_URL".to_string(),
            "http://127.0.0.1:9000/v1".to_string()
        )]
    );
}
