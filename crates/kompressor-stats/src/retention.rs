//! Retention: roll a day up, then let the rows go.
//!
//! An event store that only ever grows is an outage waiting for a quiet
//! weekend, but deleting raw events deletes the answer to "what did we save
//! last quarter". So the two operations here are a pair, and the order matters:
//! roll a day up first, prune afterwards. `daily_rollups` is small enough to
//! keep forever and is the only thing that can answer a question from beyond
//! the retention window.

use crate::error::StatsError;
use crate::writer::StatsWriter;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Rows removed by one [`StatsWriter::prune`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneCounts {
    /// Compression events removed.
    pub optimization_events: usize,
    /// Retrieval events removed.
    pub retrieval_events: usize,
    /// Protected-handle events removed.
    pub protected_ref_events: usize,
    /// Proxy rows removed.
    pub proxy_requests: usize,
    /// Store samples removed.
    pub store_samples: usize,
}

impl PruneCounts {
    /// Every row removed, across all five tables.
    pub fn total(&self) -> usize {
        self.optimization_events
            + self.retrieval_events
            + self.protected_ref_events
            + self.proxy_requests
            + self.store_samples
    }
}

/// Days archived in one maintenance pass. Thirty is a month of backlog per
/// hourly pass: a year of unpruned history catches up in half a day of
/// uptime, and no single transaction is large enough to stall the writer.
const MAX_DAYS_PER_PASS: usize = 30;

impl StatsWriter {
    /// Delete every event older than `older_than_ms`.
    ///
    /// One transaction across all five tables so a report cannot be taken
    /// half-way through a prune and see a day that still has its retrievals but
    /// has lost the compressions they were a debit against — which would read
    /// as a large negative saving that never happened.
    ///
    /// `daily_rollups` is never pruned: it is one row per day, tenant, mode and
    /// surface, and keeping it is what makes pruning safe.
    pub fn prune(&mut self, older_than_ms: i64) -> Result<PruneCounts, StatsError> {
        let conn = self.connection_mut();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let counts = prune_on(&tx, older_than_ms)?;
        tx.commit()?;
        Ok(counts)
    }

    /// Add uncounted events for `day` (YYYY-MM-DD, UTC) to daily_rollups.
    /// Retention may have removed any subset of the original rows. Preserve
    /// their contributions and mark new rows in the same transaction.
    ///
    /// Retrievals are attributed to the mode of the compression that shares
    /// their `request_id`, and to `unknown` when there is no such row. The
    /// unary `+` on `o.tenant` keeps the planner on `oe_request`: without
    /// `ANALYZE` statistics it preferred `oe_tenant_time` to skip a sort of
    /// one or two rows, and walked the tenant's whole history from the
    /// oldest row to find the request — 974 thousand VM steps for one day of
    /// a year's backlog, against 3.4 thousand. Dropping
    /// the unattributable ones instead would quietly delete debits and leave
    /// only credits, making the preserved aggregate flattering rather than
    /// merely incomplete.
    pub fn rollup(&mut self, day: &str) -> Result<usize, StatsError> {
        let conn = self.connection_mut();
        let tx = conn.transaction()?;
        let (start, end) = day_bounds_ms(&tx, day)?;
        let tenants = tenants_json(&tx, &EVENT_TABLES)?;
        let written = rollup_on(&tx, day, &tenants)?;
        if written == 0 {
            return Ok(0);
        }
        for table in ["optimization_events", "retrieval_events"] {
            tx.execute(
                &format!(
                    "UPDATE {table} SET rolled_up = 1 WHERE rolled_up = 0 AND {}",
                    on_day("", 1)
                ),
                params![start, end, tenants],
            )?;
        }
        tx.commit()?;
        Ok(written)
    }
    /// Archive and remove complete UTC days outside the raw retention window.
    /// Rollups and deletion commit together; retries never double-count rows.
    pub fn maintain(&mut self, older_than_ms: i64) -> Result<PruneCounts, StatsError> {
        self.maintain_bounded(older_than_ms, MAX_DAYS_PER_PASS)
    }

    /// [`StatsWriter::maintain`], with the number of days archived in one
    /// transaction capped.
    ///
    /// The cap exists because the first pass after an upgrade can face years of
    /// rows, and all of this — every day's rollup plus the delete — is one
    /// transaction holding the write lock. Unbounded, that stalls the writer
    /// thread and backs events up behind it. Capped, a long backlog is caught
    /// up an hour at a time and nothing waits. Pruning still uses the full
    /// cutoff when the backlog is clear, so the steady state is one pass.
    pub fn maintain_bounded(
        &mut self,
        older_than_ms: i64,
        max_days: usize,
    ) -> Result<PruneCounts, StatsError> {
        let tx = self
            .connection_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let counts = maintain_on(&tx, older_than_ms, max_days)?;
        tx.commit()?;
        Ok(counts)
    }
}

/// [`StatsWriter::maintain_bounded`] inside a transaction the caller holds:
/// roll each complete UTC day before `older_than_ms` up, then prune as far as
/// the days rolled up reach. Also what a delete "before a date" from the
/// Maintenance page is, so it keeps the aggregates retention would.
pub(crate) fn maintain_on(
    tx: &rusqlite::Connection,
    older_than_ms: i64,
    max_days: usize,
) -> Result<PruneCounts, StatsError> {
    // A zero cap archives nothing, and the horizon below would still fall
    // through to the full cutoff — deleting every eligible row with no copy
    // taken. Nothing to do is the only safe reading of "zero days".
    if max_days == 0 {
        return Ok(PruneCounts::default());
    }
    let cutoff = older_than_ms.div_euclid(DAY) * DAY;
    // Only the first `max_days` days are archived, so only one more than that
    // is looked for: enough to know whether the pass is capped. Each tenant's
    // next day is one seek on its (tenant, time_ms) index, where the
    // `SELECT DISTINCT date(...) ... WHERE time_ms < ?` this replaces read and
    // sorted every row before the cutoff — the whole backlog — on every pass.
    let tenants = tenant_list(tx, &EVENT_TABLES)?;
    let wanted = max_days.saturating_add(1);
    let mut days = BTreeSet::new();
    for (_, day) in days_before(tx, &EVENT_TABLES, &tenants, cutoff, wanted)? {
        days.insert(day);
    }
    let days: Vec<i64> = days.into_iter().take(wanted).collect();
    let capped = days.len() > max_days;
    let days = &days[..days.len().min(max_days)];
    let tenants = serde_json::to_string(&tenants)?;
    for &day_ms in days {
        let day = day_name(tx, day_ms)?;
        rollup_on(tx, &day, &tenants)?;
        requests_rollup_on(tx, &day, false, &tenants)?;
        conversations_rollup_on(tx, &day, false, &tenants)?;
    }
    // When the backlog is longer than one pass allows, prune only as far as
    // the days actually archived: deleting past that would drop rows whose
    // rollup has not been written yet.
    let horizon = match (capped, days.last()) {
        (true, Some(&last)) => (last + DAY).min(cutoff),
        _ => cutoff,
    };
    prune_on(tx, horizon)
}
fn rollup_on(conn: &rusqlite::Connection, day: &str, tenants: &str) -> Result<usize, StatsError> {
    let (start, end) = day_bounds_ms(conn, day)?;
    Ok(conn.execute(
        &format!(
            "INSERT INTO daily_rollups
                 (day, tenant, mode, surface, requests, tokens_in, tokens_out,
                  retrievals, retrieval_hits, retrieved_tokens)
             SELECT day, tenant, mode, surface,
                    SUM(requests), SUM(tokens_in), SUM(tokens_out),
                    SUM(retrievals), SUM(hits), SUM(retrieved)
             FROM (
               SELECT ?1 AS day, tenant, mode, surface,
                      1 AS requests, tokens_in AS tokens_in, (CASE WHEN coalesce(outcome,'') = 'discarded' THEN tokens_in ELSE tokens_out END) AS tokens_out,
                      0 AS retrievals, 0 AS hits, 0 AS retrieved
                 FROM optimization_events
                WHERE {} AND rolled_up = 0
               UNION ALL
               SELECT ?1 AS day, r.tenant,
                      COALESCE((SELECT o.mode FROM optimization_events o
                                WHERE +o.tenant = r.tenant AND o.request_id = r.request_id
                                ORDER BY o.time_ms, o.id LIMIT 1), 'unknown') AS mode,
                      r.surface, 0, 0, 0,
                      1 AS retrievals, r.found AS hits,
                      CASE WHEN r.found = 1 THEN r.returned_tokens ELSE 0 END AS retrieved
                 FROM retrieval_events r
                WHERE {} AND r.rolled_up = 0 AND r.withheld = 0
             )
             GROUP BY day, tenant, mode, surface
             ON CONFLICT(day, tenant, mode, surface) DO UPDATE SET
               requests = daily_rollups.requests + excluded.requests,
               tokens_in = daily_rollups.tokens_in + excluded.tokens_in,
               tokens_out = daily_rollups.tokens_out + excluded.tokens_out,
               retrievals = daily_rollups.retrievals + excluded.retrievals,
               retrieval_hits = daily_rollups.retrieval_hits + excluded.retrieval_hits,
               retrieved_tokens = daily_rollups.retrieved_tokens + excluded.retrieved_tokens",
            on_day("", 2),
            on_day("r.", 2),
        ),
        params![day, start, end, tenants],
    )?)
}

/// The billed-prompt side of a day, archived before the raw rows go.
///
/// Separate from [`rollup_on`] because the grain differs: a proxy request
/// carries no `mode` or `surface`. Only additive quantities live in the table;
/// conversation identities go to `daily_conversations`, where a set union keeps
/// the count exact across however many passes a day takes to archive.
fn requests_rollup_on(
    conn: &rusqlite::Connection,
    day: &str,
    include_rolled: bool,
    tenants: &str,
) -> Result<usize, StatsError> {
    let (start, end) = day_bounds_ms(conn, day)?;
    Ok(conn.execute(
        &format!(
            "INSERT INTO daily_requests
             (day, tenant, requests, prompt_tokens, cache_read_tokens,
              cache_write_tokens, completion_tokens)
         SELECT ?1 AS day, tenant,
                COUNT(*),
                COALESCE(SUM(prompt_tokens), 0),
                COALESCE(SUM(cache_read_tokens), 0),
                COALESCE(SUM(cache_write_tokens), 0),
                COALESCE(SUM(completion_tokens), 0)
           FROM proxy_requests
          WHERE {} AND (?2 OR rolled_up = 0)
          GROUP BY day, tenant
         ON CONFLICT(day, tenant) DO UPDATE SET
           requests = daily_requests.requests + excluded.requests,
           prompt_tokens = daily_requests.prompt_tokens + excluded.prompt_tokens,
           cache_read_tokens = daily_requests.cache_read_tokens + excluded.cache_read_tokens,
           cache_write_tokens = daily_requests.cache_write_tokens + excluded.cache_write_tokens,
           completion_tokens = daily_requests.completion_tokens + excluded.completion_tokens",
            on_day("", 3),
        ),
        params![day, include_rolled, start, end, tenants],
    )?)
}

/// The conversations active on a day, unioned into the archive.
///
/// `INSERT OR IGNORE` against the primary key makes this idempotent: a day
/// archived in two passes, or a pass repeated after a crash, converges on the
/// same set. A row with no conversation is skipped — a passthrough request
/// belongs to no conversation, and counting it as one would inflate exactly the
/// number this table exists to get right.
///
/// The `conversation IS NOT NULL` filter is belt-and-braces: the column is
/// `NOT NULL` and `INSERT OR IGNORE` already drops the violation, so removing
/// the filter changes no behaviour and no test can tell the difference. It
/// stays because depending on a constraint violation being silently swallowed
/// is a fragile way to express "skip these", and it would stop being true the
/// day someone made the column nullable.
fn conversations_rollup_on(
    conn: &rusqlite::Connection,
    day: &str,
    include_rolled: bool,
    tenants: &str,
) -> Result<usize, StatsError> {
    let (start, end) = day_bounds_ms(conn, day)?;
    Ok(conn.execute(
        &format!(
            "INSERT OR IGNORE INTO daily_conversations (day, tenant, conversation)
             SELECT ?1, tenant, conversation
               FROM proxy_requests
              WHERE {}
                AND conversation IS NOT NULL
                AND (?2 OR rolled_up = 0)",
            on_day("", 3),
        ),
        params![day, include_rolled, start, end, tenants],
    )?)
}

/// `[midnight, next midnight)` of `day` (`YYYY-MM-DD`, UTC) in epoch
/// milliseconds.
///
/// The rollups used to select a day with `date(time_ms/1000,'unixepoch') = ?`,
/// which no index can serve, so every statement of every day in a pass read
/// the whole table inside the one write transaction the writer waits behind.
/// For the non-negative timestamps the proxy records the range is the same
/// set of rows: `date()` of the truncated second falls on `day` exactly when
/// the millisecond does.
fn day_bounds_ms(conn: &rusqlite::Connection, day: &str) -> Result<(i64, i64), StatsError> {
    Ok(conn.query_row(
        "SELECT CAST(strftime('%s', ?1) AS INTEGER) * 1000,
                CAST(strftime('%s', ?1, '+1 day') AS INTEGER) * 1000",
        params![day],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// The rows (aliased by `alias`, `""` or `"r."`) inside the day whose bounds
/// are bound at `?{first}` and `?{first + 1}`, for the tenants in the JSON
/// array bound at `?{first + 2}`.
///
/// The tenant list carries no filtering of its own: it gives the planner the
/// leading column of the `(tenant, time_ms)` index, so each tenant's day is a
/// range seek. It used to be `tenant IN (SELECT DISTINCT tenant FROM t)`,
/// which read the whole index to learn a handful of names — for every
/// statement of every day. [`tenant_list`] learns them with one seek each.
fn on_day(alias: &str, first: usize) -> String {
    format!(
        "{alias}tenant IN (SELECT value FROM json_each(?{list})) \
         AND {alias}time_ms >= ?{first} AND {alias}time_ms < ?{next}",
        next = first + 1,
        list = first + 2
    )
}

const DAY: i64 = 86_400_000;

/// The event tables a maintenance pass archives; each has a `(tenant,
/// time_ms)` index.
pub(crate) const EVENT_TABLES: [&str; 3] =
    ["optimization_events", "retrieval_events", "proxy_requests"];

/// Every tenant with a row in any of `tables`, in order.
///
/// One seek per tenant on each table's `(tenant, time_ms)` index — "the next
/// tenant after this one" — rather than a `DISTINCT` over every index entry.
pub(crate) fn tenant_list(
    conn: &rusqlite::Connection,
    tables: &[&str],
) -> Result<Vec<String>, StatsError> {
    let mut all = BTreeSet::new();
    for table in tables {
        let mut first = conn.prepare_cached(&format!(
            "SELECT tenant FROM {table} ORDER BY tenant LIMIT 1"
        ))?;
        let mut next = conn.prepare_cached(&format!(
            "SELECT tenant FROM {table} WHERE tenant > ?1 ORDER BY tenant LIMIT 1"
        ))?;
        let mut current: Option<String> = first.query_row([], |r| r.get(0)).optional()?;
        while let Some(tenant) = current {
            current = next.query_row([&tenant], |r| r.get(0)).optional()?;
            all.insert(tenant);
        }
    }
    Ok(all.into_iter().collect())
}

/// [`tenant_list`] as the JSON array the statements here bind.
fn tenants_json(conn: &rusqlite::Connection, tables: &[&str]) -> Result<String, StatsError> {
    Ok(serde_json::to_string(&tenant_list(conn, tables)?)?)
}

/// The `(tenant, UTC midnight)` pairs before `cutoff` that have a row in any
/// of `tables`: at most `per_tenant` days for each tenant of each table, the
/// earliest first.
///
/// Each day costs one seek: the first row at or after the cursor, which then
/// jumps to the next midnight. So the work follows the number of distinct
/// tenant-days found, not the number of rows before the cutoff. Capped at
/// `n`, the result always holds the `n` earliest days overall, because each
/// of those is among the `n` earliest of some tenant.
pub(crate) fn days_before(
    conn: &rusqlite::Connection,
    tables: &[&str],
    tenants: &[String],
    cutoff: i64,
    per_tenant: usize,
) -> Result<BTreeSet<(String, i64)>, StatsError> {
    let mut found = BTreeSet::new();
    for table in tables {
        let mut seek = conn.prepare_cached(&format!(
            "SELECT time_ms FROM {table} WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
             ORDER BY time_ms LIMIT 1"
        ))?;
        for tenant in tenants {
            let mut cursor = i64::MIN;
            for _ in 0..per_tenant {
                let Some(time) = seek
                    .query_row(params![tenant, cursor, cutoff], |r| r.get::<_, i64>(0))
                    .optional()?
                else {
                    break;
                };
                let day = time.div_euclid(DAY) * DAY;
                found.insert((tenant.clone(), day));
                match day.checked_add(DAY) {
                    Some(next) => cursor = next,
                    None => break,
                }
            }
        }
    }
    Ok(found)
}

/// `YYYY-MM-DD` of the UTC midnight `day_ms`.
fn day_name(conn: &rusqlite::Connection, day_ms: i64) -> Result<String, StatsError> {
    Ok(conn.query_row(
        "SELECT date(?1 / 1000, 'unixepoch')",
        params![day_ms],
        |row| row.get(0),
    )?)
}

pub(crate) fn prune_on(
    conn: &rusqlite::Connection,
    older_than_ms: i64,
) -> Result<PruneCounts, StatsError> {
    crate::history::archive_before(conn, older_than_ms)?;
    // Per tenant, so each delete is a range on the `(tenant, time_ms)` index.
    // `WHERE time_ms < ?` alone has no index to use and read every row of the
    // table, the retained ones included, to find the day leaving it.
    let tenants = serde_json::to_string(&tenant_list(
        conn,
        &[
            "optimization_events",
            "retrieval_events",
            "protected_ref_events",
            "proxy_requests",
        ],
    )?)?;
    let delete = |table: &str| -> Result<usize, StatsError> {
        Ok(conn.execute(
            &format!(
                "DELETE FROM {table}
                  WHERE tenant IN (SELECT value FROM json_each(?2)) AND time_ms < ?1"
            ),
            params![older_than_ms, tenants],
        )?)
    };
    let proxy_requests = delete("proxy_requests")?;
    let optimization_events = delete_compressions(conn, || delete("optimization_events"))?;
    if older_than_ms.rem_euclid(DAY) != 0 && optimization_events > 0 {
        crate::history::forget_removed(conn, Some(older_than_ms.div_euclid(DAY) * DAY), None)?;
    }
    let counts = PruneCounts {
        optimization_events,
        retrieval_events: delete("retrieval_events")?,
        protected_ref_events: delete("protected_ref_events")?,
        proxy_requests,
        store_samples: conn.execute(
            "DELETE FROM store_samples WHERE time_ms < ?1",
            params![older_than_ms],
        )?,
    };
    conn.execute("DELETE FROM request_context WHERE time_ms<?1 AND NOT EXISTS(SELECT 1 FROM optimization_events o WHERE o.tenant=request_context.tenant AND o.request_id=request_context.request_id) AND NOT EXISTS(SELECT 1 FROM proxy_requests p WHERE p.tenant=request_context.tenant AND p.request_id=request_context.request_id) AND NOT EXISTS(SELECT 1 FROM retrieval_events r WHERE r.tenant=request_context.tenant AND r.request_id=request_context.request_id)",[older_than_ms])?;
    Ok(counts)
}

// The child column is unindexed. Check once under the write lock already
// acquired by the proxy DELETE. Imported links require normal FK enforcement.
// SQLite's db_config (unlike PRAGMA) can scope the change inside a transaction.
pub(crate) fn delete_compressions(
    conn: &rusqlite::Connection,
    delete: impl FnOnce() -> Result<usize, StatsError>,
) -> Result<usize, StatsError> {
    use rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY as FK;
    if conn.is_autocommit()
        || conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM proxy_requests WHERE compression_event_id IS NOT NULL)",
            [],
            |row| row.get::<_, bool>(0),
        )?
    {
        return delete();
    }
    struct Restore<'a>(&'a rusqlite::Connection);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let _ = self.0.set_db_config(FK, true);
        }
    }
    conn.set_db_config(FK, false)?;
    let guard = Restore(conn);
    let result = delete();
    conn.set_db_config(FK, true)?;
    std::mem::forget(guard);
    result
}
