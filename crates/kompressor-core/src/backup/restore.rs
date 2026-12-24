//! Putting the databases of an archive back.

use std::fs::File;
use std::path::{Path, PathBuf};

use super::archive::{Scratch, archive_name};
use super::verify::{ChecksumMatch, checksum_path, checksum_state, sha256_file, snapshot_identity};
use super::{BackedUp, FORMAT, Manifest, Skipped, recovery};
use crate::config::{Config, RefsBackend};
use crate::error::CoreError;
use serde::{Deserialize, Serialize};

/// What became of one database in a restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restored {
    pub name: String,
    /// Where it goes: `stats.path` or `refs.path`.
    pub target: Option<String>,
    /// Its size and schema version in the archive.
    pub bytes: u64,
    pub schema_version: u32,
    /// Whether it was put in place — or, without `apply`, would be.
    pub restored: bool,
    /// Where the file that was there has been moved; nothing is deleted.
    pub moved_aside: Option<String>,
    /// Why it was left alone, when it was.
    pub skipped: Option<String>,
}

/// What a restore did, or would do.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreReport {
    pub manifest: Manifest,
    /// False for a rehearsal: everything was checked and nothing changed.
    pub applied: bool,
    pub databases: Vec<Restored>,
    /// Things worth knowing that did not stop it.
    pub notes: Vec<String>,
}

/// The databases an archive may hold, where `config` keeps each, and the
/// schema version this build brings one to.
pub(super) fn restore_targets(
    config: &Config,
) -> [(&'static str, Result<PathBuf, &'static str>, u32); 2] {
    [
        (
            "stats.db",
            if config.stats.enabled {
                Ok(config.stats.path.clone())
            } else {
                Err("statistics are off (stats.enabled = false)")
            },
            kompressor_stats::schema::latest_version(),
        ),
        (
            "refs.db",
            match config.refs.backend {
                RefsBackend::Sqlite => Ok(config.refs.path.clone()),
                RefsBackend::Memory => {
                    Err("the ref store is in memory (refs.backend = \"memory\")")
                }
            },
            kompressor_store::sqlite::latest_version(),
        ),
    ]
}

/// `path` with `suffix` appended to its file name: `stats.db` + `-wal`.
pub(super) fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Give the restored file the owner and mode of the one it replaces — or,
/// where there was none, the owner of the directory it is in. A restore is
/// run by whoever can stop the service, often root, and a database only root
/// can open is a service that does not start.
#[cfg(unix)]
fn adopt_ownership(restored: &Path, replaced: Option<&Path>, notes: &mut Vec<String>) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let like = replaced
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|meta| (meta.uid(), meta.gid(), Some(meta.mode() & 0o777)))
        .or_else(|| {
            let parent = restored.parent()?;
            let meta = std::fs::metadata(parent).ok()?;
            Some((meta.uid(), meta.gid(), None))
        });
    let Some((uid, gid, mode)) = like else { return };
    if let Some(mode) = mode {
        let _ = std::fs::set_permissions(restored, std::fs::Permissions::from_mode(mode));
    }
    let own = std::fs::metadata(restored).map(|meta| (meta.uid(), meta.gid()));
    if own.is_ok_and(|own| own != (uid, gid))
        && std::os::unix::fs::chown(restored, Some(uid), Some(gid)).is_err()
    {
        notes.push(format!(
            "{} is owned by whoever ran this, not by the owner of the file it replaced \
             (uid {uid}): make sure the service can open it",
            restored.display()
        ));
    }
}

#[cfg(not(unix))]
fn adopt_ownership(_: &Path, _: Option<&Path>, _: &mut Vec<String>) {}

/// One of [`restore_targets`].
type Target = (&'static str, Result<PathBuf, &'static str>, u32);

/// What an archive held, staged beside where it goes.
struct Unpacked {
    /// The directories the copies are in; dropping one removes it.
    scratches: Vec<Scratch>,
    /// Each copy, by the index of its target.
    copies: Vec<(usize, PathBuf)>,
    manifest: Manifest,
}

