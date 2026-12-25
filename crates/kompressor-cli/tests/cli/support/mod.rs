//! The command line, driven as a user drives it.
//!
//! These run the real binary rather than calling the command functions, because
//! most of what can break here is the part a unit test does not reach: argument
//! parsing, what lands on stdout against stderr, and the exit code. The exit
//! code in particular is load-bearing — `bench replay --compare` is meant to
//! gate CI on it.

// Each test file is its own binary, and none of them uses all of this.
#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};

use assert_cmd::Command;

/// The binary under test, built by cargo for this test target.
///
/// Configuration discovery is pinned at a directory that holds no
/// configuration, because otherwise every one of these runs would read
/// whatever the developer happens to have on the search path: a `[refs] path`
/// in a personal config would send `retrieve` looking somewhere the test never
/// wrote. `$XDG_CONFIG_HOME` ends the search before `$HOME` is consulted.
pub(crate) fn kompressor() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kompressor"));
    command
        .env_remove("KOMPRESSOR_CONFIG")
        .env("XDG_CONFIG_HOME", no_config_dir())
        .current_dir(scratch_dir());
    command
}

/// A working directory belonging to this invocation alone.
///
/// `compress` in recoverable mode retains fragments in the configured refs
/// store, and the default is `./data/refs.db` — *relative to the working
/// directory*. Every test that did not set one ran in the package directory
/// and shared one SQLite file, in parallel. Under contention the retention
/// check fails, the CLI correctly declines to emit a handle it cannot honour
/// and returns the payload uncompressed, and an assertion that compression
/// shrank anything fails.
///
/// It failed twice before the cause was understood, both times passing on
/// every re-run in isolation, which is exactly how a shared-state flake
/// presents. A test that sets its own `current_dir` still overrides this.
pub(crate) fn scratch_dir() -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "cwd-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&path).expect("a working directory for this invocation");
    path
}

/// A directory that exists and contains no `kompressor/config.toml`.
pub(crate) fn no_config_dir() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("no-config");
    std::fs::create_dir_all(&path).expect("a directory to point config discovery at");
    path
}

/// A payload well over the size gate that the log compressor folds hard.
/// Lines sharing a template but differing in their values, so the fold cannot
/// be reversed from its `[×N]` count and a handle is retained.
pub(crate) fn varying_log() -> String {
    (0..200)
        .map(|i| format!("2026-01-01T00:00:00Z INFO worker heartbeat ok, queue depth {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn foldable_log() -> String {
    (0..200)
        .map(|_| "2026-01-01T00:00:00Z INFO worker heartbeat ok, queue depth 0")
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).expect("a temp file");
    file.write_all(body.as_bytes()).expect("written");
    path
}

/// A configuration for `mcp serve` that touches no disk.
pub(crate) const MCP_PLAIN: &str = "[refs]\nbackend = \"memory\"\n\n[stats]\nenabled = false\n";
