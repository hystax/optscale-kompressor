//! What each kind of payload gives back.

use std::collections::{BTreeMap, HashMap};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::MAX_ROWS;
use crate::{StatsError, StatsReader};

// --------------------------------------------------------------- ref store

/// One ref-store entry's bookkeeping, as the caller read it from the store.
/// Times are in seconds, as the store keeps them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRef {
    /// The handle, with or without the `k_` marker prefix.
    pub id: String,
    pub kind: String,
    pub bytes: u64,
    pub created_at: u64,
    pub last_accessed: u64,
    pub expires_at: u64,
    pub expired: bool,
}

/// A handle without its `k_` marker, the form the ref store keys on.
fn handle_body(handle: &str) -> &str {
    handle.strip_prefix("k_").unwrap_or(handle)
}

/// What retrieval asked of one handle in the window.
#[derive(Clone, Debug, Default)]
pub(super) struct Asked {
    pub(super) asks: u64,
    pub(super) hits: u64,
    pub(super) expired: u64,
    returned: i64,
    pub(super) first_ms: i64,
}

impl StatsReader {
    pub(super) fn asked_refs(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<HashMap<String, Asked>, StatsError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ref, COUNT(*), SUM(found), SUM(expired),
                    SUM(CASE WHEN found = 1 AND withheld = 0 THEN returned_tokens ELSE 0 END),
                    MIN(time_ms)
             FROM retrieval_events
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
             GROUP BY ref",
        )?;
        let rows = stmt.query_map(params![tenant, from_ms, to_ms], |row| {
            Ok((
                handle_body(&row.get::<_, String>(0)?).to_string(),
                Asked {
                    asks: row.get::<_, i64>(1)?.max(0) as u64,
                    hits: row.get::<_, i64>(2)?.max(0) as u64,
                    expired: row.get::<_, i64>(3)?.max(0) as u64,
                    returned: row.get(4)?,
                    first_ms: row.get(5)?,
                },
            ))
        })?;
        let mut out: HashMap<String, Asked> = HashMap::new();
        for row in rows {
            let (id, asked) = row?;
            // `k_x` and `x` are one handle.
            let entry = out.entry(id).or_insert(Asked {
                first_ms: asked.first_ms,
                ..Default::default()
            });
            entry.asks += asked.asks;
            entry.hits += asked.hits;
            entry.expired += asked.expired;
            entry.returned += asked.returned;
            entry.first_ms = entry.first_ms.min(asked.first_ms);
        }
        Ok(out)
    }
}

// ------------------------------------------------------------------- yield

/// What the engine removed from one content type.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TypeYield {
    pub content_type: String,
    /// Compressing runs with at least one message of this type.
    pub requests: u64,
    pub messages: u64,
    /// Tokens removed, each run's saving split across its types by message
    /// count. An estimate: the engine does not record tokens per type.
    pub saved_estimate: f64,
    /// Runs whose messages were all this type, and what they removed: the
    /// exact figure the estimate can be checked against.
    pub single_type_requests: u64,
    pub single_type_saved: i64,
}

/// What retrieval took back from one kind of fragment.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KindAskBack {
    pub kind: String,
    /// Entries of this kind stored during the window and still in the store.
    pub refs_stored: u64,
    pub bytes_stored: u64,
    /// Of those, entries asked for at least once in the window.
    pub refs_asked: u64,
    pub asked_share: Option<f64>,
    /// Every ask in the window for a handle of this kind.
    pub asks: u64,
    pub hits: u64,
    pub returned_tokens: i64,
    /// Median seconds from storing an entry to its first ask.
    pub median_first_ask_s: Option<i64>,
}

/// Compression yield by content type: what was removed and what came back.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct YieldReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub compressing_runs: u64,
    pub saved_gross: i64,
    pub retrieved_tokens: i64,
    pub types: Vec<TypeYield>,
    pub kinds: Vec<KindAskBack>,
    /// Asks for handles the store no longer holds, whose kind is unknown.
    pub unknown_kind: KindAskBack,
    pub truncated: bool,
    /// Whether the store census was cut short.
    pub store_truncated: bool,
}

