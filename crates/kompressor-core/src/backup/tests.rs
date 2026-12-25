use super::archive::{
    SCRATCH_PREFIX, archive_name, archive_time, list_archives, next_due_ms, prune_archives,
    publish, remove_stale_scratch, run_scheduled, write_archive,
};
use super::restore::{beside, restore};
use super::verify::{
    ChecksumMatch, checksum_path, read_checksum, sha256_file, verify_archive, write_checksum,
};
use super::*;
use crate::config::{Config, RefsBackend};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// A configuration over two real, populated databases in `dir`.
fn deployment(dir: &Path) -> Config {
    let mut config = Config::default();
    config.stats.path = dir.join("stats.db");
    config.refs.path = dir.join("refs.db");
    let stats = kompressor_stats::schema::open_read_write(&config.stats.path).unwrap();
    stats
        .execute(
            "INSERT INTO store_samples (time_ms, live_refs, live_bytes) VALUES (1, 2, 3)",
            [],
        )
        .unwrap();
    drop(stats);
    let store = kompressor_store::SqliteRefStore::open(&config.refs.path).unwrap();
    drop(store);
    config
}

/// An archive's entries: name and bytes, in order.
type Entries = Vec<(String, Vec<u8>)>;

/// Every entry of an archive, by name.
fn unpack(archive: &Path) -> Entries {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive).unwrap()));
    tar.entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

#[test]
fn an_archive_holds_the_manifest_and_a_usable_copy_of_each_database() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let output = dir.path().join("out").join("backup.tar.gz");
    std::fs::create_dir(output.parent().unwrap()).unwrap();
    let manifest = write_archive(&config, &output).unwrap();

    assert_eq!(manifest.format, FORMAT);
    assert_eq!(manifest.kompressor, env!("CARGO_PKG_VERSION"));
    assert!(manifest.skipped.is_empty());
    let names: Vec<&str> = manifest.databases.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["stats.db", "refs.db"]);
    assert_eq!(
        manifest.databases[0].schema_version,
        kompressor_stats::schema::latest_version()
    );

    let entries = unpack(&output);
    let listed: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(listed, ["manifest.json", "stats.db", "refs.db"]);
    let inside: Manifest = serde_json::from_slice(&entries[0].1).unwrap();
    assert_eq!(
        inside, manifest,
        "the manifest in the archive is the one returned"
    );
    for (database, (_, bytes)) in manifest.databases.iter().zip(&entries[1..]) {
        assert_eq!(bytes.len() as u64, database.bytes);
        assert!(bytes.starts_with(b"SQLite format 3\0"), "{}", database.name);
    }

    // Restored, the statistics open and hold the row that was there.
    let restored = dir.path().join("restored.db");
    std::fs::write(&restored, &entries[1].1).unwrap();
    let conn = kompressor_stats::schema::open_read_write(&restored).unwrap();
    let rows: i64 = conn
        .query_row("SELECT live_bytes FROM store_samples", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 3);

    // Nothing but the archive is left beside it.
    let left: Vec<_> = std::fs::read_dir(output.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["backup.tar.gz"]);
}

/// Rows still in the write-ahead log are in the snapshot: it is taken
/// through SQLite, not by copying the main file.
#[test]
fn rows_not_yet_checkpointed_are_in_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let writer = kompressor_stats::schema::open_read_write(&config.stats.path).unwrap();
    writer
        .execute_batch("PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    for sample in 10..200 {
        writer
            .execute(
                "INSERT INTO store_samples (time_ms, live_refs, live_bytes) VALUES (?1, 0, 0)",
                [sample],
            )
            .unwrap();
    }
    assert!(
        std::fs::metadata(dir.path().join("stats.db-wal"))
            .unwrap()
            .len()
            > 0,
        "the rows are in the log, with the writer still open"
    );
    let output = dir.path().join("backup.tar.gz");
    write_archive(&config, &output).unwrap();
    let restored = dir.path().join("restored.db");
    std::fs::write(&restored, &unpack(&output)[1].1).unwrap();
    let conn = rusqlite_free_count(&restored);
    assert_eq!(conn, 191);
    drop(writer);
}

