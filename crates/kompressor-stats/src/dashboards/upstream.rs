//! How the provider answered.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::MAX_ROWS;
use crate::live::{Latency, bucket_for, percentiles};
use crate::{StatsError, StatsReader};

/// Failures closer together than this belong to one burst.
pub const BURST_GAP_MS: i64 = 60_000;
/// The fewest failures that make a burst.
pub const BURST_MIN_FAILURES: u64 = 3;
/// Bursts and failures listed, newest first.
pub const MAX_BURSTS: usize = 20;
pub const MAX_FAILURES: usize = 50;
/// Characters of an upstream error message kept.
const ERROR_CHARS: usize = 300;

// ---------------------------------------------------------------- upstream

/// What a set of upstream requests came back with.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StatusMix {
    pub requests: u64,
    pub ok: u64,
    pub redirect: u64,
    /// 4xx other than 429.
    pub client_error: u64,
    pub rate_limited: u64,
    pub server_error: u64,
    /// No status: the upstream never answered.
    pub no_status: u64,
    /// Requests that failed by any measure: no status, 4xx/5xx, or an error.
    pub failed: u64,
    /// Requests the proxy sent more than once.
    pub retried: u64,
    pub pings: u64,
}

impl StatusMix {
    pub(super) fn add(&mut self, row: &UpstreamRow) {
        self.requests += 1;
        match row.status {
            None => self.no_status += 1,
            Some(429) => self.rate_limited += 1,
            Some(s) if (200..300).contains(&s) => self.ok += 1,
            Some(s) if (300..400).contains(&s) => self.redirect += 1,
            Some(s) if (400..500).contains(&s) => self.client_error += 1,
            Some(s) if s >= 500 => self.server_error += 1,
            Some(_) => {}
        }
        if row.failed() {
            self.failed += 1;
        }
        if row.attempts > 1 {
            self.retried += 1;
        }
        if row.keep_warm {
            self.pings += 1;
        }
    }

