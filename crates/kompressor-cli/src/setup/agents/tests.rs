use super::claude::claude_env;
use super::codex::{CODEX_MARKERS, codex_target};
use super::*;
use crate::wrap::configfile;
use crate::wrap::configfile::CodexAuth;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

fn endpoints() -> Endpoints {
    Endpoints {
        port: 8817,
        intercept: Some(("127.0.0.1:8840".into(), PathBuf::from("/s/ca/ca.pem"))),
    }
}

fn keys(text: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(text)
        .unwrap()
        .as_object()
        .unwrap()
        .clone()
}

/// The plan holds the whole file, and the prompt can wait for minutes while
/// the agent goes on saving to it.
#[test]
fn a_file_changed_since_the_plan_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.json");
    std::fs::write(&file, "{}").unwrap();
    let plan = Plan {
        agent: "claude",
        file: file.clone(),
        before: Some("{}".into()),
        after: "{\"env\":{}}".into(),
        notes: Vec::new(),
        record: Record::default(),
        post: Post::None,
    };
    let edited = "{\"permissions\":{\"allow\":[\"Bash(ls)\"]}}";
    std::fs::write(&file, edited).unwrap();
    assert!(write(&plan).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
    std::fs::write(&file, "{}").unwrap();
    write(&plan).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), plan.after);
}

#[test]
fn set_then_restore_puts_every_key_back() {
    let original = keys(r#"{"env":{"KEEP":"1","HTTPS_PROXY":"http://corp:3128"},"x":true}"#);
    let mut map = original.clone();
    let set = set_keys(
        &mut map,
        vec![
            (
                path_of("env.HTTPS_PROXY"),
                Value::String("http://127.0.0.1:8840".into()),
            ),
            (
                path_of("env.NODE_EXTRA_CA_CERTS"),
                Value::String("/ca.pem".into()),
            ),
        ],
        None,
    );
    assert_eq!(
        get(&map, &path_of("env.HTTPS_PROXY")),
        Some(&Value::String("http://127.0.0.1:8840".into()))
    );
    let changed = restore_keys(&mut map, &set);
    assert!(changed.is_empty());
    assert_eq!(map, original);
}

#[test]
fn a_key_the_user_changed_since_is_left_alone() {
    let mut map = Map::new();
    let set = set_keys(
        &mut map,
        vec![(path_of("env.A"), Value::String("ours".into()))],
        None,
    );
    map.insert("env".into(), serde_json::json!({"A": "theirs"}));
    assert_eq!(restore_keys(&mut map, &set), vec!["env.A".to_string()]);
    assert_eq!(
        get(&map, &path_of("env.A")),
        Some(&Value::String("theirs".into()))
    );
}

#[test]
fn a_second_run_keeps_the_first_runs_original() {
    let mut map = keys(r#"{"env":{"A":"original"}}"#);
    let first = set_keys(
        &mut map,
        vec![(path_of("env.A"), Value::String("one".into()))],
        None,
    );
    let record = Record {
        keys: first,
        ..Record::default()
    };
    let second = set_keys(
        &mut map,
        vec![(path_of("env.A"), Value::String("two".into()))],
        Some(&record),
    );
    assert_eq!(second[0].before, Some(Value::String("original".into())));
}

#[test]
fn switching_claude_modes_drops_the_old_modes_keys() {
    let mut map = Map::new();
    let intercept = claude_env(ClaudeMode::Intercept, &endpoints()).unwrap();
    let first = set_keys(
        &mut map,
        intercept
            .into_iter()
            .map(|(k, v)| (vec!["env".into(), k.into()], Value::String(v)))
            .collect(),
        None,
    );
    let record = Record {
        keys: first,
        ..Record::default()
    };
    drop_stale(
        &mut map,
        Some(&record),
        &[path_of("env.ANTHROPIC_BASE_URL")],
    );
    assert!(map.is_empty(), "{map:?}");
}

#[test]
fn intercept_mode_needs_an_intercept_listener() {
    let none = Endpoints {
        port: 8817,
        intercept: None,
    };
    assert!(claude_env(ClaudeMode::Intercept, &none).is_err());
    let base = claude_env(ClaudeMode::BaseUrl, &none).unwrap();
    assert_eq!(
        base[0],
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:8817".into())
    );
}

#[test]
fn a_codex_subscription_gets_the_backend_mount_and_survives_a_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let original = "# mine\nmodel = \"gpt-5.5\"\nopenai_base_url = \"http://127.0.0.1:8817/backend-api/codex\"\n\n[mcp_servers.x]\ncommand = \"y\"\n";
    let target = codex_target(8817, dir.path(), CodexAuth::Subscription);
    let injected = configfile::inject_with(&target, original, &CODEX_MARKERS);
    let table: toml::Table = injected.parse().expect("still valid TOML");
    assert_eq!(
        table["openai_base_url"].as_str(),
        Some("http://127.0.0.1:8817/backend-api/codex")
    );
    assert!(injected.contains(CODEX_MARKERS.disabled), "{injected}");
    assert!(
        table.get("model_provider").is_none(),
        "no provider under a plan"
    );
    assert_eq!(configfile::clean_with(&injected, &CODEX_MARKERS), original);
    // Idempotent: a second run replaces its own block.
    let again = configfile::inject_with(&target, &injected, &CODEX_MARKERS);
    assert_eq!(again, injected);
}

#[test]
fn a_codex_api_key_gets_the_provider_block() {
    let dir = tempfile::tempdir().unwrap();
    let target = codex_target(9000, dir.path(), CodexAuth::StoredApiKey);
    let injected = configfile::inject_with(&target, "", &CODEX_MARKERS);
    let table: toml::Table = injected.parse().unwrap();
    assert_eq!(table["model_provider"].as_str(), Some("kompressor"));
    assert_eq!(
        table["model_providers"]["kompressor"]["base_url"].as_str(),
        Some("http://127.0.0.1:9000/v1")
    );
    assert!(
        configfile::clean_with(&injected, &CODEX_MARKERS)
            .trim()
            .is_empty()
    );
}

#[test]
fn the_codex_block_survives_a_wrap_session_on_top() {
    // wrap strips only its own markers; ours are plain lines to it.
    let target = codex_target(8817, Path::new("/x"), CodexAuth::Subscription);
    let ours = configfile::inject_with(&target, "model = \"m\"\n", &CODEX_MARKERS);
    assert!(!ours.contains("kompressor wrap"));
    assert!(ours.contains(CODEX_MARKERS.begin));
}

#[test]
fn undo_deletes_a_file_setup_created_and_restores_one_it_did_not() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.json");
    let mut map = Map::new();
    let keys = set_keys(
        &mut map,
        vec![(path_of("env.A"), Value::String("1".into()))],
        None,
    );
    std::fs::write(&file, render_json(&map).unwrap()).unwrap();
    let record = Record {
        file: file.clone(),
        existed: false,
        keys: keys.clone(),
        ..Record::default()
    };
    assert_eq!(undo(&record).unwrap().0, Undo::Delete);
    let record = Record {
        existed: true,
        ..record
    };
    assert_eq!(undo(&record).unwrap().0, Undo::Write("{}\n".into()));
}

