//! [`RefStore`](crate::RefStore) over SQLite.

use std::sync::atomic::Ordering;

use kompressor_engine::refs::RefId;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::browse::into_stats;
use super::{
    BATCH_ROWS, RECLAIM_PAGES, SQL_BYTES_OF, SQL_CAP_BYTES, SQL_DELETE_EXPIRED, SQL_DELETE_ONE,
    SQL_EVICTION_CANDIDATES, SQL_GET, SQL_PING, SQL_PURGE, SQL_PURGE_FIRST, SQL_RETAINED,
    SQL_STATS, SQL_STATS_FOR_TENANT, SQL_TOTAL_BYTES, SQL_TOUCH, SQL_UPSERT, SqliteRefStore,
    clamp_i64,
};
use crate::browse::RefBrowse;
use crate::types::{
    Lookup, PutMeta, RefRecord, RefStore, StoreError, StoreStats, Tenant, expires_at, is_expired,
};

impl SqliteRefStore {
    /// Evict by last access until live bytes sit under 90% of the cap.
    pub(super) fn enforce_byte_cap(
        &self,
        conn: &mut Connection,
        now: u64,
    ) -> Result<(), StoreError> {
        let Some(cap) = self.max_bytes else {
            return Ok(());
        };
        // Live bytes are a subset of stored bytes, so a bound under the cap
        // answers without reading the table.
        if self.stored_bytes.load(Ordering::Relaxed) <= cap {
            return Ok(());
        }
        let now = clamp_i64(now);
        // Read the total under the same write lock as the victims. Otherwise
        // two writers can both evict for the same excess. Between batches
        // SQLite's data_version changes only for commits by other connections.
        let target = cap / 10 * 9;
        let mut version = None;
        let mut remaining = 0;
        let mut before = None;
        loop {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current: i64 = tx.query_row("PRAGMA data_version", [], |row| row.get(0))?;
            if version != Some(current) {
                let (total, live): (i64, i64) =
                    tx.query_row(SQL_CAP_BYTES, params![now], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
                self.stored_bytes
                    .store(total.max(0) as u64, Ordering::Relaxed);
                remaining = live.max(0) as u64;
                if remaining <= cap {
                    return Ok(());
                }
                before.get_or_insert(remaining);
                version = Some(current);
            }
            let batch_start = remaining;
            // Candidates are collected before anything is deleted: stepping a
            // SELECT while DELETEing from the same table leaves which rows the
            // cursor still sees up to SQLite.
            let candidates: Vec<(String, String, i64)> = {
                let mut select = tx.prepare_cached(SQL_EVICTION_CANDIDATES)?;
                let rows = select.query_map(params![BATCH_ROWS as i64, now], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
                rows.collect::<Result<_, _>>()?
            };
            if candidates.is_empty() {
                tx.commit()?;
                break;
            }
            {
                let mut delete = tx.prepare_cached(SQL_DELETE_ONE)?;
                for (tenant, id, bytes) in candidates {
                    if remaining <= target {
                        break;
                    }
                    delete
                        .query_row(params![tenant, id], |row| row.get::<_, i64>(0))
                        .optional()?;
                    remaining = remaining.saturating_sub(bytes.max(0) as u64);
                }
            }
            tx.commit()?;
            self.release((batch_start - remaining) as i64);
            if remaining <= target {
                break;
            }
        }
        tracing::debug!(
            live_bytes_before = before.unwrap_or_default(),
            live_bytes_after = remaining,
            "evicted least-recently-accessed fragments to fit the byte cap"
        );
        Ok(())
    }

    // The test hook runs after the SELECT releases its SQLite snapshot.
    pub(super) fn lookup(
        &self,
        tenant: &Tenant,
        id: &RefId,
        touch: bool,
        after_read: impl FnOnce(),
    ) -> Result<Lookup, StoreError> {
        let conn = self.conn.lock();
        let now = self.clock.now();
        let row = {
            let mut stmt = conn.prepare_cached(SQL_GET)?;
            stmt.query_row(params![tenant.as_str(), id.body()], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .optional()?
        };
        let Some((fragment, kind, request_id, created_at, last_accessed, ttl, max_lifetime)) = row
        else {
            return Ok(Lookup::Miss);
        };

        after_read();
        let fragment = String::from_utf8(fragment).map_err(|_| StoreError::CorruptRow {
            id: id.to_string(),
            // The bytes are not quoted: a row is most likely unreadable because
            // its content is unexpected, which is exactly when putting it in a
            // log is worst.
            detail: "fragment is not valid UTF-8",
        })?;
        let mut record = RefRecord {
            id: *id,
            fragment,
            kind,
            request_id,
            created_at: created_at.max(0) as u64,
            last_accessed: last_accessed.max(0) as u64,
            ttl_seconds: ttl.max(0) as u64,
        };
        let max_lifetime = max_lifetime.max(0) as u64;

        // Liveness is decided in Rust, not in the WHERE clause, because a dead
        // row and an absent one are different answers and the SQL that filters
        // them out cannot tell the caller which it saw.
        if is_expired(&record, max_lifetime, now) {
            let expired_at = expires_at(&record, max_lifetime);
            let mut stmt = conn.prepare_cached(SQL_DELETE_EXPIRED)?;
            if let Some(bytes) = stmt
                .query_row(params![tenant.as_str(), id.body(), clamp_i64(now)], |row| {
                    row.get::<_, i64>(0)
                })
                .optional()?
            {
                self.release(bytes);
            }
            return Ok(Lookup::Expired { expired_at });
        }
        if touch {
            let mut stmt = conn.prepare_cached(SQL_TOUCH)?;
            stmt.execute(params![tenant.as_str(), id.body(), clamp_i64(now)])?;
            record.last_accessed = record.last_accessed.max(now);
        }
        Ok(Lookup::Hit(record))
    }
}

impl RefStore for SqliteRefStore {
    fn put_many(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, String)],
        meta: &PutMeta,
    ) -> Result<(), StoreError> {
        self.put_many_created(tenant, refs, meta).map(|_| ())
    }

    fn put_many_created(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, String)],
        meta: &PutMeta,
    ) -> Result<Option<Vec<u64>>, StoreError> {
        if refs.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut conn = self.conn.lock();
        let now = self.clock.now();
        let mut created = Vec::with_capacity(refs.len());
        let mut added: i64 = 0;
        {
            // One transaction for the batch: a request's elisions become
            // retrievable together, and fsync cost is paid once rather than per
            // fragment.
            //
            // The write lock is taken at the start. This reads before it
            // writes, and a transaction that began as a read cannot wait to
            // become a write: with another process on the file it failed at
            // once, `busy_timeout` or not, and the request went out
            // uncompressed.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut stmt = tx.prepare_cached(SQL_UPSERT)?;
                let mut sized = tx.prepare_cached(SQL_BYTES_OF)?;
                for (id, fragment) in refs {
                    // A point read on the primary key: a re-store, which is
                    // most of them on a long conversation, charges only the
                    // difference (normally none) instead of the whole fragment.
                    let previous: i64 = sized
                        .query_row(params![tenant.as_str(), id.body()], |row| row.get(0))
                        .optional()?
                        .unwrap_or(0);
                    added += fragment.len() as i64 - previous.max(0);
                    // `RETURNING` reports the row as it stands after the
                    // upsert, so a re-store answers with its first creation.
                    let at: i64 = stmt.query_row(
                        params![
                            tenant.as_str(),
                            id.body(),
                            fragment.as_bytes(),
                            fragment.len() as i64,
                            meta.kind.as_str(),
                            meta.request_id.as_deref(),
                            clamp_i64(now),
                            clamp_i64(now),
                            clamp_i64(meta.ttl_seconds),
                            clamp_i64(meta.max_lifetime_seconds),
                        ],
                        |row| row.get(0),
                    )?;
                    created.push(at.max(0) as u64);
                }
            }
            tx.commit()?;
        }
        // Charged only after the commit: a batch that rolled back stored nothing.
        if added >= 0 {
            self.stored_bytes.fetch_add(added as u64, Ordering::Relaxed);
        } else {
            self.release(-added);
        }
        // The batch is committed and retrievable, so a cap that could not be
        // enforced now is the next write's to enforce, not this one's failure.
        if let Err(error) = self.enforce_byte_cap(&mut conn, now) {
            tracing::warn!(%error, "could not evict fragments to fit refs.max_bytes");
        }
        Ok(Some(created))
    }

    fn get(&self, tenant: &Tenant, id: &RefId, touch: bool) -> Result<Lookup, StoreError> {
        self.lookup(tenant, id, touch, || {})
    }

    fn first_unretained(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, String)],
    ) -> Result<Option<RefId>, StoreError> {
        let mut conn = self.conn.lock();
        let now = clamp_i64(self.clock.now());
        // One snapshot for the batch rather than one per fragment.
        let tx = conn.transaction()?;
        let mut stmt = tx.prepare_cached(SQL_RETAINED)?;
        for (id, fragment) in refs {
            if !stmt.exists(params![
                tenant.as_str(),
                id.body(),
                fragment.len() as i64,
                now
            ])? {
                return Ok(Some(*id));
            }
        }
        Ok(None)
    }

    fn touch_many(&self, tenant: &Tenant, ids: &[RefId]) -> Result<usize, StoreError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let now = clamp_i64(self.clock.now());
        let tx = conn.transaction()?;
        let mut touched = 0;
        {
            let mut stmt = tx.prepare_cached(SQL_TOUCH)?;
            for id in ids {
                touched += stmt.execute(params![tenant.as_str(), id.body(), now])?;
            }
        }
        tx.commit()?;
        Ok(touched)
    }

    fn purge_expired(&self, now: u64) -> Result<u64, StoreError> {
        let mut removed = 0u64;
        let mut cursor: Option<(String, String)> = None;
        loop {
            // The lock is taken per batch, so a put or a retrieval waits for
            // one batch rather than the whole sweep; the cursor is what makes
            // letting go safe.
            let conn = self.conn.lock();
            let keys = {
                let key = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String)> {
                    Ok((row.get(0)?, row.get(1)?))
                };
                let (now, batch) = (clamp_i64(now), BATCH_ROWS as i64);
                match &cursor {
                    None => conn
                        .prepare_cached(SQL_PURGE_FIRST)?
                        .query_map(params![now, batch], key)?
                        .collect::<Result<Vec<_>, _>>()?,
                    Some((tenant, id)) => conn
                        .prepare_cached(SQL_PURGE)?
                        .query_map(params![now, batch, tenant, id], key)?
                        .collect::<Result<Vec<_>, _>>()?,
                }
            };
            drop(conn);
            removed += keys.len() as u64;
            // A short pass means the sweep reached the end of the key; anything
            // else and there may be another batch of dead rows past it.
            if keys.len() < BATCH_ROWS {
                break;
            }
            // `RETURNING` promises no order; the cursor is the largest key.
            cursor = keys.into_iter().max();
        }
        // The periodic sweep is where the bound is made exact again: it is off
        // the request path, and it also picks up rows another process wrote or
        // deleted.
        let mut conn = self.conn.lock();
        let stored: i64 = conn.query_row(SQL_TOTAL_BYTES, [], |row| row.get(0))?;
        self.stored_bytes
            .store(stored.max(0) as u64, Ordering::Relaxed);
        self.enforce_byte_cap(&mut conn, now)?;
        Ok(removed)
    }

    fn reclaim(&self) -> Result<u64, StoreError> {
        let conn = self.conn.lock();
        let number = |pragma: &str| -> Result<i64, StoreError> {
            Ok(conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))?)
        };
        // Only a file in incremental mode can give pages back piecemeal; one
        // that is not yet waits for a vacuum to convert it.
        if number("auto_vacuum")? != 2 {
            return Ok(0);
        }
        let before = number("freelist_count")?;
        if before == 0 {
            return Ok(0);
        }
        // It frees one page per step: stepped to the end, not run once.
        let mut statement = conn.prepare(&format!("PRAGMA incremental_vacuum({RECLAIM_PAGES})"))?;
        let mut rows = statement.query([])?;
        while rows.next()?.is_some() {}
        drop(rows);
        drop(statement);
        let after = number("freelist_count")?;
        Ok(((before - after).max(0) * number("page_size")?.max(0)) as u64)
    }

    fn ping(&self) -> Result<(), StoreError> {
        let conn = self.conn.lock();
        conn.prepare_cached(SQL_PING)?
            .query_row([], |row| row.get::<_, i64>(0))?;
        Ok(())
    }

    fn stats(&self) -> Result<StoreStats, StoreError> {
        let conn = self.conn.lock();
        let now = clamp_i64(self.clock.now());
        let mut stmt = conn.prepare_cached(SQL_STATS)?;
        let row: (i64, i64, Option<i64>) = stmt.query_row(params![now], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        Ok(into_stats(row))
    }

    fn stats_for(&self, tenant: &Tenant) -> Result<StoreStats, StoreError> {
        let conn = self.conn.lock();
        let now = clamp_i64(self.clock.now());
        let mut stmt = conn.prepare_cached(SQL_STATS_FOR_TENANT)?;
        let row: (i64, i64, Option<i64>) = stmt.query_row(params![now, tenant.0], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        Ok(into_stats(row))
    }

    fn browser(&self) -> Option<&dyn RefBrowse> {
        Some(self)
    }
}
