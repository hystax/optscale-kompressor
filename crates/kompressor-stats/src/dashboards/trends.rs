//! Volume and savings over time.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{DAY_MS, civil_from_days, days_from_civil, utc_date};
use crate::history::{HistoryFilter, HistoryMetrics, HistorySummary, history_spans};
use crate::{StatsError, StatsReader};

/// The most points a trend draws.
pub const MAX_TREND_POINTS: usize = 400;

// ------------------------------------------------------------------ trends

/// How wide one trend point is. Weeks start on Monday, months on the 1st,
/// both in UTC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrendBucket {
    Day,
    #[default]
    Week,
    Month,
}

impl TrendBucket {
    pub fn parse(name: &str) -> Option<TrendBucket> {
        match name {
            "day" => Some(TrendBucket::Day),
            "week" => Some(TrendBucket::Week),
            "month" => Some(TrendBucket::Month),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TrendBucket::Day => "day",
            TrendBucket::Week => "week",
            TrendBucket::Month => "month",
        }
    }

    /// Start of the bucket holding `ms`.
    pub(super) fn start(self, ms: i64) -> i64 {
        let day = ms.div_euclid(DAY_MS);
        match self {
            TrendBucket::Day => day * DAY_MS,
            // 1970-01-01 was a Thursday: three days after a Monday.
            TrendBucket::Week => (day - (day + 3).rem_euclid(7)) * DAY_MS,
            TrendBucket::Month => {
                let (y, m, _) = civil_from_days(day);
                days_from_civil(y, m, 1) * DAY_MS
            }
        }
    }

    /// Start of the bucket after the one starting at `start`.
    pub(super) fn next(self, start: i64) -> i64 {
        match self {
            TrendBucket::Day => start + DAY_MS,
            TrendBucket::Week => start + 7 * DAY_MS,
            TrendBucket::Month => {
                let (y, m, _) = civil_from_days(start.div_euclid(DAY_MS));
                let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                days_from_civil(y, m, 1) * DAY_MS
            }
        }
    }

    /// The buckets covering `[from, to)`, the first widened back to its start
    /// so every point is a whole period (the last may still be running).
    pub fn spans(self, from: i64, to: i64) -> Vec<(i64, i64)> {
        let mut spans = Vec::new();
        let mut start = self.start(from);
        while start < to {
            let next = self.next(start);
            spans.push((start, next.min(to)));
            start = next;
        }
        spans
    }
}

/// One period of the trend.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TrendPoint {
    pub from_ms: i64,
    pub to_ms: i64,
    /// UTC date the period starts on.
    pub label: String,
    pub metrics: HistoryMetrics,
    pub conversations: usize,
    /// Tokens the engine removed less tokens retrieved back.
    pub net_reduction: i64,
    /// Share of the uncached price the prompt cache saved:
    /// `1 - input_equivalent_cost / input_tokens`.
    pub cache_saving: Option<f64>,
    pub error_share: Option<f64>,
    pub mean_latency_ms: Option<f64>,
    /// Builds and models seen in the period.
    pub builds: Vec<String>,
    pub models: Vec<String>,
    /// Archived days that straddle the period's edge and so could not be
    /// split; they are left out of it.
    pub archived_partial_days_omitted: usize,
}

/// Where a build was first seen.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildMarker {
    pub build_version: String,
    pub first_ms: i64,
    pub label: String,
}

/// The long-horizon trend: one point per period, from archived days and raw
/// rows alike, so it reaches past the raw-row retention.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrendsReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket: TrendBucket,
    /// Whether older periods were dropped to stay within
    /// [`MAX_TREND_POINTS`].
    pub truncated: bool,
    pub points: Vec<TrendPoint>,
    pub totals: TrendPoint,
    pub markers: Vec<BuildMarker>,
}

fn trend_point(summary: HistorySummary) -> TrendPoint {
    let mut builds = BTreeSet::new();
    let mut models = BTreeSet::new();
    for row in &summary.rows {
        if !row.dimension.build_version.is_empty() {
            builds.insert(row.dimension.build_version.clone());
        }
        if row.dimension.model != "unrecorded" && !row.dimension.model.is_empty() {
            models.insert(row.dimension.model.clone());
        }
    }
    let m = &summary.metrics;
    TrendPoint {
        from_ms: summary.from_ms,
        to_ms: summary.to_ms,
        label: utc_date(summary.from_ms),
        cache_saving: (m.input_tokens > 0)
            .then_some(1.0 - m.input_equivalent_cost / m.input_tokens as f64),
        metrics: summary.metrics.clone(),
        conversations: summary.conversations,
        net_reduction: summary.net_reduction,
        error_share: summary.error_share,
        mean_latency_ms: summary.mean_latency_ms,
        builds: builds.into_iter().collect(),
        models: models.into_iter().collect(),
        archived_partial_days_omitted: summary.archived_partial_days_omitted,
    }
}

impl StatsReader {
    /// The trend for `tenant` over `[from_ms, to_ms)` in `bucket` periods.
    ///
    /// Past [`MAX_TREND_POINTS`] periods the newest are kept and the report
    /// says it was truncated.
    pub fn trends(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        bucket: TrendBucket,
    ) -> Result<TrendsReport, StatsError> {
        let mut spans = bucket.spans(from_ms, to_ms);
        let truncated = spans.len() > MAX_TREND_POINTS;
        if truncated {
            spans.drain(..spans.len() - MAX_TREND_POINTS);
        }
        let _snapshot = self.conn.unchecked_transaction()?;
        let start = spans.first().map_or(from_ms, |s| s.0);
        // One read of the whole range, split into periods as the rows pass.
        // A query per period read every row twice, once for its period and
        // once more for the totals.
        let (points, totals) =
            history_spans(&self.conn, tenant, &spans, &HistoryFilter::default())?;
        let points: Vec<TrendPoint> = points.into_iter().map(trend_point).collect();
        let totals = trend_point(totals);
        let mut seen = BTreeSet::new();
        let mut markers = Vec::new();
        for point in &points {
            for build in &point.builds {
                if seen.insert(build.clone()) {
                    markers.push(BuildMarker {
                        build_version: build.clone(),
                        first_ms: point.from_ms,
                        label: point.label.clone(),
                    });
                }
            }
        }
        Ok(TrendsReport {
            tenant: tenant.to_string(),
            from_ms: start,
            to_ms,
            bucket,
            truncated,
            points,
            totals,
            markers,
        })
    }
}
