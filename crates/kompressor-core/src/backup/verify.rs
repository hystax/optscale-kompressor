//! Whether an archive is what was written.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::archive::Scratch;
use super::{FORMAT, Manifest};
use crate::error::CoreError;
use serde::{Deserialize, Serialize};

/// Where the checksum of `archive` is kept: beside it, as `<name>.sha256`.
pub fn checksum_path(archive: &Path) -> PathBuf {
    let mut path = archive.as_os_str().to_owned();
    path.push(".sha256");
    PathBuf::from(path)
}

/// The SHA-256 of the file at `path`, as lowercase hex. Read a buffer at a
/// time: an archive can be larger than memory.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    sha256_reader(File::open(path)?)
}

pub(crate) fn sha256_reader(mut file: impl std::io::Read) -> std::io::Result<String> {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Write the SHA-256 of `archive` beside it, in the format `sha256sum`
/// writes — `<hex>  <name>` — so `sha256sum -c` checks a copy anywhere.
/// Returns the checksum.
pub fn write_checksum(archive: &Path) -> Result<String, CoreError> {
    let sum = sha256_file(archive)?;
    let name = archive
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(checksum_path(archive))?;
    if let Err(error) = writeln!(file, "{sum}  {name}") {
        drop(file);
        let _ = std::fs::remove_file(checksum_path(archive));
        return Err(error.into());
    }
    Ok(sum)
}

/// The checksum written beside `archive`, when there is a readable one.
pub fn read_checksum(archive: &Path) -> Option<String> {
    let text = std::fs::read_to_string(checksum_path(archive)).ok()?;
    let sum = text.split_whitespace().next()?.to_ascii_lowercase();
    (sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sum)
}

/// Whether an archive matches the checksum written when it was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumMatch {
    Matches,
    /// The bytes have changed since: a damaged or replaced file.
    Differs,
    /// None was written: an archive from before they were, or a copy.
    Absent,
}

/// One database in an archive, as [`verify_archive`] found it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedDatabase {
    pub name: String,
    pub bytes: u64,
    pub schema_version: u32,
    /// What SQLite's full integrity check found; empty when it is sound.
    pub problems: Vec<String>,
}

/// What [`verify_archive`] found: whether `kompressor restore` would accept
/// the archive, without stopping anything or touching a database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified {
    pub ok: bool,
    pub bytes: u64,
    pub sha256: String,
    pub checksum: ChecksumMatch,
    /// Absent when there was none to read.
    pub manifest: Option<Manifest>,
    pub databases: Vec<VerifiedDatabase>,
    /// Everything wrong with it, in words; empty when `ok`.
    pub problems: Vec<String>,
}

pub(super) fn snapshot_identity(name: &str, path: &Path) -> Result<(), String> {
    let tables: &[&str] = match name {
        "stats.db" => &[
            "optimization_events",
            "retrieval_events",
            "proxy_requests",
            "daily_rollups",
        ],
        "refs.db" => &["refs"],
        _ => return Err(format!("unknown database {name}")),
    };
    if kompressor_store::sqlite::snapshot_has_tables(path, tables).map_err(|e| e.to_string())? {
        Ok(())
    } else {
        Err(format!("{name} is empty or missing expected tables"))
    }
}

pub(crate) fn checksum_state(archive: &Path, actual: &str) -> ChecksumMatch {
    match read_checksum(archive) {
        Some(sum) if sum == actual => ChecksumMatch::Matches,
        None if checksum_path(archive)
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            ChecksumMatch::Absent
        }
        _ => ChecksumMatch::Differs,
    }
}

/// Unpack the databases of `archive` into `scratch` and read its manifest. What
/// was read before the problem it reports is kept.
fn unpack(
    archive: &Path,
    scratch: &Path,
    unpacked: &mut Vec<(String, PathBuf)>,
    manifest: &mut Option<Manifest>,
) -> Result<(), String> {
    let file = File::open(archive).map_err(|error| error.to_string())?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in tar
        .entries()
        .map_err(|error| format!("not a gzipped tar ({error})"))?
    {
        let mut entry = entry.map_err(|error| format!("damaged ({error})"))?;
        let name = entry
            .path()
            .map_err(|error| error.to_string())?
            .to_string_lossy()
            .into_owned();
        // Only the names a backup writes, as plain files: nothing in an
        // archive chooses where it lands.
        if !entry.header().entry_type().is_file() {
            continue;
        }
        if name == "manifest.json" {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::Read::take(&mut entry, 1 << 20), &mut text)
                .map_err(|error| format!("damaged ({error})"))?;
            if manifest.is_some() {
                return Err("duplicate manifest.json".to_string());
            }
            *manifest = Some(
                serde_json::from_str(&text)
                    .map_err(|error| format!("unreadable manifest ({error})"))?,
            );
            continue;
        }
        if !matches!(name.as_str(), "stats.db" | "refs.db") {
            continue;
        }
        if unpacked.iter().any(|(seen, _)| *seen == name) {
            return Err(format!("{name} is in it twice"));
        }
        let path = scratch.join(&name);
        let mut out = File::create(&path).map_err(|error| error.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|error| format!("damaged ({error})"))?;
        unpacked.push((name, path));
    }
    read_to_gzip_end(tar.into_inner()).map_err(|error| format!("damaged ({error})"))
}

