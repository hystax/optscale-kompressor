//! What the tool definitions cost.

use std::collections::BTreeMap;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::growth::MAX_CONVERSATIONS;
use super::{MAX_ROWS, Timeline, USAGE, band, share, usage};
use crate::breakdown::{Billed, Prices};
use crate::context::PrefixObservation;
use crate::reader::text;
use crate::{StatsError, StatsReader};

/// Rendered tools per request: label and exclusive upper bound.
pub const TOOL_BANDS: &[(&str, Option<i64>)] = &[
    ("none", Some(1)),
    ("1–9", Some(10)),
    ("10–24", Some(25)),
    ("25–49", Some(50)),
    ("50–99", Some(100)),
    ("100+", None),
];

// ------------------------------------------------------------ tool overhead

/// Tool definitions over some set of observed requests.
///
/// Sizes are bytes of request JSON as sent upstream. Tokens are an estimate:
/// the request's billed input split by share of bytes. Their cost takes them
/// as the first tokens of the prompt, where a provider renders them, so they
/// are priced as cache reads as far as the request's reads go.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolLoad {
    pub requests: u64,
    pub body_bytes: u64,
    pub tools_bytes: u64,
    pub system_bytes: u64,
    pub messages_bytes: u64,
    /// `tools_bytes / body_bytes`.
    pub tools_share: Option<f64>,
    pub tools_per_request: Option<f64>,
    pub tools_bytes_per_request: Option<f64>,
    /// Bytes `proxy.tools_compact` took out, already gone from the sizes
    /// above, and bytes it would take out where it is off.
    pub compacted_bytes: u64,
    pub compactable_bytes: u64,
    pub estimated_tokens: i64,
    pub estimated_cost: f64,
    /// For the average. Not part of the report: flattened into a row that has
    /// a `tools` of its own, it would replace it.
    #[serde(skip)]
    rendered: u64,
}

impl ToolLoad {
    pub(super) fn add(&mut self, seen: &PrefixObservation, tokens: i64, cost: f64) {
        let compacted = seen.tools_compacted_bytes;
        self.requests += 1;
        self.body_bytes += u64::from(seen.body_bytes.saturating_sub(compacted));
        self.tools_bytes += u64::from(seen.tools_bytes.saturating_sub(compacted));
        self.system_bytes += u64::from(seen.system_bytes);
        self.messages_bytes += u64::from(seen.messages_bytes);
        self.compacted_bytes += u64::from(compacted);
        self.compactable_bytes += u64::from(seen.tools_compactable_bytes);
        self.rendered += u64::from(seen.tools_count);
        self.estimated_tokens += tokens;
        self.estimated_cost += cost;
    }