fn rusqlite_free_count(path: &Path) -> i64 {
    kompressor_stats::schema::open_read_write(path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM store_samples", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn what_has_no_file_is_listed_as_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = deployment(dir.path());
    config.refs.backend = RefsBackend::Memory;
    let output = dir.path().join("backup.tar.gz");
    let manifest = write_archive(&config, &output).unwrap();
    assert_eq!(manifest.databases.len(), 1);
    assert_eq!(manifest.skipped.len(), 1);
    assert_eq!(manifest.skipped[0].name, "refs.db");
    assert!(manifest.skipped[0].reason.contains("in memory"));
    assert_eq!(unpack(&output).len(), 2);

    // A store configured on disk that has never been written.
    config.refs.backend = RefsBackend::Sqlite;
    config.refs.path = dir.path().join("never-created.db");
    let manifest = write_archive(&config, &dir.path().join("second.tar.gz")).unwrap();
    assert!(manifest.skipped[0].reason.ends_with("does not exist"));
    assert!(
        !config.refs.path.exists(),
        "backing up does not create what it was asked to copy"
    );
}

#[test]
fn nothing_to_back_up_is_an_error_and_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.stats.enabled = false;
    config.refs.backend = RefsBackend::Memory;
    let output = dir.path().join("backup.tar.gz");
    let error = write_archive(&config, &output).unwrap_err().to_string();
    assert!(error.contains("no database to back up"), "{error}");
    assert!(error.contains("stats.enabled = false"), "{error}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn an_existing_file_is_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let output = dir.path().join("backup.tar.gz");
    std::fs::write(&output, b"last week's").unwrap();
    assert!(write_archive(&config, &output).is_err());
    assert_eq!(std::fs::read(&output).unwrap(), b"last week's");
    let scratch = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.')
        })
        .count();
    assert_eq!(scratch, 0, "the snapshots are removed all the same");
}

#[cfg(unix)]
#[test]
fn the_archive_is_readable_by_its_owner_alone() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let output = dir.path().join("backup.tar.gz");
    write_archive(&config, &output).unwrap();
    let mode = std::fs::metadata(&output).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn archives_are_named_for_the_utc_second_they_were_taken() {
    assert_eq!(archive_name(0), "kompressor-backup-19700101-000000.tar.gz");
    // 2026-11-20T07:15:30Z, and a leap day.
    assert_eq!(
        archive_name(1_795_158_930_000),
        "kompressor-backup-20261120-071530.tar.gz"
    );
    assert_eq!(
        archive_name(1_709_251_199_000),
        "kompressor-backup-20240229-235959.tar.gz"
    );
}

#[test]
fn an_archive_name_reads_back_as_the_time_it_was_written_for() {
    for ms in [0, 1_795_158_930_000, 1_709_251_199_000, 951_782_400_000] {
        assert_eq!(archive_time(&archive_name(ms)), Some(ms));
    }
    for not_ours in [
        "kompressor-backup-20261120-071530.tar",
        "kompressor-backup-20261120-071530.tar.gz.part",
        "kompressor-backup-2026112-0071530.tar.gz",
        "kompressor-backup-20261131-071530.tar.gz",
        "kompressor-backup-20261120-246060.tar.gz",
        "kompressor-backup-2026112a-071530.tar.gz",
        "kompressor-backup-202é120-071530.tar.gz",
        "../kompressor-backup-20261120-071530.tar.gz",
        "stats.db",
    ] {
        assert_eq!(archive_time(not_ours), None, "{not_ours}");
    }
}

const HOUR: i64 = 3_600_000;

/// A backup directory with an archive taken at each of `hours`, and two
/// files that are not archives.
fn backup_dir(dir: &Path, hours: &[i64]) -> PathBuf {
    let backups = dir.join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    for hour in hours {
        std::fs::write(backups.join(archive_name(hour * HOUR)), b"archive").unwrap();
    }
    std::fs::write(backups.join("notes.txt"), b"mine").unwrap();
    std::fs::write(backups.join("kompressor-backup-old.tar.gz"), b"mine").unwrap();
    backups
}

#[test]
fn pruning_keeps_the_newest_and_touches_nothing_that_is_not_an_archive() {
    let dir = tempfile::tempdir().unwrap();
    let backups = backup_dir(dir.path(), &[5, 1, 9, 3]);
    let listed: Vec<i64> = list_archives(&backups)
        .iter()
        .map(|archive| archive.created_at_ms / HOUR)
        .collect();
    assert_eq!(listed, [9, 5, 3, 1], "newest first, archives only");
    assert_eq!(
        prune_archives(&backups, 0, 10 * HOUR),
        Vec::<String>::new(),
        "zero keeps all"
    );
    assert_eq!(list_archives(&backups).len(), 4);

    let removed = prune_archives(&backups, 2, 10 * HOUR);
    assert_eq!(removed, [archive_name(3 * HOUR), archive_name(HOUR)]);
    let left: Vec<i64> = list_archives(&backups)
        .iter()
        .map(|archive| archive.created_at_ms / HOUR)
        .collect();
    assert_eq!(left, [9, 5]);
    assert!(backups.join("notes.txt").exists());
    assert!(backups.join("kompressor-backup-old.tar.gz").exists());
    assert!(list_archives(&dir.path().join("missing")).is_empty());
}

