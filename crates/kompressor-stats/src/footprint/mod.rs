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

mod growth;
mod missed;
mod tools;

use std::collections::BTreeMap;

use crate::breakdown::{Billed, Prices, prices};
use crate::live::bucket_for;

pub use growth::{
    ContextConversation, ContextPoint, ContextReport, GrowthStep, LARGE_CONTEXT, MAX_CONVERSATIONS,
    PeakBand, SHRINK_FLOOR, SIZE_BANDS, SizeBand, TURN_BANDS,
};
pub use missed::{MissedBuild, MissedPoint, MissedReason, MissedReport, Skipped, skip_group};
pub use tools::{
    TOOL_BANDS, ToolBand, ToolConversation, ToolLoad, ToolModel, ToolPoint, ToolReport,
};

/// Rows a report reads, newest first. Past it the report says so.
pub const MAX_ROWS: usize = 200_000;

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

#[cfg(test)]
mod tests;
