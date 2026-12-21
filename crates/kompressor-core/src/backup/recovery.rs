//! The first journal is the commit point. Publish it last, unlink it first.
//! Every participant has a copy so a service with a different configuration
//! refuses to open half a restore. No paths from an archive are trusted.
use super::{Config, CoreError, DATABASE_SUFFIXES, beside, restore_targets, sha256_file};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub struct ServiceGuard {
    _locks: Vec<File>,
    absent_locks: Vec<PathBuf>,
}

impl ServiceGuard {
    // Cooperating writers always create their locks and never unlink them.
    // If one appeared during a rehearsal its observations may be stale.
    pub(super) fn finish_rehearsal(&self) -> Result<(), CoreError> {
        for lock in &self.absent_locks {
            if lock.try_exists()? {
                return Err(CoreError::BadRequest(format!(
                    "{} appeared during rehearsal; stop the service and retry",
                    lock.display()
                )));
            }
        }
        Ok(())
    }
}

fn marker(path: &Path) -> PathBuf {
    beside(path, ".restore-pending")
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let mut dir = parent_dir(&path);
    let mut tail = vec![
        path.file_name()
            .ok_or_else(|| io::Error::other("invalid database path"))?,
    ];
    while !dir.try_exists()? {
        tail.push(
            dir.file_name()
                .ok_or_else(|| io::Error::other("invalid database directory"))?,
        );
        dir = parent_dir(dir);
    }
    let mut resolved = dir.canonicalize()?;
    resolved.extend(tail.into_iter().rev());
    Ok(resolved)
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(parent_dir(path))?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

enum LockMode {
    Service,
    Restore,
    Rehearsal,
}

fn acquire(paths: &[PathBuf], mode: LockMode) -> Result<ServiceGuard, CoreError> {
    let mut locks = Vec::new();
    let mut absent_locks = Vec::new();
    for path in paths {
        let name = beside(path, ".restore-lock");
        // Never unlink a lock file. Other openers must lock the same inode.
        let file = if matches!(mode, LockMode::Rehearsal) {
            match File::open(&name) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    absent_locks.push(name);
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            fs::create_dir_all(parent_dir(path))?;
            match File::create_new(&name) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => File::open(&name)?,
                Err(e) => return Err(e.into()),
            }
        };
        let result = if matches!(mode, LockMode::Service) {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        result.map_err(|e| {
            CoreError::BadRequest(format!(
                "{} is locked: stop the service first or wait for restore ({e})",
                path.display()
            ))
        })?;
        locks.push(file);
    }
    Ok(ServiceGuard {
        _locks: locks,
        absent_locks,
    })
}

fn paths(config: &Config) -> io::Result<Vec<PathBuf>> {
    let mut paths = restore_targets(config)
        .into_iter()
        .filter_map(|(_, path, _)| path.ok())
        .map(|p| absolute(&p))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort();
    // Check the entire deployment before creating locks or replaying a journal.
    // An excluded database can still be mistaken for another database's WAL.
    let mut names = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    for target in &paths {
        for suffix in DATABASE_SUFFIXES
            .into_iter()
            .chain([".restore-lock", ".restore-pending"])
        {
            let path = beside(target, suffix);
            let collision =
                || io::Error::other(format!("overlapping restore paths at {}", path.display()));
            if !names.insert(path.clone()) {
                return Err(collision());
            }
            match path.symlink_metadata() {
                Ok(meta) if meta.is_file() => {
                    if !ids.insert(file_id(&path)?) {
                        return Err(collision());
                    }
                }
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "expected a regular file at {}",
                        path.display()
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    // Reserve both recovery namespaces, including numbered retries and
    // sidecars, even when the configured destination does not exist yet.
    for target in &paths {
        for name in &names {
            if target.parent() != name.parent() {
                continue;
            }
            let base = target.file_name().unwrap().as_encoded_bytes();
            let Some(tail) = name
                .file_name()
                .unwrap()
                .as_encoded_bytes()
                .strip_prefix(base)
            else {
                continue;
            };
            if tail.starts_with(b".before-restore-") || tail.starts_with(b".after-restore-") {
                return Err(io::Error::other(format!(
                    "overlapping restore paths at {}",
                    name.display()
                )));
            }
        }
    }
    Ok(paths)
}

// A restore stages beside each database. Killed, it leaves that private
// directory behind, journal and all. No restore can be running while the
// caller holds a lock on these databases, and the sweep only takes known
// names from directories over an hour old.
fn sweep_staging(paths: &[PathBuf]) {
    let mut dirs: Vec<&Path> = paths.iter().map(|p| parent_dir(p)).collect();
    dirs.sort();
    dirs.dedup();
    for dir in dirs {
        super::remove_stale_scratch(dir);
    }
}

/// Hold this guard from before the first database open through shutdown.
pub fn service_guard(config: &Config) -> Result<ServiceGuard, CoreError> {
    let paths = paths(config)?;
    loop {
        let guard = acquire(&paths, LockMode::Service)?;
        if !pending(&paths)? {
            sweep_staging(&paths);
            return Ok(guard);
        }
        drop(guard);
        let _exclusive = acquire(&paths, LockMode::Restore)?;
        recover(&paths)?;
    }
}

fn pending(paths: &[PathBuf]) -> io::Result<bool> {
    for path in paths {
        if marker(path).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn restore_guard(config: &Config, apply: bool) -> Result<ServiceGuard, CoreError> {
    let paths = paths(config)?;
    let guard = acquire(
        &paths,
        if apply {
            LockMode::Restore
        } else {
            LockMode::Rehearsal
        },
    )?;
    if apply {
        recover(&paths)?;
    } else if pending(&paths)? {
        return Err(CoreError::BadRequest(
            "interrupted restore pending; restart the service to recover first".into(),
        ));
    }
    Ok(guard)
}

#[derive(Serialize, Deserialize)]
struct Entry {
    target: PathBuf,
    suffix: String,
    original: [bool; 4],
    #[serde(default)]
    original_ids: [Option<(u64, u128)>; 4],
    #[serde(default)]
    installed_id: Option<(u64, u128)>,
    installed_hash: String,
    #[serde(default)]
    original_hashes: [Option<String>; 4],
}

#[cfg(unix)]
fn file_id(path: &Path) -> io::Result<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("expected a regular restore file"));
    }
    Ok((meta.dev(), meta.ino().into()))
}

#[cfg(windows)]
fn file_id(path: &Path) -> io::Result<(u64, u128)> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("expected a regular restore file"));
    }
    match file_id::get_high_res_file_id(path)? {
        file_id::FileId::HighRes {
            volume_serial_number,
            file_id,
        } => Ok((volume_serial_number, file_id)),
        _ => Err(io::Error::other("unavailable restore file identity")),
    }
}

