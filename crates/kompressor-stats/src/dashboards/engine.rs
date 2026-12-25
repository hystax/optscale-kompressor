//! What the engine cost and what it did.

use std::collections::BTreeMap;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::MAX_ROWS;
use crate::live::{Latency, bucket_for, percentiles};
use crate::{StatsError, StatsReader};

/// Slowest engine runs listed.
pub const MAX_SLOWEST: usize = 20;

// ------------------------------------------------------------------ engine

/// Engine runs grouped one way.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EngineGroup {
    pub name: String,
    pub runs: u64,
    pub tokens_in: i64,
    pub saved: i64,
    pub total_ms: f64,
    pub latency: Latency,
    /// Engine milliseconds per thousand tokens in.
    pub ms_per_1k_tokens: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EnginePoint {
    pub bucket_ms: i64,
    pub runs: u64,
    pub total_ms: f64,
    pub p95_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SlowRun {
    pub time_ms: i64,
    pub request_id: String,
    pub surface: String,
    pub engine_ms: f64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub messages: i64,
    /// The content type with the most messages in the run.
    pub content_type: String,
    pub outcome: Option<String>,
}

/// Where the compression engine spends its time.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EngineReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket_ms: i64,
    pub runs: u64,
    pub truncated: bool,
    pub total_ms: f64,
    pub latency: Latency,
    pub by_type: Vec<EngineGroup>,
    pub by_size: Vec<EngineGroup>,
    pub by_outcome: Vec<EngineGroup>,
    pub by_surface: Vec<EngineGroup>,
    pub timeline: Vec<EnginePoint>,
    pub slowest: Vec<SlowRun>,
}

/// Prompt sizes the engine report groups by, as (label, upper bound).
pub const SIZE_BUCKETS: &[(&str, i64)] = &[
    ("<4K", 4_096),
    ("4K-16K", 16_384),
    ("16K-64K", 65_536),
    ("64K+", i64::MAX),
];

#[derive(Default)]
pub(super) struct Samples {
    pub(super) runs: u64,
    pub(super) tokens_in: i64,
    pub(super) saved: i64,
    pub(super) total_ms: f64,
    pub(super) ms: Vec<f64>,
}

impl Samples {
    pub(super) fn add(&mut self, ms: f64, tokens_in: i64, saved: i64) {
        self.runs += 1;
        self.tokens_in += tokens_in;
        self.saved += saved;
        self.total_ms += ms;
        self.ms.push(ms);
    }

    pub(super) fn group(self, name: String) -> EngineGroup {
        EngineGroup {
            name,
            runs: self.runs,
            tokens_in: self.tokens_in,
            saved: self.saved,
            total_ms: self.total_ms,
            ms_per_1k_tokens: (self.tokens_in > 0)
                .then_some(self.total_ms * 1_000.0 / self.tokens_in as f64),
            latency: percentiles(self.ms),
        }
    }
}

pub(super) fn groups(map: BTreeMap<String, Samples>) -> Vec<EngineGroup> {
    let mut out: Vec<EngineGroup> = map
        .into_iter()
        .map(|(name, samples)| samples.group(name))
        .collect();
    out.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms).then(a.name.cmp(&b.name)));
    out
}

/// The type holding the most messages of a run; ties go to the first name.
pub(super) fn dominant_type(content_types: &str) -> String {
    serde_json::from_str::<BTreeMap<String, i64>>(content_types)
        .ok()
        .and_then(|types| {
            types.into_iter().filter(|(_, n)| *n > 0).fold(
                None,
                |best: Option<(String, i64)>, (name, n)| match best {
                    Some((_, top)) if top >= n => best,
                    _ => Some((name, n)),
                },
            )
        })
        .map_or_else(|| "none".to_string(), |(name, _)| name)
}