/// Unpack the databases asked for, and read the manifest.
fn unpack(
    archive: &Path,
    targets: &[Target],
    only: Option<&str>,
    invalid: &dyn Fn(String) -> CoreError,
) -> Result<Unpacked, CoreError> {
    // Unpack beside each target, so putting a file in place is a rename.
    let mut scratches: Vec<Scratch> = Vec::new();
    let mut unpacked: Vec<(usize, PathBuf)> = Vec::new();
    let mut manifest: Option<Manifest> = None;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?));
    for entry in tar
        .entries()
        .map_err(|error| invalid(format!("not a gzipped tar ({error})")))?
    {
        let mut entry = entry.map_err(|error| invalid(format!("damaged ({error})")))?;
        let name = entry
            .path()
            .map_err(|error| invalid(error.to_string()))?
            .to_string_lossy()
            .into_owned();
        // Only the names a backup writes, as plain files: nothing in an
        // archive chooses where it lands.
        if !entry.header().entry_type().is_file() {
            continue;
        }
        if name == "manifest.json" {
            let mut text = String::new();
            std::io::Read::read_to_string(
                &mut std::io::Read::take(&mut entry, 1 << 20),
                &mut text,
            )?;
            if manifest.is_some() {
                return Err(invalid("duplicate manifest.json".into()));
            }
            manifest = Some(
                serde_json::from_str(&text)
                    .map_err(|error| invalid(format!("unreadable manifest ({error})")))?,
            );
            continue;
        }
        let Some(index) = targets.iter().position(|(known, ..)| *known == name) else {
            continue;
        };
        if unpacked.iter().any(|(seen, _)| *seen == index) {
            return Err(invalid(format!("{name} is in it twice")));
        }
        let (_, Ok(target), _) = &targets[index] else {
            continue;
        };
        if only.is_some_and(|only| only != name) {
            continue;
        }
        // Applied restores already created the parent when locking. A
        // rehearsal stages under the closest existing ancestor instead.
        let mut staging = target.as_path();
        while let Some(parent) = staging.parent().filter(|p| !p.as_os_str().is_empty()) {
            if parent.try_exists()? {
                break;
            }
            staging = parent;
        }
        let scratch = Scratch::beside(staging)?;
        let path = scratch.0.join(&name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        std::io::copy(&mut entry, &mut file)?;
        file.sync_all()?;
        scratches.push(scratch);
        unpacked.push((index, path));
    }
    // The gzip trailer, which nothing above reaches; see `read_to_gzip_end`.
    super::verify::read_to_gzip_end(tar.into_inner())
        .map_err(|error| invalid(format!("damaged ({error})")))?;
    let manifest =
        manifest.ok_or_else(|| invalid("no manifest.json: not a kompressor backup".into()))?;
    if manifest.format > FORMAT {
        return Err(invalid(format!(
            "written in format {} by kompressor {}; this build reads up to {FORMAT}",
            manifest.format, manifest.kompressor
        )));
    }
    Ok(Unpacked {
        scratches,
        copies: unpacked,
        manifest,
    })
}