#[test]
fn a_backup_is_due_an_interval_after_the_newest_archive() {
    let dir = tempfile::tempdir().unwrap();
    let every = std::time::Duration::from_secs(6 * 3_600);
    let empty = dir.path().join("none");
    assert_eq!(
        next_due_ms(&empty, every, 50 * HOUR),
        50 * HOUR,
        "none yet: now"
    );
    let backups = backup_dir(dir.path(), &[10, 4]);
    assert_eq!(next_due_ms(&backups, every, 11 * HOUR), 16 * HOUR);
    // Taken by a clock that ran ahead: not a reason to wait a year, nor to
    // take another now. The schedule goes on from the newest real one.
    std::fs::write(backups.join(archive_name(9_000 * HOUR)), b"archive").unwrap();
    assert_eq!(next_due_ms(&backups, every, 11 * HOUR), 16 * HOUR);
    assert!(next_due_ms(&backups, every, 20 * HOUR) <= 20 * HOUR, "due");
}

#[test]
fn an_archive_dated_in_the_future_costs_no_genuine_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = deployment(dir.path());
    let backups = backup_dir(dir.path(), &[70, 80, 90, 9_000]);
    config.maintenance.backup_dir = backups.clone();
    config.maintenance.backup_every = std::time::Duration::from_secs(6 * 3_600);
    config.maintenance.backup_keep = 3;
    for minute in 0..3 {
        let now = 91 * HOUR + minute * 60_000;
        assert!(run_scheduled(&config, now).unwrap().is_none(), "not due");
    }
    let taken = run_scheduled(&config, 96 * HOUR).unwrap().expect("due");
    assert_eq!(taken.removed, [archive_name(70 * HOUR)]);
    let kept: Vec<i64> = list_archives(&backups)
        .iter()
        .map(|archive| archive.created_at_ms / HOUR)
        .collect();
    assert_eq!(kept, [9_000, 96, 90, 80]);
}

#[test]
fn a_scheduled_backup_is_taken_when_due_and_old_ones_are_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = deployment(dir.path());
    assert!(
        run_scheduled(&config, 100 * HOUR).unwrap().is_none(),
        "no schedule"
    );
    let backups = dir.path().join("deep").join("backups");
    config.maintenance.backup_dir = backups.clone();
    config.maintenance.backup_every = std::time::Duration::from_secs(6 * 3_600);
    config.maintenance.backup_keep = 2;

    let first = run_scheduled(&config, 100 * HOUR)
        .unwrap()
        .expect("none yet: due");
    assert_eq!(first.archive, backups.join(archive_name(100 * HOUR)));
    assert_eq!(first.manifest.databases.len(), 2);
    assert_eq!(
        first.bytes,
        std::fs::metadata(&first.archive).unwrap().len()
    );
    assert!(first.removed.is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&backups).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "the directory it made is its owner's alone");
    }

    assert!(
        run_scheduled(&config, 103 * HOUR).unwrap().is_none(),
        "not yet"
    );
    assert!(run_scheduled(&config, 106 * HOUR).unwrap().is_some());
    let third = run_scheduled(&config, 112 * HOUR).unwrap().unwrap();
    assert_eq!(third.removed, [archive_name(100 * HOUR)]);
    let kept: Vec<i64> = list_archives(&backups)
        .iter()
        .map(|archive| archive.created_at_ms / HOUR)
        .collect();
    assert_eq!(kept, [112, 106]);
    assert_eq!(
        std::fs::read_dir(&backups).unwrap().count(),
        4,
        "two archives and their checksums; no scratch left, and the pruned one's checksum \
             went with it"
    );
    let newest = &list_archives(&backups)[0];
    assert_eq!(newest.sha256.as_deref(), third.sha256.as_deref());
    let line = std::fs::read_to_string(checksum_path(&third.archive)).unwrap();
    assert_eq!(
        line,
        format!("{}  {}\n", third.sha256.unwrap(), archive_name(112 * HOUR)),
        "the format sha256sum -c reads"
    );
}

