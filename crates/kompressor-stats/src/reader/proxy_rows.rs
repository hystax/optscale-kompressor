//! What the provider was asked and what it billed.

use super::StatsReader;
use crate::error::StatsError;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

/// What one upstream mount carried.
///
/// "Provider" is the mount's own name — the string the operator wrote in their
/// configuration — rather than a host, because one mount can send to more than
/// one host: the same `openai` mount goes to `api.openai.com` on an API key and
/// to `chatgpt.com` under a subscription. `hosts` says which it actually used,
/// so a report can show the split without the grouping key moving under it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderCoverage {
    /// The upstream mount's name, or `""` for traffic that never named one.
    pub provider: String,
    /// The origins this mount actually sent to, most-used first.
    pub hosts: Vec<String>,
    pub requests: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    /// Tokens removed, gross.
    pub saved: i64,
    /// Share of tokens removed, 0.0 to 1.0.
    pub ratio: f64,
}

/// The proxy's own view of a request, with the provider's billed numbers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProxyRow {
    /// Wire dialect the client spoke.
    pub api_family: String,
    /// Model requested.
    pub model: Option<String>,
    /// Upstream the request went to.
    pub upstream: String,
    /// HTTP status returned to the client.
    pub status: Option<i64>,
    /// Whether the response was streamed.
    pub stream: bool,
    /// Prompt tokens the provider billed. This is measured, unlike
    /// [`RequestEconomy::saved_gross`], which is estimated.
    pub prompt_tokens: Option<i64>,
    /// Completion tokens the provider billed.
    pub completion_tokens: Option<i64>,
    /// Prompt tokens served from the provider's cache, at a fraction of the
    /// price — the share of a saving that was never going to cost full rate.
    pub cache_read_tokens: Option<i64>,
    /// Prompt tokens written into the provider's cache.
    pub cache_write_tokens: Option<i64>,
    /// What the prompt would have billed uncompressed, when measured.
    pub shadow_prompt_tokens: Option<i64>,
    /// Retrieval rounds inside this request.
    pub retrieve_rounds: i64,
    /// Tokens re-injected across those rounds.
    pub retrieve_tokens_injected: i64,
    /// Time waiting on the upstream, in milliseconds.
    pub upstream_ms: Option<f64>,
    /// Total time in the proxy, in milliseconds.
    pub total_ms: Option<f64>,
    /// Error text, if it failed.
    pub error: Option<String>,
}

/// One request's economy: compression, retrievals and proxy row joined on
/// `request_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestEconomy {
    /// Tenant.
    pub tenant: String,
    /// The request.
    pub request_id: String,
    /// Earliest event time for the request.
    pub time_ms: i64,
    /// Mode of its first compression, absent if it was never compressed.
    pub mode: Option<String>,
    /// Model, as the compression recorded it.
    pub model: Option<String>,
    /// Surface that compressed it.
    pub surface: Option<String>,
    /// Compression events under this id. More than one is normal on the proxy:
    /// an agent loop re-compresses the conversation on every round.
    pub compressions: u64,
    /// Estimated tokens before compression, summed.
    pub tokens_in: i64,
    /// Estimated tokens after compression, summed.
    pub tokens_out: i64,
    /// Credit for this request.
    pub saved_gross: i64,
    /// Debit for this request.
    pub retrieved_tokens: i64,
    /// `saved_gross - retrieved_tokens`; may be negative.
    pub saved_net: i64,
    /// Retrieval attempts stamped with this id.
    pub retrievals: u64,
    /// Attempts that found their fragment.
    pub retrieval_hits: u64,
    /// The proxy's row, when the request went through the proxy.
    pub proxy: Option<ProxyRow>,
}