#[cfg(not(any(unix, windows)))]
fn file_id(_: &Path) -> io::Result<(u64, u128)> {
    Err(io::Error::other("restore requires stable file identities"))
}

// A device number can change after a reboot. Require the same inode and
// digest on Unix. Never trust an inode by itself after an interruption.
fn matches_file(path: &Path, id: (u64, u128), digest: &str) -> io::Result<bool> {
    if !path.try_exists()? {
        return Ok(false);
    }
    let actual = file_id(path)?;
    let identity = actual == id || (cfg!(unix) && actual.1 == id.1);
    Ok(identity && sha256_file(path)? == digest)
}

// The installed copy, perhaps written to since by a client that ignored the
// service lock: the same file, its bytes not compared. Only ever used to move
// it aside with its sidecars, never to delete it.
fn same_file(path: &Path, id: (u64, u128)) -> io::Result<bool> {
    if !path.try_exists()? {
        return Ok(false);
    }
    let actual = file_id(path)?;
    Ok(actual == id || (cfg!(unix) && actual.1 == id.1))
}

// Where an installed copy that gained data of its own is kept on rollback:
// `stats.db.after-restore-<stamp>`, beside the original's `before-restore`.
fn kept(e: &Entry) -> PathBuf {
    beside(
        &e.target,
        &e.suffix.replacen("before-restore", "after-restore", 1),
    )
}

// Sidecars at the live name that are not the recorded originals: a WAL or
// shared-memory file a client created against the installed copy.
fn strays(e: &Entry) -> io::Result<Vec<usize>> {
    let mut strays = Vec::new();
    for (i, suffix) in DATABASE_SUFFIXES.iter().enumerate().skip(1) {
        let live = beside(&e.target, suffix);
        let original = match (e.original_ids[i], e.original_hashes[i].as_deref()) {
            (Some(id), Some(hash)) => matches_file(&live, id, hash)?,
            _ => false,
        };
        if !original && live.try_exists()? {
            strays.push(i);
        }
    }
    Ok(strays)
}

