//! Three reports on what fills the prompt, each over time:
//!
//! - **context growth**: how large the prompt is on each turn, how it grows
//!   with a conversation's length, and what the turns past [`LARGE_CONTEXT`]
//!   cost.
//! - **missed savings**: the tokens the engine was shown and left alone, by
//!   reason, over time and by build. `stats skips` gives one total per reason;
//!   this says whether it is getting better and which release moved it.
//! - **tool overhead**: the share of each request that is tool definitions,
//!   with an estimate of its tokens and cost.
//!
//! Nothing here adds a table, a column or a view, and each report is one
//! statement however long the window: rows are read once, newest first up to
//! [`MAX_ROWS`], and every breakdown is filled as they pass.

use std::collections::{BTreeMap, HashMap};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::breakdown::{Billed, Prices, prices};
use crate::context::PrefixObservation;
use crate::live::bucket_for;
use crate::reader::text;
use crate::{StatsError, StatsReader};

/// Rows a report reads, newest first. Past it the report says so.
pub const MAX_ROWS: usize = 200_000;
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
/// Rendered tools per request: label and exclusive upper bound.
pub const TOOL_BANDS: &[(&str, Option<i64>)] = &[
    ("none", Some(1)),
    ("1–9", Some(10)),
    ("10–24", Some(25)),
    ("25–49", Some(50)),
    ("50–99", Some(100)),
    ("100+", None),
];

/// The index of the band `value` falls in.
fn band(bands: &[(&str, Option<i64>)], value: i64) -> usize {
    bands
        .iter()
        .position(|(_, upto)| upto.is_none_or(|upto| value < upto))
        .unwrap_or(bands.len() - 1)
}

fn share(part: f64, whole: f64) -> Option<f64> {
    (whole > 0.0).then_some(part / whole)
}

/// The value at `q` of `values` by nearest rank, so always one that occurred.
fn quantile(values: &mut [i64], q: f64) -> Option<i64> {
    values.sort_unstable();
    let rank = (q * values.len() as f64).ceil() as usize;
    values.get(rank.saturating_sub(1)).copied()
}

/// The points of a timeline, by position. Gaps between two points that have
/// data are filled, since the pages draw points evenly spaced.
struct Timeline<P> {
    from_ms: i64,
    bucket_ms: i64,
    points: BTreeMap<i64, P>,
}

impl<P: Default> Timeline<P> {
    fn new(from_ms: i64, to_ms: i64) -> Self {
        Timeline {
            from_ms,
            bucket_ms: bucket_for(to_ms.saturating_sub(from_ms)),
            points: BTreeMap::new(),
        }
    }

    fn at(&mut self, time_ms: i64) -> &mut P {
        self.points
            .entry((time_ms - self.from_ms) / self.bucket_ms)
            .or_default()
    }

    /// Every bucket from the first with data to the last, with its start.
    fn finish(mut self) -> Vec<(i64, P)> {
        let (Some(first), Some(last)) = (
            self.points.keys().next().copied(),
            self.points.keys().next_back().copied(),
        ) else {
            return Vec::new();
        };
        (first..=last)
            .map(|i| {
                let point = self.points.remove(&i).unwrap_or_default();
                (self.from_ms + i * self.bucket_ms, point)
            })
            .collect()
    }
}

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
struct Turn {
    time_ms: i64,
    model: String,
    conversation: Option<String>,
    billed: Billed,
    prices: Prices,
    /// Upstream calls the usage is summed over.
    calls: i64,
    upstream_ms: Option<f64>,
}

impl Turn {
    fn context(&self) -> i64 {
        self.billed.input / self.calls
    }

    fn beyond(&self) -> i64 {
        (self.billed.input - LARGE_CONTEXT * self.calls).max(0)
    }
}

