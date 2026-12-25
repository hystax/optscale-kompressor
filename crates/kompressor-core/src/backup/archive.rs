//! Writing archives: their names, when one is due, and which are pruned.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::restore::{DATABASE_SUFFIXES, beside, take};
use super::verify::{checksum_path, read_checksum, write_checksum};
use super::{BackedUp, FORMAT, Manifest, Skipped, now_ms};
use crate::config::{Config, RefsBackend};
use crate::error::CoreError;
use serde::{Deserialize, Serialize};

const STAGED_ARCHIVE: &str = "archive.partial";

/// Prefix of every scratch directory a backup creates beside its output, so
/// one a crashed process left behind can be recognised and removed.
pub(super) const SCRATCH_PREFIX: &str = ".kompressor-backup-";

/// A name for an archive written now: `kompressor-backup-20261120-071530.tar.gz`,
/// in UTC.
pub fn archive_name(now_ms: i64) -> String {
    let (year, month, day, hour, minute, second) = civil(now_ms);
    format!("kompressor-backup-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}.tar.gz")
}

/// UTC `(year, month, day, hour, minute, second)` of a time in milliseconds
/// since the epoch.
pub(crate) fn civil(now_ms: i64) -> (i64, i64, i64, i64, i64, i64) {
    let seconds = now_ms.div_euclid(1_000);
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Civil date from days since the epoch (Howard Hinnant's algorithm), so
    // naming a file does not need a date library.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60,
    )
}

