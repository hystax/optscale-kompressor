//! The first journal is the commit point. Publish it last, unlink it first.
//! Every participant has a copy so a service with a different configuration
//! refuses to open half a restore. No paths from an archive are trusted.
use super::restore::{DATABASE_SUFFIXES, beside, restore_targets};
use super::sha256_file;
use crate::config::Config;
use crate::error::CoreError;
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
#[path = "recovery_tests.rs"]
mod tests;