#[derive(Default)]
struct ConversationAcc {
    row: ContextConversation,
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

// ----------------------------------------------------------- missed savings

/// Tokens left alone, by what kind of reason it was.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Skipped {
    /// Inside the provider's cached prefix. Rewriting these would cost more
    /// than it saved, so they are not a missed saving.
    pub frozen: i64,
    /// Protected by role or flag.
    pub protected: i64,
    /// A compressor looked and declined, or there is none for the type.
    pub declined: i64,
    /// Too short to try, or the saving was under the minimum.
    pub small: i64,
    /// Kept whole because the model had asked for it back, or read it again.
    pub kept: i64,
    pub other: i64,
}

impl Skipped {
    fn slot(&mut self, group: &str) -> &mut i64 {
        match group {
            "frozen" => &mut self.frozen,
            "protected" => &mut self.protected,
            "declined" => &mut self.declined,
            "small" => &mut self.small,
            "kept" => &mut self.kept,
            _ => &mut self.other,
        }
    }

    /// What a better compressor or a looser setting could still reach.
    fn reachable(&self) -> i64 {
        self.declined + self.small + self.kept
    }
}

/// Which field of [`Skipped`] a `skipped_by_reason` key counts under.
pub fn skip_group(reason: &str) -> &'static str {
    match reason {
        "protected:frozen" => "frozen",
        "retrieved_before" | "read_again" => "kept",
        r if r.starts_with("protected:") => "protected",
        r if r.starts_with("declined:") => "declined",
        r if r.starts_with("below_") => "small",
        _ => "other",
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedReason {
    pub reason: String,
    /// See [`skip_group`].
    pub group: String,
    pub messages: i64,
    /// Summed over every run. A client re-sends its history on each turn, so
    /// one message counts once per turn it was sent on.
    pub tokens: i64,
    /// The most any one run of each conversation left for this reason, added
    /// up: about what was distinct, and never more than `tokens`. Runs of no
    /// known conversation count in full.
    pub distinct_tokens: i64,
    /// `tokens` over the tokens the engine was shown, in the window and in
    /// each half of it.
    pub input_share: Option<f64>,
    pub first_half_share: Option<f64>,
    pub second_half_share: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedPoint {
    pub bucket_ms: i64,
    pub runs: u64,
    pub tokens_in: i64,
    pub saved: i64,
    pub skipped: Skipped,
    /// Reachable tokens over `tokens_in`.
    pub reachable_share: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedBuild {
    /// Empty when the run carried no context.
    pub build_version: String,
    pub first_ms: i64,
    pub last_ms: i64,
    pub runs: u64,
    pub tokens_in: i64,
    pub saved: i64,
    pub reduction: Option<f64>,
    pub skipped: Skipped,
    pub reachable_share: Option<f64>,
}

/// Tokens the engine was shown and left alone.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket_ms: i64,
    /// Runs that recorded their skip reasons, and runs that did not, which
    /// are in no other figure here.
    pub runs: u64,
    pub unrecorded: u64,
    pub tokens_in: i64,
    /// Engine credit, discarded rewrites excluded.
    pub saved: i64,
    pub reduction: Option<f64>,
    pub skipped: Skipped,
    pub reachable: i64,
    pub reachable_share: Option<f64>,
    /// `distinct_tokens` of the reachable reasons.
    pub reachable_distinct: i64,
    /// Where the window's two halves meet.
    pub half_ms: i64,
    /// Most distinct tokens first.
    pub reasons: Vec<MissedReason>,
    /// Oldest build first.
    pub builds: Vec<MissedBuild>,
    pub timeline: Vec<MissedPoint>,
    pub truncated: bool,
}

#[derive(Default)]
struct ReasonAcc {
    messages: i64,
    halves: [i64; 2],
    /// Tokens of runs with no conversation.
    loose: i64,
    /// Largest run by conversation.
    most: HashMap<u32, i64>,
}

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
    fn add(&mut self, seen: &PrefixObservation, tokens: i64, cost: f64) {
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

    fn finish(&mut self) {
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

// ------------------------------------------------------------------ reading

/// The usage columns [`usage`] reads, in its order.
const USAGE: &str = "api_family, coalesce(model, ''), prompt_tokens, cache_read_tokens,
                     cache_write_tokens, cache_write_1h_tokens, completion_tokens";

/// A row's model and bill, `None` where the provider reported no usage.
fn usage(
    row: &rusqlite::Row<'_>,
    at: usize,
) -> rusqlite::Result<(String, String, Prices, Option<Billed>)> {
    let family: String = row.get(at)?;
    let model: String = row.get(at + 1)?;
    let prices = prices(&family, Some(&model));
    let prompt: Option<i64> = row.get(at + 2)?;
    let read: Option<i64> = row.get(at + 3)?;
    let write: Option<i64> = row.get(at + 4)?;
    let billed = if prompt.is_none() && read.is_none() && write.is_none() {
        None
    } else {
        Some(Billed::of_row(
            &family,
            prices,
            [prompt, read, write, row.get(at + 5)?, row.get(at + 6)?],
        ))
    };
    Ok((family, model, prices, billed))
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

    /// Tokens the engine left alone for `tenant` over `[from_ms, to_ms)`.
    pub fn missed_savings(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<MissedReport, StatsError> {
        let mut report = MissedReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            half_ms: from_ms + (to_ms - from_ms) / 2,
            ..MissedReport::default()
        };
        // The unary plus keeps the lookup on the request-id index: without
        // planner statistics SQLite may otherwise walk the tenant's rows.
        let mut stmt = self.conn.prepare_cached(
            "SELECT o.time_ms, o.tokens_in, o.tokens_out, o.outcome,
                    o.skipped_by_reason, o.skipped_tokens_by_reason,
                    (SELECT p.conversation FROM proxy_requests p
                      WHERE p.request_id = o.request_id AND +p.tenant = o.tenant
                        AND +p.conversation IS NOT NULL
                      ORDER BY p.id LIMIT 1),
                    x.context
               FROM optimization_events o
               LEFT JOIN request_context x
                 ON x.tenant = o.tenant AND x.request_id = o.request_id
              WHERE o.tenant = ?1 AND o.time_ms >= ?2 AND o.time_ms < ?3
              ORDER BY o.time_ms DESC, o.id DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![tenant, from_ms, to_ms, (MAX_ROWS + 1) as i64])?;

        let mut timeline: Timeline<MissedPoint> = Timeline::new(from_ms, to_ms);
        let mut reasons: BTreeMap<String, ReasonAcc> = BTreeMap::new();
        let mut builds: BTreeMap<String, MissedBuild> = BTreeMap::new();
        let mut shown = [0i64; 2];
        let mut conversations: HashMap<String, u32> = HashMap::new();
        // A run's context is kilobytes and the same for the whole run.
        let mut contexts: HashMap<String, String> = HashMap::new();
        let mut read = 0;
        while let Some(row) = rows.next()? {
            read += 1;
            if read > MAX_ROWS {
                report.truncated = true;
                break;
            }
            let parse = |at: usize| -> Result<Option<BTreeMap<String, i64>>, StatsError> {
                let json = text(row, at)?;
                Ok(json.and_then(|json| serde_json::from_str(json).ok()))
            };
            let Some(tokens) = parse(5)? else {
                report.unrecorded += 1;
                continue;
            };
            let messages = parse(4)?.unwrap_or_default();
            let time_ms: i64 = row.get(0)?;
            let (tokens_in, tokens_out): (i64, i64) = (row.get(1)?, row.get(2)?);
            let discarded = text(row, 3)? == Some("discarded");
            let saved = if discarded { 0 } else { tokens_in - tokens_out };
            let half = usize::from(time_ms >= report.half_ms);
            shown[half] += tokens_in;
            let conversation = text(row, 6)?.map(|id| {
                let next = conversations.len() as u32;
                match conversations.get(id) {
                    Some(known) => *known,
                    None => *conversations.entry(id.to_string()).or_insert(next),
                }
            });

            let mut skipped = Skipped::default();
            for (reason, count) in &messages {
                match reasons.get_mut(reason) {
                    Some(acc) => acc.messages += count,
                    None => {
                        reasons.entry(reason.clone()).or_default().messages = *count;
                    }
                }
            }
            for (reason, count) in tokens {
                *skipped.slot(skip_group(&reason)) += count;
                let acc = reasons.entry(reason).or_default();
                acc.halves[half] += count;
                match conversation {
                    None => acc.loose += count,
                    Some(id) => {
                        let most = acc.most.entry(id).or_default();
                        *most = (*most).max(count);
                    }
                }
            }

            let build = match text(row, 7)? {
                None => "",
                Some(context) => {
                    if !contexts.contains_key(context) {
                        contexts.insert(context.to_string(), build_of(context));
                    }
                    contexts[context].as_str()
                }
            };
            if !builds.contains_key(build) {
                builds.insert(
                    build.to_string(),
                    MissedBuild {
                        build_version: build.to_string(),
                        first_ms: time_ms,
                        last_ms: time_ms,
                        ..MissedBuild::default()
                    },
                );
            }
            let build = builds.get_mut(build).expect("inserted above");
            build.first_ms = build.first_ms.min(time_ms);
            build.last_ms = build.last_ms.max(time_ms);
            let point = timeline.at(time_ms);
            for (runs, seen, credit, sum) in [
                (
                    &mut build.runs,
                    &mut build.tokens_in,
                    &mut build.saved,
                    &mut build.skipped,
                ),
                (
                    &mut point.runs,
                    &mut point.tokens_in,
                    &mut point.saved,
                    &mut point.skipped,
                ),
                (
                    &mut report.runs,
                    &mut report.tokens_in,
                    &mut report.saved,
                    &mut report.skipped,
                ),
            ] {
                *runs += 1;
                *seen += tokens_in;
                *credit += saved;
                sum.frozen += skipped.frozen;
                sum.protected += skipped.protected;
                sum.declined += skipped.declined;
                sum.small += skipped.small;
                sum.kept += skipped.kept;
                sum.other += skipped.other;
            }
        }

        let of = |part: i64, whole: i64| share(part as f64, whole as f64);
        report.reduction = of(report.saved, report.tokens_in);
        report.reachable = report.skipped.reachable();
        report.reachable_share = of(report.reachable, report.tokens_in);
        report.reasons = reasons
            .into_iter()
            .map(|(reason, acc)| {
                let tokens = acc.halves[0] + acc.halves[1];
                MissedReason {
                    group: skip_group(&reason).to_string(),
                    reason,
                    messages: acc.messages,
                    tokens,
                    distinct_tokens: acc.loose + acc.most.values().sum::<i64>(),
                    input_share: of(tokens, report.tokens_in),
                    first_half_share: of(acc.halves[0], shown[0]),
                    second_half_share: of(acc.halves[1], shown[1]),
                }
            })
            .collect();
        report.reachable_distinct = report
            .reasons
            .iter()
            .filter(|r| matches!(r.group.as_str(), "declined" | "small" | "kept"))
            .map(|r| r.distinct_tokens)
            .sum();
        // Stable, so equal reasons stay in name order.
        report
            .reasons
            .sort_by_key(|r| std::cmp::Reverse((r.distinct_tokens, r.messages)));
        report.builds = builds.into_values().collect();
        for build in &mut report.builds {
            build.reduction = of(build.saved, build.tokens_in);
            build.reachable_share = of(build.skipped.reachable(), build.tokens_in);
        }
        report.builds.sort_by_key(|build| build.first_ms);
        report.bucket_ms = timeline.bucket_ms;
        report.timeline = timeline
            .finish()
            .into_iter()
            .map(|(bucket_ms, point)| MissedPoint {
                bucket_ms,
                reachable_share: of(point.skipped.reachable(), point.tokens_in),
                ..point
            })
            .collect();
        Ok(report)
    }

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

/// The build a run context names, empty where it names none.
fn build_of(context: &str) -> String {
    #[derive(Deserialize)]
    struct Build {
        #[serde(default)]
        build_version: String,
    }
    serde_json::from_str::<Build>(context)
        .map(|context| context.build_version)
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "footprint_tests.rs"]
mod tests;
