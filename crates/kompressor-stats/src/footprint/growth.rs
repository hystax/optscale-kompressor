//! How large conversations get, and how fast.

use std::collections::HashMap;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::{MAX_ROWS, Timeline, USAGE, band, quantile, share, usage};
use crate::breakdown::{Billed, Prices};
use crate::{StatsError, StatsReader};

/// Conversations listed, costliest first.
pub const MAX_CONVERSATIONS: usize = 50;
/// A context larger than this is called large, in tokens.
pub const LARGE_CONTEXT: i64 = 200_000;
/// A turn has shrunk when its context is under half the turn's before it, and
/// that one was at least this large: below it, short side calls would count.
pub const SHRINK_FLOOR: i64 = 50_000;

/// Context sizes: label and exclusive upper bound, in tokens.
pub const SIZE_BANDS: &[(&str, Option<i64>)] = &[
    ("under 50K", Some(50_000)),
    ("50–100K", Some(100_000)),
    ("100–200K", Some(200_000)),
    ("200–400K", Some(400_000)),
    ("400–600K", Some(600_000)),
    ("600K+", None),
];
/// Turns into a conversation: label and exclusive upper bound.
pub const TURN_BANDS: &[(&str, Option<i64>)] = &[
    ("1", Some(2)),
    ("2–5", Some(6)),
    ("6–20", Some(21)),
    ("21–50", Some(51)),
    ("51–100", Some(101)),
    ("101–200", Some(201)),
    ("201–500", Some(501)),
    ("501+", None),
];

// ----------------------------------------------------------- context growth

/// Turns whose context fell in one size band.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SizeBand {
    pub size: String,
    pub turns: u64,
    pub billed: Billed,
    /// Of every measured turn's billed input, and of its cost.
    pub input_share: Option<f64>,
    pub cost_share: Option<f64>,
    /// Median wait for the upstream's response head.
    pub median_upstream_ms: Option<i64>,
}

/// Conversations whose largest context fell in one size band.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PeakBand {
    pub size: String,
    pub conversations: u64,
    pub turns: u64,
    pub billed: Billed,
    /// Of every measured conversation's billed input, and of its cost.
    pub input_share: Option<f64>,
    pub cost_share: Option<f64>,
}

/// Context by how far into its conversation a turn came.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GrowthStep {
    /// Position among the conversation's turns *in the window*.
    pub turns: String,
    pub samples: u64,
    pub median_context: Option<i64>,
    pub p90_context: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ContextPoint {
    pub bucket_ms: i64,
    pub turns: u64,
    /// Billed input up to [`LARGE_CONTEXT`] per upstream call, and past it.
    pub within: i64,
    pub beyond: i64,
    pub median_context: Option<i64>,
    pub largest_context: Option<i64>,
}

/// One conversation's context in the window.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ContextConversation {
    pub conversation: String,
    /// The model of its latest turn.
    pub model: String,
    pub first_ms: i64,
    pub last_ms: i64,
    pub turns: u64,
    pub first_context: i64,
    pub peak_context: i64,
    pub last_context: i64,
    /// Median change from one turn to the next.
    pub median_growth: Option<i64>,
    /// Turns under half the size of the one before: the client compacted, or
    /// a smaller side call shares the conversation's opening.
    pub shrinks: u64,
    pub billed: Billed,
    pub cost_share: Option<f64>,
    pub beyond: i64,
    pub beyond_cost: f64,
}

/// How large prompts are, how they get there and what the large ones cost.
///
/// *Context* is the prompt of one upstream call, however it was billed. A
/// request that spent retrieval rounds reports the usage of all its calls
/// added up, so its context is that sum over the calls made.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ContextReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket_ms: i64,
    pub large_context: i64,
    /// Client turns with usage reported, and those without.
    pub turns: u64,
    pub unmeasured: u64,
    /// Measured turns filed under no conversation: in the bands and the
    /// timeline, not in anything per conversation.
    pub without_conversation: u64,
    pub conversations: u64,
    /// Conversations that passed `large_context` at least once.
    pub large_conversations: u64,
    pub billed: Billed,
    pub median_context: Option<i64>,
    pub largest_context: Option<i64>,
    /// Billed input past `large_context`, and the least it cost: every one of
    /// those tokens at the cache-read price.
    pub beyond: i64,
    pub beyond_cost: f64,
    pub beyond_cost_share: Option<f64>,
    pub by_size: Vec<SizeBand>,
    pub by_peak: Vec<PeakBand>,
    pub growth: Vec<GrowthStep>,
    pub timeline: Vec<ContextPoint>,
    /// Costliest first, at most [`MAX_CONVERSATIONS`].
    pub top: Vec<ContextConversation>,
    pub truncated: bool,
}