impl StatsReader {
    /// Engine time for `tenant` over `[from_ms, to_ms)`.
    pub fn engine(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<EngineReport, StatsError> {
        let bucket_ms = bucket_for(to_ms.saturating_sub(from_ms));
        let mut stmt = self.conn.prepare_cached(
            "SELECT time_ms, request_id, surface, engine_ms, tokens_in, tokens_out,
                    messages_total, content_types, outcome
             FROM optimization_events
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
             ORDER BY time_ms DESC, id DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![tenant, from_ms, to_ms, (MAX_ROWS + 1) as i64])?;
        let mut report = EngineReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            bucket_ms,
            ..Default::default()
        };
        let mut all = Vec::new();
        let mut by_type: BTreeMap<String, Samples> = BTreeMap::new();
        let mut by_size: BTreeMap<String, Samples> = BTreeMap::new();
        let mut by_outcome: BTreeMap<String, Samples> = BTreeMap::new();
        let mut by_surface: BTreeMap<String, Samples> = BTreeMap::new();
        let mut timeline: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
        let mut slowest: Vec<SlowRun> = Vec::new();
        while let Some(row) = rows.next()? {
            if all.len() == MAX_ROWS {
                report.truncated = true;
                break;
            }
            let time_ms: i64 = row.get(0)?;
            let ms: f64 = row.get::<_, f64>(3)?.max(0.0);
            let tokens_in: i64 = row.get(4)?;
            let tokens_out: i64 = row.get(5)?;
            let outcome: Option<String> = row.get(8)?;
            let saved = if outcome.as_deref() == Some("discarded") {
                0
            } else {
                tokens_in - tokens_out
            };
            let content_type = dominant_type(&row.get::<_, String>(7)?);
            let surface: String = row.get(2)?;
            all.push(ms);
            report.total_ms += ms;
            by_type
                .entry(content_type.clone())
                .or_default()
                .add(ms, tokens_in, saved);
            let size = SIZE_BUCKETS
                .iter()
                .find(|(_, upto)| tokens_in < *upto)
                .map_or("64K+", |(label, _)| label);
            by_size
                .entry(size.to_string())
                .or_default()
                .add(ms, tokens_in, saved);
            by_outcome
                .entry(outcome.clone().unwrap_or_else(|| "unrecorded".into()))
                .or_default()
                .add(ms, tokens_in, saved);
            by_surface
                .entry(surface.clone())
                .or_default()
                .add(ms, tokens_in, saved);
            timeline
                .entry(from_ms + ((time_ms - from_ms) / bucket_ms) * bucket_ms)
                .or_default()
                .push(ms);
            if slowest.len() < MAX_SLOWEST || slowest.last().is_some_and(|s| s.engine_ms < ms) {
                slowest.push(SlowRun {
                    time_ms,
                    request_id: row.get(1)?,
                    surface,
                    engine_ms: ms,
                    tokens_in,
                    tokens_out,
                    messages: row.get(6)?,
                    content_type,
                    outcome,
                });
                slowest.sort_by(|a, b| b.engine_ms.total_cmp(&a.engine_ms));
                slowest.truncate(MAX_SLOWEST);
            }
        }
        report.runs = all.len() as u64;
        report.latency = percentiles(all);
        report.by_type = groups(by_type);
        report.by_outcome = groups(by_outcome);
        report.by_surface = groups(by_surface);
        // Sizes keep their natural order rather than cost order.
        report.by_size = SIZE_BUCKETS
            .iter()
            .filter_map(|(label, _)| {
                by_size
                    .remove(*label)
                    .map(|samples| samples.group(label.to_string()))
            })
            .collect();
        report.timeline = timeline
            .into_iter()
            .map(|(bucket_ms, ms)| EnginePoint {
                bucket_ms,
                runs: ms.len() as u64,
                total_ms: ms.iter().sum(),
                p95_ms: percentiles(ms).p95,
            })
            .collect();
        report.slowest = slowest;
        Ok(report)
    }
}
