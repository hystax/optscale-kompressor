//! The totals.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::{StatsReader, ratio};
use crate::error::StatsError;

/// Totals for one compression mode.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModeTotals {
    /// `aggressive`, `lossless` or `recoverable`.
    pub mode: String,
    /// Compressions recorded in the window.
    pub requests: u64,
    /// Estimated tokens before compression.
    pub tokens_in: i64,
    /// Estimated tokens after compression.
    pub tokens_out: i64,
    /// `tokens_in - tokens_out`.
    pub saved_gross: i64,
    /// The debit charged to this mode: tokens re-injected by retrievals that
    /// happened during a request this mode compressed.
    ///
    /// Only `recoverable` mints handles, so in practice every other mode reads
    /// zero here and its [`saved_net`](ModeTotals::saved_net) equals its gross.
    /// A retrieval on a request that was never compressed — `kompressor
    /// retrieve` from a terminal, say — joins to no mode and is in none of
    /// these rows, so the column can sum to less than
    /// [`Summary::retrieved_tokens`].
    pub retrieved_tokens: i64,
}

impl ModeTotals {
    /// `saved_gross - retrieved_tokens`; may be negative.
    pub fn saved_net(&self) -> i64 {
        self.saved_gross - self.retrieved_tokens
    }
}

/// Totals for one surface.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SurfaceTotals {
    /// `api`, `mcp`, `proxy` or `cli`.
    pub surface: String,
    /// Compressions recorded in the window.
    pub requests: u64,
    /// Estimated tokens before compression.
    pub tokens_in: i64,
    /// Estimated tokens after compression.
    pub tokens_out: i64,
    /// `tokens_in - tokens_out`.
    pub saved_gross: i64,
}

/// What a window of traffic did, credits and debits together.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    /// Tenant the window was scoped to.
    pub tenant: String,
    /// Start of the window, inclusive.
    pub from_ms: i64,
    /// End of the window, exclusive.
    pub to_ms: i64,
    /// Compressions recorded.
    pub requests: u64,
    /// Messages seen across them.
    pub messages_total: i64,
    /// Messages the engine rewrote.
    pub messages_compressed: i64,
    /// Estimated tokens before compression.
    pub tokens_in: i64,
    /// Estimated tokens after compression.
    pub tokens_out: i64,
    /// The credit: `Σ(tokens_in - tokens_out)`. Over-counts in agent loops —
    /// see the module doc — because re-sent history is credited every turn.
    pub saved_gross: i64,
    /// The debit: tokens re-injected by retrievals that found their fragment.
    pub retrieved_tokens: i64,
    /// `saved_gross - retrieved_tokens`. **May be negative**, and a caller that
    /// shows only `saved_gross` is reporting a number this crate knows to be
    /// wrong.
    pub saved_net: i64,
    /// Retrieval attempts in the window.
    pub retrievals: u64,
    /// Attempts that found their fragment.
    pub retrieval_hits: u64,
    /// Hits over attempts; zero when there were no attempts.
    pub hit_rate: f64,
    /// Split by compression mode.
    pub by_mode: Vec<ModeTotals>,
    /// Split by surface.
    pub by_surface: Vec<SurfaceTotals>,
}

/// Coverage of one detected content type.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TypeCoverage {
    /// The engine's own type name (`json`, `log`, `source_code`, …), with mixed
    /// bodies already unfolded into their constituents.
    pub content_type: String,
    /// Messages compressed as that type.
    pub messages: i64,
    /// Share of all typed messages in the window, 0.0 to 1.0.
    pub share: f64,
}

