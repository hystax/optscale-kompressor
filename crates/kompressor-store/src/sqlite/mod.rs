//! The SQLite backend: the production default.
//!
//! A fragment store is a peculiar workload — write-once per handle, read rarely
//! (the model asks for a minority of what it is offered), delete by policy, and
//! absolutely not worth losing a request over. SQLite in WAL mode fits it: one
//! file to point at encrypted or ephemeral storage, no daemon to operate, and
//! readers that do not block the writer. That last property is the reason WAL
//! is not optional here: retrievals for handles minted seconds ago land while a
//! compression is still flushing its batch, and under the rollback journal each
//! of those reads would wait on the write.
//!
//! `refs.db` is deliberately a separate file from `stats.db`: different write
//! patterns, different retention, and only this one holds payload bytes, so
//! only this one has to be placed with care.

mod admin;
mod batch;
mod browse;
mod store;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use kompressor_engine::refs::RefId;
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{Connection, OpenFlags, params};

use crate::clock::Clock;
use crate::types::{RefRecord, StoreError, Tenant};

pub use admin::{
    Checkpointed, DatabaseFacts, Space, Vacuumed, checkpoint, facts, in_use, integrity_check,
    on_disk, optimize, snapshot, snapshot_has_tables, space, vacuum, vacuum_incremental,
};

/// The default size cap on live fragments.
pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// How many rows one purge or eviction statement touches.
///
/// Bounded batches keep a sweep that finds a million dead rows from holding the
/// write lock for the length of a single transaction, which would stall every
/// compression flushing behind it.
const BATCH_ROWS: usize = 5_000;

