//! `serve` and `mcp serve`, as processes.

use crate::support::{MCP_PLAIN, no_config_dir, scratch_dir};
use std::io::Write;
use std::path::Path;

/// `mcp serve` fronting one server, answering `tools/list`.
///
/// The fronted server is this binary too, but reading a configuration that
/// names no servers. Pointing it at its own configuration would test the same
/// guard, and a regression in that guard would then fork without bound rather
/// than fail. That the spawned process is told it is fronted is covered against
/// a fake server in `kompressor-mcp`'s `tests/proxy.rs`.
///
/// Returns every tool name it listed. With `fronted` set, the process is
/// started as though some other kompressor had spawned it.
fn mcp_proxy_tool_names(fronted: bool) -> Vec<String> {
    let dir = scratch_dir();
    let inner = dir.join("inner.toml");
    std::fs::write(&inner, MCP_PLAIN).unwrap();
    let servers = format!(
        "[[mcp.servers]]\nname = \"inner\"\ncommand = {binary:?}\n\
         args = [\"mcp\", \"serve\", \"--config\", {inner:?}]\n",
        binary = env!("CARGO_BIN_EXE_kompressor"),
        inner = inner.to_str().unwrap(),
    );
    mcp_serve_tools_list(&dir, &servers, fronted).0
}

/// Run `mcp serve` with `servers` appended to [`MCP_PLAIN`], ask `tools/list`,
/// and hang up. Returns the tool names and everything written to stderr.
fn mcp_serve_tools_list(dir: &Path, servers: &str, fronted: bool) -> (Vec<String>, String) {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;

    let outer = dir.join("mcp-proxy.toml");
    std::fs::write(&outer, format!("{MCP_PLAIN}\n{servers}")).unwrap();

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_kompressor"));
    command
        .args(["mcp", "serve", "--config"])
        .arg(&outer)
        .env_remove("KOMPRESSOR_CONFIG")
        .env_remove("KOMPRESSOR_MCP_FRONTED")
        .env("XDG_CONFIG_HOME", no_config_dir())
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if fronted {
        command.env("KOMPRESSOR_MCP_FRONTED", "1");
    }
    let mut child = command.spawn().expect("mcp serve starts");

    let mut stdin = child.stdin.take().unwrap();
    for message in [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    // Stdin stays open until the answer is in: closing it ends the session.
    let listed = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(&line).expect("one JSON message a line")
        })
        .find(|message| message["id"] == 2)
        .expect("an answer to tools/list");
    drop(stdin);
    let _ = child.wait();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();

    let names = listed["result"]["tools"]
        .as_array()
        .expect("a tool list")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    (names, stderr)
}

/// `mcp serve` with `[[mcp.servers]]` is proxy mode: ours unprefixed, the
/// fronted server's under its name.
#[test]
fn mcp_serve_fronts_the_servers_it_names() {
    let names = mcp_proxy_tool_names(false);
    assert!(
        names.iter().any(|n| n == "optscale_kompressor_retrieve"),
        "ours, unprefixed: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|n| n == "inner__optscale_kompressor_retrieve"),
        "the fronted server's, prefixed: {names:?}"
    );
}

/// A process started as somebody's fronted server ignores `[[mcp.servers]]`
/// and serves only its own tools: the guard that keeps a self-referential
/// configuration from recursing.
#[test]
fn a_fronted_mcp_serve_ignores_its_own_servers() {
    let names = mcp_proxy_tool_names(true);
    assert!(
        names.iter().any(|n| n == "optscale_kompressor_retrieve"),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("__")),
        "nothing may be fronted: {names:?}"
    );
}

/// A server that cannot be fronted says why, on stderr, where a runtime keeps
/// a stdio server's log — and stdout stays nothing but the protocol, which the
/// listing parsing every stdout line as JSON-RPC already holds to.
#[test]
fn mcp_serve_logs_a_server_it_could_not_front_to_stderr() {
    let dir = scratch_dir();
    let (names, stderr) =
        mcp_serve_tools_list(&dir, "[[mcp.servers]]\nname = \"nowhere\"\n", false);
    assert!(
        names.iter().any(|n| n == "optscale_kompressor_retrieve"),
        "{names:?}"
    );
    assert!(
        stderr.contains("mcp server not fronted"),
        "nothing said why: {stderr:?}"
    );
    assert!(
        stderr.contains("nowhere") && stderr.contains("names neither command nor url"),
        "the reason names the server: {stderr:?}"
    );
}

/// `serve` as `kompressor wrap` starts it: stdin is a pipe the wrap holds.
fn supervised_serve() -> std::process::Child {
    supervised_serve_with(&[])
}

fn supervised_serve_with(extra: &[&std::ffi::OsStr]) -> std::process::Child {
    std::process::Command::new(env!("CARGO_BIN_EXE_kompressor"))
        .args([
            "serve",
            "--api",
            "--listen",
            "127.0.0.1:0",
            "--stop-on-stdin",
        ])
        .args(extra)
        .env_remove("KOMPRESSOR_CONFIG")
        .env("XDG_CONFIG_HOME", no_config_dir())
        .current_dir(scratch_dir())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("serve starts")
}

