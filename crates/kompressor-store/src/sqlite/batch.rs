//! Bounded statements for a single request. Each caller holds one transaction
//! across all chunks. Only placeholder counts enter the SQL, never user data.

use std::collections::HashMap;
use std::sync::OnceLock;

use kompressor_engine::refs::RefId;
use rusqlite::{Connection, params};

use super::{SQL_RETAINED, SQL_TOUCH, SQL_UPSERT, clamp_i64};
use crate::types::{PutMeta, StoreError, Tenant};

// Cap both placeholder count and the volume of bound blobs. A single
// oversized fragment gets a statement of its own.
const ROWS: usize = 64;
const BLOB_BUDGET: usize = 512 * 1024;

struct Statements {
    sizes: String,
    upsert: String,
    verify: String,
    touch: String,
}

fn statements(n: usize) -> &'static Statements {
    static SQL: [OnceLock<Statements>; ROWS] = [const { OnceLock::new() }; ROWS];
    SQL[n - 1].get_or_init(|| {
        let ids = std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",");
        let incoming = (0..n)
            .map(|i| format!("({i},?{},?{})", 3 + 2 * i, 4 + 2 * i))
            .collect::<Vec<_>>()
            .join(",");
        // The first row uses SQL_UPSERT's ten parameters. Following rows
        // share tenant and metadata and bind only id, blob and byte count.
        let extra = ",(?1,?,?,?,?5,?6,?7,?8,?9,?10)".repeat(n - 1);
        Statements {
            sizes: format!(
                "SELECT coalesce(sum(max(bytes,0)),0) FROM refs WHERE tenant=?1 AND ref IN ({ids})"
            ),
            upsert: SQL_UPSERT.replace("ON CONFLICT", &format!("{extra} ON CONFLICT")) + ", ref",
            verify: format!(
                "WITH wanted(pos,id,len) AS (VALUES {incoming})
                SELECT min(pos) FROM wanted WHERE NOT EXISTS (
                    SELECT 1 FROM refs WHERE tenant=?1 AND ref=wanted.id
                    AND length(fragment)=wanted.len AND last_accessed+ttl_seconds>=?2
                    AND created_at+max_lifetime>=?2)"
            ),
            touch: format!(
                "UPDATE refs SET last_accessed=max(last_accessed,?2)
                WHERE tenant=?1 AND ref IN ({ids}) AND last_accessed+ttl_seconds>=?2
                AND created_at+max_lifetime>=?2"
            ),
        }
    })
}

pub(super) fn put(
    tx: &Connection,
    tenant: &Tenant,
    mut refs: &[(RefId, String)],
    meta: &PutMeta,
    now: i64,
    created: &mut Vec<u64>,
) -> Result<i64, StoreError> {
    let mut delta = 0;
    // RETURNING has no order guarantee. Map each row back to its input
    // position, starting a fresh statement on a duplicate to preserve order.
    let mut positions = HashMap::with_capacity(refs.len().min(ROWS));
    while !refs.is_empty() {
        positions.clear();
        let mut bytes = 0;
        for (id, text) in refs.iter().take(ROWS) {
            if positions.contains_key(id.body())
                || (!positions.is_empty() && bytes + text.len() > BLOB_BUDGET)
            {
                break;
            }
            positions.insert(id.body(), created.len() + positions.len());
            bytes += text.len();
        }
        let (chunk, rest) = refs.split_at(positions.len());
        refs = rest;
        let sql = statements(chunk.len());
        let mut sizes = tx.prepare_cached(&sql.sizes)?;
        sizes.raw_bind_parameter(1, tenant.as_str())?;
        let mut stmt = tx.prepare_cached(&sql.upsert)?;
        stmt.raw_bind_parameter(1, tenant.as_str())?;
        stmt.raw_bind_parameter(5, meta.kind.as_str())?;
        stmt.raw_bind_parameter(6, meta.request_id.as_deref())?;
        stmt.raw_bind_parameter(7, now)?;
        stmt.raw_bind_parameter(8, now)?;
        stmt.raw_bind_parameter(9, clamp_i64(meta.ttl_seconds))?;
        stmt.raw_bind_parameter(10, clamp_i64(meta.max_lifetime_seconds))?;
        for (i, (id, text)) in chunk.iter().enumerate() {
            sizes.raw_bind_parameter(i + 2, id.body())?;
            let at = if i == 0 { 2 } else { 11 + (i - 1) * 3 };
            stmt.raw_bind_parameter(at, id.body())?;
            stmt.raw_bind_parameter(at + 1, text.as_bytes())?;
            stmt.raw_bind_parameter(at + 2, text.len() as i64)?;
        }
        let previous: i64 = sizes
            .raw_query()
            .next()?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?
            .get(0)?;
        delta += bytes as i64 - previous;
        created.resize(created.len() + chunk.len(), 0);
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next()? {
            let id = row
                .get_ref(1)?
                .as_str()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let pos = positions.remove(id).ok_or(rusqlite::Error::InvalidQuery)?;
            created[pos] = row.get::<_, i64>(0)?.max(0) as u64;
        }
        if !positions.is_empty() {
            return Err(rusqlite::Error::QueryReturnedNoRows.into());
        }
    }
    Ok(delta)
}

pub(super) fn verify(
    tx: &Connection,
    tenant: &Tenant,
    refs: &[(RefId, String)],
    now: i64,
) -> Result<Option<RefId>, StoreError> {
    if let [(id, text)] = refs {
        if !tx.prepare_cached(SQL_RETAINED)?.exists(params![
            tenant.as_str(),
            id.body(),
            text.len() as i64,
            now
        ])? {
            return Ok(Some(*id));
        }
        return Ok(None);
    }
    for chunk in refs.chunks(ROWS) {
        let mut stmt = tx.prepare_cached(&statements(chunk.len()).verify)?;
        stmt.raw_bind_parameter(1, tenant.as_str())?;
        stmt.raw_bind_parameter(2, now)?;
        for (i, (id, text)) in chunk.iter().enumerate() {
            stmt.raw_bind_parameter(3 + 2 * i, id.body())?;
            stmt.raw_bind_parameter(4 + 2 * i, text.len() as i64)?;
        }
        let missing: Option<i64> = stmt
            .raw_query()
            .next()?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?
            .get(0)?;
        if let Some(i) = missing {
            return Ok(Some(chunk[i as usize].0));
        }
    }
    Ok(None)
}

pub(super) fn touch(
    tx: &Connection,
    tenant: &Tenant,
    ids: &[RefId],
    now: i64,
) -> Result<usize, StoreError> {
    if let [id] = ids {
        return Ok(tx.prepare_cached(SQL_TOUCH)?.execute(params![
            tenant.as_str(),
            id.body(),
            now
        ])?);
    }
    let mut total = 0;
    for chunk in ids.chunks(ROWS) {
        // IN collapses repeated keys. The API counts each occurrence.
        if chunk.iter().collect::<std::collections::HashSet<_>>().len() != chunk.len() {
            let mut stmt = tx.prepare_cached(SQL_TOUCH)?;
            for id in chunk {
                total += stmt.execute(params![tenant.as_str(), id.body(), now])?;
            }
            continue;
        }
        let mut stmt = tx.prepare_cached(&statements(chunk.len()).touch)?;
        stmt.raw_bind_parameter(1, tenant.as_str())?;
        stmt.raw_bind_parameter(2, now)?;
        for (i, id) in chunk.iter().enumerate() {
            stmt.raw_bind_parameter(i + 3, id.body())?;
        }
        total += stmt.raw_execute()?;
    }
    Ok(total)
}