impl StatsReader {
    /// `SUM(withheld)`, or a literal zero on a database that predates it.
    pub(super) fn withheld_sum(&self) -> &'static str {
        if self.has_withheld {
            "COALESCE(SUM(withheld),0)"
        } else {
            "0"
        }
    }

    /// Credits, debits and the split by mode and surface for
    /// `[from_ms, to_ms)`.
    pub fn summary(&self, tenant: &str, from_ms: i64, to_ms: i64) -> Result<Summary, StatsError> {
        // One pass grouped both ways at once: the window's totals and either
        // split are sums over these few groups.
        let mut by_mode: BTreeMap<String, ModeTotals> = BTreeMap::new();
        let mut by_surface: BTreeMap<String, SurfaceTotals> = BTreeMap::new();
        let (mut requests, mut tokens_in, mut tokens_out) = (0u64, 0i64, 0i64);
        let (mut messages_total, mut messages_compressed) = (0i64, 0i64);
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT mode, surface, COUNT(*), SUM(tokens_in),
                        SUM(CASE WHEN outcome = 'discarded' THEN tokens_in ELSE tokens_out END),
                        SUM(messages_total), SUM(messages_compressed)
                 FROM optimization_events
                 WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
                 GROUP BY mode, surface",
            )?;
            let mut rows = stmt.query((tenant, from_ms, to_ms))?;
            while let Some(row) = rows.next()? {
                let (mode, surface): (String, String) = (row.get(0)?, row.get(1)?);
                let n = row.get::<_, i64>(2)? as u64;
                let (group_in, group_out): (i64, i64) = (row.get(3)?, row.get(4)?);
                requests += n;
                tokens_in += group_in;
                tokens_out += group_out;
                messages_total += row.get::<_, i64>(5)?;
                messages_compressed += row.get::<_, i64>(6)?;
                let m = by_mode.entry(mode.clone()).or_insert_with(|| ModeTotals {
                    mode,
                    requests: 0,
                    tokens_in: 0,
                    tokens_out: 0,
                    saved_gross: 0,
                    retrieved_tokens: 0,
                });
                m.requests += n;
                m.tokens_in += group_in;
                m.tokens_out += group_out;
                m.saved_gross += group_in - group_out;
                let s = by_surface
                    .entry(surface.clone())
                    .or_insert_with(|| SurfaceTotals {
                        surface,
                        requests: 0,
                        tokens_in: 0,
                        tokens_out: 0,
                        saved_gross: 0,
                    });
                s.requests += n;
                s.tokens_in += group_in;
                s.tokens_out += group_out;
                s.saved_gross += group_in - group_out;
            }
        }

        let (retrievals, hits, retrieved_tokens) = self.retrieval_totals(
            "tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3",
            (tenant, from_ms, to_ms),
        )?;

        // The debit, split by the mode of the request the retrieval happened
        // in. A scalar subquery rather than a join: a join would multiply a
        // retrieval by however many optimization rows shared its request id,
        // and nothing in the schema forbids two. This way each retrieval is
        // counted once no matter what, and an unattributable one groups under
        // NULL, which is dropped here and shows up as the difference between
        // this column and the window total.
        {
            let mut stmt = self.conn.prepare_cached(&format!(
                "SELECT (SELECT o.mode FROM optimization_events o
                          WHERE +o.tenant = r.tenant AND o.request_id = r.request_id
                          ORDER BY o.time_ms, o.id LIMIT 1) AS mode,
                        COALESCE(SUM(r.returned_tokens), 0)
                 FROM retrieval_events r
                 WHERE r.tenant = ?1 AND r.time_ms >= ?2 AND r.time_ms < ?3
                   AND r.found = 1 AND {}
                 GROUP BY mode",
                self.served()
            ))?;
            let rows = stmt.query_map((tenant, from_ms, to_ms), |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (mode, tokens) = row?;
                if let Some(m) = mode.and_then(|mode| by_mode.get_mut(&mode)) {
                    m.retrieved_tokens += tokens;
                }
            }
        }

        let saved_gross = tokens_in - tokens_out;
        Ok(Summary {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            requests,
            messages_total,
            messages_compressed,
            tokens_in,
            tokens_out,
            saved_gross,
            retrieved_tokens,
            saved_net: saved_gross - retrieved_tokens,
            retrievals: retrievals as u64,
            retrieval_hits: hits as u64,
            hit_rate: ratio(hits, retrievals),
            by_mode: by_mode.into_values().collect(),
            by_surface: by_surface.into_values().collect(),
        })
    }

    pub fn by_type(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<TypeCoverage>, StatsError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT j.key AS content_type, SUM(j.value) AS messages
             FROM optimization_events o, json_each(o.content_types) AS j
             WHERE o.tenant = ?1 AND o.time_ms >= ?2 AND o.time_ms < ?3
             GROUP BY j.key
             ORDER BY messages DESC, content_type",
        )?;
        let rows = stmt.query_map((tenant, from_ms, to_ms), |row| {
            Ok(TypeCoverage {
                content_type: row.get(0)?,
                messages: row.get(1)?,
                share: 0.0,
            })
        })?;
        let mut out: Vec<TypeCoverage> = Vec::new();
        for row in rows {
            out.push(row?);
        }
        let total: i64 = out.iter().map(|t| t.messages).sum();
        for entry in &mut out {
            entry.share = ratio(entry.messages, total);
        }
        Ok(out)
    }
}