/// Poll for exit, since `std` has no wait with a timeout.
fn exited_within(child: &mut std::process::Child, limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if child.try_wait().expect("the child can be polled").is_some() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// The stop request a wrap session sends instead of a signal, which is the only
/// way it can stop its proxy on Windows. Before this, every wrap there left the
/// proxy running after the agent exited.
#[test]
fn a_supervised_proxy_stops_on_the_stop_line() {
    let mut child = supervised_serve();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "stop").unwrap();
    let stopped = exited_within(&mut child, std::time::Duration::from_secs(20));
    if !stopped {
        let _ = child.kill();
    }
    assert!(stopped, "serve ignored the stop line");
    assert!(
        child.wait().unwrap().success(),
        "a requested stop is a clean exit"
    );
}

/// A proxy whose owner has gone (exited while others used it, or was killed)
/// keeps serving while a live session holds its marker, and stops by itself,
/// cleanly, once the last one lets go. Before this nothing ever stopped it: no
/// later session owns it, and on Windows it has no window to close.
#[test]
fn an_orphaned_proxy_stops_once_no_session_uses_it() {
    // An assertion failure must not leave a proxy running after the test.
    struct ReapOnDrop(std::process::Child);
    impl Drop for ReapOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let clients = tempfile::tempdir().unwrap();
    let live = clients.path().join(format!("{}.held", std::process::id()));
    let marker = std::fs::File::create(&live).unwrap();
    marker.lock().unwrap();
    // A dead session's marker: nobody holds its lock, so it must not count.
    // Zero cannot be the proxy's own pid, which the sweep skips.
    let dead = clients.path().join("0.held");
    std::fs::File::create(&dead).unwrap();

    let mut child = ReapOnDrop(supervised_serve_with(&[
        "--stop-when-unused".as_ref(),
        clients.path().as_os_str(),
    ]));
    let child = &mut child.0;
    drop(child.stdin.take());

    // Startup and the first sweep can take more than six seconds on a busy
    // runner. Observe a sweep before starting the keep-alive window; merely
    // seeing a process that has not exited says nothing about its readiness.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while dead.exists() {
        let status = child.try_wait().expect("the child can be polled");
        assert!(
            status.is_none(),
            "proxy exited before its first sweep: {status:?}"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "the dead session's marker was not reaped"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let exited_while_used = exited_within(child, std::time::Duration::from_secs(6));
    assert!(!exited_while_used, "stopped while a live session used it");

    marker.unlock().unwrap();
    drop(marker);
    let stopped = exited_within(child, std::time::Duration::from_secs(20));
    assert!(stopped, "an unused orphaned proxy kept running");
    assert!(
        child.wait().unwrap().success(),
        "stopping when unused is a clean exit"
    );
}

/// What a .NET supervisor writes: a UTF-8 byte-order mark, a line that is not
/// UTF-8 at all, then the stop with a CRLF ending. Neither of the first two may
/// end the listener, or the stop that follows is never heard.
#[test]
fn a_supervised_proxy_stops_after_a_bom_and_a_line_that_is_not_utf8() {
    let mut child = supervised_serve();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"\xFF\xFEnoise\r\n").unwrap();
    stdin.write_all(b"\xEF\xBB\xBFstop\r\n").unwrap();
    stdin.flush().unwrap();
    let stopped = exited_within(&mut child, std::time::Duration::from_secs(20));
    if !stopped {
        let _ = child.kill();
    }
    assert!(stopped, "serve ignored a BOM-prefixed stop line");
    assert!(
        child.wait().unwrap().success(),
        "a requested stop is a clean exit"
    );
}

/// The wrap that started a proxy can exit while another session still uses it.
/// Its end of the pipe closes then, and that must not take the proxy down.
#[test]
fn a_supervised_proxy_outlives_its_supervisor() {
    let mut child = supervised_serve();
    drop(child.stdin.take());
    let exited = exited_within(&mut child, std::time::Duration::from_secs(2));
    let _ = child.kill();
    let _ = child.wait();
    assert!(!exited, "end of input stopped the proxy");
}

/// What `serve` logs to stdout from start to a clean stop, with `NO_COLOR`
/// set to `no_color` or absent.
fn serve_stdout(no_color: Option<&str>) -> String {
    use std::io::Read;
    let dir = scratch_dir();
    // The human-readable format: JSON lines carry no colour to begin with.
    let config = dir.join("text-log.toml");
    std::fs::write(&config, format!("{MCP_PLAIN}\n[log]\nformat = \"text\"\n")).unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_kompressor"));
    command
        .args([
            "serve",
            "--api",
            "--listen",
            "127.0.0.1:0",
            "--stop-on-stdin",
            "--config",
        ])
        .arg(&config)
        .env_remove("KOMPRESSOR_CONFIG")
        .env_remove("RUST_LOG")
        .env_remove("NO_COLOR")
        .env("XDG_CONFIG_HOME", no_config_dir())
        .current_dir(&dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(value) = no_color {
        command.env("NO_COLOR", value);
    }
    let mut child = command.spawn().expect("serve starts");
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "stop").unwrap();
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(child.wait().unwrap().success());
    stdout
}

/// `serve` logs in colour unless `NO_COLOR` says not to. Routing `mcp serve`'s
/// log to stderr passed an explicit "colour on" for stdout, which overrides
/// the variable: an operator's `NO_COLOR=1` stopped working for every command
/// that logs.
#[test]
fn serve_honours_no_color_in_its_log() {
    let plain = serve_stdout(Some("1"));
    assert!(plain.contains("listening"), "it did log: {plain:?}");
    assert!(
        !plain.contains('\u{1b}'),
        "NO_COLOR is set and the log is coloured: {plain:?}"
    );
    let coloured = serve_stdout(None);
    assert!(
        coloured.contains('\u{1b}'),
        "the default is unchanged: {coloured:?}"
    );
}