/// Schema version 1 — [DESIGN.md Appendix C.1].
///
/// `fragment` is a BLOB rather than TEXT so SQLite's type affinity cannot get
/// an opinion about payload that merely looks numeric, and `WITHOUT ROWID`
/// keeps the row in the primary-key b-tree: every access here is a point read
/// on `(tenant, ref)`, so the extra indirection would be pure cost.
const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS refs (
  tenant        TEXT    NOT NULL,
  ref           TEXT    NOT NULL,
  fragment      BLOB    NOT NULL,
  bytes         INTEGER NOT NULL,
  kind          TEXT    NOT NULL,
  request_id    TEXT,
  created_at    INTEGER NOT NULL,
  last_accessed INTEGER NOT NULL,
  ttl_seconds   INTEGER NOT NULL,
  max_lifetime  INTEGER NOT NULL,
  PRIMARY KEY (tenant, ref)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS refs_expiry ON refs (last_accessed);
";

/// Schema migrations, applied in **numeric** order of the `u32`.
///
/// The ordering is spelled out because the usual shortcut — sorting migration
/// *filenames* as strings — puts `V10_` before `V2_`, so the tenth migration
/// runs first the moment a tenth one exists. Keying on an integer and iterating
/// the array cannot express that bug.
const MIGRATIONS: &[(u32, &str)] = &[(1, SCHEMA_V1)];

// `created_at` survives a re-store so the absolute lifetime cannot be reset
// every turn — but only while the row is alive. A row already past its window
// and not yet swept is the same thing as no row: keeping its `created_at` would
// hand back a handle that is expired the moment it is minted, and whether that
// happened would depend on when the sweep last ran. Every right-hand side reads
// the row as it was before the update, so the test sees the old deadlines.
const SQL_UPSERT: &str = "
INSERT INTO refs (tenant, ref, fragment, bytes, kind, request_id,
                  created_at, last_accessed, ttl_seconds, max_lifetime)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
ON CONFLICT(tenant, ref) DO UPDATE SET
  created_at    = CASE WHEN min(refs.last_accessed + refs.ttl_seconds,
                                refs.created_at + refs.max_lifetime) < excluded.created_at
                       THEN excluded.created_at ELSE refs.created_at END,
  fragment      = excluded.fragment,
  bytes         = excluded.bytes,
  last_accessed = max(refs.last_accessed, excluded.last_accessed),
  ttl_seconds   = excluded.ttl_seconds,
  max_lifetime  = excluded.max_lifetime,
  kind          = excluded.kind,
  request_id    = coalesce(excluded.request_id, refs.request_id)
RETURNING created_at
";

const SQL_GET: &str = "
SELECT fragment, kind, request_id, created_at, last_accessed, ttl_seconds, max_lifetime
FROM refs WHERE tenant = ?1 AND ref = ?2
";

// `length` of a blob comes from the row's header: the fragment is not read.
// The deadlines are compared as `is_expired` does, dead being strictly past.
const SQL_RETAINED: &str = "
SELECT 1 FROM refs
WHERE tenant = ?1 AND ref = ?2 AND length(fragment) = ?3
  AND last_accessed + ttl_seconds >= ?4 AND created_at + max_lifetime >= ?4
";

const SQL_DELETE_ONE: &str = "DELETE FROM refs WHERE tenant = ?1 AND ref = ?2 RETURNING bytes";

// Another connection may have reissued this key since SQL_GET.
const SQL_DELETE_EXPIRED: &str = "
DELETE FROM refs WHERE tenant = ?1 AND ref = ?2
  AND (last_accessed + ttl_seconds < ?3 OR created_at + max_lifetime < ?3)
RETURNING bytes
";

/// The stored size of one row, read before an upsert so the byte counter can
/// charge the difference rather than the whole fragment again.
const SQL_BYTES_OF: &str = "SELECT bytes FROM refs WHERE tenant = ?1 AND ref = ?2";

/// Every row's bytes, live or not: what [`SqliteRefStore`] seeds its byte
/// counter from, and reconciles it against on each purge.
const SQL_TOTAL_BYTES: &str = "SELECT coalesce(sum(bytes), 0) FROM refs";

/// The liveness predicate is repeated in SQL rather than filtered in Rust so a
/// touch cannot resurrect an entry the absolute cap already killed.
const SQL_TOUCH: &str = "
UPDATE refs SET last_accessed = max(last_accessed, ?3)
WHERE tenant = ?1 AND ref = ?2
  AND last_accessed + ttl_seconds >= ?3
  AND created_at + max_lifetime >= ?3
";

/// A `WITHOUT ROWID` table has no `rowid`, so the bounded sub-select carries the
/// primary key instead — the shape the design's batch-delete sketch assumed.
///
/// Paged on that key: each batch walks the primary key from where the last
/// one stopped (`?3`, `?4`), and the first batch from the start
/// ([`SQL_PURGE_FIRST`]). Without the cursor every batch scanned from the
/// first row again, re-reading every live row in front of the dead ones once
/// per batch: 200,000 rows with the expired quarter at the end of key order
/// cost 14.6 million VM steps. Expiry is decided in the same statement as the
/// delete, so a row refreshed meanwhile is never removed; one that expires
/// behind the cursor during a sweep is the next sweep's.
const SQL_PURGE: &str = "
DELETE FROM refs WHERE (tenant, ref) IN (
  SELECT tenant, ref FROM refs
  WHERE (tenant, ref) > (?3, ?4)
    AND (last_accessed + ttl_seconds < ?1 OR created_at + max_lifetime < ?1)
  ORDER BY tenant, ref
  LIMIT ?2
)
RETURNING tenant, ref
";

/// [`SQL_PURGE`] for the first batch of a sweep, before there is a cursor.
const SQL_PURGE_FIRST: &str = "
DELETE FROM refs WHERE (tenant, ref) IN (
  SELECT tenant, ref FROM refs
  WHERE last_accessed + ttl_seconds < ?1 OR created_at + max_lifetime < ?1
  ORDER BY tenant, ref
  LIMIT ?2
)
RETURNING tenant, ref
";

/// Total and live bytes in one pass: the cap is enforced against the live
/// figure, and the total re-seeds the byte counter the scan was run to check.
const SQL_CAP_BYTES: &str = "
SELECT coalesce(sum(bytes), 0),
       coalesce(sum(CASE WHEN last_accessed + ttl_seconds >= ?1
                          AND created_at + max_lifetime >= ?1 THEN bytes ELSE 0 END), 0)
FROM refs
";

/// The cheapest statement that still proves the table is readable.
const SQL_PING: &str = "SELECT count(*) FROM (SELECT 1 FROM refs LIMIT 1)";

/// Eviction order is last access first, with the key as a tie-break: one
/// compression stores its whole batch in the same second, and without the
/// tie-break which member of that batch dies would vary run to run.
///
/// **Live rows only, and that is load-bearing.** The byte cap is enforced
/// against the live half of `SQL_CAP_BYTES`, which excludes expired rows; an expired row among
/// the candidates had its bytes subtracted from a total that never included
/// them, so the loop stopped early and left the store over its cap. Measured:
/// cap 100, one expired 100-byte row and two live 60-byte rows, eviction
/// computed 20 bytes remaining and stopped with 120 live. Expired rows are not
/// this function's job — `purge_expired` and expiry-on-read reclaim them.
const SQL_EVICTION_CANDIDATES: &str = "
SELECT tenant, ref, bytes FROM refs
WHERE last_accessed + ttl_seconds >= ?2 AND created_at + max_lifetime >= ?2
ORDER BY last_accessed ASC, tenant ASC, ref ASC LIMIT ?1
";

const SQL_STATS: &str = "
SELECT count(*), coalesce(sum(bytes), 0), min(created_at) FROM refs
WHERE last_accessed + ttl_seconds >= ?1 AND created_at + max_lifetime >= ?1
";

/// The same, for one tenant. See [`RefStore::stats_for`].
const SQL_STATS_FOR_TENANT: &str = "
SELECT count(*), coalesce(sum(bytes), 0), min(created_at) FROM refs
WHERE tenant = ?2 AND last_accessed + ttl_seconds >= ?1 AND created_at + max_lifetime >= ?1
";

/// The row the browser reads: [`SQL_GET`] plus the handle, with the fragment
/// cut to a preview so a page never pulls whole fragments. `{head}` and
/// `{start}` are the preview and the characters before it.
const SQL_BROWSE_COLUMNS: &str = "ref, {head}, {start}, bytes, kind, request_id, \
     created_at, last_accessed, ttl_seconds, max_lifetime";

/// Bookkeeping only: the fragment column is never read, so a census of a
/// gigabyte store moves a few megabytes.
const SQL_CENSUS: &str = "
SELECT ref, kind, bytes, created_at, last_accessed, ttl_seconds, max_lifetime
FROM refs WHERE tenant = ?1
ORDER BY created_at DESC, ref
LIMIT ?2
";

const SQL_INSPECT: &str = "
SELECT fragment, kind, request_id, created_at, last_accessed, ttl_seconds, max_lifetime
FROM refs WHERE tenant = ?1 AND ref = ?2
";

/// Knobs that are not the file path.
#[derive(Clone, Debug)]
pub struct SqliteOptions {
    /// Where TTL decisions read time from.
    pub clock: Clock,
    /// Evict least-recently-accessed rows once live fragments exceed this.
    pub max_bytes: Option<u64>,
}

impl Default for SqliteOptions {
    fn default() -> SqliteOptions {
        SqliteOptions {
            clock: Clock::system(),
            max_bytes: Some(DEFAULT_MAX_BYTES),
        }
    }
}

/// Fragments in a SQLite file.
///
/// `rusqlite::Connection` is `!Sync`, so it lives behind a mutex and every
/// operation is serialized within the process. WAL still earns its place:
/// other processes and other connections to the same file — an operator's
/// `sqlite3`, a second instance during a rolling restart — read without
/// blocking this one's writes.
#[derive(Debug)]
pub struct SqliteRefStore {
    conn: Mutex<Connection>,
    clock: Clock,
    max_bytes: Option<u64>,
    /// An upper bound on the bytes of every row, expired ones included,
    /// maintained by this process's own writes and only changed while `conn`
    /// is locked.
    ///
    /// It exists so a put does not have to sum the whole table to learn that
    /// the store is nowhere near its cap: live bytes can never exceed stored
    /// bytes, so a bound under the cap settles the question with no scan. The
    /// exact scan still runs once the bound crosses the cap, and re-seeds it.
    /// Another process writing the same file is not seen here; the purge pass
    /// re-reads the true total, which bounds how long that can mislead.
    stored_bytes: AtomicU64,
    /// A second, read-only connection for the ref browser, when the store is
    /// a file.
    ///
    /// A browse search lowercases every fragment it scans and sorts on columns
    /// no index covers; on the main connection that held the lock every put
    /// and retrieval waits on for as long as an operator's search took. WAL
    /// lets this connection read a committed snapshot beside the writer. An
    /// in-memory store cannot be opened twice and browses on `conn`.
    browse_conn: Option<Mutex<Connection>>,
}

impl SqliteRefStore {
    /// Open (creating if absent) `refs.db` at `path` with default options.
    pub fn open(path: impl AsRef<Path>) -> Result<SqliteRefStore, StoreError> {
        SqliteRefStore::open_with(path, SqliteOptions::default())
    }

    /// Open `path` with explicit options.
    pub fn open_with(
        path: impl AsRef<Path>,
        options: SqliteOptions,
    ) -> Result<SqliteRefStore, StoreError> {
        let path = path.as_ref();
        let conn = Connection::open(path)?;
        let mut store = SqliteRefStore::from_connection(conn, options)?;
        // Opened after the main connection has created and migrated the file.
        // A failure here costs only the isolation, never the store.
        store.browse_conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .and_then(|reader| {
            reader.execute_batch("PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY;")?;
            Ok(reader)
        })
        .map_err(|error| {
            tracing::debug!(%error, "ref browser shares the store connection");
        })
        .ok()
        .map(Mutex::new);
        Ok(store)
    }

    /// A private in-memory database.
    ///
    /// WAL does not apply and nothing else can attach to it, so this is a
    /// faster [`crate::MemoryRefStore`] with SQL semantics — useful for
    /// exercising the statements, not for the sharing guarantees.
    /// Every fragment this store holds, oldest first.
    ///
    /// For building a corpus out of what a real run actually elided. The
    /// [`RefStore`] trait deliberately has no such method — serving a handle is
    /// a point lookup and nothing in the request path should be able to walk
    /// the table — so it lives here, on the concrete store, where only tooling
    /// can reach it.
    ///
    /// Expiry is ignored on purpose: a dump is read long after the run that
    /// wrote it, so every row would be stale by the rules the proxy applies.
    ///
    /// [`RefStore`]: crate::RefStore
    pub fn scan(&self, tenant: &Tenant) -> Result<Vec<RefRecord>, StoreError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT ref, fragment, kind, request_id, created_at, last_accessed, ttl_seconds \
             FROM refs WHERE tenant = ?1 ORDER BY created_at, ref",
        )?;
        let rows = stmt.query_map(params![tenant.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, fragment, kind, request_id, created, accessed, ttl) = row?;
            // Stored as a BLOB. A fragment that is not UTF-8 was never text
            // the engine elided, so it is skipped rather than lossily repaired.
            let Ok(fragment) = String::from_utf8(fragment) else {
                continue;
            };
            // A row whose handle does not parse was not written by this
            // engine. Skipped rather than failed: one unreadable row in a
            // dump is not a reason to refuse the other thousand.
            let Some(id) = RefId::parse(&id) else {
                continue;
            };
            out.push(RefRecord {
                id,
                fragment,
                kind,
                request_id,
                created_at: created.max(0) as u64,
                last_accessed: accessed.max(0) as u64,
                ttl_seconds: ttl.max(0) as u64,
            });
        }
        Ok(out)
    }

    pub fn open_in_memory(options: SqliteOptions) -> Result<SqliteRefStore, StoreError> {
        let conn = Connection::open_in_memory()?;
        SqliteRefStore::from_connection(conn, options)
    }

    fn from_connection(
        conn: Connection,
        options: SqliteOptions,
    ) -> Result<SqliteRefStore, StoreError> {
        configure(&conn)?;
        migrate(&conn)?;
        let stored: i64 = conn.query_row(SQL_TOTAL_BYTES, [], |row| row.get(0))?;
        Ok(SqliteRefStore {
            conn: Mutex::new(conn),
            clock: options.clock,
            max_bytes: options.max_bytes,
            stored_bytes: AtomicU64::new(stored.max(0) as u64),
            browse_conn: None,
        })
    }

    /// The connection browse reads go through: the read-only one when there is
    /// one, otherwise the store's own.
    fn reader(&self) -> MutexGuard<'_, Connection> {
        self.browse_conn.as_ref().unwrap_or(&self.conn).lock()
    }

    /// Take `bytes` off the stored-bytes bound, never below zero.
    fn release(&self, bytes: i64) {
        // Every caller holds the connection lock, which is what serialises
        // writes to the bound, so a load and a store cannot interleave.
        let held = self.stored_bytes.load(Ordering::Relaxed);
        self.stored_bytes
            .store(held.saturating_sub(bytes.max(0) as u64), Ordering::Relaxed);
    }
}