/// A good archive passes, and each way one can go bad is named.
#[test]
fn an_archive_is_verified_without_restoring_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let good = dir.path().join("good.tar.gz");
    write_archive(&config, &good).unwrap();

    let verified = verify_archive(&good).unwrap();
    assert!(verified.ok, "{verified:?}");
    assert_eq!(verified.checksum, ChecksumMatch::Absent, "none written yet");
    assert_eq!(verified.databases.len(), 2);
    assert!(verified.databases.iter().all(|d| d.problems.is_empty()));
    assert_eq!(verified.sha256, sha256_file(&good).unwrap());

    let sum = write_checksum(&good).unwrap();
    assert_eq!(read_checksum(&good).as_deref(), Some(sum.as_str()));
    assert_eq!(
        verify_archive(&good).unwrap().checksum,
        ChecksumMatch::Matches
    );
    let leftovers = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(SCRATCH_PREFIX))
        .count();
    assert_eq!(leftovers, 0, "nothing unpacked is left behind");

    // The same bytes and one more: the checksum notices.
    let grown = dir.path().join("grown.tar.gz");
    let mut bytes = std::fs::read(&good).unwrap();
    bytes.push(0);
    std::fs::write(&grown, &bytes).unwrap();
    std::fs::copy(checksum_path(&good), checksum_path(&grown)).unwrap();
    let differs = verify_archive(&grown).unwrap();
    assert_eq!(differs.checksum, ChecksumMatch::Differs);
    assert!(!differs.ok);

    // Damage in the middle of the compressed stream.
    let damaged = dir.path().join("damaged.tar.gz");
    let mut bytes = std::fs::read(&good).unwrap();
    let middle = bytes.len() / 2;
    for byte in &mut bytes[middle..middle + 64] {
        *byte ^= 0x5A;
    }
    std::fs::write(&damaged, &bytes).unwrap();
    let found = verify_archive(&damaged).unwrap();
    assert!(!found.ok);
    assert!(!found.problems.is_empty(), "{found:?}");

    // A tar of a database and nothing else is not one of ours.
    let bare = dir.path().join("bare.tar.gz");
    let gzip =
        flate2::write::GzEncoder::new(File::create(&bare).unwrap(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    tar.append_path_with_name(&config.refs.path, "refs.db")
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    let foreign = verify_archive(&bare).unwrap();
    assert!(!foreign.ok);
    assert!(
        foreign
            .problems
            .iter()
            .any(|p| p.contains("not a kompressor backup")),
        "{foreign:?}"
    );

    assert!(verify_archive(&dir.path().join("absent.tar.gz")).is_err());
}

/// A scheduled backup that cannot be written removes nothing: the
/// archives that worked are still there.
#[test]
fn a_failed_scheduled_backup_prunes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = deployment(dir.path());
    let backups = backup_dir(dir.path(), &[1, 2, 3]);
    config.maintenance.backup_dir = backups.clone();
    config.maintenance.backup_every = std::time::Duration::from_secs(3_600);
    config.maintenance.backup_keep = 1;
    // Nothing to back up: both databases gone.
    config.stats.enabled = false;
    config.refs.backend = RefsBackend::Memory;
    assert!(run_scheduled(&config, 50 * HOUR).is_err());
    assert_eq!(list_archives(&backups).len(), 3);
}

/// How many samples the statistics database at `path` holds.
fn samples(path: &Path) -> i64 {
    kompressor_stats::schema::open_read_write(path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM store_samples", [], |row| row.get(0))
        .unwrap()
}

fn add_sample(config: &Config, time_ms: i64) {
    kompressor_stats::schema::open_read_write(&config.stats.path)
        .unwrap()
        .execute(
            "INSERT INTO store_samples (time_ms, live_refs, live_bytes) VALUES (?1, 0, 0)",
            [time_ms],
        )
        .unwrap();
}

const STAMP: i64 = 1_795_158_930_000;

#[test]
fn rehearsals_leave_no_locks_or_missing_target_directories_behind() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = deployment(dir.path());
    let archive = dir.path().join("backup.tar.gz");
    write_archive(&config, &archive).unwrap();
    let empty = tempfile::tempdir().unwrap();
    config.stats.path = empty.path().join("a/nested/stats.db");
    config.refs.path = empty.path().join("b/refs.db");
    for only in [None, Some("stats.db")] {
        restore(&config, &archive, only, false, STAMP).unwrap();
        assert!(restore(&config, &dir.path().join("missing"), only, false, STAMP).is_err());
        assert_eq!(std::fs::read_dir(empty.path()).unwrap().count(), 0);
    }
}

