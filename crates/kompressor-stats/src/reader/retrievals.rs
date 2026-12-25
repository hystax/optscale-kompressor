//! What came back out of the store.

use serde::{Deserialize, Serialize};

use super::{StatsReader, ratio};
use crate::error::StatsError;

/// Handles reported by [`StatsReader::retrievals`].
pub const TOP_REFS_LIMIT: usize = 20;

/// Everything recorded about the asks for one handle.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RefHistory {
    /// Times it was asked for and the store was read.
    pub retrievals: u64,
    /// Times it was there.
    pub hits: u64,
    /// Times the budget refused it without reading the store.
    pub withheld: u64,
    /// Tokens it re-injected in total.
    pub returned_tokens: i64,
    pub first_ms: Option<i64>,
    pub last_ms: Option<i64>,
    /// The latest asks, newest first, withheld ones included.
    pub recent: Vec<RefAsk>,
}

/// One ask for a handle.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RefAsk {
    pub time_ms: i64,
    pub request_id: Option<String>,
    pub surface: String,
    pub found: bool,
    pub expired: bool,
    pub ranged: bool,
    pub withheld: bool,
    pub returned_tokens: i64,
}

/// One frequently-asked handle.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RefCount {
    /// The handle, `k_` prefix included.
    pub reference: String,
    /// Times it was asked for.
    pub retrievals: u64,
    /// Times it was there.
    pub hits: u64,
    /// Tokens it re-injected in total.
    pub returned_tokens: i64,
    /// Times the budget refused it without reading the store. Not counted in
    /// `retrievals`; a handle that appears here and nowhere else is one the
    /// model wanted and never got.
    pub withheld: u64,
}

/// The retrieval side on its own.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetrievalSummary {
    /// Attempts in the window.
    pub retrievals: u64,
    /// Attempts that found their fragment.
    pub hits: u64,
    /// Attempts that did not.
    pub misses: u64,
    /// Misses that were expiries — a fragment held and let go — as opposed to a
    /// handle never stored. A rising expiry count is a TTL problem; a rising
    /// miss count with no expiries is a client inventing handles.
    pub expiries: u64,
    /// Attempts asking for a byte range instead of the whole fragment.
    pub ranged: u64,
    /// Ranged over attempts; zero when there were none.
    pub ranged_share: f64,
    /// Hits over attempts; zero when there were none.
    pub hit_rate: f64,
    /// Tokens re-injected by hits: the debit in [`Summary::saved_net`].
    ///
    /// [`Summary::saved_net`]: super::Summary::saved_net
    pub retrieved_tokens: i64,
    /// Asks the per-request token budget refused before the store was read.
    ///
    /// Outside every field above, deliberately. These never reached the store,
    /// so counting them as attempts would divide hits by a denominator that
    /// includes asks the store was never given, and counting them as misses
    /// would blame it for a budget the operator set. A rising figure here with
    /// a healthy `hit_rate` means `proxy.retrieve_max_tokens_per_request` is
    /// the binding constraint, which is not visible anywhere else.
    pub withheld: u64,
    /// Busiest handles, at most [`TOP_REFS_LIMIT`].
    pub top_refs: Vec<RefCount>,
}

