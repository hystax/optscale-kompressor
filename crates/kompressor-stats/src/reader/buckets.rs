//! The same totals over time.

use serde::{Deserialize, Serialize};

use super::{MS_PER_DAY, MS_PER_HOUR, StatsReader};
use crate::error::StatsError;

/// Time granularity for [`StatsReader::histogram`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Bucket {
    /// One row per UTC hour.
    Hour,
    /// One row per UTC day.
    Day,
}

impl Bucket {
    /// Bucket width in milliseconds.
    pub fn width_ms(self) -> i64 {
        match self {
            Bucket::Hour => MS_PER_HOUR,
            Bucket::Day => MS_PER_DAY,
        }
    }

    /// SQL flooring `time_ms` to the start of its bucket.
    ///
    /// Written with the modulo rather than `(t / w) * w` because SQLite's
    /// integer division truncates toward zero, which for a timestamp before
    /// 1970 rounds *up* and files the event in the following bucket. Clocks do
    /// go backwards — a container starting before NTP has run stamps events in
    /// 1970 or earlier — and a row landing in the wrong bucket is exactly the
    /// class of error this crate exists to have stopped making.
    fn floor_expr(self, column: &str) -> String {
        let w = self.width_ms();
        format!("({column} - (({column} % {w}) + {w}) % {w})")
    }

    /// SQL rendering a floored `bucket` column as a human label.
    fn label_expr(self) -> &'static str {
        match self {
            Bucket::Hour => "strftime('%Y-%m-%dT%H:00:00Z', bucket/1000, 'unixepoch')",
            Bucket::Day => "date(bucket/1000, 'unixepoch')",
        }
    }
}

/// One time bucket of the histogram.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BucketRow {
    /// Start of the bucket, milliseconds since the Unix epoch.
    pub bucket_ms: i64,
    /// The same instant as a UTC label.
    pub label: String,
    /// Compressions in the bucket.
    pub requests: u64,
    /// Estimated tokens before compression.
    pub tokens_in: i64,
    /// Estimated tokens after compression.
    pub tokens_out: i64,
    /// Credit in this bucket.
    pub saved_gross: i64,
    /// Debit in this bucket, bucketed by when the retrieval happened — which
    /// is not necessarily when the fragment was created.
    pub retrieved_tokens: i64,
    /// `saved_gross - retrieved_tokens` for this bucket; may be negative.
    pub saved_net: i64,
}

/// One row of `daily_rollups`: an aggregate that outlives pruning.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DailyRollup {
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    /// Tenant.
    pub tenant: String,
    /// Compression mode, or `unknown` for retrievals whose request could not be
    /// located.
    pub mode: String,
    /// Surface.
    pub surface: String,
    /// Compressions that day.
    pub requests: i64,
    /// Estimated tokens before compression.
    pub tokens_in: i64,
    /// Estimated tokens after compression.
    pub tokens_out: i64,
    /// Retrieval attempts.
    pub retrievals: i64,
    /// Attempts that found their fragment.
    pub retrieval_hits: i64,
    /// Tokens re-injected by those hits.
    pub retrieved_tokens: i64,
}

impl DailyRollup {
    /// `tokens_in - tokens_out` for the day.
    pub fn saved_gross(&self) -> i64 {
        self.tokens_in - self.tokens_out
    }

    /// Gross minus what retrieval gave back; may be negative.
    pub fn saved_net(&self) -> i64 {
        self.saved_gross() - self.retrieved_tokens
    }
}

impl StatsReader {
    /// The same credits and debits, bucketed by hour or by day.
    ///
    /// Compressions and retrievals are bucketed by their own `time_ms` and
    /// summed in one pass over the union, so the columns of this report add up
    /// to [`StatsReader::summary`] over the same window exactly. Attributing a
    /// retrieval back to the bucket of the compression that created the
    /// fragment would read better and would no longer sum to anything.
    pub fn histogram(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        bucket: Bucket,
    ) -> Result<Vec<BucketRow>, StatsError> {
        let floor = bucket.floor_expr("time_ms");
        let sql = format!(
            "SELECT bucket, {label},
                    SUM(requests), SUM(tokens_in), SUM(tokens_out), SUM(retrieved)
             FROM (
               SELECT {floor} AS bucket, 1 AS requests, tokens_in AS tokens_in,
                      (CASE WHEN coalesce(outcome,'') = 'discarded' THEN tokens_in ELSE tokens_out END) AS tokens_out, 0 AS retrieved
                 FROM optimization_events
                WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
               UNION ALL
               SELECT {floor} AS bucket, 0, 0, 0, returned_tokens
                 FROM retrieval_events
                WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3 AND found = 1 AND {served}
             )
             GROUP BY bucket ORDER BY bucket",
            label = bucket.label_expr(), served=self.served(),
        );

        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map((tenant, from_ms, to_ms), |row| {
            let tokens_in: i64 = row.get(3)?;
            let tokens_out: i64 = row.get(4)?;
            let retrieved_tokens: i64 = row.get(5)?;
            let saved_gross = tokens_in - tokens_out;
            Ok(BucketRow {
                bucket_ms: row.get(0)?,
                label: row.get(1)?,
                requests: row.get::<_, i64>(2)? as u64,
                tokens_in,
                tokens_out,
                saved_gross,
                retrieved_tokens,
                saved_net: saved_gross - retrieved_tokens,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Daily aggregates, inclusive of both `YYYY-MM-DD` bounds.
    ///
    /// These survive [`crate::StatsWriter::prune`], so they are the only thing
    /// that answers a question older than the retention window.
    pub fn rollups(
        &self,
        tenant: &str,
        from_day: &str,
        to_day: &str,
    ) -> Result<Vec<DailyRollup>, StatsError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT day, tenant, mode, surface,
                    COALESCE(requests,0), COALESCE(tokens_in,0), COALESCE(tokens_out,0),
                    COALESCE(retrievals,0), COALESCE(retrieval_hits,0), COALESCE(retrieved_tokens,0)
             FROM daily_rollups
             WHERE tenant = ?1 AND day >= ?2 AND day <= ?3
             ORDER BY day, mode, surface",
        )?;
        let rows = stmt.query_map((tenant, from_day, to_day), |row| {
            Ok(DailyRollup {
                day: row.get(0)?,
                tenant: row.get(1)?,
                mode: row.get(2)?,
                surface: row.get(3)?,
                requests: row.get(4)?,
                tokens_in: row.get(5)?,
                tokens_out: row.get(6)?,
                retrievals: row.get(7)?,
                retrieval_hits: row.get(8)?,
                retrieved_tokens: row.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}