#[test]
fn restore_preflights_all_recovery_paths_and_rolls_back_failed_moves() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let archive = dir.path().join("backup.tar.gz");
    write_archive(&config, &archive).unwrap();
    add_sample(&config, 50);
    let collision = dir.path().join("refs.db.before-restore-20261120-071530");
    std::fs::write(&collision, b"prior copy").unwrap();
    let journal = beside(&collision, "-1-wal");
    std::fs::write(&journal, b"prior journal").unwrap();
    restore(&config, &archive, None, false, STAMP).unwrap();
    assert_eq!(samples(&config.stats.path), 2);
    let done = restore(&config, &archive, None, true, STAMP).unwrap();
    assert_eq!(
        Path::new(done.databases[1].moved_aside.as_ref().unwrap()),
        beside(&collision, "-2")
    );
    let previous = PathBuf::from(done.databases[0].moved_aside.as_ref().unwrap());
    let again = restore(&config, &archive, Some("stats.db"), true, STAMP).unwrap();
    assert_eq!(
        Path::new(again.databases[0].moved_aside.as_ref().unwrap()),
        beside(&previous, "-1")
    );
    assert_eq!(samples(&previous), 2);
    assert_eq!(std::fs::read(journal).unwrap(), b"prior journal");
    assert_eq!(std::fs::read(collision).unwrap(), b"prior copy");
}

#[test]
fn a_restore_puts_the_archive_back_and_moves_what_was_there_aside() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let archive = dir.path().join("backup.tar.gz");
    write_archive(&config, &archive).unwrap();
    // Life goes on after the backup: these rows are not in it.
    add_sample(&config, 50);
    add_sample(&config, 51);
    assert_eq!(samples(&config.stats.path), 3);

    // A rehearsal changes nothing and says what it would do.
    let rehearsal = restore(&config, &archive, None, false, STAMP).unwrap();
    assert!(!rehearsal.applied);
    assert!(
        rehearsal
            .databases
            .iter()
            .all(|d| d.restored && d.moved_aside.is_none())
    );
    assert_eq!(samples(&config.stats.path), 3);
    let before: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(
        before
            .iter()
            .all(|name| !name.to_string_lossy().contains("before-restore"))
    );
    assert!(
        before
            .iter()
            .all(|name| !name.to_string_lossy().starts_with('.')),
        "no scratch left: {before:?}"
    );

    let done = restore(&config, &archive, None, true, STAMP).unwrap();
    assert!(done.applied);
    assert_eq!(samples(&config.stats.path), 1, "as it was when backed up");
    let stats = &done.databases[0];
    assert_eq!((stats.name.as_str(), stats.restored), ("stats.db", true));
    let aside = PathBuf::from(stats.moved_aside.as_ref().expect("moved, not deleted"));
    assert_eq!(
        aside.file_name().unwrap().to_string_lossy(),
        "stats.db.before-restore-20261120-071530"
    );
    assert_eq!(samples(&aside), 3, "what was there is whole, beside it");
    assert!(done.databases[1].moved_aside.is_some());
    // Both open, and the store is a store.
    kompressor_store::SqliteRefStore::open(&config.refs.path).unwrap();
    assert!(done.notes.is_empty(), "{:?}", done.notes);
}

#[cfg(unix)]
#[test]
fn a_restored_file_has_the_mode_of_the_one_it_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let archive = dir.path().join("backup.tar.gz");
    write_archive(&config, &archive).unwrap();
    std::fs::set_permissions(&config.stats.path, std::fs::Permissions::from_mode(0o644)).unwrap();
    restore(&config, &archive, None, true, STAMP).unwrap();
    let mode = std::fs::metadata(&config.stats.path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o644,
        "the service that could read the old one can read this"
    );
}

#[test]
fn one_database_can_be_restored_and_the_other_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let archive = dir.path().join("backup.tar.gz");
    write_archive(&config, &archive).unwrap();
    add_sample(&config, 50);
    let refs_before = std::fs::read(&config.refs.path).unwrap();
    // The store is in use; the statistics are not, and only they are asked for.
    let store = kompressor_store::SqliteRefStore::open(&config.refs.path).unwrap();
    let done = restore(&config, &archive, Some("stats.db"), true, STAMP).unwrap();
    assert_eq!(samples(&config.stats.path), 1);
    assert_eq!(done.databases[1].skipped.as_deref(), Some("not asked for"));
    assert!(!done.databases[1].restored);
    drop(store);
    assert_eq!(
        std::fs::read(&config.refs.path).unwrap()[..100],
        refs_before[..100]
    );
    let unknown = restore(&config, &archive, Some("config.toml"), true, STAMP).unwrap_err();
    assert!(
        unknown.to_string().contains("stats.db and refs.db"),
        "{unknown}"
    );
}

