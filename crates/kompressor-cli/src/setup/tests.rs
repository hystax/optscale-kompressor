use super::agents::Record;
use super::apply::{diff, selected};
use super::manifest::Manifest;
use super::overlay::{
    Base, base_table, health_address, layered_table, reachable_on_ipv4_loopback, resolve_base, runs,
};
use super::remove::remove_agent_file;
use super::service::{Kind, Service};
use super::*;
use kompressor_core::Config;
use kompressor_core::config::overlay_dir;
use std::path::Path;

#[test]
fn proposed_profile_obeys_the_services_overlay_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "").unwrap();
    let overlays = overlay_dir(&path);
    std::fs::create_dir(&overlays).unwrap();
    let ours = overlays.join(profile::OVERLAY_NAME);
    std::fs::write(
        overlays.join("10-early.toml"),
        "[engine]\nmode = \"aggressive\"\n",
    )
    .unwrap();
    std::fs::write(&ours, "invalid stale profile [").unwrap();
    std::fs::write(
        overlays.join("90-local.toml"),
        "[engine]\nmode = \"lossless\"\n[proxy.intercept]\nca_path = \"/local/ca\"\n",
    )
    .unwrap();
    let base = Base {
        path: path.clone(),
        service: Service {
            kind: Kind::None,
            active: false,
            config: None,
            binary: None,
        },
        install: None,
    };
    let table = base_table(&base, &ours).unwrap();
    let (profile, _) = profile::render(&table, Path::new("/state"), true);
    let planned = layered_table(&base, &ours, Some(&profile)).unwrap();
    assert_eq!(planned["engine"]["mode"].as_str(), Some("lossless"));
    assert_eq!(
        planned["proxy"]["intercept"]["ca_path"].as_str(),
        Some("/local/ca")
    );
    std::fs::write(&ours, profile).unwrap();
    let actual = Config::read_layered(&path).unwrap().0;
    assert_eq!(
        Config::from_table(planned).unwrap().redacted_toml(),
        actual.redacted_toml()
    );
}

#[test]
fn unrelated_missing_configs_do_not_select_a_service() {
    let dir = tempfile::tempdir().unwrap();
    let service = Service {
        kind: Kind::System,
        active: true,
        config: Some(dir.path().join("one.toml")),
        binary: None,
    };
    assert_eq!(
        runs(service, Some(&dir.path().join("two.toml"))).kind,
        Kind::None
    );
}

#[test]
fn explicit_config_is_recorded_as_an_absolute_path() {
    let base = resolve_base(
        Some(Path::new("review-relative.toml")),
        &Manifest::default(),
    )
    .unwrap();
    assert!(base.path.is_absolute());
    assert_eq!(
        base.path,
        std::env::current_dir()
            .unwrap()
            .join("review-relative.toml")
    );
}

#[test]
fn failed_agent_deletion_is_not_reported_as_success() {
    let dir = tempfile::tempdir().unwrap();
    assert!(remove_agent_file(dir.path()).is_err());
    let file = dir.path().join("settings.json");
    std::fs::write(&file, "{}").unwrap();
    remove_agent_file(&file).unwrap();
    assert!(!file.exists());
    remove_agent_file(&file).unwrap();
}

#[test]
fn the_diff_shows_changed_lines_with_context() {
    let before = "a\nb\nc\nd\ne\nf\n";
    let after = "a\nb\nc\nX\ne\nf\n";
    let shown = diff(before, after);
    assert!(shown.contains("- d"), "{shown}");
    assert!(shown.contains("+ X"), "{shown}");
    assert!(shown.contains("  c") && shown.contains("  e"), "{shown}");
    assert!(!shown.contains("  a"), "{shown}");
}

#[test]
fn only_listeners_that_answer_on_127_0_0_1_are_accepted() {
    for ok in [
        "127.0.0.1:8817",
        "localhost:8817",
        "0.0.0.0:8817",
        "[::]:8817",
        ":8817",
    ] {
        assert!(reachable_on_ipv4_loopback(ok), "{ok}");
    }
    for refused in ["127.0.0.2:8817", "[::1]:8817", "192.168.1.5:8817"] {
        assert!(!reachable_on_ipv4_loopback(refused), "{refused}");
    }
}

#[test]
fn a_wildcard_listener_is_asked_on_loopback() {
    assert_eq!(health_address("0.0.0.0:8817"), "127.0.0.1:8817");
    assert_eq!(health_address("127.0.0.1:18817"), "127.0.0.1:18817");
}

#[test]
fn an_unknown_agent_is_refused() {
    assert!(selected(Some(&["cursor".to_string()])).is_err());
    assert_eq!(
        selected(Some(&["codex".to_string()])).unwrap(),
        vec!["codex"]
    );
}

#[test]
fn the_manifest_round_trips() {
    let mut manifest = Manifest {
        version: 1,
        ..Manifest::default()
    };
    manifest.agents.insert(
        "codex".into(),
        Record {
            file: "/x/config.toml".into(),
            existed: true,
            block: true,
            ..Record::default()
        },
    );
    let text = serde_json::to_string(&manifest).unwrap();
    let back: Manifest = serde_json::from_str(&text).unwrap();
    assert_eq!(back.agents["codex"], manifest.agents["codex"]);
}
