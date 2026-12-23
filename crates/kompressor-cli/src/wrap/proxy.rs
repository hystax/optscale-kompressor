//! Starting, sharing and stopping the proxy a wrap session runs behind.
//!
//! The awkward part is not starting one. It is that two `kompressor wrap`
//! sessions in two terminals should share a proxy, and neither of them knows
//! about the other. The rule that makes that work is reference counting through
//! the filesystem: each session drops a marker file naming itself, the last
//! session to remove its marker stops the proxy, and a marker whose owner has
//! died does not count. See [`super::paths::ProcessId`] for why "has died" is
//! answered with a start time rather than a bare pid.
//!
//! A proxy this process did **not** start is never stopped by it. Someone ran
//! `kompressor serve` deliberately; a wrap session exiting is not a reason to
//! take it away.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use kompressor_core::config::{Config, EnvEffect, Upstream};

use super::paths::Paths;
use crate::error::CliError;

/// How long to wait for a freshly started proxy to answer `/healthz`.
///
/// Generous because the first start compiles nothing but does open a SQLite
/// database and, with `code-aware`, registers nine tree-sitter grammars. A
/// timeout that fires on a loaded machine would send the user hunting for a
/// configuration problem that is not there.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const READY_POLL: Duration = Duration::from_millis(200);

/// How long a proxy asked to stop gets before it is killed.
///
/// By the time a session stops its proxy the agent has exited, so there are no
/// connections left to drain and a healthy proxy is gone in well under a
/// second. This only bounds a proxy that is wedged.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// [`STOP_TIMEOUT`] once this process has been asked to stop: well inside the
/// five seconds Windows allows after a closed window or a logoff. A wrap ended
/// there before its kill would leave the proxy running in its own hidden
/// console, which nothing closes.
const HURRIED_STOP_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_POLL: Duration = Duration::from_millis(100);

/// How the proxy behind this session came to exist, which decides who may stop
/// it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ownership {
    /// This session started it, so this session may stop it.
    Started,
    /// It was already listening. Left alone on exit.
    Adopted,
}

pub struct Proxy {
    pub port: u16,
    pub ownership: Ownership,
    pub log_path: PathBuf,
    /// The proxy process, for one this session started. Its standard input is
    /// how [`stop`] asks it to go; dropping it unstopped closes that pipe,
    /// which the proxy takes as "keep running".
    pub child: Option<std::process::Child>,
}

/// Whether something is already serving `/healthz` on `port`.
pub async fn is_serving(client: &reqwest::Client, port: u16) -> bool {
    client
        .get(format!("http://127.0.0.1:{port}/healthz"))
        .timeout(Duration::from_millis(1500))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Whether a TCP port can be bound right now.
fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The first free port at or above `start`.
///
/// Only consulted when the preferred port is occupied by something that is not
/// a kompressor proxy — a wrap session must not fail because an unrelated
/// service happens to own 8817.
pub fn find_free_port(start: u16) -> Result<u16, CliError> {
    (start..start.saturating_add(64))
        .find(|port| port_is_free(*port))
        .ok_or_else(|| {
            CliError::Runtime(format!(
                "no free port in {start}..{}; pass --port to choose one",
                start.saturating_add(64)
            ))
        })
}

/// Write the configuration the supervised proxy will run under.
///
/// Built by layering the agent's upstreams onto the user's own configuration
/// rather than replacing it, so a wrap session honours the mode, the store
/// paths and the retention the user already configured. An upstream whose name
/// the user has already defined is left alone: an explicit mount is a decision,
/// and silently overriding it would route their traffic somewhere they did not
/// choose.
pub fn write_config(
    paths: &Paths,
    base: &Config,
    upstreams: Vec<Upstream>,
    port: u16,
) -> Result<PathBuf, CliError> {
    let mut config = base.clone();
    for upstream in upstreams {
        if config
            .proxy
            .upstreams
            .iter()
            .any(|existing| existing.name == upstream.name)
        {
            continue;
        }
        config.proxy.upstreams.push(upstream);
    }
    // `upstreams` is ordered longest-prefix-first by `agents::upstreams_for`,
    // but a user's own mounts come first and may be broader. Sorting by prefix
    // length keeps "first match wins" from depending on who wrote which entry.
    config
        .proxy
        .upstreams
        .sort_by_key(|u| std::cmp::Reverse(u.path_prefix.len()));

    // One listener, on the port given with `--listen`. The configuration may
    // name others for the service that runs from it, and beside that service
    // every one of them is taken: the proxy exited before serving anything.
    // The statistics pages are on the API listener as well.
    config.server.api_listen.clear();
    config.server.mcp_listen.clear();
    config.server.proxy_listen.clear();
    config.server.stats_listen.clear();
    config.proxy.intercept.listen = None;

    let dir = paths.run_dir();
    super::paths::ensure_dir(&dir)
        .map_err(|e| CliError::runtime(&format!("could not create {}", dir.display()), e))?;
    let path = paths.proxy_config(port);
    let text = toml::to_string_pretty(&config)
        .map_err(|e| CliError::runtime("could not serialise the proxy configuration", e))?;
    // Owner-only: this is the user's configuration, `auth` section included.
    super::paths::write_private(&path, &text)
        .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))?;
    Ok(path)
}