/// A database a process has open is not replaced under it.
#[test]
fn a_database_in_use_is_refused_and_nothing_is_touched() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let archive = dir.path().join("backup.tar.gz");
    write_archive(&config, &archive).unwrap();
    add_sample(&config, 50);
    let service = kompressor_store::SqliteRefStore::open(&config.refs.path).unwrap();
    for apply in [false, true] {
        let refused = restore(&config, &archive, None, apply, STAMP)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("stop the service first"), "{refused}");
        assert!(refused.contains("refs.db"), "{refused}");
    }
    // Not half done: the statistics, which were free, were not replaced.
    assert_eq!(samples(&config.stats.path), 2);
    let left: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("before-restore") || name.starts_with('.'))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    drop(service);
    restore(&config, &archive, None, true, STAMP).unwrap();
}

/// Onto a host with no databases yet — a new machine — and the old log
/// of a database that is being replaced does not survive to be replayed.
#[test]
fn a_restore_onto_nothing_creates_the_databases() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let archive = dir.path().join("backup.tar.gz");
    write_archive(&config, &archive).unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let mut elsewhere = config.clone();
    elsewhere.stats.path = fresh.path().join("data").join("stats.db");
    elsewhere.refs.path = fresh.path().join("data").join("refs.db");
    // A stray log from some earlier life.
    std::fs::create_dir_all(fresh.path().join("data")).unwrap();
    std::fs::write(fresh.path().join("data").join("stats.db-wal"), b"stale").unwrap();
    let done = restore(&elsewhere, &archive, None, true, STAMP).unwrap();
    assert!(
        done.databases
            .iter()
            .all(|d| d.restored && d.moved_aside.is_none())
    );
    assert_eq!(samples(&elsewhere.stats.path), 1);

    // With the store in memory there, only the statistics go back.
    let mut partly = elsewhere.clone();
    partly.refs.backend = RefsBackend::Memory;
    let done = restore(&partly, &archive, None, true, STAMP + 1_000).unwrap();
    assert!(done.databases[0].restored);
    assert!(
        done.databases[1]
            .skipped
            .as_deref()
            .unwrap()
            .contains("in memory")
    );
    // And with nowhere to put either, it is an error, not a quiet success.
    partly.stats.enabled = false;
    let nothing = restore(&partly, &archive, None, true, STAMP)
        .unwrap_err()
        .to_string();
    assert!(
        nothing.contains("nothing in it to restore here"),
        "{nothing}"
    );
}

/// What is not a sound backup this build can read is refused before
/// anything moves.
/// The gzip trailer is the only check on the bytes of an archive that has no
/// `.sha256` beside it, and neither `tar` nor the unpackers ever read as far.
#[test]
fn a_gzip_stream_that_fails_its_own_checksum_is_damaged() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let good = dir.path().join("good.tar.gz");
    write_archive(&config, &good).unwrap();

    // The trailer is CRC32 then length, four bytes each. Changing the CRC
    // stands in for any change to the data that keeps its length.
    let mut bytes = std::fs::read(&good).unwrap();
    let crc = bytes.len() - 8;
    bytes[crc] ^= 0xFF;
    let bad = dir.path().join("bad.tar.gz");
    std::fs::write(&bad, &bytes).unwrap();

    let found = verify_archive(&bad).unwrap();
    assert!(!found.ok, "{found:?}");
    assert!(
        found.problems.iter().any(|p| p.contains("damaged")),
        "{found:?}"
    );

    let refused = restore(&config, &bad, None, true, STAMP)
        .unwrap_err()
        .to_string();
    assert!(refused.contains("damaged"), "{refused}");
    // Nothing was put in place of the live databases.
    assert_eq!(samples(&config.stats.path), 1);
}