fn clear(entries: &[Entry]) -> io::Result<()> {
    for entry in entries {
        let path = marker(&entry.target);
        if path.try_exists()? {
            fs::remove_file(&path)?;
            sync_parent(&path)?;
        }
    }
    Ok(())
}

fn recover(paths: &[PathBuf]) -> io::Result<()> {
    for path in paths {
        let pending = marker(path);
        if !pending.try_exists()? {
            continue;
        }
        let data = fs::read(&pending)?;
        let entries: Vec<Entry> = serde_json::from_slice(&data)?;
        if !entries.iter().any(|e| e.target == *path)
            || entries.iter().any(|e| {
                !paths.contains(&e.target)
                    || !e.suffix.strip_prefix(".before-restore-").is_some_and(|s| {
                        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                    })
            })
        {
            return Err(io::Error::other(
                "restore journal does not match configured databases",
            ));
        }
        let primary = marker(&entries[0].target);
        if primary.try_exists()? {
            for e in &entries {
                if fs::read(marker(&e.target))? != data {
                    return Err(io::Error::other("inconsistent restore journals"));
                }
            }
            // Validate every participant before changing any of them. In
            // particular, never put an old main file under an unexpected WAL.
            for e in &entries {
                let aside = beside(&e.target, &e.suffix);
                // The installed copy, live or already kept by an interrupted
                // rollback, owns any stray sidecar: both are kept together.
                let (ours_live, ours) = match e.installed_id {
                    Some(id) => {
                        let live = same_file(&e.target, id)?;
                        (live, live || same_file(&kept(e), id)?)
                    }
                    None => (false, false),
                };
                for (i, suffix) in DATABASE_SUFFIXES.iter().enumerate() {
                    let live = beside(&e.target, suffix);
                    let old = beside(&aside, suffix);
                    if e.original[i] {
                        let id = e.original_ids[i]
                            .ok_or_else(|| io::Error::other("ambiguous legacy restore journal"))?;
                        let hash = e.original_hashes[i]
                            .as_deref()
                            .ok_or_else(|| io::Error::other("missing original digest"))?;
                        if matches_file(&live, id, hash)? {
                            continue;
                        }
                        if !matches_file(&old, id, hash)? {
                            return Err(io::Error::other("restore original missing or replaced"));
                        }
                    }
                    if live.try_exists()? && (i != 0 || e.original[i] || e.installed_id.is_none()) {
                        let owned = if i == 0 { ours_live } else { ours };
                        if !owned {
                            return Err(io::Error::other(format!(
                                "unexpected file during recovery: {}",
                                live.display()
                            )));
                        }
                    }
                }
            }
            for e in entries.iter().rev() {
                let aside = beside(&e.target, &e.suffix);
                // A client that opened the installed copy without the service
                // lock may have written to it or left a WAL. Deleting either
                // could lose committed data, and putting the original back
                // under that WAL would corrupt it. Keep the whole set aside,
                // main file first, so a crash here resumes with the sidecars.
                if let Some(id) = e.installed_id {
                    let strays = strays(e)?;
                    let keep = kept(e);
                    let live_ours = same_file(&e.target, id)?;
                    let written = live_ours && !matches_file(&e.target, id, &e.installed_hash)?;
                    if live_ours && (written || !strays.is_empty()) {
                        preserve(&e.target, &keep)?;
                    }
                    if !strays.is_empty() && same_file(&keep, id)? {
                        for i in strays {
                            let suffix = DATABASE_SUFFIXES[i];
                            preserve(&beside(&e.target, suffix), &beside(&keep, suffix))?;
                        }
                    }
                    if same_file(&keep, id)? {
                        tracing::warn!(
                            kept = %keep.display(),
                            "an interrupted restore's database was opened by another client; \
                             kept it with its sidecars and put the original back"
                        );
                    }
                }
                for (i, suffix) in DATABASE_SUFFIXES.iter().enumerate() {
                    let old = beside(&aside, suffix);
                    let live = beside(&e.target, suffix);
                    if let (Some(id), Some(hash)) =
                        (e.original_ids[i], e.original_hashes[i].as_deref())
                    {
                        if matches_file(&live, id, hash)? {
                            // Only unlink a second name for this very file.
                            if old.try_exists()? && file_id(&old)? == file_id(&live)? {
                                fs::remove_file(&old)?;
                                sync_parent(&old)?;
                            }
                            continue;
                        }
                        if !matches_file(&old, id, hash)? {
                            return Err(io::Error::other("restore original missing or replaced"));
                        }
                    }
                    if live.try_exists()? {
                        if i == 0
                            && let Some(id) = e.installed_id
                            && matches_file(&live, id, &e.installed_hash)?
                        {
                            fs::remove_file(&live)?;
                        } else if i != 0 || e.original[i] {
                            return Err(io::Error::other("unexpected file during rollback"));
                        }
                    }
                    if e.original[i] {
                        move_new(&old, &live)?;
                    }
                }
                sync_parent(&e.target)?;
            }
        }
        clear(&entries)?;
    }
    Ok(())
}

