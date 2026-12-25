//! `setup`, against homes that are not this one.

use std::io::Write;
use std::path::Path;

use crate::support::{kompressor, write};
use assert_cmd::Command;
use predicates::prelude::*;

// Linux only: service detection (`systemctl show`) is compiled out elsewhere,
// so on macOS the simulated unit would never be found.
#[cfg(target_os = "linux")]
#[test]
fn setup_restarts_an_inactive_service_even_when_its_files_are_unchanged() {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::write(&config, format!("[server]\nlisten = \"{address}\"\n")).unwrap();
    let systemctl = dir.path().join("systemctl");
    let restarted = dir.path().join("restarted");
    // Only the user manager has a unit. No real service manager is invoked.
    std::fs::write(&systemctl, format!(
        "#!/bin/sh\n[ \"$1\" = --user ] || exit 1\ncase \"$2\" in\nshow) printf '%s\\n' 'LoadState=loaded' 'ActiveState=inactive' 'ExecStart={{ path={} ; argv[]=kompressor serve --config {} ; }}';;\nrestart) printf restarted > '{}';;\nesac\n",
        env!("CARGO_BIN_EXE_kompressor"), config.display(), restarted.display()
    )).unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut requests = 0;
        while requests < 3 && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let _ = socket.read(&mut [0; 1024]);
                    socket
                        .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .unwrap();
                    requests += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        }
        requests
    });
    let run = |no_restart: bool| {
        let mut command = kompressor();
        command
            .env("PATH", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("CODEX_HOME", dir.path().join("codex"))
            .env_remove("OPENAI_API_KEY")
            .args(["setup", "--agents", "codex", "--yes", "--config"])
            .arg(&config);
        if no_restart {
            command.arg("--no-restart");
        }
        command.assert().success();
    };
    run(true);
    assert!(!restarted.exists());
    let agent_config = dir.path().join("codex/config.toml");
    let before = std::fs::read_to_string(&agent_config).unwrap();
    run(false);
    assert!(
        restarted.exists(),
        "an unchanged overlay must not suppress recovery"
    );
    assert_eq!(std::fs::read_to_string(agent_config).unwrap(), before);
    assert_eq!(server.join().unwrap(), 3);
}

fn isolated_setup(dir: &Path) -> Command {
    let mut cmd = kompressor();
    cmd.current_dir(dir)
        .env("PATH", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("CLAUDE_CONFIG_DIR", "claude-home")
        // Without it these edit the real `~/.codex` of whoever runs them.
        .env("CODEX_HOME", dir.join("codex-home"))
        .arg("setup");
    cmd
}

fn setup_agent(dir: &Path, agent: &str) -> Command {
    let config = dir.join("config.toml");
    std::fs::write(&config, "[server]\nlisten = \"127.0.0.1:1\"\n").unwrap();
    let mut cmd = isolated_setup(dir);
    cmd.args([
        "--agents",
        agent,
        "--claude-mode",
        "base-url",
        "--yes",
        "--no-restart",
        "--config",
    ])
    .arg(config);
    cmd
}

#[test]
fn setup_rerun_respects_a_changed_claude_route_even_after_force_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    setup_agent(root, "claude")
        .arg("--force")
        .assert()
        .success();
    let file = root.join("claude-home/settings.json");
    let mut settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    settings["env"]["ANTHROPIC_BASE_URL"] = "https://custom.example".into();
    std::fs::write(&file, settings.to_string()).unwrap();
    setup_agent(root, "claude")
        .arg("--dry-run")
        .assert()
        .stderr(predicate::str::contains("SKIPPED"));
    setup_agent(root, "claude")
        .arg("--force")
        .assert()
        .success();
    isolated_setup(root)
        .args(["remove", "--agents", "claude", "--yes"])
        .assert()
        .success();
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(
        restored,
        serde_json::json!({"env":{"ANTHROPIC_BASE_URL":"https://custom.example"}})
    );
}

#[test]
fn setup_remove_resolves_relative_agent_paths_from_the_original_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    setup_agent(root, "claude")
        .arg("--force")
        .assert()
        .success();
    let other = root.join("other");
    std::fs::create_dir(&other).unwrap();
    isolated_setup(root)
        .current_dir(other)
        .args(["remove", "--agents", "claude", "--yes"])
        .assert()
        .success();
    assert!(!root.join("claude-home/settings.json").exists());
}

