use super::*;

fn config(dir: &Path) -> Config {
    let mut config = Config::default();
    config.stats.path = dir.join("stats.db");
    config.refs.path = dir.join("other/refs.db");
    config
}

#[test]
fn partial_restore_checks_excluded_paths_before_locking_or_recovering() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    config.refs.backend = crate::config::RefsBackend::Sqlite;
    let stats = &config.stats.path;
    fs::write(marker(stats), b"pending").unwrap();
    for suffix in [
        "",
        "-wal",
        "-shm",
        "-journal",
        ".restore-lock",
        ".restore-pending",
        ".before-restore-123",
        ".after-restore-123-wal",
    ] {
        config.refs.path = beside(stats, suffix);
        for apply in [false, true] {
            let error = super::super::restore(
                &config,
                &dir.path().join("missing"),
                Some("stats.db"),
                apply,
                0,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("overlapping restore paths"),
                "{error}"
            );
        }
        assert!(service_guard(&config).is_err());
        assert!(!beside(stats, ".restore-lock").exists());
        assert_eq!(fs::read(marker(stats)).unwrap(), b"pending");
    }
}

#[test]
fn hard_link_to_an_excluded_database_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    config.refs.backend = crate::config::RefsBackend::Sqlite;
    config.refs.path = dir.path().join("refs.db");
    fs::write(&config.refs.path, b"excluded").unwrap();
    fs::hard_link(&config.refs.path, beside(&config.stats.path, "-wal")).unwrap();
    assert!(
        paths(&config)
            .unwrap_err()
            .to_string()
            .contains("overlapping restore paths")
    );
}

#[test]
fn rehearsal_detects_a_service_starting_and_respects_existing_locks() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let rehearsal = restore_guard(&config, false).unwrap();
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    let service = service_guard(&config).unwrap();
    assert!(rehearsal.finish_rehearsal().is_err());
    assert!(restore_guard(&config, false).is_err());
    drop(service);
    let _guard = restore_guard(&config, false).unwrap();
    assert!(service_guard(&config).is_err());
}

#[test]
fn service_and_restore_exclude_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let first = service_guard(&config).unwrap();
    let second = service_guard(&config).unwrap();
    assert!(restore_guard(&config, true).is_err());
    drop((first, second));
    let _restore = restore_guard(&config, true).unwrap();
    assert!(service_guard(&config).is_err());
    assert!(restore_guard(&config, true).is_err());
}

#[test]
fn every_interrupted_move_recovers_both_original_sets() {
    for stop in 0..10 {
        for immediate in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path());
            let lock = restore_guard(&config, true).unwrap();
            let mut moves = Vec::new();
            let mut ready = Vec::new();
            let mut original = Vec::new();
            for target in [&config.stats.path, &config.refs.path] {
                let aside = beside(target, ".before-restore-123");
                for suffix in DATABASE_SUFFIXES {
                    let src = beside(target, suffix);
                    let bytes = src.display().to_string();
                    fs::write(&src, &bytes).unwrap();
                    original.push((src.clone(), bytes));
                    moves.push((src, beside(&aside, suffix)));
                }
                let copy = beside(target, ".new");
                fs::write(&copy, b"new").unwrap();
                ready.push((copy.clone(), target.clone()));
                moves.push((copy, target.clone()));
            }
            let result = std::panic::catch_unwind(|| {
                install(&ready, &moves, |i| {
                    if i == stop {
                        if immediate {
                            return Err(io::Error::other("injected failure"));
                        }
                        panic!("simulate interruption before rollback");
                    }
                    Ok(())
                })
            });
            if immediate {
                assert!(result.unwrap().is_err());
            } else {
                assert!(result.is_err());
                assert!(pending(&paths(&config).unwrap()).unwrap());
            }
            drop(lock);
            let _service = service_guard(&config).unwrap();
            for (path, bytes) in original {
                assert_eq!(fs::read_to_string(path).unwrap(), bytes);
            }
            assert!(!pending(&paths(&config).unwrap()).unwrap());
        }
    }
}

#[cfg(unix)]
#[test]
fn bare_database_names_sync_the_current_directory() {
    sync_parent(Path::new("stats.db")).unwrap();
}