#[test]
fn undo_leaves_an_adopted_codex_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let text = "openai_base_url = \"http://127.0.0.1:8817/backend-api/codex\"\n";
    std::fs::write(&file, text).unwrap();
    // What plan_codex records when it adopts the user's own settings.
    let record = Record {
        file,
        existed: true,
        block: false,
        ..Record::default()
    };
    assert_eq!(undo(&record).unwrap(), (Undo::Nothing, Vec::new()));
}

#[test]
fn a_codex_file_that_already_says_it_is_adopted_not_rewritten() {
    let target = codex_target(8817, Path::new("/x"), CodexAuth::Subscription);
    let wanted: toml::Table = configfile::inject_with(&target, "", &CODEX_MARKERS)
        .parse()
        .unwrap();
    let same: toml::Table =
        "model = \"m\"\nopenai_base_url = \"http://127.0.0.1:8817/backend-api/codex\"\n"
            .parse()
            .unwrap();
    let other_port: toml::Table = "openai_base_url = \"http://127.0.0.1:9/backend-api/codex\"\n"
        .parse()
        .unwrap();
    assert!(contains(&same, &wanted));
    assert!(!contains(&other_port, &wanted));
}

#[test]
fn versions_compare_numerically() {
    assert!(older_than("opencode v2.0.11", (2, 2, 4)));
    assert!(!older_than("v2.3.0", (2, 2, 4)));
    assert!(!older_than("2.10.0", (2, 2, 4)));
    assert!(!older_than("dev build", (2, 2, 4)));
}