#[cfg(unix)]
#[test]
fn setup_rerun_removes_mcp_even_when_settings_are_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude = root.join("claude");
    std::fs::write(&claude, "#!/bin/sh\necho \"$2\" >> calls\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
    setup_agent(root, "claude")
        .args(["--force", "--with-mcp"])
        .assert()
        .success();
    setup_agent(root, "claude")
        .arg("--force")
        .assert()
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("calls")).unwrap(),
        "remove\nadd\nremove\n"
    );
}

/// One agent's settings file that is no longer JSON is that agent's problem.
/// It used to end the whole removal before anything was undone: every other
/// agent stayed pointed at the proxy, and there was no way to finish short of
/// repairing the file.
#[test]
fn setup_remove_undoes_the_other_agents_when_one_file_cannot_be_undone() {
    const CODEX: &str = "model = \"m\"\n";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let codex = root.join("codex-home/config.toml");
    std::fs::create_dir(root.join("codex-home")).unwrap();
    std::fs::write(&codex, CODEX).unwrap();
    setup_agent(root, "claude,codex")
        .arg("--force")
        .assert()
        .success();
    assert_ne!(std::fs::read_to_string(&codex).unwrap(), CODEX, "edited");

    let settings = root.join("claude-home/settings.json");
    let good = std::fs::read_to_string(&settings).unwrap();
    // What a hand edit leaves: a comment, which strict JSON does not have.
    std::fs::write(&settings, format!("// mine\n{good}")).unwrap();

    let remove = || {
        let mut cmd = isolated_setup(root);
        cmd.args(["remove", "--yes"]);
        cmd
    };
    // A dry run says the same thing the real run will, and changes nothing.
    let edited = std::fs::read_to_string(&codex).unwrap();
    remove()
        .arg("--dry-run")
        .assert()
        .failure()
        .stderr(predicate::str::contains("claude"));
    assert_eq!(std::fs::read_to_string(&codex).unwrap(), edited);

    remove()
        .assert()
        .failure()
        .stderr(predicate::str::contains("claude"));
    assert_eq!(
        std::fs::read_to_string(&codex).unwrap(),
        CODEX,
        "codex was undone all the same"
    );
    assert!(
        std::fs::read_to_string(&settings)
            .unwrap()
            .starts_with("// mine"),
        "the file that could not be read was left alone"
    );

    // Repaired, the same command finishes the job.
    std::fs::write(&settings, good).unwrap();
    remove().assert().success();
    assert!(!settings.exists());
}

#[cfg(unix)]
#[test]
fn setup_remove_can_retry_a_failed_mcp_unregistration() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude = root.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\necho \"$2\" >> calls\nexit ${FAIL:-0}\n",
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
    setup_agent(root, "claude")
        .args(["--force", "--with-mcp"])
        .assert()
        .success();
    let remove = || {
        let mut cmd = isolated_setup(root);
        cmd.args(["remove", "--agents", "claude", "--yes"]);
        cmd
    };
    remove().env("FAIL", "1").assert().failure();
    remove().assert().success();
    assert_eq!(
        std::fs::read_to_string(root.join("calls")).unwrap(),
        "remove\nadd\nremove\nremove\n"
    );
}

/// The user took the MCP entry out by hand, and Claude Code fails to remove
/// what is not there. Nothing would ever put it back, so a removal that waited
/// for it never finished, and left every other agent on the proxy.
#[cfg(unix)]
#[test]
fn setup_remove_finishes_when_the_mcp_entry_is_already_gone() {
    use std::os::unix::fs::PermissionsExt;
    const CODEX: &str = "model = \"m\"\nopenai_base_url = \"http://127.0.0.1:2/v1\"\n";
    for (fail, known) in [
        (
            "No MCP server named \"optscale_kompressor\" in user scope",
            false,
        ),
        ("some other wording", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let claude = root.join("claude");
        std::fs::write(
            &claude,
            "#!/bin/sh\n[ -z \"$FAIL\" ] || { echo \"$FAIL\" >&2; exit 1; }\n",
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        let codex = root.join("codex-home/config.toml");
        std::fs::create_dir(root.join("codex-home")).unwrap();
        std::fs::write(&codex, CODEX).unwrap();
        setup_agent(root, "claude,codex")
            .args(["--force", "--with-mcp"])
            .assert()
            .success();
        if known {
            std::fs::write(root.join("claude-home/.claude.json"), "{\"mcpServers\":{}}").unwrap();
        }
        isolated_setup(root)
            .args(["remove", "--agents", "claude,codex", "--yes"])
            .env("FAIL", fail)
            .assert()
            .success();
        assert!(!root.join("claude-home/settings.json").exists());
        assert_eq!(std::fs::read_to_string(&codex).unwrap(), CODEX);
    }
}

/// The package's install script, run against a scratch root.
#[cfg(target_os = "linux")]
#[test]
fn a_package_upgrade_leaves_permissions_the_operator_chose() {
    use std::os::unix::fs::PermissionsExt;
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/debian/postinst"),
    )
    .unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let chmod = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // (version configured before, state directory before, config, state, database)
    for (previous, state_was, config_is, state_is, db_is) in [
        ("", 0o755, 0o644, 0o755, 0o640),
        ("2.7.2", 0o750, 0o640, 0o750, 0o640),
        ("2.7.2", 0o700, 0o640, 0o755, 0o644),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (etc, state) = (root.join("etc/kompressor"), root.join("var/lib/kompressor"));
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let config = write(&etc, "config.toml", "");
        let db = write(&state, "refs.db", "");
        chmod(&config, 0o640);
        chmod(&db, 0o640);
        chmod(&state, state_was);
        let rooted = script
            .replace("/etc/kompressor", etc.to_str().unwrap())
            .replace("/var/lib/kompressor", state.to_str().unwrap());
        let stubs = "getent() { :; }; adduser() { :; }; addgroup() { :; }; chown() { :; }\n";
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("{stubs}{rooted}"),
                "postinst",
                "configure",
                previous,
            ])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(mode(&config), config_is, "config, from {previous:?}");
        assert_eq!(mode(&state), state_is, "state, from {state_was:o}");
        assert_eq!(mode(&db), db_is, "database, from {state_was:o}");
    }
}