impl StatsReader {
    /// Hit rate, expiries, ranged share and the busiest handles.
    pub fn retrievals(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<RetrievalSummary, StatsError> {
        // `withheld = 0` on every aggregate but the last. A refusal is an ask
        // the store never saw, so it belongs in neither the numerator nor the
        // denominator of a hit rate — see `RetrievalSummary::withheld`.
        let (served, withheld_sum) = (self.served(), self.withheld_sum());
        let (retrievals, hits, expiries, ranged, retrieved_tokens, withheld) =
            self.conn.query_row(
                &format!(
                    "SELECT COALESCE(SUM(CASE WHEN {served} THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN {served} THEN found ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN {served} THEN expired ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN {served} THEN ranged ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN {served} AND found = 1
                                          THEN returned_tokens ELSE 0 END),0),
                        {withheld_sum}
                 FROM retrieval_events
                 WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3"
                ),
                (tenant, from_ms, to_ms),
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )?;

        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT \"ref\", COALESCE(SUM(CASE WHEN {served} THEN 1 ELSE 0 END),0) AS n,
                    COALESCE(SUM(CASE WHEN {served} THEN found ELSE 0 END),0),
                    COALESCE(SUM(CASE WHEN {served} AND found = 1
                                      THEN returned_tokens ELSE 0 END),0),
                    {withheld_sum}
             FROM retrieval_events
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
             GROUP BY \"ref\"
             ORDER BY COUNT(*) DESC, \"ref\"
             LIMIT ?4"
        ))?;
        let rows = stmt.query_map((tenant, from_ms, to_ms, TOP_REFS_LIMIT as i64), |row| {
            Ok(RefCount {
                reference: row.get(0)?,
                retrievals: row.get::<_, i64>(1)? as u64,
                hits: row.get::<_, i64>(2)? as u64,
                returned_tokens: row.get(3)?,
                withheld: row.get::<_, i64>(4)? as u64,
            })
        })?;
        let mut top_refs = Vec::new();
        for row in rows {
            top_refs.push(row?);
        }

        Ok(RetrievalSummary {
            retrievals: retrievals as u64,
            hits: hits as u64,
            misses: (retrievals - hits) as u64,
            withheld: withheld as u64,
            expiries: expiries as u64,
            ranged: ranged as u64,
            ranged_share: ratio(ranged, retrievals),
            hit_rate: ratio(hits, retrievals),
            retrieved_tokens,
            top_refs,
        })
    }

    /// Every recorded ask for one handle, `recent` of them listed.
    ///
    /// `handle` is the bare handle body. The `ref` column holds whatever the
    /// caller asked with, so the three spellings a model uses — bare, `k_`
    /// and the marker's `ref:k_` — are all matched.
    pub fn ref_history(
        &self,
        tenant: &str,
        handle: &str,
        recent: usize,
    ) -> Result<RefHistory, StatsError> {
        let (served, withheld_sum) = (self.served(), self.withheld_sum());
        let prefixed = format!("k_{handle}");
        let marker = format!("ref:k_{handle}");
        let spellings = (tenant, handle, prefixed.as_str(), marker.as_str());
        let mut history = self.conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(CASE WHEN {served} THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN {served} THEN found ELSE 0 END),0),
                        {withheld_sum},
                        COALESCE(SUM(CASE WHEN {served} AND found = 1
                                          THEN returned_tokens ELSE 0 END),0),
                        MIN(time_ms), MAX(time_ms)
                 FROM retrieval_events
                 WHERE tenant = ?1 AND \"ref\" IN (?2, ?3, ?4)"
            ),
            spellings,
            |row| {
                Ok(RefHistory {
                    retrievals: row.get::<_, i64>(0)?.max(0) as u64,
                    hits: row.get::<_, i64>(1)?.max(0) as u64,
                    withheld: row.get::<_, i64>(2)?.max(0) as u64,
                    returned_tokens: row.get(3)?,
                    first_ms: row.get(4)?,
                    last_ms: row.get(5)?,
                    recent: Vec::new(),
                })
            },
        )?;

        let withheld = if self.has_withheld { "withheld" } else { "0" };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT time_ms, request_id, surface, found, expired, ranged, {withheld},
                    returned_tokens
             FROM retrieval_events
             WHERE tenant = ?1 AND \"ref\" IN (?2, ?3, ?4)
             ORDER BY time_ms DESC, id DESC
             LIMIT ?5"
        ))?;
        let rows = stmt.query_map(
            (
                tenant,
                handle,
                prefixed.as_str(),
                marker.as_str(),
                recent as i64,
            ),
            |row| {
                Ok(RefAsk {
                    time_ms: row.get(0)?,
                    request_id: row.get(1)?,
                    surface: row.get(2)?,
                    found: row.get::<_, i64>(3)? != 0,
                    expired: row.get::<_, i64>(4)? != 0,
                    ranged: row.get::<_, i64>(5)? != 0,
                    withheld: row.get::<_, i64>(6)? != 0,
                    returned_tokens: row.get(7)?,
                })
            },
        )?;
        for row in rows {
            history.recent.push(row?);
        }
        Ok(history)
    }

    /// `(attempts, hits, tokens re-injected by hits)` for a `WHERE` fragment.
    ///
    /// The debit counts **found** rows only: a miss returns an apology, not a
    /// fragment, so charging the economy for it would invent an expense.
    /// Attempts, hits and tokens returned — over the asks that reached the
    /// store.
    ///
    /// Withheld rows are excluded here for the same reason they are in
    /// [`StatsReader::retrievals`], and this one matters more: it feeds
    /// `kompressor stats summary`, the headline. Counting them reported `25
    /// retrievals (14 hits, 56.0% hit rate)` for a database in which every one
    /// of the 14 asks the store saw was answered — an invented 44% failure
    /// rate, on the one line most readers will look at. Measured on a real
    /// database after the column shipped and before this followed.
    pub(crate) fn retrieval_totals(
        &self,
        predicate: &str,
        params: impl rusqlite::Params,
    ) -> Result<(i64, i64, i64), StatsError> {
        let served = self.served();
        let sql = format!(
            "SELECT COALESCE(SUM(CASE WHEN {served} THEN 1 ELSE 0 END),0),
                    COALESCE(SUM(CASE WHEN {served} THEN found ELSE 0 END),0),
                    COALESCE(SUM(CASE WHEN {served} AND found = 1
                                      THEN returned_tokens ELSE 0 END),0)
             FROM retrieval_events WHERE {predicate}"
        );
        Ok(self.conn.query_row(&sql, params, |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?)
    }
}