/// Make the paths of the two databases absolute.
///
/// They are relative by default, and a proxy outlives the directory it was
/// started from: a session elsewhere that shares it has to open the same files.
pub fn anchor_stores(config: &mut Config) -> Result<(), CliError> {
    for path in [&mut config.refs.path, &mut config.stats.path] {
        *path = std::path::absolute(&*path)
            .map_err(|e| CliError::runtime("could not read the working directory", e))?;
    }
    Ok(())
}

/// Point `config` at the databases of the proxy already serving on `port`.
///
/// Only a relative path is in doubt: that proxy resolved it against a working
/// directory of its own. One a wrap session started wrote down where its files
/// are, and is known to be that proxy by another session still using it.
/// Returns whether the paths are certain.
pub fn adopt_stores(paths: &Paths, port: u16, config: &mut Config) -> bool {
    if config.refs.path.is_absolute() && config.stats.path.is_absolute() {
        return true;
    }
    if other_live_clients(paths, port) == 0 {
        return false;
    }
    let theirs = std::fs::read_to_string(paths.proxy_config(port))
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok());
    match theirs {
        Some(theirs) if theirs.refs.path.is_absolute() && theirs.stats.path.is_absolute() => {
            config.refs.path = theirs.refs.path;
            config.stats.path = theirs.stats.path;
            true
        }
        _ => false,
    }
}

/// The environment variables the generated configuration already accounts for.
///
/// The proxy reads its environment over its file, so left in place they undid
/// what this command decided: `KOMPRESSOR_MODE` won over `--mode`, and
/// `KOMPRESSOR__SERVER__STATS_LISTEN` put back a listener that is taken.
fn settled_variables(config: &Config) -> impl Iterator<Item = &str> {
    config
        .env
        .iter()
        .filter(|variable| variable.effect != EnvEffect::Elsewhere)
        .map(|variable| variable.name.as_str())
}