/// A client turn the provider reported usage for.
pub(super) struct Turn {
    pub(super) time_ms: i64,
    pub(super) model: String,
    pub(super) conversation: Option<String>,
    pub(super) billed: Billed,
    pub(super) prices: Prices,
    /// Upstream calls the usage is summed over.
    calls: i64,
    upstream_ms: Option<f64>,
}

impl Turn {
    pub(super) fn context(&self) -> i64 {
        self.billed.input / self.calls
    }

    pub(super) fn beyond(&self) -> i64 {
        (self.billed.input - LARGE_CONTEXT * self.calls).max(0)
    }
}

#[derive(Default)]
pub(super) struct ConversationAcc {
    pub(super) row: ContextConversation,
    changes: Vec<i64>,
}

/// Everything in the context report that follows from its turns, which are in
/// time order. Pure, so the arithmetic is testable without a database.
fn context_of(turns: &[Turn], report: &mut ContextReport) {
    let mut by_size: Vec<(SizeBand, Vec<i64>)> = SIZE_BANDS
        .iter()
        .map(|(label, _)| {
            let band = SizeBand {
                size: (*label).to_string(),
                ..SizeBand::default()
            };
            (band, Vec::new())
        })
        .collect();
    let mut steps: Vec<Vec<i64>> = vec![Vec::new(); TURN_BANDS.len()];
    let mut timeline: Timeline<(ContextPoint, Vec<i64>)> =
        Timeline::new(report.from_ms, report.to_ms);
    let mut conversations: HashMap<&str, ConversationAcc> = HashMap::new();
    let mut contexts = Vec::with_capacity(turns.len());

    for turn in turns {
        let (context, beyond) = (turn.context(), turn.beyond());
        let beyond_cost = beyond as f64 * turn.prices.read;
        contexts.push(context);
        report.billed.add(&turn.billed);
        report.beyond += beyond;
        report.beyond_cost += beyond_cost;

        let (size, waits) = &mut by_size[band(SIZE_BANDS, context)];
        size.turns += 1;
        size.billed.add(&turn.billed);
        waits.extend(turn.upstream_ms.map(|ms| ms.round() as i64));

        let (point, seen) = timeline.at(turn.time_ms);
        point.turns += 1;
        point.within += turn.billed.input - beyond;
        point.beyond += beyond;
        seen.push(context);

        let Some(id) = turn.conversation.as_deref() else {
            report.without_conversation += 1;
            continue;
        };
        let ConversationAcc { row, changes } = conversations.entry(id).or_default();
        if row.turns == 0 {
            row.conversation = id.to_string();
            row.first_ms = turn.time_ms;
            row.first_context = context;
        } else {
            changes.push(context - row.last_context);
            if row.last_context >= SHRINK_FLOOR && context * 2 < row.last_context {
                row.shrinks += 1;
            }
        }
        row.turns += 1;
        row.last_ms = turn.time_ms;
        row.last_context = context;
        row.peak_context = row.peak_context.max(context);
        row.model.clone_from(&turn.model);
        row.billed.add(&turn.billed);
        row.beyond += beyond;
        row.beyond_cost += beyond_cost;
        steps[band(TURN_BANDS, row.turns as i64)].push(context);
    }

    report.turns = turns.len() as u64;
    report.billed.finish();
    let (input, cost) = (report.billed.input as f64, report.billed.cost);
    report.beyond_cost_share = share(report.beyond_cost, cost);
    report.largest_context = contexts.iter().copied().max();
    report.median_context = quantile(&mut contexts, 0.5);
    report.by_size = by_size
        .into_iter()
        .map(|(mut band, mut waits)| {
            band.billed.finish();
            band.input_share = share(band.billed.input as f64, input);
            band.cost_share = share(band.billed.cost, cost);
            band.median_upstream_ms = quantile(&mut waits, 0.5);
            band
        })
        .collect();
    report.growth = TURN_BANDS
        .iter()
        .zip(&mut steps)
        .map(|((label, _), contexts)| GrowthStep {
            turns: (*label).to_string(),
            samples: contexts.len() as u64,
            median_context: quantile(contexts, 0.5),
            p90_context: quantile(contexts, 0.9),
        })
        .collect();
    report.bucket_ms = timeline.bucket_ms;
    report.timeline = timeline
        .finish()
        .into_iter()
        .map(|(bucket_ms, (point, mut seen))| ContextPoint {
            bucket_ms,
            largest_context: seen.iter().copied().max(),
            median_context: quantile(&mut seen, 0.5),
            ..point
        })
        .collect();

    // By id first: sums of floats and ties both depend on the order visited.
    let mut rows: Vec<ContextConversation> = conversations
        .into_values()
        .map(
            |ConversationAcc {
                 mut row,
                 mut changes,
             }| {
                row.median_growth = quantile(&mut changes, 0.5);
                row
            },
        )
        .collect();
    rows.sort_unstable_by(|a, b| a.conversation.cmp(&b.conversation));
    report.conversations = rows.len() as u64;
    let mut peaks: Vec<PeakBand> = SIZE_BANDS
        .iter()
        .map(|(label, _)| PeakBand {
            size: (*label).to_string(),
            ..PeakBand::default()
        })
        .collect();
    let mut all = Billed::default();
    for row in &mut rows {
        let peak = &mut peaks[band(SIZE_BANDS, row.peak_context)];
        peak.conversations += 1;
        peak.turns += row.turns;
        peak.billed.add(&row.billed);
        all.add(&row.billed);
        report.large_conversations += u64::from(row.peak_context > LARGE_CONTEXT);
        row.billed.finish();
    }
    for peak in &mut peaks {
        peak.billed.finish();
        peak.input_share = share(peak.billed.input as f64, all.input as f64);
        peak.cost_share = share(peak.billed.cost, all.cost);
    }
    report.by_peak = peaks;
    rows.sort_by(|a, b| b.billed.cost.total_cmp(&a.billed.cost));
    rows.truncate(MAX_CONVERSATIONS);
    for row in &mut rows {
        row.cost_share = share(row.billed.cost, all.cost);
    }
    report.top = rows;
}

