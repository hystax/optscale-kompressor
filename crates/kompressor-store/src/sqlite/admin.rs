//! Snapshots, checks and upkeep of a database file.

use rusqlite::{Connection, OpenFlags};
use std::path::Path;

use crate::types::StoreError;

/// Write a consistent copy of the store at `source` to `destination`, which
/// must not exist, and return the schema version the copy holds.
///
/// `VACUUM INTO` on a read-only connection, for the reasons
/// `kompressor_stats::schema::snapshot` gives: one snapshot of the file
/// whatever is being written meanwhile, the WAL folded in, and a result that
/// is a single self-contained file. Checked (`PRAGMA quick_check`) before it
/// is returned.
///
/// The copy holds every tenant's fragments, expired ones included: it is the
/// file, not a view of it.
pub fn snapshot(source: &Path, destination: &Path) -> Result<u32, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(source, flags)?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    conn.execute("VACUUM INTO ?1", [destination.to_string_lossy().as_ref()])?;
    drop(conn);
    let copy = Connection::open_with_flags(destination, flags)?;
    let verdict: String = copy.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if verdict != "ok" {
        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(format!("the copy failed its check: {verdict}")),
        )));
    }
    let version: i64 = copy.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok(u32::try_from(version).unwrap_or(0))
}

/// What SQLite says about a database file. Any SQLite file: the statistics
/// database is described through this too, by whoever holds its path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DatabaseFacts {
    /// `PRAGMA user_version`: the schema the file holds.
    pub schema_version: u32,
    pub page_size: u64,
    pub page_count: u64,
    /// Pages in the file that hold nothing: what a `VACUUM` would give back.
    pub free_pages: u64,
    /// Whether the file is in write-ahead-log mode.
    pub wal: bool,
    /// Whether it holds planner statistics: [`optimize`] has run on it.
    pub analyzed: bool,
    /// `PRAGMA auto_vacuum`: 0 none, 1 full, 2 incremental — whether freed
    /// pages can go back to the disk without a full vacuum.
    pub auto_vacuum: u8,
}

impl DatabaseFacts {
    /// Bytes a `VACUUM` would return to the filesystem.
    pub fn reclaimable_bytes(&self) -> u64 {
        self.free_pages * self.page_size
    }
}

fn read_only(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    Ok(conn)
}

/// Validate the minimum identity of a backup without opening a writer or migrating.
pub fn snapshot_has_tables(path: &Path, names: &[&str]) -> Result<bool, StoreError> {
    let conn = read_only(path)?;
    let mut stmt =
        conn.prepare("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)")?;
    for name in names {
        if !stmt.query_row([name], |r| r.get::<_, bool>(0))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Read [`DatabaseFacts`] from the file at `path`, as one more reader: four
/// header fields, no table is scanned.
pub fn facts(path: &Path) -> Result<DatabaseFacts, StoreError> {
    let conn = read_only(path)?;
    let number = |pragma: &str| -> Result<u64, StoreError> {
        let value: i64 = conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))?;
        Ok(value.max(0) as u64)
    };
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    Ok(DatabaseFacts {
        schema_version: number("user_version")?.min(u64::from(u32::MAX)) as u32,
        page_size: number("page_size")?,
        page_count: number("page_count")?,
        free_pages: number("freelist_count")?,
        wal: mode.eq_ignore_ascii_case("wal"),
        analyzed: number("table_info(sqlite_stat1)").is_ok(),
        auto_vacuum: number("auto_vacuum")?.min(2) as u8,
    })
}

/// Run `PRAGMA integrity_check` on the file at `path` and return what it
/// found: empty when the database is sound, otherwise up to a hundred
/// problems in SQLite's own words.
///
/// The full check, not `quick_check`: every page, every index against its
/// table. It reads the whole file — seconds for hundreds of megabytes — on a
/// read-only connection, so writers carry on.
pub fn integrity_check(path: &Path) -> Result<Vec<String>, StoreError> {
    let conn = read_only(path)?;
    let mut statement = conn.prepare("PRAGMA integrity_check")?;
    let lines = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(lines.into_iter().filter(|line| line != "ok").collect())
}

/// Whether another connection — another process, in practice the running
/// service — has the database at `path` open.
///
/// SQLite will not take a database out of write-ahead-log mode while anyone
/// else has it open, however idle, and says so at once; nothing else it
/// offers sees an idle connection. So this asks for exactly that and, when it
/// is granted, puts the mode back: the file is left as it was found.
///
/// `false` for a file that is missing, is not in WAL mode, or cannot be read
/// as a database at all — none of which a running service is quietly using.
pub fn in_use(path: &Path) -> bool {
    let Ok(conn) = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    let mode = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, String>(0));
    match mode("PRAGMA journal_mode") {
        Ok(current) if current.eq_ignore_ascii_case("wal") => {}
        _ => return false,
    }
    match mode("PRAGMA journal_mode=DELETE") {
        Ok(now) if now.eq_ignore_ascii_case("delete") => {
            let _ = mode("PRAGMA journal_mode=WAL");
            false
        }
        // Still "wal": refused, without an error, because someone has it.
        Ok(_) => true,
        Err(rusqlite::Error::SqliteFailure(error, _)) => matches!(
            error.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        ),
        Err(_) => false,
    }
}

