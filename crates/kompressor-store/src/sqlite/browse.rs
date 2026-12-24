//! [`RefBrowse`](crate::RefBrowse): lists, counts and inspections.

use kompressor_engine::refs::RefId;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use super::{
    SQL_BROWSE_COLUMNS, SQL_CENSUS, SQL_DELETE_ONE, SQL_INSPECT, SqliteRefStore, clamp_i64,
};
use crate::browse::{
    BrowseOrder, BrowsePage, BrowseQuery, MAX_CENSUS_ENTRIES, RefBrowse, RefCensus, RefCensusEntry,
    RefDetail, RefSummary,
};
use crate::types::{RefRecord, StoreError, StoreStats, Tenant};

/// A `WHERE` clause and the values it binds, built one filter at a time.
pub(super) struct Filter {
    clause: String,
    values: Vec<Value>,
}

impl Filter {
    pub(super) fn new(tenant: &Tenant) -> Filter {
        Filter {
            clause: "tenant = ?1".to_owned(),
            values: vec![Value::Text(tenant.0.clone())],
        }
    }

    /// Append `condition`, which numbers its placeholders from the index it
    /// is handed, and the values they bind in that order.
    fn and(&mut self, condition: impl FnOnce(usize) -> String, values: Vec<Value>) {
        let next = self.values.len() + 1;
        self.clause.push_str(" AND ");
        self.clause.push_str(&condition(next));
        self.values.extend(values);
    }

    pub(super) fn live(&mut self, now: i64) {
        self.and(
            |n| {
                format!("last_accessed + ttl_seconds >= ?{n} AND created_at + max_lifetime >= ?{n}")
            },
            vec![Value::Integer(now)],
        );
    }
}