/// The schema version a store this build opens is brought to.
pub fn latest_version() -> u32 {
    MIGRATIONS.last().map_or(0, |(version, _)| *version)
}

/// Connection pragmas, applied before the schema.
fn configure(conn: &Connection) -> Result<(), StoreError> {
    // The timeout first: what follows takes the file's lock, and a process
    // opening the same file at the same moment has to wait rather than fail.
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    // Before anything creates a table: on a new file this is what lets the
    // sweep hand freed pages back to the disk a few at a time
    // ([`RefStore::reclaim`]) instead of keeping them until a full vacuum.
    // Only on a file with no tables yet: on one that has them it would
    // change nothing until a vacuum (which converts it) and still write the
    // header, so merely opening a store would modify the file.
    let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
    if tables == 0 {
        conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
    }
    // `PRAGMA journal_mode` answers with the mode it settled on, so it is a
    // query: an in-memory database keeps "memory" and that is fine.
    //
    // Retried, because the busy timeout does not cover it. Switching a new
    // file to WAL needs it exclusively, and when two processes create the
    // file together each holds a read lock the other waits on; SQLite refuses
    // one at once instead of calling the busy handler. A `serve` and an
    // `mcp serve` starting together on a fresh install lost one of the two
    // to "database is locked". Asking again resolves it, and on a file
    // already in WAL the statement changes nothing.
    let started = std::time::Instant::now();
    loop {
        match conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(())) {
            Ok(()) => break,
            Err(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && started.elapsed() < std::time::Duration::from_secs(5) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }
    conn.execute_batch(&format!(
        "PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA journal_size_limit={JOURNAL_SIZE_LIMIT};"
    ))?;
    Ok(())
}

/// The size a write-ahead log is cut back to after a checkpoint
/// (`PRAGMA journal_size_limit`). SQLite reuses the log rather than shrinking
/// it, so without this one burst — a vacuum, a sweep of a full store — leaves
/// a log that size on disk for good.
pub const JOURNAL_SIZE_LIMIT: u64 = 16 * 1024 * 1024;

/// Free pages one [`RefStore::reclaim`] hands back: 8 MiB at the default page
/// size, so it holds the store's lock for milliseconds.
const RECLAIM_PAGES: i64 = 2_048;

/// Bring the schema up to the last entry of [`MIGRATIONS`].
fn migrate(conn: &Connection) -> Result<(), StoreError> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let mut current = current.max(0) as u32;
    for (version, sql) in MIGRATIONS {
        if *version <= current {
            continue;
        }
        // Schema change and version bump commit together, so a crash mid-way
        // leaves a database that the next open migrates again rather than one
        // that claims a version it does not have.
        // `IMMEDIATE`, so a second process opening the file waits here for
        // the first instead of starting the same step beside it.
        let script = format!("BEGIN IMMEDIATE;\n{sql}\nPRAGMA user_version = {version};\nCOMMIT;");
        conn.execute_batch(&script)
            .map_err(|source| StoreError::Migration {
                version: *version,
                source,
            })?;
        current = *version;
    }
    Ok(())
}

/// Narrow a `u64` timestamp or duration to SQLite's signed integer.
///
/// A `u64::MAX` TTL means "never expire"; handed to SQLite unclamped it wraps
/// to a negative number and the entry reads as expired on the spot — the exact
/// opposite of what was asked for. Clamping instead pushes the deadline past
/// any clock this will run under.
fn clamp_i64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

#[cfg(test)]
mod query_bench;

#[cfg(test)]
mod tests;