#[test]
fn rollback_preserves_a_late_collision_even_when_the_backup_matches_live() {
    for collision in [b"original".as_slice(), b"other"] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("stats.db");
        let aside = beside(&target, ".before-restore-123");
        let copy = dir.path().join("copy");
        fs::write(&target, b"original").unwrap();
        fs::write(&copy, b"original").unwrap();
        // A separate file appeared after planning the moves.
        fs::write(&aside, collision).unwrap();
        let ready = [(copy.clone(), target.clone())];
        let moves = [(target.clone(), aside.clone()), (copy, target.clone())];
        assert!(install(&ready, &moves, |_| Ok(())).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read(&aside).unwrap(), collision);
        assert!(!marker(&target).exists());
    }
}

#[test]
fn rollback_preserves_an_unrelated_new_target_with_identical_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("stats.db");
    let copy = dir.path().join("copy");
    fs::write(&target, b"same").unwrap();
    fs::write(&copy, b"same").unwrap();
    let ready = [(copy, target.clone())];
    assert!(install(&ready, &ready, |_| Ok(())).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"same");
    assert!(!marker(&target).exists());
}

#[test]
fn crash_between_link_and_unlink_preserves_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("stats.db");
    let aside = beside(&target, ".before-restore-123");
    fs::write(&target, b"original").unwrap();
    let id = file_id(&target).unwrap();
    let entry = Entry {
        target: absolute(&target).unwrap(),
        suffix: ".before-restore-123".into(),
        original: [true, false, false, false],
        original_hashes: [Some(sha256_file(&target).unwrap()), None, None, None],
        original_ids: [Some(id), None, None, None],
        installed_id: Some((1, u128::MAX)),
        installed_hash: String::new(),
    };
    fs::write(marker(&target), serde_json::to_vec(&[entry]).unwrap()).unwrap();
    fs::hard_link(&target, &aside).unwrap();
    recover(&[absolute(&target).unwrap()]).unwrap();
    assert_eq!(file_id(&target).unwrap(), id);
    assert!(!aside.exists());
    assert!(!marker(&target).exists());
}

#[test]
fn rollback_checks_every_sidecar_and_digest_before_removing_live() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("stats.db");
    let aside = beside(&target, ".before-restore-123");
    let wal = beside(&target, "-wal");
    fs::write(&target, b"new").unwrap();
    fs::write(&aside, b"old").unwrap();
    let id = file_id(&aside).unwrap();
    let mut entry = Entry {
        target: absolute(&target).unwrap(),
        suffix: ".before-restore-123".into(),
        original: [true, false, false, false],
        original_ids: [Some(id), None, None, None],
        original_hashes: Default::default(),
        installed_id: Some(file_id(&target).unwrap()),
        installed_hash: sha256_file(&target).unwrap(),
    };
    let paths = [entry.target.clone()];
    let publish =
        |e: &Entry| fs::write(marker(&target), serde_json::to_vec(&[e]).unwrap()).unwrap();
    publish(&entry);
    assert!(recover(&paths).is_err(), "ambiguous old journal");
    entry.original_hashes[0] = Some(sha256_file(&aside).unwrap());
    publish(&entry);
    fs::write(&aside, b"wrong bytes at same inode").unwrap();
    assert!(recover(&paths).is_err());
    fs::write(&aside, b"old").unwrap();
    // A WAL beside a main file that is not the installed copy belongs to
    // nobody recovery knows: stop, touching nothing.
    let installed = entry.installed_id;
    entry.installed_id = Some((1, u128::MAX));
    publish(&entry);
    fs::write(&wal, b"external").unwrap();
    assert!(recover(&paths).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"new");
    assert_eq!(fs::read(&wal).unwrap(), b"external");
    fs::remove_file(wal).unwrap();
    entry.installed_id = installed;
    publish(&entry);
    // Interrupted rollback after unlinking the installed file.
    fs::remove_file(&target).unwrap();
    #[cfg(unix)]
    {
        entry.original_ids[0] = Some((id.0.wrapping_add(1), id.1));
        publish(&entry);
    }
    recover(&paths).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"old");
    assert!(!marker(&target).exists());
}

#[test]
fn preservation_never_unlinks_a_distinct_file_with_the_same_contents() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dest = dir.path().join("dest");
    fs::write(&src, b"same").unwrap();
    fs::write(&dest, b"same").unwrap();
    assert!(preserve(&src, &dest).is_err());
    assert_eq!(fs::read(src).unwrap(), b"same");
    assert_eq!(fs::read(dest).unwrap(), b"same");
}