/// Read what is left of the gzip stream, which is what checks it.
///
/// `tar` stops at the archive's end marker and gzip only compares its CRC once
/// the stream has been read to its end, so nothing ever reached the trailer:
/// a byte changed inside the compressed data that still inflated to the right
/// length went through as sound. SQLite's integrity check does not cover a
/// changed byte in a row or a fragment either, and with no `.sha256` beside the
/// archive that left nothing between the damage and a restore.
pub(super) fn read_to_gzip_end(mut gzip: impl std::io::Read) -> std::io::Result<()> {
    std::io::copy(&mut gzip, &mut std::io::sink()).map(|_| ())
}

/// Check the archive at `archive` as a restore would, and say what is wrong
/// with it: the checksum written beside it, the manifest, and every database
/// in it unpacked and put through a full integrity check against what the
/// manifest says it holds.
///
/// Unpacked into a private directory beside the archive, removed afterwards,
/// so it needs the archive's uncompressed size free there for as long as it
/// runs. An archive that is damaged is a verdict, not an error: `Err` is for
/// one that cannot be read at all.
pub fn verify_archive(archive: &Path) -> Result<Verified, CoreError> {
    let bytes = std::fs::metadata(archive)?.len();
    let sha256 = sha256_file(archive)?;
    let checksum = checksum_state(archive, &sha256);
    let mut verified = Verified {
        ok: false,
        bytes,
        sha256,
        checksum,
        manifest: None,
        databases: Vec::new(),
        problems: Vec::new(),
    };
    if checksum == ChecksumMatch::Differs {
        verified
            .problems
            .push("its bytes differ from the checksum written when it was taken".to_string());
    }
    let scratch = Scratch::beside(archive)?;
    let mut unpacked: Vec<(String, PathBuf)> = Vec::new();
    let unpacking = unpack(archive, &scratch.0, &mut unpacked, &mut verified.manifest);
    if let Err(problem) = unpacking {
        verified.problems.push(problem);
    }
    match &verified.manifest {
        None => verified
            .problems
            .push("no manifest.json: not a kompressor backup".to_string()),
        Some(manifest) if manifest.format > FORMAT => verified.problems.push(format!(
            "written in format {} by kompressor {}; this build reads up to {FORMAT}",
            manifest.format, manifest.kompressor
        )),
        Some(_) => {}
    }
    let listed = verified
        .manifest
        .as_ref()
        .map(|manifest| manifest.databases.clone())
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    for expected in &listed {
        if !seen.insert(&expected.name) {
            verified
                .problems
                .push(format!("manifest lists {} twice", expected.name));
        }
        if !unpacked.iter().any(|(name, _)| *name == expected.name) {
            verified.problems.push(format!(
                "the manifest lists {} and it is not there",
                expected.name
            ));
        }
    }
    for (name, path) in &unpacked {
        let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
        let mut problems = kompressor_store::sqlite::integrity_check(path)
            .unwrap_or_else(|error| vec![error.to_string()]);
        let schema_version =
            kompressor_store::sqlite::facts(path).map_or(0, |facts| facts.schema_version);
        if let Err(problem) = snapshot_identity(name, path) {
            problems.push(problem);
        }
        let supported = if name == "stats.db" {
            kompressor_stats::schema::latest_version()
        } else {
            kompressor_store::sqlite::latest_version()
        };
        if schema_version > supported {
            problems.push(format!("schema v{schema_version} newer than this build"));
        }
        match listed.iter().find(|database| database.name == *name) {
            None => problems.push("it is not in the manifest".to_string()),
            Some(expected) => {
                if expected.bytes != size {
                    problems.push(format!(
                        "{size} bytes where the manifest says {}",
                        expected.bytes
                    ));
                }
                if expected.schema_version != schema_version {
                    problems.push(format!(
                        "schema v{schema_version} where the manifest says v{}",
                        expected.schema_version
                    ));
                }
            }
        }
        for problem in problems.iter().take(3) {
            verified.problems.push(format!("{name}: {problem}"));
        }
        verified.databases.push(VerifiedDatabase {
            name: name.clone(),
            bytes: size,
            schema_version,
            problems,
        });
    }
    if verified.manifest.is_some() && verified.databases.is_empty() && verified.problems.is_empty()
    {
        verified.problems.push("it holds no database".to_string());
    }
    verified.ok = verified.problems.is_empty();
    drop(scratch);
    Ok(verified)
}
