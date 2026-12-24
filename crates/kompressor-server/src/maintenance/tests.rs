use super::backup::spool_dir;
use super::database::{STATS_DB, located};
use super::permit::{Wanted, grant, refusal};
use super::status::{checked_from_record, databases, schedule};
use super::*;
use kompressor_core::config::{AuthMode, RefsBackend};

#[test]
fn a_backup_needs_the_setting_and_a_caller_who_acts_for_everyone() {
    let mut config = Config::default();
    for (wanted, setting) in [
        (Wanted::Backup, "maintenance.backup"),
        (Wanted::Action, "maintenance.actions"),
    ] {
        let mut config = config.clone();
        assert!(refusal(wanted, &config, true).unwrap().contains(setting));
        assert!(!grant(wanted, &config, true).enabled);
        config.maintenance.backup = wanted == Wanted::Backup;
        config.maintenance.actions = wanted == Wanted::Action;
        assert_eq!(
            refusal(wanted, &config, false),
            None,
            "one tenant: anyone is it"
        );
        config.auth.mode = AuthMode::ApiKeys;
        let said = refusal(wanted, &config, false).unwrap();
        assert!(said.contains("shared secret"), "{said}");
        assert!(grant(wanted, &config, false).enabled);
        assert_eq!(refusal(wanted, &config, true), None);
    }
    // One does not grant the other.
    config.maintenance.backup = true;
    assert!(refusal(Wanted::Action, &config, true).is_some());
}

/// After a restart the last check on record stands in for one this
/// process ran, problems and all.
#[test]
fn a_check_on_record_reads_back_as_a_check() {
    let recorded = MaintenanceEvent {
        time_ms: 42,
        action: "check".into(),
        target: STATS_DB.into(),
        origin: "http".into(),
        actor: None,
        took_ms: 7,
        ok: false,
        bytes_before: None,
        bytes_after: None,
        detail: Some(r#"{"problems":["row 3 missing from index"]}"#.into()),
        error: Some("row 3 missing from index".into()),
    };
    let checked = checked_from_record(&recorded);
    assert_eq!((checked.at_ms, checked.took_ms, checked.ok), (42, 7, false));
    assert_eq!(checked.problems, ["row 3 missing from index"]);
    // A record with no detail still says what was wrong.
    let bare = checked_from_record(&MaintenanceEvent {
        detail: None,
        ..recorded
    });
    assert_eq!(bare.problems, ["row 3 missing from index"]);
}

#[test]
fn one_backup_at_a_time() {
    let mut config = Config::default();
    config.refs.backend = RefsBackend::Memory;
    config.stats.enabled = false;
    let refs = kompressor_core::build_ref_store(&config).unwrap();
    let core = Arc::new(kompressor_core::AppCore::new(
        config,
        refs,
        kompressor_stats::null_sink(),
    ));
    let state = ServerState::new(core);
    let first = Slot::take(&state).expect("nothing is running");
    assert!(Slot::take(&state).is_none());
    drop(first);
    assert!(Slot::take(&state).is_some(), "and the slot comes back");
}

#[test]
fn the_status_says_what_a_backup_would_hold() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.stats.path = dir.path().join("stats.db");
    config.refs.backend = RefsBackend::Memory;
    std::fs::write(&config.stats.path, [0; 100]).unwrap();
    std::fs::write(dir.path().join("stats.db-wal"), [0; 30]).unwrap();
    let listed = databases(&config);
    assert_eq!(
        (listed[0].name, listed[0].bytes, listed[0].included),
        ("stats.db", Some(130), true)
    );
    assert_eq!(listed[0].wal_bytes, Some(30));
    assert!(
        listed[0].error.is_some() && listed[0].schema_version.is_none(),
        "a file SQLite cannot read is listed, with what it said"
    );
    assert_eq!(
        listed[0].expected_schema_version,
        kompressor_stats::schema::latest_version()
    );
    assert_eq!(
        (listed[1].path.as_deref(), listed[1].included),
        (None, false)
    );
    assert!(
        schedule(&config, 0).is_none(),
        "no directory, nothing to list"
    );
    assert!(located(&config, "other.db").is_none());
    assert_eq!(
        listed[1].reason.as_deref(),
        Some("the ref store is in memory")
    );

    config.refs.backend = RefsBackend::Sqlite;
    config.refs.path = dir.path().join("refs.db");
    let listed = databases(&config);
    assert!(!listed[1].included);
    assert!(
        listed[1]
            .reason
            .as_deref()
            .unwrap()
            .ends_with("does not exist yet")
    );
    assert_eq!(spool_dir(&config), dir.path());
    config.stats.enabled = false;
    assert_eq!(spool_dir(&config), dir.path(), "beside the ref store then");
}