    pub(super) fn finish(&mut self) {
        let requests = self.requests as f64;
        self.tools_share = share(self.tools_bytes as f64, self.body_bytes as f64);
        self.tools_per_request = share(self.rendered as f64, requests);
        self.tools_bytes_per_request = share(self.tools_bytes as f64, requests);
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolPoint {
    pub bucket_ms: i64,
    #[serde(flatten)]
    pub load: ToolLoad,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolModel {
    pub api_family: String,
    pub model: String,
    /// Requests that load tools on demand, and so render fewer than they have.
    pub deferring_requests: u64,
    #[serde(flatten)]
    pub load: ToolLoad,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolBand {
    /// Rendered tools per request.
    pub tools: String,
    #[serde(flatten)]
    pub load: ToolLoad,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolConversation {
    pub conversation: String,
    /// The model of its latest request.
    pub model: String,
    pub last_ms: i64,
    /// Fewest and most tools any of its requests rendered.
    pub fewest_tools: u32,
    pub most_tools: u32,
    #[serde(flatten)]
    pub load: ToolLoad,
}

/// What tool definitions take of each request.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket_ms: i64,
    /// False when the database predates schema v15 and holds no observations.
    pub available: bool,
    /// Client model requests in the window. `total.requests` of them carry an
    /// observation; nothing below covers the others.
    pub requests: u64,
    pub total: ToolLoad,
    /// Billed input and cost of the observed requests, which the estimates
    /// are shares of.
    pub input: i64,
    pub cost: f64,
    pub estimated_token_share: Option<f64>,
    pub estimated_cost_share: Option<f64>,
    pub timeline: Vec<ToolPoint>,
    pub by_model: Vec<ToolModel>,
    pub by_count: Vec<ToolBand>,
    /// Costliest tool lists first, at most [`MAX_CONVERSATIONS`].
    pub top: Vec<ToolConversation>,
    pub truncated: bool,
}

/// Estimated tokens and input-equivalent cost of a request's tool definitions.
fn tool_estimate(seen: &PrefixObservation, billed: &Billed, prices: Prices) -> (i64, f64) {
    let body = seen.body_bytes.saturating_sub(seen.tools_compacted_bytes);
    let tools = seen.tools_bytes.saturating_sub(seen.tools_compacted_bytes);
    let Some(part) = share(f64::from(tools), f64::from(body)) else {
        return (0, 0.0);
    };
    let tokens = billed.input as f64 * part.min(1.0);
    let read = tokens.min(billed.read as f64);
    // What was not read was written or fresh, at whatever the two averaged.
    let rest = share(
        billed.cost - billed.read as f64 * prices.read,
        (billed.input - billed.read) as f64,
    );
    let cost = read * prices.read + (tokens - read) * rest.unwrap_or(0.0);
    (tokens.round() as i64, cost)
}

impl StatsReader {
    /// Tool-definition overhead for `tenant` over `[from_ms, to_ms)`.
    pub fn tool_overhead(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<ToolReport, StatsError> {
        let mut timeline: Timeline<ToolLoad> = Timeline::new(from_ms, to_ms);
        let mut report = ToolReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            bucket_ms: timeline.bucket_ms,
            available: self.has_observations(),
            by_count: TOOL_BANDS
                .iter()
                .map(|(label, _)| ToolBand {
                    tools: (*label).to_string(),
                    ..ToolBand::default()
                })
                .collect(),
            ..ToolReport::default()
        };
        if !report.available {
            return Ok(report);
        }
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT time_ms, conversation, prefix_json, {USAGE}
               FROM proxy_requests
              WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3 AND keep_warm = 0
                AND api_family <> 'passthrough' AND coalesce(status, 0) <> 101
              ORDER BY time_ms DESC, id DESC LIMIT ?4"
        ))?;
        let mut rows = stmt.query(params![tenant, from_ms, to_ms, (MAX_ROWS + 1) as i64])?;
        let mut models: BTreeMap<(String, String), ToolModel> = BTreeMap::new();
        let mut conversations: BTreeMap<String, ToolConversation> = BTreeMap::new();
        let mut read = 0;
        while let Some(row) = rows.next()? {
            read += 1;
            if read > MAX_ROWS {
                report.truncated = true;
                break;
            }
            report.requests += 1;
            // A row this build cannot read is unobserved, not fatal.
            let Some(seen) =
                text(row, 2)?.and_then(|json| serde_json::from_str::<PrefixObservation>(json).ok())
            else {
                continue;
            };
            let time_ms: i64 = row.get(0)?;
            let conversation: Option<String> = row.get(1)?;
            let (family, model, prices, billed) = usage(row, 3)?;
            let billed = billed.unwrap_or_default();
            let (tokens, cost) = tool_estimate(&seen, &billed, prices);
            report.input += billed.input;
            report.cost += billed.cost;
            report.total.add(&seen, tokens, cost);
            timeline.at(time_ms).add(&seen, tokens, cost);
            report.by_count[band(TOOL_BANDS, i64::from(seen.tools_count))]
                .load
                .add(&seen, tokens, cost);
            if let Some(id) = conversation {
                let entry = conversations
                    .entry(id)
                    .or_insert_with_key(|id| ToolConversation {
                        conversation: id.clone(),
                        // Newest first: the first row seen is the latest.
                        model: model.clone(),
                        last_ms: time_ms,
                        fewest_tools: seen.tools_count,
                        ..ToolConversation::default()
                    });
                entry.fewest_tools = entry.fewest_tools.min(seen.tools_count);
                entry.most_tools = entry.most_tools.max(seen.tools_count);
                entry.load.add(&seen, tokens, cost);
            }
            let entry = models
                .entry((family, model))
                .or_insert_with_key(|(family, model)| ToolModel {
                    api_family: family.clone(),
                    model: model.clone(),
                    ..ToolModel::default()
                });
            entry.deferring_requests += u64::from(seen.tools_deferred > 0 || seen.tool_search);
            entry.load.add(&seen, tokens, cost);
        }

        report.total.finish();
        report.estimated_token_share =
            share(report.total.estimated_tokens as f64, report.input as f64);
        report.estimated_cost_share = share(report.total.estimated_cost, report.cost);
        report.timeline = timeline
            .finish()
            .into_iter()
            .map(|(bucket_ms, mut load)| {
                load.finish();
                ToolPoint { bucket_ms, load }
            })
            .collect();
        for band in &mut report.by_count {
            band.load.finish();
        }
        report.by_model = models.into_values().collect();
        report.by_model.iter_mut().for_each(|m| m.load.finish());
        report
            .by_model
            .sort_by(|a, b| b.load.estimated_cost.total_cmp(&a.load.estimated_cost));
        report.top = conversations.into_values().collect();
        report
            .top
            .sort_by(|a, b| b.load.estimated_cost.total_cmp(&a.load.estimated_cost));
        report.top.truncate(MAX_CONVERSATIONS);
        report.top.iter_mut().for_each(|c| c.load.finish());
        Ok(report)
    }
}