/// An archive gets its name only once it is whole, and never takes one that
/// is in use.
#[test]
fn an_archive_is_named_only_when_it_is_finished() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("archive.partial");
    let output = dir.path().join("kompressor-backup.tar.gz");
    std::fs::write(&staged, b"whole").unwrap();
    publish(&staged, &output).unwrap();
    assert_eq!(std::fs::read(&output).unwrap(), b"whole");

    // Unlinked first, as the scratch directory is: the two names are one file.
    std::fs::remove_file(&staged).unwrap();
    std::fs::write(&staged, b"another").unwrap();
    let error = publish(&staged, &output).unwrap_err().to_string();
    assert!(error.contains("exists"), "{error}");
    assert_eq!(std::fs::read(&output).unwrap(), b"whole", "not replaced");

    // And a real backup leaves exactly the archive: no partial file, no
    // scratch directory a later listing could mistake for one.
    let config = deployment(dir.path());
    let backups = dir.path().join("backups");
    std::fs::create_dir(&backups).unwrap();
    write_archive(&config, &backups.join("one.tar.gz")).unwrap();
    let names: Vec<String> = std::fs::read_dir(&backups)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["one.tar.gz"]);
}

#[test]
fn an_archive_that_cannot_be_trusted_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let good = dir.path().join("good.tar.gz");
    write_archive(&config, &good).unwrap();
    let entries = unpack(&good);
    // Rebuild the archive with `change` applied to its entries.
    let rebuilt = |name: &str, change: &dyn Fn(&mut Entries)| {
        let mut entries = entries.clone();
        change(&mut entries);
        let path = dir.path().join(name);
        let gzip = flate2::write::GzEncoder::new(
            File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut archive = tar::Builder::new(gzip);
        for (name, bytes) in &entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o600);
            // The name written raw: the builder refuses a path with
            // `..` in it, and a hostile archive is not built by it.
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            archive.append(&header, bytes.as_slice()).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        path
    };
    let refused = |path: &Path| {
        restore(&config, path, None, true, STAMP)
            .unwrap_err()
            .to_string()
    };

    let junk = dir.path().join("junk.tar.gz");
    std::fs::write(&junk, b"not an archive at all").unwrap();
    assert!(refused(&junk).contains("not a gzipped tar") || refused(&junk).contains("damaged"));

    let bare = rebuilt("bare.tar.gz", &|entries| {
        entries.retain(|(name, _)| name != "manifest.json")
    });
    assert!(refused(&bare).contains("not a kompressor backup"));

    for (name, change) in [
        ("unlisted", 0),
        ("wrong-size", 1),
        ("wrong-version", 2),
        ("duplicate", 3),
    ] {
        let bad = rebuilt(name, &|entries| {
            let mut manifest: Manifest = serde_json::from_slice(&entries[0].1).unwrap();
            match change {
                0 => {
                    manifest.databases.pop();
                }
                1 => manifest.databases[0].bytes += 1,
                2 => manifest.databases[0].schema_version += 1,
                _ => entries.push(entries[0].clone()),
            }
            entries[0].1 = serde_json::to_vec(&manifest).unwrap();
        });
        assert!(refused(&bad).contains("manifest"));
    }
    std::fs::write(checksum_path(&good), "0".repeat(64)).unwrap();
    assert!(refused(&good).contains("checksum"));

    for case in ["empty", "duplicate", "swapped"] {
        let bad = rebuilt(case, &|entries| {
            let mut manifest: Manifest = serde_json::from_slice(&entries[0].1).unwrap();
            match case {
                "empty" => {
                    entries[1].1.clear();
                    manifest.databases[0].bytes = 0;
                }
                "duplicate" => manifest.databases.push(manifest.databases[0].clone()),
                _ => {
                    entries[1].1 = entries[2].1.clone();
                    manifest.databases[0].bytes = manifest.databases[1].bytes;
                    manifest.databases[0].schema_version = manifest.databases[1].schema_version;
                }
            }
            entries[0].1 = serde_json::to_vec(&manifest).unwrap();
        });
        assert!(!verify_archive(&bad).unwrap().ok);
        refused(&bad);
    }
    std::fs::write(checksum_path(&good), "malformed").unwrap();
    assert!(!verify_archive(&good).unwrap().ok);
    assert!(refused(&good).contains("checksum"));
    let future = rebuilt("future.tar.gz", &|entries| {
        let mut manifest: Manifest = serde_json::from_slice(&entries[0].1).unwrap();
        manifest.format = FORMAT + 1;
        entries[0].1 = serde_json::to_vec(&manifest).unwrap();
    });
    assert!(refused(&future).contains("this build reads up to"));

    let damaged = rebuilt("damaged.tar.gz", &|entries| {
        let bytes = &mut entries[1].1;
        let middle = bytes.len() / 2;
        for byte in &mut bytes[middle..middle + 4_096] {
            *byte = 0xAB;
        }
    });
    assert!(
        refused(&damaged).contains("stats.db in it is damaged"),
        "{}",
        refused(&damaged)
    );

    let missing = rebuilt("missing.tar.gz", &|entries| {
        entries.retain(|(name, _)| name != "refs.db")
    });
    assert!(refused(&missing).contains("lists refs.db and it is not there"));

    // A database from a build newer than this one.
    let newer = rebuilt("newer.tar.gz", &|entries| {
        let path = dir.path().join("bump.db");
        std::fs::write(&path, &entries[1].1).unwrap();
        let conn = kompressor_stats::schema::open_read_write(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version = 9999;")
            .unwrap();
        drop(conn);
        entries[1].1 = std::fs::read(&path).unwrap();
    });
    let said = refused(&newer);
    assert!(said.contains("newer than this build"), "{said}");

    // An entry that would climb out of the directory is not one of ours,
    // and is not written anywhere.
    let sneaky = rebuilt("sneaky.tar.gz", &|entries| {
        entries.push(("evil/../../escaped.db".to_string(), b"x".to_vec()));
    });
    restore(&config, &sneaky, None, false, STAMP).unwrap();
    assert!(!dir.path().parent().unwrap().join("escaped.db").exists());

    // Through all of that, the live databases were never moved.
    assert_eq!(samples(&config.stats.path), 1);
    let moved = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("before-restore"))
        .count();
    assert_eq!(moved, 0);
}

