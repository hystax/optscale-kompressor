//! What the fragment store holds.

use std::collections::BTreeMap;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::yield_::StoredRef;
use crate::{StatsError, StatsReader};

// ------------------------------------------------------------ store health

/// Entries of one kind in the store now.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KindHeld {
    pub kind: String,
    pub refs: u64,
    pub bytes: u64,
    pub expired: u64,
    /// Live entries never read since they were stored.
    pub never_read: u64,
}

/// Live entries by how old they are, or how soon they expire.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgeBucket {
    pub label: String,
    pub upto_s: Option<u64>,
    pub refs: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StorePoint {
    pub time_ms: i64,
    pub live_refs: u64,
    pub live_bytes: u64,
}

/// What the ref store holds and how retrieval is faring against it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoreHealth {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub now_s: u64,
    pub live_refs: u64,
    pub live_bytes: u64,
    /// Entries past their window that no sweep has removed yet.
    pub expired_refs: u64,
    pub expired_bytes: u64,
    pub never_read_share: Option<f64>,
    pub by_kind: Vec<KindHeld>,
    pub age: Vec<AgeBucket>,
    pub expiring: Vec<AgeBucket>,
    /// The whole store's size over the window, every tenant together: the
    /// sampler does not split by tenant.
    pub samples: Vec<StorePoint>,
    /// Handles the engine minted in the window, and their bytes.
    pub minted_refs: u64,
    pub minted_bytes: u64,
    /// Distinct handles retrieval asked for in the window.
    pub asked_refs: u64,
    pub asked_share: Option<f64>,
    pub asks: u64,
    pub hits: u64,
    /// Asks that found the entry past its window.
    pub expired_asks: u64,
    /// Asks for a handle the store never had or had already dropped.
    pub missing_asks: u64,
    /// Asks refused by policy rather than by the store.
    pub withheld_asks: u64,
    pub store_truncated: bool,
}

/// Age buckets, in seconds.
pub const AGE_BUCKETS: &[(&str, u64)] = &[
    ("<5m", 300),
    ("5-30m", 1_800),
    ("30m-2h", 7_200),
    ("2-6h", 21_600),
    ("6-24h", 86_400),
    (">1d", u64::MAX),
];
/// Time-to-expiry buckets, in seconds.
pub const EXPIRY_BUCKETS: &[(&str, u64)] = &[
    ("<5m", 300),
    ("5-30m", 1_800),
    ("30m-2h", 7_200),
    (">2h", u64::MAX),
];
/// The most store-size samples drawn; more are thinned evenly.
pub const MAX_SAMPLES: usize = 240;

fn age_buckets(spec: &[(&str, u64)]) -> Vec<AgeBucket> {
    spec.iter()
        .map(|(label, upto)| AgeBucket {
            label: label.to_string(),
            upto_s: (*upto != u64::MAX).then_some(*upto),
            ..Default::default()
        })
        .collect()
}

fn file(buckets: &mut [AgeBucket], seconds: u64, bytes: u64) {
    if let Some(bucket) = buckets
        .iter_mut()
        .find(|b| b.upto_s.is_none_or(|upto| seconds < upto))
    {
        bucket.refs += 1;
        bucket.bytes += bytes;
    }
}

impl StatsReader {
    /// The ref store's health for `tenant`: `store` is its census, taken at
    /// `now_s`; retrieval and minting are read over `[from_ms, to_ms)`.
    pub fn store_health(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        store: &[StoredRef],
        store_truncated: bool,
        now_s: u64,
    ) -> Result<StoreHealth, StatsError> {
        let _snapshot = self.conn.unchecked_transaction()?;
        let mut report = StoreHealth {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            now_s,
            age: age_buckets(AGE_BUCKETS),
            expiring: age_buckets(EXPIRY_BUCKETS),
            store_truncated,
            ..Default::default()
        };
        let mut kinds: BTreeMap<String, KindHeld> = BTreeMap::new();
        let mut never_read = 0u64;
        for entry in store {
            let kind = kinds.entry(entry.kind.clone()).or_insert_with(|| KindHeld {
                kind: entry.kind.clone(),
                ..Default::default()
            });
            kind.refs += 1;
            kind.bytes += entry.bytes;
            if entry.expired {
                kind.expired += 1;
                report.expired_refs += 1;
                report.expired_bytes += entry.bytes;
                continue;
            }
            report.live_refs += 1;
            report.live_bytes += entry.bytes;
            if entry.last_accessed <= entry.created_at {
                kind.never_read += 1;
                never_read += 1;
            }
            file(
                &mut report.age,
                now_s.saturating_sub(entry.created_at),
                entry.bytes,
            );
            file(
                &mut report.expiring,
                entry.expires_at.saturating_sub(now_s),
                entry.bytes,
            );
        }
        report.never_read_share =
            (report.live_refs > 0).then_some(never_read as f64 / report.live_refs as f64);
        let mut by_kind: Vec<KindHeld> = kinds.into_values().collect();
        by_kind.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.kind.cmp(&b.kind)));
        report.by_kind = by_kind;

        let mut stmt = self.conn.prepare_cached(
            "SELECT time_ms, live_refs, live_bytes FROM store_samples
             WHERE time_ms >= ?1 AND time_ms < ?2 ORDER BY time_ms",
        )?;
        let samples: Vec<StorePoint> = stmt
            .query_map(params![from_ms, to_ms], |row| {
                Ok(StorePoint {
                    time_ms: row.get(0)?,
                    live_refs: row.get::<_, i64>(1)?.max(0) as u64,
                    live_bytes: row.get::<_, i64>(2)?.max(0) as u64,
                })
            })?
            .collect::<Result<_, _>>()?;
        let stride = samples.len().div_ceil(MAX_SAMPLES).max(1);
        let last = samples.len().saturating_sub(1);
        report.samples = samples
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % stride == 0 || *i == last)
            .map(|(_, point)| point)
            .collect();

        let (minted, minted_bytes): (i64, i64) = self.conn.query_row(
            "SELECT coalesce(SUM(refs_emitted), 0), coalesce(SUM(ref_bytes_emitted), 0)
             FROM optimization_events WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3",
            params![tenant, from_ms, to_ms],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        report.minted_refs = minted.max(0) as u64;
        report.minted_bytes = minted_bytes.max(0) as u64;
        let (asks, hits, expired, withheld): (i64, i64, i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), coalesce(SUM(found), 0), coalesce(SUM(expired), 0),
                    coalesce(SUM(withheld), 0)
             FROM retrieval_events WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3",
            params![tenant, from_ms, to_ms],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        report.asks = asks.max(0) as u64;
        report.hits = hits.max(0) as u64;
        report.expired_asks = expired.max(0) as u64;
        report.withheld_asks = withheld.max(0) as u64;
        // A withheld ask is filed as not found; it is not a missing entry.
        report.missing_asks = report
            .asks
            .saturating_sub(report.hits)
            .saturating_sub(report.expired_asks)
            .saturating_sub(report.withheld_asks);
        report.asked_refs = self.asked_refs(tenant, from_ms, to_ms)?.len() as u64;
        report.asked_share = (report.minted_refs > 0)
            .then(|| (report.asked_refs as f64 / report.minted_refs as f64).min(1.0));
        Ok(report)
    }
}