// Only rollback can resume a partially completed move. Compare both live
// identities strictly: a different file with the same contents is a collision.
fn preserve(src: &Path, dest: &Path) -> io::Result<()> {
    if dest.try_exists()? && file_id(src)? == file_id(dest)? {
        return finish_move(src, dest);
    }
    move_new(src, dest)
}

// Link before unlink gives create-new semantics on every supported filesystem.
// If hard links are unavailable, fail before removing the source.
fn move_new(src: &Path, dest: &Path) -> io::Result<()> {
    fs::hard_link(src, dest)?;
    finish_move(src, dest)
}

fn finish_move(src: &Path, dest: &Path) -> io::Result<()> {
    sync_parent(dest)?;
    fs::remove_file(src)?;
    sync_parent(src)
}

pub(super) fn install(
    ready: &[(PathBuf, PathBuf)],
    moves: &[(PathBuf, PathBuf)],
    mut after_move: impl FnMut(usize) -> io::Result<()>,
) -> io::Result<()> {
    let mut entries = Vec::new();
    for (copy, target) in ready {
        let mut suffix = String::new();
        let mut original = [false; 4];

        let mut original_ids = [None; 4];
        let mut original_hashes: [Option<String>; 4] = Default::default();
        for (i, ext) in DATABASE_SUFFIXES.iter().enumerate() {
            if let Some((_, dest)) = moves.iter().find(|(src, _)| *src == beside(target, ext)) {
                original[i] = true;

                original_ids[i] = Some(file_id(&beside(target, ext))?);
                original_hashes[i] = Some(sha256_file(&beside(target, ext))?);
                let dest = dest
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF8 recovery path"))?;
                let target = target
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF8 restore target"))?;
                suffix = dest[target.len()..dest.len() - ext.len()].into();
            }
        }
        if suffix.is_empty() {
            suffix = ".before-restore-0".into();
        }
        entries.push(Entry {
            target: absolute(target)?,
            suffix,
            original,

            original_ids,
            original_hashes,

            installed_id: Some(file_id(copy)?),
            installed_hash: sha256_file(copy)?,
        });
    }
    let paths: Vec<_> = entries.iter().map(|e| e.target.clone()).collect();
    let data = serde_json::to_vec(&entries)?;
    for (e, (copy, _)) in entries.iter().zip(ready).rev() {
        let path = marker(&e.target);
        // Reuse the private staging directory. No separate journal directory
        // to strand on a crash, and create_new never clobbers another file.
        let tmp = beside(copy, ".journal");
        let mut file = File::create_new(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        fs::hard_link(&tmp, &path)?;
        fs::remove_file(&tmp)?;
        sync_parent(&path)?;
    }
    for (i, (src, dest)) in moves.iter().enumerate() {
        if let Err(error) = move_new(src, dest).and_then(|_| after_move(i)) {
            recover(&paths)
                .map_err(|undo| io::Error::other(format!("{error}; rollback failed: {undo}")))?;
            return Err(error);
        }
    }
    clear(&entries)
}

#[cfg(test)]
mod tests {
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
        config.refs.backend = super::super::RefsBackend::Sqlite;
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
        config.refs.backend = super::super::RefsBackend::Sqlite;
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
}
