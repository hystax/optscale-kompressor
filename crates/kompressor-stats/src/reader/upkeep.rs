//! Samples of the store, backups and maintenance runs.

use rusqlite::OptionalExtension;

use super::StatsReader;
use crate::error::StatsError;
use crate::events::StoreSample;

impl StatsReader {
    /// The most recent fragment-store sample.
    ///
    /// `tenant` is accepted for symmetry with the other queries and ignored:
    /// the store sweep walks the whole file, so the sample is per process. It
    /// stays in the signature because making it per-tenant later should not be
    /// a breaking change at every call site.
    pub fn store(&self, _tenant: &str) -> Result<Option<StoreSample>, StatsError> {
        Ok(self
            .conn
            .query_row(
                "SELECT time_ms, live_refs, live_bytes FROM store_samples
                 ORDER BY time_ms DESC LIMIT 1",
                [],
                |row| {
                    Ok(StoreSample {
                        time_ms: row.get(0)?,
                        live_refs: row.get(1)?,
                        live_bytes: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// The newest `limit` backups on record, newest first. Empty for a
    /// database from before they were recorded.
    pub fn backups(&self, limit: usize) -> Result<Vec<crate::events::BackupEvent>, StatsError> {
        self.backups_until(limit, i64::MAX)
    }

    /// Apply the clock cutoff before limiting the history. A clock correction
    /// can leave an entire page of events ahead of the current time.
    pub fn backups_until(
        &self,
        limit: usize,
        now_ms: i64,
    ) -> Result<Vec<crate::events::BackupEvent>, StatsError> {
        let recorded: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'backups'",
            [],
            |row| row.get(0),
        )?;
        if recorded == 0 {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare_cached(
            "SELECT time_ms, origin, destination, bytes, databases, ok, error
             FROM backups WHERE time_ms <= ?2 ORDER BY time_ms DESC, id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit.min(1_000) as i64, now_ms], |row| {
            Ok(crate::events::BackupEvent {
                time_ms: row.get(0)?,
                origin: row.get(1)?,
                destination: row.get(2)?,
                bytes: row.get(3)?,
                databases: row.get(4)?,
                ok: row.get(5)?,
                error: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// The newest `limit` pieces of maintenance work on record, newest
    /// first. Empty for a database from before they were recorded.
    pub fn maintenance(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::events::MaintenanceEvent>, StatsError> {
        self.maintenance_where("1", limit)
    }

    /// The newest piece of each kind of work on each target: what the page
    /// shows as a database's last check, checkpoint, vacuum and optimize, and
    /// an archive's last verification.
    pub fn latest_maintenance(&self) -> Result<Vec<crate::events::MaintenanceEvent>, StatsError> {
        self.maintenance_where(
            "id IN (SELECT max(id) FROM maintenance_events GROUP BY target, action)",
            1_000,
        )
    }

    fn maintenance_where(
        &self,
        filter: &str,
        limit: usize,
    ) -> Result<Vec<crate::events::MaintenanceEvent>, StatsError> {
        if !crate::schema::has_table(&self.conn, "maintenance_events")? {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare_cached(&format!(
            "SELECT time_ms, action, target, origin, actor, took_ms, ok, bytes_before,
                    bytes_after, detail, error
             FROM maintenance_events WHERE {filter} ORDER BY time_ms DESC, id DESC LIMIT ?1"
        ))?;
        let rows = statement.query_map([limit.min(1_000) as i64], |row| {
            Ok(crate::events::MaintenanceEvent {
                time_ms: row.get(0)?,
                action: row.get(1)?,
                target: row.get(2)?,
                origin: row.get(3)?,
                actor: row.get(4)?,
                took_ms: row.get(5)?,
                ok: row.get(6)?,
                bytes_before: row.get(7)?,
                bytes_after: row.get(8)?,
                detail: row.get(9)?,
                error: row.get(10)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// When the last backup that worked was taken, and — when one has failed
    /// since — when that was.
    pub fn last_backup(&self) -> Result<(Option<i64>, Option<i64>), StatsError> {
        self.last_backup_until(i64::MAX)
    }

    /// The most recent backup outcomes as of the health check.
    pub fn last_backup_until(&self, now_ms: i64) -> Result<(Option<i64>, Option<i64>), StatsError> {
        let Some(latest) = self.backups_until(1, now_ms)?.pop() else {
            return Ok((None, None));
        };
        if latest.ok {
            return Ok((Some(latest.time_ms), None));
        }
        // Failed retries can fill any fixed-size history page. Look up the
        // latest success independently, bounded by the same clock cutoff.
        let worked = self.conn.query_row(
            "SELECT MAX(time_ms) FROM backups WHERE ok = 1 AND time_ms <= ?1",
            [now_ms],
            |row| row.get(0),
        )?;
        Ok((worked, Some(latest.time_ms)))
    }
}