impl StatsReader {
    /// Yield by content type for `tenant` over `[from_ms, to_ms)`, joined to
    /// `store`, the tenant's ref-store census.
    pub fn compression_yield(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        store: &[StoredRef],
        store_truncated: bool,
    ) -> Result<YieldReport, StatsError> {
        let _snapshot = self.conn.unchecked_transaction()?;
        let mut report = YieldReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            store_truncated,
            ..Default::default()
        };
        let mut types: BTreeMap<String, TypeYield> = BTreeMap::new();
        let mut stmt = self.conn.prepare_cached(
            "SELECT content_types, tokens_in - tokens_out
             FROM optimization_events
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
               AND messages_compressed > 0 AND coalesce(outcome, '') <> 'discarded'
             ORDER BY time_ms DESC, id DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![tenant, from_ms, to_ms, (MAX_ROWS + 1) as i64])?;
        while let Some(row) = rows.next()? {
            if report.compressing_runs as usize == MAX_ROWS {
                report.truncated = true;
                break;
            }
            report.compressing_runs += 1;
            let saved: i64 = row.get(1)?;
            report.saved_gross += saved;
            let counts: BTreeMap<String, i64> =
                serde_json::from_str(&row.get::<_, String>(0)?).unwrap_or_default();
            let counts: Vec<(String, i64)> = counts.into_iter().filter(|(_, n)| *n > 0).collect();
            let messages: i64 = counts.iter().map(|(_, n)| n).sum();
            let single = counts.len() == 1;
            for (name, n) in counts {
                let entry = types.entry(name.clone()).or_insert_with(|| TypeYield {
                    content_type: name,
                    ..Default::default()
                });
                entry.requests += 1;
                entry.messages += n as u64;
                entry.saved_estimate += saved as f64 * n as f64 / messages as f64;
                if single {
                    entry.single_type_requests += 1;
                    entry.single_type_saved += saved;
                }
            }
        }
        drop(rows);
        let mut types: Vec<TypeYield> = types.into_values().collect();
        types.sort_by(|a, b| {
            b.saved_estimate
                .total_cmp(&a.saved_estimate)
                .then(a.content_type.cmp(&b.content_type))
        });
        report.types = types;

        let asked = self.asked_refs(tenant, from_ms, to_ms)?;
        report.retrieved_tokens = asked.values().map(|a| a.returned).sum();
        let by_id: HashMap<&str, &StoredRef> =
            store.iter().map(|r| (handle_body(&r.id), r)).collect();
        let (from_s, to_s) = (from_ms.div_euclid(1_000), to_ms.div_euclid(1_000));
        let mut kinds: BTreeMap<String, (KindAskBack, Vec<i64>)> = BTreeMap::new();
        for entry in store {
            let created = entry.created_at as i64;
            if created < from_s || created >= to_s {
                continue;
            }
            let (kind, waits) = kinds.entry(entry.kind.clone()).or_default();
            kind.refs_stored += 1;
            kind.bytes_stored += entry.bytes;
            if let Some(ask) = asked.get(handle_body(&entry.id)) {
                kind.refs_asked += 1;
                waits.push((ask.first_ms.div_euclid(1_000) - created).max(0));
            }
        }
        for (id, ask) in &asked {
            let target = match by_id.get(id.as_str()) {
                Some(entry) => &mut kinds.entry(entry.kind.clone()).or_default().0,
                None => {
                    // A purged handle has no stored entry to count it under
                    // `refs_asked` above, so it is counted here.
                    report.unknown_kind.refs_asked += 1;
                    &mut report.unknown_kind
                }
            };
            target.asks += ask.asks;
            target.hits += ask.hits;
            target.returned_tokens += ask.returned;
        }
        report.unknown_kind.kind = "unknown".into();
        let mut kinds: Vec<KindAskBack> = kinds
            .into_iter()
            .map(|(name, (mut kind, mut waits))| {
                kind.kind = name;
                kind.asked_share = (kind.refs_stored > 0)
                    .then_some(kind.refs_asked as f64 / kind.refs_stored as f64);
                waits.sort_unstable();
                kind.median_first_ask_s = waits.get(waits.len().saturating_sub(1) / 2).copied();
                kind
            })
            .collect();
        kinds.sort_by(|a, b| {
            b.returned_tokens
                .cmp(&a.returned_tokens)
                .then(b.refs_stored.cmp(&a.refs_stored))
                .then(a.kind.cmp(&b.kind))
        });
        report.kinds = kinds;
        Ok(report)
    }
}
