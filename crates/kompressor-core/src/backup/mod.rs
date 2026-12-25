//! One archive holding every database this deployment keeps.
//!
//! Two files carry state that cannot be recomputed: `stats.db`, the record of
//! every request and what compression did to it, and `refs.db`, the fragments
//! recoverable compression elided. Losing the first loses the history the
//! dashboards are drawn from; losing the second loses the content behind every
//! handle still in a conversation. A backup is both, taken together.
//!
//! # What is in the archive
//!
//! A gzipped tar of:
//!
//! - `manifest.json` — what was written and what was not, and why
//!   ([`Manifest`]). First, so it can be read without unpacking the rest.
//! - `stats.db` — a snapshot of the statistics database.
//! - `refs.db` — a snapshot of the ref store, when it is on disk.
//!
//! Each snapshot is one self-contained SQLite file: taken through SQLite
//! (`VACUUM INTO`) rather than copied, so it is consistent however busy the
//! service is, has its write-ahead log folded in, and has passed
//! `PRAGMA quick_check`. The service is neither stopped nor paused.
//!
//! # What is not
//!
//! The configuration, which holds API keys and the shared secret, and the
//! interception CA, which holds a private key. Neither is state this process
//! produced, and an archive that is safe to hand to whoever asked for the
//! statistics should not carry either. An in-memory ref store has no file and
//! is listed in the manifest as skipped.
//!
//! # Restoring
//!
//! Stop the service, put `stats.db` and `refs.db` where `stats.path` and
//! `refs.path` point, remove any `-wal` and `-shm` files beside them, and
//! start it. A database older than the binary is migrated on start, as any
//! other is; one newer than the binary is not something to restore.

mod archive;
mod restore;
mod verify;

mod recovery;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub use recovery::{ServiceGuard, service_guard};

pub(crate) use archive::civil;
pub use archive::{
    Archive, Scheduled, archive_name, archive_time, archives_until, list_archives, next_due_ms,
    prune_archives, remove_stale_scratch, run_scheduled, write_archive,
};
pub use restore::{RestoreReport, Restored, restore};
pub use verify::{
    ChecksumMatch, Verified, VerifiedDatabase, checksum_path, read_checksum, sha256_file,
    verify_archive, write_checksum,
};
pub(crate) use verify::{checksum_state, sha256_reader};

/// The archive layout this build writes. Raised when a reader of an older
/// archive would be misled by a newer one.
pub const FORMAT: u32 = 1;

/// One database in the archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackedUp {
    /// Its name in the archive: `stats.db` or `refs.db`.
    pub name: String,
    /// Where it was read from.
    pub source: String,
    /// Size of the snapshot, uncompressed.
    pub bytes: u64,
    /// The schema version (`PRAGMA user_version`) the snapshot holds.
    pub schema_version: u32,
}

/// A database that is not in the archive, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    pub name: String,
    pub reason: String,
}

/// What an archive holds. Written into it as `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The version of the binary that wrote the archive.
    pub kompressor: String,
    pub created_at_ms: i64,
    pub databases: Vec<BackedUp>,
    pub skipped: Vec<Skipped>,
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