/// Start a proxy on `port` and wait until it answers.
///
/// Spawned into its own process group so that a Ctrl-C meant for the wrapped
/// agent cannot reach it. Without that, interrupting the agent would also kill a
/// proxy that other wrap sessions are still using.
pub async fn start(
    paths: &Paths,
    client: &reqwest::Client,
    port: u16,
    config: &Config,
    config_path: &std::path::Path,
) -> Result<Proxy, CliError> {
    let log_dir = paths.log_dir();
    super::paths::ensure_dir(&log_dir)
        .map_err(|e| CliError::runtime(&format!("could not create {}", log_dir.display()), e))?;
    let log_path = paths.proxy_log(port);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| CliError::runtime(&format!("could not open {}", log_path.display()), e))?;
    let log_err = log
        .try_clone()
        .map_err(|e| CliError::runtime("could not duplicate the log handle", e))?;

    let exe = std::env::current_exe()
        .map_err(|e| CliError::runtime("could not find this executable", e))?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("serve")
        // The proxy is what the agent talks to; the API comes along because
        // `/healthz` lives on it, and a supervised process with no readiness
        // endpoint can only be waited for by guessing. It also gives the user a
        // working `kompressor retrieve` against the same fragment store while
        // the session is up. Both surfaces share one listener, so this costs a
        // router merge and nothing else.
        .arg("--proxy")
        .arg("--api")
        .arg("--config")
        .arg(config_path)
        .arg("--listen")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--stop-on-stdin")
        // Once this session's end of the pipe closes, whether it exited while
        // others still used the proxy or was killed outright, the proxy watches
        // the client markers and stops itself when the last one is gone. No
        // later session owns it, so nothing else ever would.
        .arg("--stop-when-unused")
        .arg(paths.clients(port))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    for name in settled_variables(config) {
        command.env_remove(name);
    }
    // Out of reach of the terminal's interrupt keys: the proxy may serve other
    // sessions, and it is stopped through its stdin, not by whoever pressed
    // Ctrl-C here. A process group of its own does that on Unix. On Windows a
    // console delivers its keys and its closing to every process attached to
    // it, so the proxy gets a hidden console of its own instead.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut unready =
        Unready(Some(command.spawn().map_err(|e| {
            CliError::runtime("could not start the proxy", e)
        })?));
    let child = unready.0.as_mut().expect("just spawned");

    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    loop {
        if is_serving(client, port).await {
            return Ok(Proxy {
                port,
                ownership: Ownership::Started,
                log_path,
                child: unready.0.take(),
            });
        }
        // A proxy that exited has a reason in its log, and printing the tail
        // here is the difference between "it did not start" and knowing why.
        if let Ok(Some(status)) = child.try_wait() {
            let tail = log_tail(&log_path, 24);
            return Err(CliError::Runtime(format!(
                "the proxy exited with {status} before it began serving.\n\
                 Last lines of {}:\n{tail}",
                log_path.display()
            )));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            return Err(CliError::Runtime(format!(
                "the proxy did not answer /healthz on port {port} within {}s. \
                 Its log is {}",
                READY_TIMEOUT.as_secs(),
                log_path.display()
            )));
        }
        tokio::time::sleep(READY_POLL).await;
    }
}

/// A proxy not yet handed to its session, killed if the wait for it is given up
/// — an interrupted wrap — since nothing else would ever stop it.
struct Unready(Option<std::process::Child>);

impl Drop for Unready {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn log_tail(path: &std::path::Path, lines: usize) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return "  (the log could not be read)".to_string();
    };
    let kept: Vec<&str> = text.lines().rev().take(lines).collect();
    if kept.is_empty() {
        return "  (the log is empty)".to_string();
    }
    kept.into_iter()
        .rev()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Register this process as a client of the proxy on `port`.
pub fn register_client(paths: &Paths, port: u16) -> std::io::Result<()> {
    let dir = paths.clients(port);
    super::paths::ensure_dir(&dir)?;
    let me = super::paths::ProcessId::current();
    // The lock on `<pid>.held` is the record. Where it cannot be taken, a
    // `<pid>` file naming the process stands in, judged by the pid, as markers
    // from versions before the lock still are. It needs a name of its own: an
    // unlocked `.held` file is a dead session's, and a peer would remove it.
    if super::paths::hold(&held_marker(&dir, me.pid)).is_ok() {
        return Ok(());
    }
    let body = match me.start_time {
        Some(start) => format!("{} {}\n", me.pid, start),
        None => format!("{}\n", me.pid),
    };
    std::fs::write(dir.join(me.pid.to_string()), body)
}