/// A scratch directory that removes itself, snapshots and all.
pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    /// A new, empty, private directory beside `output`: on the same
    /// filesystem as the archive, so nothing is copied across one, and never
    /// in a `/tmp` that may be memory.
    pub(super) fn beside(output: &Path) -> std::io::Result<Scratch> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = match output.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let path = parent.join(format!(
            "{SCRATCH_PREFIX}{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            // The snapshots hold every tenant's data; the directory they
            // wait in is this process's alone.
            let mut builder = builder;
            builder.mode(0o700);
            builder.create(&path)?;
        }
        #[cfg(not(unix))]
        builder.create(&path)?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Remove scratch directories a backup or restore that was killed left in
/// `dir`: a backup directory, or a database directory a restore staged in.
///
/// Only ones old enough that no running backup can own them: an hour, against
/// a snapshot that takes seconds.
pub fn remove_stale_scratch(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        // The CLI may be writing into an ordinary user directory. Only
        // sweep the exact names and file types our scratch writers create.
        let Some((pid, tail)) = name
            .to_str()
            .and_then(|s| s.strip_prefix(SCRATCH_PREFIX))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let spool = tail
            .strip_suffix(".tar.gz")
            .and_then(|s| s.strip_prefix("http").or_else(|| s.strip_prefix("s3")))
            .is_some_and(digits);
        if !digits(pid) || !(kind.is_dir() && digits(tail) || kind.is_file() && spool) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > std::time::Duration::from_secs(3_600));
        if old {
            let path = entry.path();
            if kind.is_dir() {
                // Never recurse into an unknown tree sharing the name. A
                // restore stages `<db>` and its journal `<db>.journal` here.
                for db in ["stats.db", "refs.db"] {
                    for suffix in DATABASE_SUFFIXES.iter().chain(&[".journal"]) {
                        let _ = std::fs::remove_file(beside(&path.join(db), suffix));
                    }
                }
                let _ = std::fs::remove_file(path.join(STAGED_ARCHIVE));
                let _ = std::fs::remove_dir(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// One archive in a backup directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archive {
    pub name: String,
    pub bytes: u64,
    /// When it was taken, from its name: the name is written once and a copy
    /// keeps it, where a file's modification time does not survive either.
    pub created_at_ms: i64,
    /// Its SHA-256, from the `.sha256` file written beside it; absent for
    /// one taken before those were.
    pub sha256: Option<String>,
}

/// When the archive called `name` was taken, if `name` is one
/// [`archive_name`] writes — exactly, so nothing else in a directory is ever
/// taken for a backup.
pub fn archive_time(name: &str) -> Option<i64> {
    let stamp = name
        .strip_prefix("kompressor-backup-")?
        .strip_suffix(".tar.gz")?;
    let bytes = stamp.as_bytes();
    if bytes.len() != 15 || bytes[8] != b'-' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = stamp.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (year, month, day) = (number(0..4)?, number(4..6)?, number(6..8)?);
    let (hour, minute, second) = (number(9..11)?, number(11..13)?, number(13..15)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    // Days from the civil date: the inverse of the conversion `archive_name`
    // makes.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = (days * 86_400 + hour * 3_600 + minute * 60 + second) * 1_000;
    // A date that does not exist (the 31st of a 30-day month) does not come
    // back as itself.
    (archive_name(ms) == name).then_some(ms)
}

/// The archives in `dir`, newest first. A directory that is missing or
/// unreadable holds none.
pub fn list_archives(dir: &Path) -> Vec<Archive> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut archives: Vec<Archive> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let created_at_ms = archive_time(&name)?;
            let meta = entry.metadata().ok()?;
            meta.is_file().then(|| Archive {
                sha256: read_checksum(&entry.path()),
                name,
                bytes: meta.len(),
                created_at_ms,
            })
        })
        .collect();
    archives.sort_by_key(|archive| std::cmp::Reverse(archive.created_at_ms));
    archives
}

/// The archives in `dir` taken no later than `now_ms`, newest first.
///
/// A name dated in the future was written while the clock ran ahead. It is a
/// good archive with a wrong name, so it is left where it is, but it says
/// nothing about when the last backup was: taken for the newest, it made one
/// due on every tick and held a `backup_keep` slot, and the genuine archives
/// were pruned within minutes.
pub fn archives_until(dir: &Path, now_ms: i64) -> Vec<Archive> {
    let mut archives = list_archives(dir);
    archives.retain(|archive| archive.created_at_ms <= now_ms);
    archives
}

/// Remove all but the `keep` newest archives in `dir` as of `now_ms`, and
/// return the names removed. Zero keeps them all. Nothing but an archive is
/// ever touched, and one dated in the future is neither counted nor removed.
pub fn prune_archives(dir: &Path, keep: u32, now_ms: i64) -> Vec<String> {
    if keep == 0 {
        return Vec::new();
    }
    archives_until(dir, now_ms)
        .into_iter()
        .skip(keep as usize)
        .filter(|archive| std::fs::remove_file(dir.join(&archive.name)).is_ok())
        .inspect(|archive| {
            let _ = std::fs::remove_file(checksum_path(&dir.join(&archive.name)));
        })
        .map(|archive| archive.name)
        .collect()
}

/// When the next scheduled backup is due: `every` after the newest archive in
/// `dir`, or now when there is none. Read from the directory, so the schedule
/// is the same after a restart.
pub fn next_due_ms(dir: &Path, every: std::time::Duration, now_ms: i64) -> i64 {
    // An archive dated in the future — a clock that was wrong — must neither
    // put the next one off for ever nor make one due on every tick.
    archives_until(dir, now_ms)
        .first()
        .map_or(now_ms, |newest| {
            newest.created_at_ms + i64::try_from(every.as_millis()).unwrap_or(i64::MAX / 2)
        })
}

/// What a scheduled backup did.
#[derive(Clone, Debug)]
pub struct Scheduled {
    pub archive: PathBuf,
    pub bytes: u64,
    pub manifest: Manifest,
    /// Older archives removed to keep `maintenance.backup_keep`.
    pub removed: Vec<String>,
    /// The archive's SHA-256, also written beside it; absent when that file
    /// could not be written.
    pub sha256: Option<String>,
}

/// Take the scheduled backup if one is due at `now_ms`: write an archive
/// into `maintenance.backup_dir` and remove the ones past
/// `maintenance.backup_keep`. `Ok(None)` when there is no schedule or it is
/// not time.
///
/// Old archives are removed only after the new one is written and has been
/// checked, so a backup that fails never costs one that worked.
pub fn run_scheduled(config: &Config, now_ms: i64) -> Result<Option<Scheduled>, CoreError> {
    let Some((dir, every)) = config.maintenance.schedule() else {
        return Ok(None);
    };
    if next_due_ms(dir, every, now_ms) > now_ms {
        return Ok(None);
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    remove_stale_scratch(dir);
    let archive = dir.join(archive_name(now_ms));
    let manifest = write_archive(config, &archive)?;
    let bytes = std::fs::metadata(&archive)?.len();
    // The archive is good without it: a checksum that cannot be written is a
    // warning, not a failed backup.
    let sha256 = write_checksum(&archive)
        .map_err(|error| tracing::warn!(%error, "the archive's checksum was not written"))
        .ok();
    let removed = prune_archives(dir, config.maintenance.backup_keep, now_ms);
    Ok(Some(Scheduled {
        archive,
        bytes,
        manifest,
        removed,
        sha256,
    }))
}

/// Write an archive of every database `config` names to `output`.
///
/// `output` is created, and must not exist: a backup never replaces a file.
/// Nothing is left behind on failure — the partial archive and the snapshots
/// are removed. An archive with no database in it is an error, not an empty
/// success: `stats.enabled = false` with an in-memory ref store has nothing
/// to back up, and saying so is better than a file that looks like a backup.
pub fn write_archive(config: &Config, output: &Path) -> Result<Manifest, CoreError> {
    match checksum_path(output).symlink_metadata() {
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} already exists", checksum_path(output).display()),
            )
            .into());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let scratch = Scratch::beside(output)?;
    let mut manifest = Manifest {
        format: FORMAT,
        kompressor: env!("CARGO_PKG_VERSION").to_string(),
        created_at_ms: now_ms(),
        databases: Vec::new(),
        skipped: Vec::new(),
    };
    let mut copies = Vec::new();
    let mut record = |taken: Result<(BackedUp, PathBuf), Skipped>| match taken {
        Ok((database, copy)) => {
            manifest.databases.push(database);
            copies.push(copy);
        }
        Err(skipped) => manifest.skipped.push(skipped),
    };

    if config.stats.enabled {
        record(take(
            "stats.db",
            &config.stats.path,
            &scratch.0,
            kompressor_stats::schema::snapshot,
        )?);
    } else {
        record(Err(Skipped {
            name: "stats.db".to_string(),
            reason: "statistics are off (stats.enabled = false)".to_string(),
        }));
    }
    match config.refs.backend {
        RefsBackend::Sqlite => record(take(
            "refs.db",
            &config.refs.path,
            &scratch.0,
            kompressor_store::sqlite::snapshot,
        )?),
        RefsBackend::Memory => record(Err(Skipped {
            name: "refs.db".to_string(),
            reason: "the ref store is in memory (refs.backend = \"memory\")".to_string(),
        })),
    }
    if manifest.databases.is_empty() {
        let reasons: Vec<&str> = manifest
            .skipped
            .iter()
            .map(|skipped| skipped.reason.as_str())
            .collect();
        return Err(CoreError::BadRequest(format!(
            "there is no database to back up: {}",
            reasons.join("; ")
        )));
    }

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Every tenant's fragments are in here: not world-readable, whatever
        // the umask.
        options.mode(0o600);
    }
    // Written under a scratch name and given its own only once it is whole.
    // Streamed straight into `output`, an archive a kill, an OOM or a power
    // cut interrupted was left truncated under a name that says "backup": the
    // schedule counted it as the newest and put the next real one off by a
    // whole interval, the S3 sync checksummed the truncated bytes and uploaded
    // them as complete, and remote pruning then removed good archives to make
    // room for it. A partial file in the scratch directory is none of those
    // things, and is swept with the directory.
    let staged = scratch.0.join(STAGED_ARCHIVE);
    let written = options
        .open(&staged)
        .map_err(CoreError::from)
        .and_then(|file| pack(&manifest, &copies, file))
        .and_then(|()| publish(&staged, output));
    written?;
    Ok(manifest)
}