    pub(super) fn error_share(&self) -> Option<f64> {
        (self.requests > 0).then_some(self.failed as f64 / self.requests as f64)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpstreamGroup {
    pub upstream: String,
    pub model: String,
    pub mix: StatusMix,
    pub error_share: Option<f64>,
    pub upstream_ms: Latency,
    pub total_ms: Latency,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpstreamPoint {
    pub bucket_ms: i64,
    pub requests: u64,
    pub failed: u64,
    pub rate_limited: u64,
    pub server_error: u64,
    pub p95_upstream_ms: Option<f64>,
}

/// Upstream incidents — no answer, 429, 5xx or a broken stream — close
/// enough together to be one episode. A 4xx the upstream rightly returned is a
/// failure but not an incident.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FailureBurst {
    pub from_ms: i64,
    pub to_ms: i64,
    pub failures: u64,
    /// Failures per status (`"429"`, `"503"`, `"none"`).
    pub statuses: BTreeMap<String, u64>,
    pub upstreams: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpstreamFailure {
    pub time_ms: i64,
    pub request_id: String,
    pub upstream: String,
    pub model: Option<String>,
    pub status: Option<i64>,
    pub error: Option<String>,
    pub attempts: i64,
    pub upstream_ms: Option<f64>,
    pub keep_warm: bool,
}

/// How the upstreams behaved.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpstreamReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket_ms: i64,
    pub truncated: bool,
    pub totals: StatusMix,
    pub error_share: Option<f64>,
    pub upstream_ms: Latency,
    pub by_upstream: Vec<UpstreamGroup>,
    pub timeline: Vec<UpstreamPoint>,
    pub bursts: Vec<FailureBurst>,
    pub failures: Vec<UpstreamFailure>,
}

pub(super) struct UpstreamRow {
    pub(super) time_ms: i64,
    pub(super) request_id: String,
    pub(super) upstream: String,
    pub(super) model: Option<String>,
    pub(super) status: Option<i64>,
    pub(super) error: Option<String>,
    pub(super) upstream_ms: Option<f64>,
    pub(super) total_ms: Option<f64>,
    pub(super) keep_warm: bool,
    pub(super) attempts: i64,
}

impl UpstreamRow {
    pub(super) fn failed(&self) -> bool {
        self.status.is_none_or(|s| s >= 400) || self.error.is_some()
    }

    /// Trouble on the upstream's side rather than a request it rightly
    /// refused: no answer, rate limiting, a 5xx, or a broken stream.
    fn incident(&self) -> bool {
        self.status.is_none_or(|s| s == 429 || s >= 500) || self.error.is_some()
    }

    fn status_name(&self) -> String {
        self.status.map_or_else(|| "none".into(), |s| s.to_string())
    }
}

fn finite(ms: Option<f64>) -> Option<f64> {
    ms.filter(|ms| ms.is_finite() && *ms >= 0.0)
}

pub(super) fn bursts(failures: &[&UpstreamRow]) -> Vec<FailureBurst> {
    let mut out: Vec<FailureBurst> = Vec::new();
    let mut current: Option<(FailureBurst, BTreeSet<String>)> = None;
    for row in failures {
        let joins = current
            .as_ref()
            .is_some_and(|(burst, _)| row.time_ms - burst.to_ms <= BURST_GAP_MS);
        if !joins
            && let Some((mut burst, upstreams)) = current.take()
            && burst.failures >= BURST_MIN_FAILURES
        {
            burst.upstreams = upstreams.into_iter().collect();
            out.push(burst);
        }
        let (burst, upstreams) = current.get_or_insert_with(|| {
            (
                FailureBurst {
                    from_ms: row.time_ms,
                    to_ms: row.time_ms,
                    ..Default::default()
                },
                BTreeSet::new(),
            )
        });
        burst.to_ms = row.time_ms;
        burst.failures += 1;
        *burst.statuses.entry(row.status_name()).or_insert(0) += 1;
        upstreams.insert(row.upstream.clone());
    }
    if let Some((mut burst, upstreams)) = current
        && burst.failures >= BURST_MIN_FAILURES
    {
        burst.upstreams = upstreams.into_iter().collect();
        out.push(burst);
    }
    out.reverse();
    out.truncate(MAX_BURSTS);
    out
}

impl StatsReader {
    /// Upstream status, errors and latency for `tenant` over `[from_ms, to_ms)`.
    pub fn upstream_health(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<UpstreamReport, StatsError> {
        let bucket_ms = bucket_for(to_ms.saturating_sub(from_ms));
        let mut stmt = self.conn.prepare_cached(
            "SELECT time_ms, request_id, upstream, model, status, error, upstream_ms, total_ms,
                    keep_warm,
                    CASE WHEN json_valid(timing_json)
                         THEN json_extract(timing_json, '$.attempts_total') END
             FROM proxy_requests
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
             ORDER BY time_ms DESC, id DESC LIMIT ?4",
        )?;
        let mut rows: Vec<UpstreamRow> = stmt
            .query_map(
                params![tenant, from_ms, to_ms, (MAX_ROWS + 1) as i64],
                |row| {
                    Ok(UpstreamRow {
                        time_ms: row.get(0)?,
                        request_id: row.get(1)?,
                        upstream: row.get(2)?,
                        model: row.get(3)?,
                        status: row.get(4)?,
                        error: row.get(5)?,
                        upstream_ms: row.get(6)?,
                        total_ms: row.get(7)?,
                        keep_warm: row.get::<_, i64>(8)? != 0,
                        attempts: row.get::<_, Option<i64>>(9)?.unwrap_or(1),
                    })
                },
            )?
            .collect::<Result<_, _>>()?;
        let truncated = rows.len() > MAX_ROWS;
        rows.truncate(MAX_ROWS);
        rows.reverse();

        let mut totals = StatusMix::default();
        let mut all_upstream_ms = Vec::new();
        // Per (upstream, model): the mix, then upstream and total milliseconds.
        type Group = (StatusMix, Vec<f64>, Vec<f64>);
        let mut groups: BTreeMap<(String, String), Group> = BTreeMap::new();
        let mut timeline: BTreeMap<i64, (UpstreamPoint, Vec<f64>)> = BTreeMap::new();
        for row in &rows {
            totals.add(row);
            let group = groups
                .entry((row.upstream.clone(), row.model.clone().unwrap_or_default()))
                .or_default();
            group.0.add(row);
            if let Some(ms) = finite(row.upstream_ms) {
                group.1.push(ms);
                all_upstream_ms.push(ms);
            }
            if let Some(ms) = finite(row.total_ms) {
                group.2.push(ms);
            }
            let (point, ms) = timeline
                .entry(from_ms + ((row.time_ms - from_ms) / bucket_ms) * bucket_ms)
                .or_default();
            point.requests += 1;
            if row.failed() {
                point.failed += 1;
            }
            match row.status {
                Some(429) => point.rate_limited += 1,
                Some(s) if s >= 500 => point.server_error += 1,
                _ => {}
            }
            if let Some(v) = finite(row.upstream_ms) {
                ms.push(v);
            }
        }
        let failures: Vec<&UpstreamRow> = rows.iter().filter(|r| r.failed()).collect();
        let incidents: Vec<&UpstreamRow> = rows.iter().filter(|r| r.incident()).collect();
        let mut by_upstream: Vec<UpstreamGroup> = groups
            .into_iter()
            .map(|((upstream, model), (mix, up, total))| UpstreamGroup {
                upstream,
                model,
                error_share: mix.error_share(),
                mix,
                upstream_ms: percentiles(up),
                total_ms: percentiles(total),
            })
            .collect();
        by_upstream.sort_by(|a, b| {
            b.mix
                .requests
                .cmp(&a.mix.requests)
                .then(a.upstream.cmp(&b.upstream))
                .then(a.model.cmp(&b.model))
        });
        Ok(UpstreamReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            bucket_ms,
            truncated,
            error_share: totals.error_share(),
            totals,
            upstream_ms: percentiles(all_upstream_ms),
            by_upstream,
            timeline: timeline
                .into_iter()
                .map(|(bucket_ms, (point, ms))| UpstreamPoint {
                    bucket_ms,
                    p95_upstream_ms: percentiles(ms).p95,
                    ..point
                })
                .collect(),
            bursts: bursts(&incidents),
            failures: failures
                .iter()
                .rev()
                .take(MAX_FAILURES)
                .map(|row| UpstreamFailure {
                    time_ms: row.time_ms,
                    request_id: row.request_id.clone(),
                    upstream: row.upstream.clone(),
                    model: row.model.clone(),
                    status: row.status,
                    error: row
                        .error
                        .as_ref()
                        .map(|e| e.chars().take(ERROR_CHARS).collect()),
                    attempts: row.attempts,
                    upstream_ms: finite(row.upstream_ms),
                    keep_warm: row.keep_warm,
                })
                .collect(),
        })
    }
}