impl StatsReader {
    /// Context growth for `tenant` over `[from_ms, to_ms)`.
    pub fn context_growth(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<ContextReport, StatsError> {
        let mut report = ContextReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            large_context: LARGE_CONTEXT,
            ..ContextReport::default()
        };
        // A WebSocket upgrade (101) is not a turn; its frames are rows of
        // their own.
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT time_ms, conversation, retrieve_rounds, upstream_ms, {USAGE}
               FROM proxy_requests
              WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3 AND keep_warm = 0
                AND api_family <> 'passthrough' AND coalesce(status, 0) <> 101
              ORDER BY time_ms DESC, id DESC LIMIT ?4"
        ))?;
        let mut rows = stmt.query(params![tenant, from_ms, to_ms, (MAX_ROWS + 1) as i64])?;
        let mut turns = Vec::new();
        let mut read = 0;
        while let Some(row) = rows.next()? {
            read += 1;
            if read > MAX_ROWS {
                report.truncated = true;
                break;
            }
            let (_, model, prices, billed) = usage(row, 4)?;
            // A provider that reports usage of nothing measured nothing.
            let Some(billed) = billed.filter(|billed| billed.input > 0) else {
                report.unmeasured += 1;
                continue;
            };
            turns.push(Turn {
                time_ms: row.get(0)?,
                conversation: row.get(1)?,
                calls: 1 + row.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0),
                upstream_ms: row.get(3)?,
                model,
                billed,
                prices,
            });
        }
        turns.reverse();
        context_of(&turns, &mut report);
        Ok(report)
    }
}