/// Check one database: whether it is to be restored, and whether it can be.
/// One that can joins `ready`, as its copy and its target.
fn check_target(
    target: &Target,
    copy: Option<&PathBuf>,
    only: Option<&str>,
    report: &mut RestoreReport,
    ready: &mut Vec<(PathBuf, PathBuf)>,
    invalid: &dyn Fn(String) -> CoreError,
) -> Result<(), CoreError> {
    let (name, target, expected) = target;
    let mut entry = Restored {
        name: name.to_string(),
        target: target.as_ref().ok().map(|path| path.display().to_string()),
        bytes: 0,
        schema_version: 0,
        restored: false,
        moved_aside: None,
        skipped: None,
    };
    let mut listed = report.manifest.databases.iter().filter(|d| d.name == *name);
    let expected_db = listed.next();
    if listed.next().is_some() {
        return Err(invalid(format!("manifest lists {name} twice")));
    }
    match (target, copy) {
        (_, None) if only.is_some_and(|only| only != *name) => {
            entry.skipped = Some("not asked for".to_string());
        }
        (Err(reason), _) => entry.skipped = Some(reason.to_string()),
        (Ok(_), None) if expected_db.is_some() => {
            return Err(invalid(format!(
                "the manifest lists {name} and it is not there"
            )));
        }
        (Ok(_), None) => entry.skipped = Some("not in the archive".to_string()),
        (Ok(target), Some(copy)) => {
            let problems = kompressor_store::sqlite::integrity_check(copy)
                .unwrap_or_else(|error| vec![error.to_string()]);
            if let Some(first) = problems.first() {
                return Err(invalid(format!("{name} in it is damaged: {first}")));
            }
            let facts = kompressor_store::sqlite::facts(copy)?;
            if facts.schema_version > *expected {
                return Err(invalid(format!(
                    "{name} in it has schema v{}, newer than this build's v{expected} \
                         (written by kompressor {}): restore with that version or later",
                    facts.schema_version, report.manifest.kompressor
                )));
            }
            let database =
                expected_db.ok_or_else(|| invalid(format!("{name} is not in the manifest")))?;
            let size = std::fs::metadata(copy)?.len();
            if size == 0
                || database.bytes != size
                || database.schema_version != facts.schema_version
            {
                return Err(invalid(format!(
                    "{name} size or schema version differs from the manifest"
                )));
            }
            snapshot_identity(name, copy).map_err(invalid)?;
            if kompressor_store::sqlite::in_use(target) {
                return Err(CoreError::BadRequest(format!(
                    "{} is open in another process: stop the service first",
                    target.display()
                )));
            }
            entry.bytes = size;
            entry.schema_version = facts.schema_version;
            entry.restored = true;
            if facts.schema_version < *expected {
                report.notes.push(format!(
                        "{name} holds schema v{}; it is migrated to v{expected} when the service starts",
                        facts.schema_version
                    ));
            }
            ready.push((copy.clone(), target.clone()));
        }
    }
    report.databases.push(entry);
    Ok(())
}