impl RefBrowse for SqliteRefStore {
    fn census(&self, tenant: &Tenant) -> Result<RefCensus, StoreError> {
        let conn = self.reader();
        let now = self.clock.now();
        let mut stmt = conn.prepare_cached(SQL_CENSUS)?;
        let mut entries = stmt
            .query_map(
                params![tenant.as_str(), (MAX_CENSUS_ENTRIES + 1) as i64],
                |row| {
                    let created = row.get::<_, i64>(3)?.max(0) as u64;
                    let accessed = row.get::<_, i64>(4)?.max(0) as u64;
                    let ttl = row.get::<_, i64>(5)?.max(0) as u64;
                    let lifetime = row.get::<_, i64>(6)?.max(0) as u64;
                    let expires_at = accessed
                        .saturating_add(ttl)
                        .min(created.saturating_add(lifetime));
                    Ok(RefCensusEntry {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        bytes: row.get::<_, i64>(2)?.max(0) as u64,
                        created_at: created,
                        last_accessed: accessed,
                        expires_at,
                        expired: expires_at < now,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let truncated = entries.len() > MAX_CENSUS_ENTRIES;
        entries.truncate(MAX_CENSUS_ENTRIES);
        Ok(RefCensus { entries, truncated })
    }

    fn browse(&self, tenant: &Tenant, query: &BrowseQuery) -> Result<BrowsePage, StoreError> {
        let conn = self.reader();
        // One read snapshot for the facets, the count and the page. Read as
        // three autocommit statements, an eviction or a sweep committed
        // between them could leave a total that disagrees with the facets or
        // a page past the end of the count. Dropped, it rolls back: nothing
        // here writes.
        let _snapshot = conn.unchecked_transaction()?;
        let now = clamp_i64(self.clock.now());
        let mut scope = Filter::new(tenant);
        if !query.include_expired {
            scope.live(now);
        }

        let filter = narrow(&scope, query);
        let narrowed = filter.clause != scope.clause;

        let kinds = {
            let mut stmt = conn.prepare(&format!(
                "SELECT kind, count(*) FROM refs WHERE {} GROUP BY kind ORDER BY kind",
                scope.clause
            ))?;
            let rows = stmt.query_map(params_from_iter(scope.values.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?.max(0) as u64,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        // Unfiltered, the facets already partition exactly the rows a count
        // would read again; only a narrowed listing needs its own count.
        let total: i64 = if narrowed {
            conn.query_row(
                &format!("SELECT count(*) FROM refs WHERE {}", filter.clause),
                params_from_iter(filter.values.iter()),
                |row| row.get(0),
            )?
        } else {
            kinds.iter().map(|(_, n)| *n as i64).sum()
        };

        let entries = read_page(&conn, query, filter, now)?;
        Ok(BrowsePage {
            total: total.max(0) as u64,
            entries,
            kinds,
        })
    }

    fn inspect(&self, tenant: &Tenant, id: &RefId) -> Result<Option<RefDetail>, StoreError> {
        let conn = self.reader();
        let now = self.clock.now();
        let mut stmt = conn.prepare_cached(SQL_INSPECT)?;
        let row = stmt
            .query_row(params![tenant.as_str(), id.body()], |row| {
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
            .optional()?;
        let Some((fragment, kind, request_id, created, accessed, ttl, lifetime)) = row else {
            return Ok(None);
        };
        // Lossy rather than `CorruptRow`: the operator looking at a damaged
        // row is the one person who should still be able to see it.
        let fragment = match String::from_utf8(fragment) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        };
        Ok(Some(RefDetail::new(
            RefRecord {
                id: *id,
                fragment,
                kind,
                request_id,
                created_at: created.max(0) as u64,
                last_accessed: accessed.max(0) as u64,
                ttl_seconds: ttl.max(0) as u64,
            },
            lifetime.max(0) as u64,
            now,
        )))
    }

    fn remove(&self, tenant: &Tenant, ids: &[RefId]) -> Result<usize, StoreError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut removed = 0;
        let mut freed: i64 = 0;
        {
            let mut stmt = tx.prepare_cached(SQL_DELETE_ONE)?;
            for id in ids {
                if let Some(bytes) = stmt
                    .query_row(params![tenant.as_str(), id.body()], |row| {
                        row.get::<_, i64>(0)
                    })
                    .optional()?
                {
                    removed += 1;
                    freed += bytes.max(0);
                }
            }
        }
        tx.commit()?;
        self.release(freed);
        Ok(removed)
    }
}

/// `scope` with everything else `query` asks for.
fn narrow(scope: &Filter, query: &BrowseQuery) -> Filter {
    let mut filter = Filter {
        clause: scope.clause.clone(),
        values: scope.values.clone(),
    };
    if let Some(kind) = &query.kind {
        filter.and(|n| format!("kind = ?{n}"), vec![Value::Text(kind.clone())]);
    }
    if let Some(request_id) = &query.request_id {
        filter.and(
            |n| format!("request_id = ?{n}"),
            vec![Value::Text(request_id.clone())],
        );
    }
    if let Some(id) = query.exact_handle() {
        filter.and(
            |n| format!("ref = ?{n}"),
            vec![Value::Text(id.body().to_owned())],
        );
    } else if let Some(needle) = query.needle() {
        // `lower()` folds ASCII only, which is what the memory backend's
        // matcher does too. A handle that cannot match passes `NULL`, and
        // `instr` of `NULL` is never positive.
        let handle = query.handle_needle().map_or(Value::Null, Value::Text);
        filter.and(
            |n| {
                format!(
                    "(instr(lower(CAST(fragment AS TEXT)), ?{n}) > 0 \
                          OR instr(lower(ref), ?{h}) > 0 \
                          OR instr(lower(coalesce(request_id, '')), ?{n}) > 0)",
                    h = n + 1
                )
            },
            vec![Value::Text(needle), handle],
        );
    }
    filter
}

/// The page of `filter` that `query` asks for, with previews.
fn read_page(
    conn: &Connection,
    query: &BrowseQuery,
    filter: Filter,
    now: i64,
) -> Result<Vec<RefSummary>, StoreError> {
    // Every order ends on the handle, as eviction does, so a page boundary
    // inside a batch written in one second is stable across requests.
    let order = match query.order {
        BrowseOrder::Newest => "created_at DESC, ref ASC",
        BrowseOrder::Oldest => "created_at ASC, ref ASC",
        BrowseOrder::RecentlyUsed => "last_accessed DESC, ref ASC",
        BrowseOrder::Largest => "bytes DESC, ref ASC",
        BrowseOrder::ExpiringSoon => {
            "min(last_accessed + ttl_seconds, created_at + max_lifetime) ASC, ref ASC"
        }
    };

    let chars = query.preview_limit();

    let mut values = filter.values;
    let mut bind = |value: Value| {
        values.push(value);
        values.len()
    };
    let needle = query.text_needle();
    let (head, start) = match &needle {
        // A window around the first match. Over TEXT, `instr` and `substr`
        // count characters, and `lower()` folds ASCII only, which keeps
        // the folded copy's positions the original's. No match in the
        // text — the hit was the handle or the request — starts at 1.
        Some(needle) => {
            let n = bind(Value::Text(needle.clone()));
            let lead = bind(Value::Integer(crate::browse::lead_in(chars) as i64));
            // One character more than shown, so a cut is detectable.
            let take = bind(Value::Integer(chars as i64 + 1));
            let at = format!("instr(lower(CAST(fragment AS TEXT)), ?{n})");
            (
                format!(
                    "CAST(substr(CAST(fragment AS TEXT), max(1, {at} - ?{lead}), ?{take}) AS BLOB)"
                ),
                format!("max(0, {at} - 1 - ?{lead})"),
            )
        }
        // Four bytes a character is the most UTF-8 can spend, so this
        // byte prefix always holds `chars` characters when there are any.
        None => {
            let take = bind(Value::Integer(chars.saturating_mul(4) as i64));
            (format!("substr(fragment, 1, ?{take})"), "0".to_owned())
        }
    };
    let limit = bind(Value::Integer(query.page_limit() as i64));
    let offset = bind(Value::Integer(query.offset.min(i64::MAX as usize) as i64));
    // The page's keys first, then its previews. Selected and previewed in
    // one statement, every matching row's preview was computed and carried
    // through the sort — the offset rows and everything past the page
    // included — though only the page's are shown. The outer query sorts
    // again because a join does not keep the inner order; it is the page
    // only.
    let sql = format!(
        "SELECT {} FROM (SELECT tenant AS page_tenant, ref AS page_ref FROM refs WHERE {} \
             ORDER BY {order} LIMIT ?{limit} OFFSET ?{offset}) AS page \
             JOIN refs ON refs.tenant = page.page_tenant AND refs.ref = page.page_ref \
             ORDER BY {order}",
        SQL_BROWSE_COLUMNS
            .replace("{head}", &head)
            .replace("{start}", &start),
        filter.clause,
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, i64>(9)?,
        ))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (handle, head, start, bytes, kind, request_id, created, accessed, ttl, lifetime) = row?;
        // A row whose handle does not parse was not written by this engine;
        // listing it would offer a handle nothing can open.
        let Some(id) = RefId::parse(&handle) else {
            continue;
        };
        let bytes = bytes.max(0) as u64;
        let head = utf8_prefix(&head);
        let (preview, cut) = crate::browse::preview(&head, chars);
        let detail = RefDetail::new(
            RefRecord {
                id,
                fragment: String::new(),
                kind,
                request_id,
                created_at: created.max(0) as u64,
                last_accessed: accessed.max(0) as u64,
                ttl_seconds: ttl.max(0) as u64,
            },
            lifetime.max(0) as u64,
            now.max(0) as u64,
        );
        entries.push(RefSummary {
            id,
            kind: detail.record.kind,
            request_id: detail.record.request_id,
            bytes,
            created_at: detail.record.created_at,
            last_accessed: detail.record.last_accessed,
            ttl_seconds: detail.record.ttl_seconds,
            max_lifetime_seconds: detail.max_lifetime_seconds,
            expires_at: detail.expires_at,
            expired: detail.expired,
            // A match window read one character past what it shows; a
            // prefix read a byte count, which the fragment may outrun.
            truncated: cut || (needle.is_none() && (head.len() as u64) < bytes),
            preview_start: start.max(0) as u64,
            preview,
        });
    }
    Ok(entries)
}

/// The longest valid UTF-8 prefix of `bytes`. A byte-counted `substr` can end
/// inside a character; the partial character is dropped, never repaired.
fn utf8_prefix(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(error) if error.valid_up_to() > 0 || error.error_len().is_none() => {
            String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned()
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

pub(super) fn into_stats((refs, bytes, oldest): (i64, i64, Option<i64>)) -> StoreStats {
    StoreStats {
        live_refs: refs.max(0) as u64,
        live_bytes: bytes.max(0) as u64,
        oldest_created_at: oldest.map(|v| v.max(0) as u64),
    }
}