/// An archive from an older schema restores, with a note that the
/// service migrates it on start.
#[test]
fn an_older_database_restores_and_says_it_will_be_migrated() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    kompressor_stats::schema::open_read_write(&config.stats.path)
        .unwrap()
        .execute_batch(
            "DROP TABLE backups; DROP TABLE maintenance_events; PRAGMA user_version = 15;",
        )
        .unwrap();
    let archive = dir.path().join("old.tar.gz");
    let manifest = write_archive(&config, &archive).unwrap();
    assert_eq!(manifest.databases[0].schema_version, 15);
    let done = restore(&config, &archive, None, true, STAMP).unwrap();
    assert_eq!(done.databases[0].schema_version, 15);
    assert!(
        done.notes.iter().any(|note| note.contains("migrated to v")),
        "{:?}",
        done.notes
    );
    // Opening it as the service does brings it up.
    let conn = kompressor_stats::schema::open_read_write(&config.stats.path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version as u32, kompressor_stats::schema::latest_version());
}

#[test]
fn a_backup_never_overwrites_an_existing_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let config = deployment(dir.path());
    let archive = dir.path().join("manual.tar.gz");
    let sidecar = checksum_path(&archive);
    std::fs::write(&sidecar, "keep").unwrap();
    assert!(write_archive(&config, &archive).is_err());
    assert!(!archive.exists());
    std::fs::write(&archive, "data").unwrap();
    assert!(write_checksum(&archive).is_err());
    assert_eq!(std::fs::read_to_string(sidecar).unwrap(), "keep");
}

#[test]
fn sweeping_leaves_unrelated_prefixed_files_alone() {
    let dir = tempfile::tempdir().unwrap();
    for suffix in ["notes", "1-0", "1-http2.tar.gz", "1-s33.tar.gz"] {
        let path = dir.path().join(format!("{SCRATCH_PREFIX}{suffix}"));
        File::create(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
    }
    remove_stale_scratch(dir.path());
    for suffix in ["notes", "1-0"] {
        assert!(
            dir.path()
                .join(format!("{SCRATCH_PREFIX}{suffix}"))
                .exists()
        );
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn only_old_scratch_directories_are_swept() {
    let dir = tempfile::tempdir().unwrap();
    let stale = dir.path().join(format!("{SCRATCH_PREFIX}1-1"));
    std::fs::create_dir(&stale).unwrap();
    std::fs::write(stale.join("archive.partial"), b"partial").unwrap();
    #[cfg(unix)]
    File::open(&stale)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    let fresh = dir.path().join(format!("{SCRATCH_PREFIX}1-0"));
    std::fs::create_dir(&fresh).unwrap();
    std::fs::write(dir.path().join("stats.db"), b"keep").unwrap();
    remove_stale_scratch(dir.path());
    #[cfg(unix)]
    assert!(!stale.exists());
    assert!(fresh.exists(), "one a backup may still be using");
    assert!(dir.path().join("stats.db").exists());
    remove_stale_scratch(&dir.path().join("missing"));
}