impl StatsReader {
    /// Messages per detected content type, busiest first.
    ///
    /// `content_types` is a JSON object per event, so this unfolds it with
    /// `json_each` rather than storing one row per type: the map belongs to the
    /// request, and splitting it at write time would have made every other
    /// query count requests more than once.
    /// What each upstream mount carried, busiest first.
    ///
    /// Joined to `proxy_requests` for the hosts rather than read from
    /// `optimization_events` alone: the event knows the mount it was compressed
    /// for, the proxy row knows where the bytes went, and under a subscription
    /// those differ.
    pub fn by_provider(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<ProviderCoverage>, StatsError> {
        let mut stmt = self.conn.prepare_cached(
            // Two things a plain `LEFT JOIN proxy_requests ON request_id` got
            // wrong. It fanned out: a request id shared by N proxy rows (a
            // retried request, a client that reuses its `x-request-id`)
            // counted the compression N times. And it did not name the tenant,
            // so another tenant's row with the same id put its upstream host in
            // this tenant's report. The sums are taken over the events alone,
            // and the hosts looked up beside them, in this tenant only.
            // Materialize only the window's narrow projection once. Aggregate
            // totals independently of retries and keep reused IDs outside
            // this window out of the host list.
            "WITH events AS MATERIALIZED (
              SELECT coalesce(provider, '') AS provider, request_id, tokens_in,
                     CASE WHEN outcome='discarded' THEN tokens_in ELSE tokens_out END AS tokens_out
              FROM optimization_events WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3
             ), totals AS (
              SELECT provider, count(*) AS requests, sum(tokens_in) AS tokens_in, sum(tokens_out) AS tokens_out
              FROM events GROUP BY provider
             ), hosts AS (
              SELECT e.provider, json_group_array(DISTINCT p.upstream) AS names
              FROM (SELECT DISTINCT provider,request_id FROM events) e
              JOIN proxy_requests p ON p.tenant=?1 AND p.request_id=e.request_id
              WHERE p.time_ms>=?2 AND p.time_ms<?3 AND p.upstream<>''
              GROUP BY e.provider
             )
             SELECT t.provider,t.requests,t.tokens_in,t.tokens_out,coalesce(h.names,'[]')
             FROM totals t LEFT JOIN hosts h ON h.provider=t.provider ORDER BY t.tokens_in DESC,t.provider",
        )?;
        let rows = stmt.query_map((tenant, from_ms, to_ms), |row| {
            let tokens_in: i64 = row.get(2)?;
            let tokens_out: i64 = row.get(3)?;
            let mut hosts: Vec<String> =
                serde_json::from_str(&row.get::<_, String>(4)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        4,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
            hosts.sort_unstable();
            Ok(ProviderCoverage {
                provider: row.get(0)?,
                requests: row.get(1)?,
                tokens_in,
                tokens_out,
                saved: tokens_in - tokens_out,
                ratio: if tokens_in > 0 {
                    (tokens_in - tokens_out) as f64 / tokens_in as f64
                } else {
                    0.0
                },
                hosts,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// One request, joined across compression, retrieval and proxy rows.
    ///
    /// `None` only when the id is unknown to all three tables. A request that
    /// was proxied but never compressed still has an economy — a zero one — and
    /// hiding it would make "no savings" indistinguishable from "no such
    /// request".
    pub fn request(
        &self,
        tenant: &str,
        request_id: &str,
    ) -> Result<Option<RequestEconomy>, StatsError> {
        let (compressions, tokens_in, tokens_out, first_opt_time) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(tokens_in),0), COALESCE(SUM((CASE WHEN coalesce(outcome,'') = 'discarded' THEN tokens_in ELSE tokens_out END)),0), MIN(time_ms)
             FROM optimization_events WHERE tenant = ?1 AND request_id = ?2",
            (tenant, request_id),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            },
        )?;

        let head = self
            .conn
            .query_row(
                // `+tenant`: look the request up on `oe_request`, not by
                // walking the tenant's history in time order (see
                // `retention::rollup_on`).
                "SELECT mode, model, surface FROM optimization_events
                 WHERE +tenant = ?1 AND request_id = ?2
                 ORDER BY time_ms, id LIMIT 1",
                (tenant, request_id),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;

        let (retrievals, hits, retrieved_tokens) = self.retrieval_totals(
            "tenant = ?1 AND request_id = ?2",
            rusqlite::params![tenant, request_id],
        )?;

        let proxy = self
            .conn
            .query_row(
                "SELECT time_ms, api_family, model, upstream, status, stream,
                        prompt_tokens, completion_tokens, cache_read_tokens, cache_write_tokens,
                        shadow_prompt_tokens, retrieve_rounds, retrieve_tokens_injected,
                        upstream_ms, total_ms, error
                 FROM proxy_requests WHERE +tenant = ?1 AND request_id = ?2
                 ORDER BY time_ms, id LIMIT 1",
                (tenant, request_id),
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        ProxyRow {
                            api_family: row.get(1)?,
                            model: row.get(2)?,
                            upstream: row.get(3)?,
                            status: row.get(4)?,
                            stream: row.get::<_, i64>(5)? != 0,
                            prompt_tokens: row.get(6)?,
                            completion_tokens: row.get(7)?,
                            cache_read_tokens: row.get(8)?,
                            cache_write_tokens: row.get(9)?,
                            shadow_prompt_tokens: row.get(10)?,
                            retrieve_rounds: row.get(11)?,
                            retrieve_tokens_injected: row.get(12)?,
                            upstream_ms: row.get(13)?,
                            total_ms: row.get(14)?,
                            error: row.get(15)?,
                        },
                    ))
                },
            )
            .optional()?;

        if compressions == 0 && retrievals == 0 && proxy.is_none() {
            return Ok(None);
        }

        let (mode, model, surface) = match head {
            Some((mode, model, surface)) => (Some(mode), model, Some(surface)),
            None => (None, None, None),
        };
        let proxy_time = proxy.as_ref().map(|(time_ms, _)| *time_ms);
        let time_ms = match (first_opt_time, proxy_time) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => 0,
        };
        let saved_gross = tokens_in - tokens_out;

        Ok(Some(RequestEconomy {
            tenant: tenant.to_string(),
            request_id: request_id.to_string(),
            time_ms,
            mode,
            model: model.or_else(|| proxy.as_ref().and_then(|(_, p)| p.model.clone())),
            surface,
            compressions: compressions as u64,
            tokens_in,
            tokens_out,
            saved_gross,
            retrieved_tokens,
            saved_net: saved_gross - retrieved_tokens,
            retrievals: retrievals as u64,
            retrieval_hits: hits as u64,
            proxy: proxy.map(|(_, p)| p),
        }))
    }
}