#[test]
fn setup_rerun_keeps_opencode_route_and_transport_edits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let run = || {
        setup_agent(root, "opencode")
            .arg("--force")
            .assert()
            .success();
    };
    run();
    let file = root.join("xdg/opencode/opencode.json");
    let mut settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    settings["providers"]["anthropic"]["settings"]["baseURL"] = "https://custom.example".into();
    settings["providers"]["openai"]["settings"]["transport"] = "websocket".into();
    std::fs::write(&file, settings.to_string()).unwrap();
    run();
    let actual: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(actual, settings);
}

#[test]
fn setup_never_replaces_a_non_object_parent_to_insert_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("xdg/opencode/opencode.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let original = r#"{"providers":{"openai":"existing"}}"#;
    std::fs::write(&file, original).unwrap();
    setup_agent(root, "opencode")
        .arg("--force")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "providers.openai is not a JSON object",
        ));
    assert_eq!(std::fs::read_to_string(file).unwrap(), original);
}

#[test]
fn setup_leaves_an_existing_local_opencode_gateway_and_its_transport_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("xdg/opencode/opencode.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let gateway = serde_json::json!({"settings":{"baseURL":"http://127.0.0.1:4000/v1"}});
    let original = serde_json::json!({"providers":{"openai":gateway}});
    std::fs::write(&file, original.to_string()).unwrap();
    setup_agent(root, "opencode")
        .arg("--force")
        .assert()
        .success();
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(settings["providers"]["openai"], gateway);
    assert_eq!(
        settings["providers"]["anthropic"]["settings"]["baseURL"],
        "http://127.0.0.1:1/v1"
    );
}

#[test]
fn setup_no_dashboard_empties_the_stats_listener_and_a_plain_rerun_restores_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        "[server]\nlisten = \"127.0.0.1:1\"\nstats_listen = \"127.0.0.1:18818\"\n",
    )
    .unwrap();
    let overlay = dir.path().join("config.d/50-setup.toml");
    let run = |no_dashboard: bool| {
        let mut cmd = isolated_setup(dir.path());
        cmd.env("CODEX_HOME", dir.path().join("codex"))
            .env_remove("OPENAI_API_KEY")
            .args([
                "--agents",
                "codex",
                "--yes",
                "--no-restart",
                "--force",
                "--config",
            ])
            .arg(&config);
        if no_dashboard {
            cmd.arg("--no-dashboard");
        }
        cmd.assert().success()
    };

    let out = run(true);
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        stderr.contains("dashboard off (--no-dashboard)"),
        "{stderr}"
    );
    assert!(!stderr.contains("Dashboard:"), "{stderr}");
    let text = std::fs::read_to_string(&overlay).unwrap();
    assert!(text.contains("stats_listen = \"\""), "{text}");

    let out = run(false);
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        stderr.contains("dashboard http://127.0.0.1:18818/"),
        "{stderr}"
    );
    let text = std::fs::read_to_string(&overlay).unwrap();
    assert!(
        !text.contains("stats_listen"),
        "the base's own address is kept: {text}"
    );
}