/// Put the databases in `archive` back where `config` keeps them.
///
/// Everything is checked before anything is touched: the archive is one this
/// build can read, each database in it passes a full integrity check and is
/// no newer than this build's schema, and nothing has the databases it would
/// replace open. Only then, and only with `apply`, is each existing file
/// moved aside — to `<name>.before-restore-<UTC>`, with its write-ahead log;
/// nothing is deleted — and the restored one put in its place. Without
/// `apply` it is a rehearsal that reports what would happen.
///
/// `only` restores one database and leaves the other alone. An older
/// database is migrated when the service next starts, as any other is.
///
/// **The service must be stopped.** A database a process has open is refused
/// ([`kompressor_store::sqlite::in_use`]); replacing a file under a running
/// writer loses whatever it writes next and can corrupt both.
pub fn restore(
    config: &Config,
    archive: &Path,
    only: Option<&str>,
    apply: bool,
    now_ms: i64,
) -> Result<RestoreReport, CoreError> {
    let invalid = |why: String| CoreError::BadRequest(format!("{}: {why}", archive.display()));
    let targets = restore_targets(config);
    if let Some(name) = only
        && !targets.iter().any(|(known, ..)| *known == name)
    {
        return Err(CoreError::BadRequest(format!(
            "no database called {name:?}; an archive holds stats.db and refs.db"
        )));
    }

    let guard = recovery::restore_guard(config, apply)?;
    if !checksum_path(archive)
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        && checksum_state(archive, &sha256_file(archive)?) != ChecksumMatch::Matches
    {
        return Err(invalid("invalid checksum file or checksum mismatch".into()));
    }

    let Unpacked {
        scratches,
        copies: unpacked,
        manifest,
    } = unpack(archive, &targets, only, &invalid)?;

    // Check everything, change nothing.
    let mut report = RestoreReport {
        manifest,
        applied: apply,
        databases: Vec::new(),
        notes: Vec::new(),
    };
    let mut ready: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        let copy = unpacked
            .iter()
            .find(|(seen, _)| *seen == index)
            .map(|(_, p)| p);
        check_target(target, copy, only, &mut report, &mut ready, &invalid)?;
    }
    if ready.is_empty() {
        let reasons: Vec<String> = report
            .databases
            .iter()
            .filter_map(|d| d.skipped.as_ref().map(|why| format!("{}: {why}", d.name)))
            .collect();
        return Err(invalid(format!(
            "nothing in it to restore here ({})",
            reasons.join("; ")
        )));
    }
    // Preflight both databases before moving either. Two restores can have
    // the same second-resolution timestamp, and rename can replace a file.
    let stamp = archive_name(now_ms);
    let stamp = stamp
        .trim_start_matches("kompressor-backup-")
        .trim_end_matches(".tar.gz");
    let mut moves = Vec::new();
    let mut owners = Vec::new();
    for ((copy, target), entry) in ready
        .iter()
        .zip(report.databases.iter_mut().filter(|d| d.restored))
    {
        let aside = recovery_path(target, stamp)?;
        // The guard checked all configured names and both recovery
        // namespaces before locking, including targets excluded by --only.
        for suffix in DATABASE_SUFFIXES {
            let src = beside(target, suffix);
            let dest = beside(&aside, suffix);
            match src.symlink_metadata() {
                Ok(meta) if meta.is_file() => moves.push((src, dest)),
                Ok(_) => {
                    return Err(invalid(format!(
                        "expected a regular file at {}",
                        src.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let replaced = target.is_file().then_some(aside);
        if apply {
            entry.moved_aside = replaced.as_ref().map(|path| path.display().to_string());
        }
        owners.push((target, replaced));
        moves.push((copy.clone(), target.clone()));
    }
    if !apply {
        guard.finish_rehearsal()?;
        return Ok(report);
    }
    for ((copy, _), (target, replaced)) in ready.iter().zip(owners) {
        adopt_ownership(
            copy,
            replaced.as_ref().map(|_| target.as_path()),
            &mut report.notes,
        );
    }
    recovery::install(&ready, &moves, |_| Ok(()))?;
    drop(scratches);
    Ok(report)
}

pub(super) const DATABASE_SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

// A second restore must preserve the entire first recovery set, even if
// only a journal remains. Count collisions independently for each target.
fn recovery_path(target: &Path, stamp: &str) -> std::io::Result<PathBuf> {
    let base = beside(target, &format!(".before-restore-{stamp}"));
    let mut candidate = base.clone();
    let mut n = 0u64;
    'candidate: loop {
        for suffix in DATABASE_SUFFIXES {
            match beside(&candidate, suffix).symlink_metadata() {
                Ok(_) => {
                    n += 1;
                    candidate = beside(&base, &format!("-{n}"));
                    continue 'candidate;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        return Ok(candidate);
    }
}

/// Snapshot one database into `scratch`, or say why it is not there to take.
pub(super) fn take<E>(
    name: &str,
    source: &Path,
    scratch: &Path,
    snapshot: impl FnOnce(&Path, &Path) -> Result<u32, E>,
) -> Result<Result<(BackedUp, PathBuf), Skipped>, CoreError>
where
    CoreError: From<E>,
{
    if !source.is_file() {
        return Ok(Err(Skipped {
            name: name.to_string(),
            reason: format!("{} does not exist", source.display()),
        }));
    }
    let copy = scratch.join(name);
    let schema_version = snapshot(source, &copy)?;
    let bytes = std::fs::metadata(&copy)?.len();
    Ok(Ok((
        BackedUp {
            name: name.to_string(),
            source: source.display().to_string(),
            bytes,
            schema_version,
        },
        copy,
    )))
}