/// A client opened the installed copy without the service lock, wrote to
/// it and left a WAL. Recovery keeps that set aside, whole, and puts the
/// original back, also when interrupted after keeping the main file.
#[test]
fn an_installed_copy_opened_by_another_client_is_kept_with_its_wal() {
    for phase in [
        "initial",
        "main linked",
        "main moved",
        "WAL linked",
        "SHM linked",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("stats.db");
        let aside = beside(&target, ".before-restore-123");
        let keep = beside(&target, ".after-restore-123");
        fs::write(&target, b"installed").unwrap();
        fs::write(&aside, b"original").unwrap();
        let entry = Entry {
            target: absolute(&target).unwrap(),
            suffix: ".before-restore-123".into(),
            original: [true, false, false, false],
            original_ids: [Some(file_id(&aside).unwrap()), None, None, None],
            original_hashes: [Some(sha256_file(&aside).unwrap()), None, None, None],
            installed_id: Some(file_id(&target).unwrap()),
            installed_hash: sha256_file(&target).unwrap(),
        };
        fs::write(marker(&target), serde_json::to_vec(&[entry]).unwrap()).unwrap();
        // Written in place, so still the installed file, with new bytes.
        fs::write(&target, b"installed, then written").unwrap();
        fs::write(beside(&target, "-wal"), b"committed frames").unwrap();
        fs::write(beside(&target, "-shm"), b"index").unwrap();
        if phase == "main linked" {
            fs::hard_link(&target, &keep).unwrap();
        } else if phase != "initial" {
            move_new(&target, &keep).unwrap();
            if phase == "WAL linked" {
                fs::hard_link(beside(&target, "-wal"), beside(&keep, "-wal")).unwrap();
            } else if phase == "SHM linked" {
                move_new(&beside(&target, "-wal"), &beside(&keep, "-wal")).unwrap();
                fs::hard_link(beside(&target, "-shm"), beside(&keep, "-shm")).unwrap();
            }
        }
        let paths = [absolute(&target).unwrap()];
        recover(&paths).unwrap();
        recover(&paths).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert!(!aside.exists());
        assert!(!beside(&target, "-wal").exists());
        assert!(!beside(&target, "-shm").exists());
        assert_eq!(fs::read(&keep).unwrap(), b"installed, then written");
        assert_eq!(
            fs::read(beside(&keep, "-wal")).unwrap(),
            b"committed frames"
        );
        assert_eq!(fs::read(beside(&keep, "-shm")).unwrap(), b"index");
        assert!(!marker(&target).exists());
    }
}

/// A restore killed while staging leaves its private directory beside the
/// database, with the staged copy and journal. The next service start
/// removes it once it is old, and nothing else that merely shares a name.
#[cfg(unix)]
#[test]
fn a_killed_restore_leaves_no_staging_behind_after_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let staged = dir.path().join(".kompressor-backup-4242-7");
    let fresh = dir.path().join(".kompressor-backup-4242-8");
    let foreign = dir.path().join(".kompressor-backup-4242-9");
    for d in [&staged, &fresh, &foreign] {
        fs::create_dir(d).unwrap();
    }
    for d in [&staged, &fresh] {
        fs::write(d.join("stats.db"), b"staged").unwrap();
        fs::write(d.join("stats.db.journal"), b"[]").unwrap();
    }
    fs::write(foreign.join("notes.txt"), b"not ours").unwrap();
    let hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3_600);
    for d in [&staged, &foreign] {
        File::open(d).unwrap().set_modified(hours_ago).unwrap();
    }
    drop(service_guard(&config).unwrap());
    assert!(!staged.exists(), "stale staging removed");
    assert!(
        fresh.join("stats.db.journal").exists(),
        "a recent one may be live"
    );
    assert!(foreign.join("notes.txt").exists(), "never recursive");
}

#[test]
fn no_replace_preserves_a_late_collision() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source");
    let dest = dir.path().join("existing");
    fs::write(&src, b"new").unwrap();
    fs::write(&dest, b"old").unwrap();
    assert!(move_new(&src, &dest).is_err());
    assert_eq!(fs::read(src).unwrap(), b"new");
    assert_eq!(fs::read(dest).unwrap(), b"old");
}