/// The marker a client keeps locked while it runs.
fn held_marker(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.held"))
}

/// Drop this process's client marker, whichever kind it is.
pub fn unregister_client(paths: &Paths, port: u16) {
    let dir = paths.clients(port);
    let pid = std::process::id();
    super::paths::let_go(&held_marker(&dir, pid));
    let _ = std::fs::remove_file(dir.join(pid.to_string()));
}

/// How many *other* live sessions are using the proxy on `port`.
///
/// Sweeps dead markers as it goes. That is not tidiness: a marker left by a
/// crashed session would otherwise keep the proxy alive forever, and the sweep
/// is the only thing that ever removes it.
pub fn other_live_clients(paths: &Paths, port: u16) -> usize {
    live_clients_in(&paths.clients(port), std::process::id())
}

/// How many live sessions hold a marker in `dir`, not counting the process
/// `me`. Sweeps dead markers as it goes, like [`other_live_clients`].
///
/// Also called by a proxy whose supervisor has gone (`serve
/// --stop-when-unused`), which is how a proxy outlives a crashed or departed
/// owner only for as long as some session still uses it.
pub fn live_clients_in(dir: &Path, me: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut live = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let (pid, held) = match name.strip_suffix(".held") {
            Some(pid) => (pid, true),
            None => (name, false),
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if pid == me {
            continue;
        }
        let by_pid = || {
            let recorded = std::fs::read_to_string(&path).unwrap_or_default();
            let start_time = recorded
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok());
            let holder = super::paths::ProcessId { pid, start_time };
            holder.is_alive() && !(start_time.is_none() && super::paths::marker_is_stale(&path))
        };
        let alive = if held {
            super::paths::reap_if_dead(&path).unwrap_or_else(by_pid)
        } else {
            by_pid()
        };
        if alive {
            live += 1;
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    live
}

/// Ask the proxy this session started to shut down, and wait for it to exit.
///
/// The request is a [`STOP_LINE`](crate::serve::STOP_LINE) on the proxy's
/// standard input, which this process has held since [`start`]. It used to be
/// `kill -TERM` to a pid looked up with `ss`, and neither exists on Windows or
/// `ss` on macOS: the lookup failed in silence and every session there left
/// its proxy running. The child handle also pins the pid, so the process asked
/// to stop is the one that was started rather than whatever owns the port now.
///
/// `serve` drains its statistics queue on the way out, which a kill would
/// discard, so killing is only the answer to a proxy that ignored the request.
/// `hurry` resolving, before or during the wait, cuts the wait short.
pub async fn stop(
    child: &mut std::process::Child,
    port: u16,
    hurry: impl std::future::Future<Output = ()>,
) {
    use std::io::Write as _;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", crate::serve::STOP_LINE);
    }
    let asked = std::time::Instant::now();
    let mut deadline = asked + STOP_TIMEOUT;
    let mut hurry = std::pin::pin!(hurry);
    let mut hurried = false;
    while std::time::Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(STOP_POLL) => {}
            _ = &mut hurry, if !hurried => {
                hurried = true;
                deadline = deadline.min(asked + HURRIED_STOP_TIMEOUT);
            }
        }
    }
    say!(
        "kompressor: the proxy on {port} did not stop within {}s; killing it",
        asked.elapsed().as_secs()
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode_of(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The generated proxy configuration is the user's own, credentials and
    /// all. It must not be readable by other users of the machine.
    #[cfg(unix)]
    #[test]
    fn the_generated_proxy_configuration_is_readable_by_its_owner_alone() {
        let (paths, dir) = scratch("private-config");
        let mut config = Config::default();
        config.auth.secret = "cluster-secret-that-must-stay-private".into();
        let path = write_config(&paths, &config, Vec::new(), 8817).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("cluster-secret-that-must-stay-private"),
            "the premise: the secret is in the file"
        );
        assert_eq!(mode_of(&path), 0o600);

        // A file an earlier version left world-readable is tightened on rewrite.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let again = write_config(&paths, &config, Vec::new(), 8817).unwrap();
        assert_eq!(again, path);
        assert_eq!(mode_of(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A scratch layout per test. No environment is touched, so these run in
    /// parallel with everything else in the binary.
    fn scratch(tag: &str) -> (Paths, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "kompressor-wrap-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        (Paths::at(&dir), dir)
    }

    /// Beside the service these come from, every one of them is taken.
    #[test]
    fn the_generated_proxy_configuration_names_no_listener_of_the_services() {
        let (paths, dir) = scratch("listeners");
        let mut config = Config::default();
        config.server.stats_listen = "127.0.0.1:8818".into();
        config.server.api_listen = "127.0.0.1:8819".into();
        config.server.mcp_listen = "127.0.0.1:8820".into();
        config.server.proxy_listen = "127.0.0.1:8821".into();
        config.proxy.intercept.listen = Some("127.0.0.1:8840".into());
        let path = write_config(&paths, &config, Vec::new(), 8818).unwrap();
        let written: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(written.server.stats_listen, "");
        assert_eq!(written.server.api_listen, "");
        assert_eq!(written.server.mcp_listen, "");
        assert_eq!(written.server.proxy_listen, "");
        assert_eq!(written.proxy.intercept.listen, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `--mode` and the cleared listeners are in the file, and the proxy reads
    /// the environment over it.
    #[test]
    fn the_proxy_is_not_given_the_settings_already_in_its_file() {
        let mut config = Config::default();
        config.apply_env(&[
            ("KOMPRESSOR_MODE".into(), "lossless".into()),
            (
                "KOMPRESSOR__SERVER__STATS_LISTEN".into(),
                "127.0.0.1:1".into(),
            ),
            ("KOMPRESSOR_SECRET".into(), "s".into()),
            ("KOMPRESSOR_BODY_CAPTURE".into(), "/tmp/x".into()),
        ]);
        assert_eq!(
            settled_variables(&config).collect::<Vec<_>>(),
            ["KOMPRESSOR_MODE", "KOMPRESSOR__SERVER__STATS_LISTEN"]
        );
    }

    #[test]
    fn a_shared_proxys_stores_are_the_ones_it_opened() {
        let (paths, dir) = scratch("stores");
        let mut theirs = Config::default();
        theirs.refs.path = std::env::temp_dir().join("a/refs.db");
        theirs.stats.path = std::env::temp_dir().join("a/stats.db");
        write_config(&paths, &theirs, Vec::new(), 9105).unwrap();

        let mut ours = Config::default();
        assert!(ours.refs.path.is_relative(), "the premise");
        assert!(
            !adopt_stores(&paths, 9105, &mut ours),
            "a file no live session vouches for may be an older proxy's"
        );
        let clients = paths.clients(9105);
        super::super::paths::ensure_dir(&clients).unwrap();
        std::fs::write(clients.join("1"), "1\n").unwrap();
        assert!(adopt_stores(&paths, 9105, &mut ours));
        assert_eq!(ours.refs.path, theirs.refs.path);
        assert_eq!(ours.stats.path, theirs.stats.path);

        let mut here = Config::default();
        anchor_stores(&mut here).unwrap();
        assert!(here.refs.path.is_absolute() && here.stats.path.is_absolute());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_registered_client_does_not_count_itself() {
        let (paths, dir) = scratch("selfcount");
        register_client(&paths, 9101).expect("marker written");
        assert_eq!(
            other_live_clients(&paths, 9101),
            0,
            "this process is the only client, and it is not an *other* client"
        );
        unregister_client(&paths, 9101);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_dead_peers_marker_is_swept_rather_than_believed() {
        let (paths, dir) = scratch("sweep");
        let clients = paths.clients(9102);
        super::super::paths::ensure_dir(&clients).unwrap();
        // What a killed session leaves: its marker, locked by no one.
        std::fs::write(clients.join("1.held"), "").unwrap();
        assert_eq!(
            other_live_clients(&paths, 9102),
            0,
            "a dead marker counts for nothing"
        );
        assert!(
            !clients.join("1.held").exists(),
            "and it is removed, or it would pin the proxy forever"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A marker with no lock, from a session that could not take one or from
    /// an older version, goes by its pid. Read as an abandoned lock, it would
    /// be removed under a live session, and its proxy stopped with it.
    #[test]
    fn a_pid_marker_is_judged_by_its_pid_not_reaped() {
        let (paths, dir) = scratch("pid-marker");
        let clients = paths.clients(9104);
        super::super::paths::ensure_dir(&clients).unwrap();
        // pid 1 is running (init on Linux, assumed alive elsewhere), and a
        // marker with no start time is believed until it goes stale.
        std::fs::write(clients.join("1"), "1\n").unwrap();
        assert_eq!(other_live_clients(&paths, 9104), 1);
        assert!(clients.join("1").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A process that ignores the stop line, as a wedged proxy would.
    fn deaf_child() -> std::process::Child {
        let mut command = if cfg!(windows) {
            let mut ping = std::process::Command::new("ping");
            ping.args(["-n", "30", "127.0.0.1"]);
            ping
        } else {
            let mut sleep = std::process::Command::new("sleep");
            sleep.arg("30");
            sleep
        };
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Once this process is asked to stop, a proxy that will not go is killed
    /// on the short timeout: Windows ends a wrap five seconds after a close.
    #[tokio::test]
    async fn a_hurried_stop_kills_a_deaf_proxy_on_the_short_timeout() {
        let mut child = deaf_child();
        let begun = std::time::Instant::now();
        stop(&mut child, 9105, std::future::ready(())).await;
        assert!(begun.elapsed() < STOP_TIMEOUT, "{:?}", begun.elapsed());
        assert!(child.try_wait().unwrap().is_some(), "and it is gone");
    }

    #[test]
    fn unregistering_is_idempotent() {
        let (paths, dir) = scratch("idempotent");
        register_client(&paths, 9103).unwrap();
        unregister_client(&paths, 9103);
        unregister_client(&paths, 9103); // must not panic on an already-removed marker
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_generated_config_keeps_the_users_own_upstream() {
        let (paths, dir) = scratch("config");
        let mut base = Config::default();
        base.proxy.upstreams.push(Upstream {
            name: "anthropic".into(),
            path_prefix: "/v1/messages".into(),
            base_url: "http://my-own-gateway.internal".into(),
            ..Default::default()
        });
        let path = write_config(
            &paths,
            &base,
            super::super::agents::upstreams_for(&[super::super::agents::Provider::Anthropic]),
            9104,
        )
        .expect("config written");
        let text = std::fs::read_to_string(path).unwrap();
        assert!(
            text.contains("my-own-gateway.internal"),
            "an explicit mount is a decision and must survive"
        );
        assert!(
            !text.contains("api.anthropic.com"),
            "and must not be shadowed by the built-in default"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_generated_config_adds_what_is_missing_longest_prefix_first() {
        let (paths, dir) = scratch("order");
        let path = write_config(
            &paths,
            &Config::default(),
            super::super::agents::upstreams_for(&[
                super::super::agents::Provider::Anthropic,
                super::super::agents::Provider::OpenAi,
            ]),
            9105,
        )
        .expect("config written");
        let text = std::fs::read_to_string(path).unwrap();
        let anthropic = text.find("/v1/messages").expect("anthropic mounted");
        let openai = text.find("api.openai.com").expect("openai mounted");
        assert!(
            anthropic < openai,
            "the narrower prefix has to be matched first"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_free_port_is_found_above_an_occupied_one() {
        let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let found = find_free_port(port).expect("some port is free");
        assert_ne!(found, port, "the occupied port must not be offered");
        assert!(found > port);
    }
}