/// Give a finished archive its name. Never replaces a file: a backup that
/// would land on an existing one fails, as it did when it was created in
/// place.
pub(super) fn publish(staged: &Path, output: &Path) -> Result<(), CoreError> {
    match std::fs::hard_link(staged, output) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(error.into());
        }
        // A filesystem with no hard links. `rename` replaces, so the check is
        // made by hand; the window between the two is the cost of running on
        // such a filesystem, and the scheduled path names archives by the
        // second.
        Err(_) => {
            match output.symlink_metadata() {
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("{} already exists", output.display()),
                    )
                    .into());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            std::fs::rename(staged, output)?;
        }
    }
    // The name is what has to survive a crash now, and it lives in the
    // directory. Best effort: not every platform can open one.
    if let Some(parent) = output.parent() {
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Tar and gzip the manifest and the snapshots into `file`.
fn pack(manifest: &Manifest, copies: &[PathBuf], file: File) -> Result<(), CoreError> {
    let gzip = flate2::write::GzEncoder::new(BufWriter::new(file), flate2::Compression::default());
    let mut archive = tar::Builder::new(gzip);
    let seconds = (manifest.created_at_ms / 1_000).max(0) as u64;

    let listing = serde_json::to_vec_pretty(manifest)
        .map_err(|error| CoreError::Io(std::io::Error::other(error)))?;
    let mut header = tar::Header::new_gnu();
    header.set_size(listing.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(seconds);
    header.set_cksum();
    archive.append_data(&mut header, "manifest.json", listing.as_slice())?;

    for (database, copy) in manifest.databases.iter().zip(copies) {
        let mut header = tar::Header::new_gnu();
        header.set_size(database.bytes);
        header.set_mode(0o600);
        header.set_mtime(seconds);
        header.set_cksum();
        archive.append_data(&mut header, &database.name, File::open(copy)?)?;
    }
    // Each layer is finished by hand: dropped, a failure to write the last
    // block would go unreported and leave an archive that ends early.
    let mut file = archive.into_inner()?.finish()?;
    file.flush()?;
    file.get_ref().sync_all()?;
    Ok(())
}