/// What a checkpoint did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpointed {
    /// False when a reader or writer was in the way and part of the log is
    /// still to be folded in. Nothing is lost; the next one finishes it.
    pub complete: bool,
    /// Frames the log held, and how many of them reached the database.
    pub log_frames: u64,
    pub moved_frames: u64,
}

/// Fold the write-ahead log of the database at `path` into the file and
/// truncate the log (`PRAGMA wal_checkpoint(TRUNCATE)`).
///
/// SQLite does this itself as the log grows; doing it by hand matters before
/// copying a file by other means, and after a burst left a large log behind.
/// It waits up to two seconds for readers to move on and then says it could
/// not finish rather than holding writers any longer.
pub fn checkpoint(path: &Path) -> Result<Checkpointed, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout=2000;")?;
    let (busy, log, moved): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    Ok(Checkpointed {
        complete: busy == 0,
        // -1 for a database that is not in WAL mode: nothing to do.
        log_frames: log.max(0) as u64,
        moved_frames: moved.max(0) as u64,
    })
}

fn read_write(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    Ok(conn)
}

/// The size on disk of the database at `path`: the file and its write-ahead
/// log. Zero for one that is not there.
pub fn on_disk(path: &Path) -> u64 {
    let len = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    len(path) + len(Path::new(&wal))
}

/// What a vacuum did to the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vacuumed {
    /// The database's size on disk before and after, write-ahead log
    /// included: rows not yet folded into the file are part of it.
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// False when a reader kept the rebuilt pages in the write-ahead log:
    /// the file shrinks at the next checkpoint instead of now.
    pub folded: bool,
}

/// Rebuild the database at `path` without its free pages (`VACUUM`), then
/// fold the write-ahead log in so the file itself shrinks.
///
/// A vacuum writes the whole database again: it needs about the file's size
/// free on its disk, twice that while the rebuilt pages wait in the log, and
/// it is the one writer for as long as it takes. Readers carry on. Whoever
/// else writes to the file waits out its busy timeout and then fails, so a
/// service that owns the file holds its own writes for the duration rather
/// than race this (`StatsSink::exclusive` in the statistics crate).
pub fn vacuum(path: &Path) -> Result<Vacuumed, StoreError> {
    vacuum_with(path, None)
}

/// [`vacuum`], converting the file to `auto_vacuum = INCREMENTAL` on the way:
/// the one moment that can be done on a file that already has tables. For
/// the ref store, whose sweep then hands pages back by itself.
pub fn vacuum_incremental(path: &Path) -> Result<Vacuumed, StoreError> {
    vacuum_with(path, Some("INCREMENTAL"))
}

fn vacuum_with(path: &Path, auto_vacuum: Option<&str>) -> Result<Vacuumed, StoreError> {
    let size = || on_disk(path);
    let bytes_before = size();
    let conn = read_write(path)?;
    if let Some(mode) = auto_vacuum {
        conn.execute_batch(&format!("PRAGMA auto_vacuum={mode};"))?;
    }
    conn.execute_batch("VACUUM;")?;
    drop(conn);
    let folded = checkpoint(path)?.complete;
    Ok(Vacuumed {
        bytes_before,
        bytes_after: size(),
        folded,
    })
}

/// Gather the statistics the query planner chooses indexes by (`ANALYZE`),
/// and return how many tables and indexes it now has figures for.
///
/// Bounded (`analysis_limit`): it samples each index rather than reading all
/// of it, so it is quick on a large file. The figures are kept in the file
/// and go stale as the data's shape changes; running it again refreshes them.
pub fn optimize(path: &Path) -> Result<u64, StoreError> {
    let conn = read_write(path)?;
    conn.execute_batch("PRAGMA analysis_limit=1000; ANALYZE;")?;
    let described: i64 =
        conn.query_row("SELECT count(*) FROM sqlite_stat1", [], |row| row.get(0))?;
    Ok(described.max(0) as u64)
}

/// The space one table or index takes in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Space {
    pub name: String,
    /// `table` or `index`.
    pub kind: String,
    /// The table an index belongs to; a table's own name.
    pub table: String,
    /// Bytes of the file its pages take, and how many of those hold nothing.
    pub bytes: u64,
    pub unused_bytes: u64,
    /// Rows of a table, entries of an index.
    pub rows: u64,
}

/// Where the bytes of the database at `path` are: every table and index,
/// largest first.
///
/// Reads every page (`dbstat`), so unlike [`facts`] it takes as long as the
/// file is large.
pub fn space(path: &Path) -> Result<Vec<Space>, StoreError> {
    let conn = read_only(path)?;
    let mut statement = conn.prepare(
        "SELECT s.name, coalesce(m.type, 'table'), coalesce(m.tbl_name, s.name),
                sum(s.pgsize), sum(s.unused),
                sum(CASE WHEN s.pagetype = 'leaf' THEN s.ncell ELSE 0 END)
         FROM dbstat s LEFT JOIN sqlite_schema m ON m.name = s.name
         GROUP BY s.name ORDER BY 4 DESC, 1",
    )?;
    let number = |value: i64| value.max(0) as u64;
    let rows = statement
        .query_map([], |row| {
            Ok(Space {
                name: row.get(0)?,
                kind: row.get(1)?,
                table: row.get(2)?,
                bytes: number(row.get(3)?),
                unused_bytes: number(row.get(4)?),
                rows: number(row.get(5)?),
            })
        })?
        .collect::<Result<Vec<Space>, _>>()?;
    Ok(rows)
}
