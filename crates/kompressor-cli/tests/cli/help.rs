//! `--help`, for every command, against what is committed.
//!
//! The help text is generated from the argument structs, so an argument
//! dropped, reordered or left without its documentation while those structs
//! move shows up here as a diff. An argument marked `hide` does not.
//!
//! To record a deliberate change:
//! `KOMPRESSOR_RECORD_FIXTURES=1 cargo test -p kompressor-cli --test cli help`.

use std::path::{Path, PathBuf};

use assert_cmd::Command;

/// The file each help text is kept in, and the command it belongs to.
const COMMANDS: &[(&str, &[&str])] = &[
    ("kompressor", &[]),
    ("compress", &["compress"]),
    ("detect", &["detect"]),
    ("retrieve", &["retrieve"]),
    ("stats", &["stats"]),
    ("stats-summary", &["stats", "summary"]),
    ("stats-histogram", &["stats", "histogram"]),
    ("stats-by-type", &["stats", "by-type"]),
    ("stats-by-provider", &["stats", "by-provider"]),
    ("stats-retrievals", &["stats", "retrievals"]),
    ("stats-request", &["stats", "request"]),
    ("stats-store", &["stats", "store"]),
    ("stats-cache", &["stats", "cache"]),
    ("stats-skips", &["stats", "skips"]),
    ("stats-conversations", &["stats", "conversations"]),
    ("stats-report", &["stats", "report"]),
    ("bench", &["bench"]),
    ("bench-replay", &["bench", "replay"]),
    ("bench-extract", &["bench", "extract"]),
    ("check-config", &["check-config"]),
    ("backup", &["backup"]),
    ("restore", &["restore"]),
    ("db", &["db"]),
    ("db-status", &["db", "status"]),
    ("db-check", &["db", "check"]),
    ("db-checkpoint", &["db", "checkpoint"]),
    ("serve", &["serve"]),
    ("mcp", &["mcp"]),
    ("mcp-serve", &["mcp", "serve"]),
    ("wrap", &["wrap"]),
    ("unwrap", &["unwrap"]),
    ("setup", &["setup"]),
    ("setup-status", &["setup", "status"]),
    ("setup-remove", &["setup", "remove"]),
    ("version", &["version"]),
];

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/help")
}

/// What `kompressor <command> --help` prints, the same on every machine.
fn help(command: &[&str]) -> String {
    let mut run = Command::new(env!("CARGO_BIN_EXE_kompressor"));
    // clap can print an argument's variable with its value, and takes the
    // width and the colour from these.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("KOMPRESSOR") {
            run.env_remove(name);
        }
    }
    let assert = run
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env("COLUMNS", "100")
        .args(command)
        .arg("--help")
        .assert()
        .success();
    let output = assert.get_output();
    assert!(output.stderr.is_empty(), "help belongs on standard output");
    String::from_utf8(output.stdout.clone())
        .expect("help is text")
        .replace("\r\n", "\n")
        .replace("kompressor.exe", "kompressor")
}

/// The subcommands a help text lists.
fn listed(help: &str) -> Vec<&str> {
    help.lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter(|line| line.starts_with("  ") && !line.starts_with("   "))
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| *name != "help")
        .collect()
}

#[test]
fn the_help_of_every_command_is_what_was_recorded() {
    let record = std::env::var_os("KOMPRESSOR_RECORD_FIXTURES").is_some();
    let mut differing = Vec::new();
    for (name, command) in COMMANDS {
        let path = fixtures().join(format!("{name}.txt"));
        let printed = help(command);
        if record {
            std::fs::create_dir_all(fixtures()).expect("a fixtures directory");
            std::fs::write(&path, &printed).expect("the help is written");
            continue;
        }
        let recorded = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        if printed != recorded {
            differing.push(format!(
                "== {name}.txt\n-- recorded:\n{recorded}\n-- printed:\n{printed}"
            ));
        }
    }
    assert!(differing.is_empty(), "{}", differing.join("\n"));
}

#[test]
fn every_command_has_its_help_recorded() {
    for (name, command) in COMMANDS {
        for sub in listed(&help(command)) {
            let path = [command, [sub].as_slice()].concat();
            assert!(
                COMMANDS.iter().any(|(_, known)| *known == path),
                "`{}`, listed by {name}, has no recorded help",
                path.join(" ")
            );
        }
    }
}
