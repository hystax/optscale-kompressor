//! Read-only queries over `stats.db`, and the token economy they report.
//!
//! # Gross, net, and why the difference is the whole point
//!
//! Compression credits `tokens_in - tokens_out` on every request. Summed over a
//! window that is `saved_gross`, and it is the number everyone wants to quote.
//!
//! In [`Mode::Recoverable`](kompressor_engine::types::Mode::Recoverable) it is
//! not the number. Every elision is stashed behind a handle, and every handle
//! the model asks for re-injects its fragment into a later prompt, which the
//! provider bills again. So the honest figure is
//!
//! ```text
//! saved_net = saved_gross - Σ returned_tokens over retrievals that found something
//! ```
//!
//! Only found retrievals are a debit: a miss returns a short "no such fragment"
//! and costs nothing worth counting, and charging for it would make an
//! over-aggressive TTL look like an expense instead of a bug.
//!
//! **Net can go negative, and the reader reports it negative.** A retrieved
//! fragment re-enters the prompt, is compressed again on the next turn, and can
//! be retrieved again — around the proxy's agent loop, one request retrieving
//! ~28 KB over ten rounds re-injected roughly 67K tokens against about 7K
//! saved. A UI that shows only gross cannot show that happening, so callers
//! must display net. Gross without net is not a summary of this system, it is
//! an advertisement for it.
//!
//! # The limitation net does not fix
//!
//! A windowed sum of gross **over-counts in agent loops**. Every turn re-sends
//! the whole growing history, the engine compresses all of it again, and the
//! same bytes are credited on every request in the window. This is per-call
//! gross, not unique bytes, and nothing in this schema can deduplicate it: that
//! needs conversation identity, which the surfaces do not carry. The size of
//! the error is known, not theoretical — a measured A/B on this workload put
//! the honest per-turn saving at roughly a tenth of what the equivalent
//! windowed histogram reported.
//!
//! Two smaller biases in the same direction, recorded so nobody rediscovers
//! them as bugs: a compression event exists even when the provider bills that
//! prefix as a cache read at a fraction of the price, so tokens saved are not
//! dollars saved; and the framing tokens a retrieval tool call costs are not
//! measured at all. Where the proxy saw provider usage,
//! [`ProxyRow::prompt_tokens`] is what was actually billed and is the number to
//! check an estimate against.

mod buckets;
mod proxy_rows;
mod retrievals;
mod sessions;
mod summary;
mod upkeep;

use rusqlite::Connection;
use std::path::Path;

use crate::error::StatsError;
use crate::schema;

pub use buckets::{Bucket, BucketRow, DailyRollup};
pub use proxy_rows::{ProviderCoverage, ProxyRow, RequestEconomy};
pub use retrievals::{RefAsk, RefCount, RefHistory, RetrievalSummary, TOP_REFS_LIMIT};
pub use sessions::SessionOutcome;
pub use summary::{ModeTotals, Summary, SurfaceTotals, TypeCoverage};

const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;

/// Read-only access to `stats.db`.
pub struct StatsReader {
    pub(crate) conn: Connection,
    /// Whether `retrieval_events` has the `withheld` column, which schema v10
    /// adds.
    ///
    /// Probed because the reader opens read-only and therefore never migrates:
    /// the writer upgrades the database when the server starts, so a `stats`
    /// command run against a database no current writer has opened yet sees
    /// the old shape. Selecting the column unconditionally turned that into a
    /// hard `no such column` failure for every retrieval query — measured on a
    /// v9 database, which is what every installation has before it restarts.
    ///
    /// A database without the column recorded no refusals, so reporting zero
    /// is not a degraded answer, it is the right one.
    has_withheld: bool,
}

impl StatsReader {
    /// Open `path` read-only. The file must already exist — the reader does not
    /// create or migrate anything, so a typo in a path reads as an error rather
    /// than as an empty report.
    pub fn open(path: impl AsRef<Path>) -> Result<StatsReader, StatsError> {
        let conn = schema::open_read_only(path.as_ref())?;
        let has_withheld = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('retrieval_events') WHERE name = 'withheld'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        Ok(StatsReader { conn, has_withheld })
    }

    /// `withheld = 0` where the column exists, and the constant true where it
    /// does not — so a query reads "the asks that reached the store" on either
    /// shape. See [`StatsReader::has_withheld`].
    pub(crate) fn served(&self) -> &'static str {
        if self.has_withheld {
            "withheld = 0"
        } else {
            "1"
        }
    }
}

/// A text column read in place, without copying it out of the row.
pub(crate) fn text<'r>(
    row: &'r rusqlite::Row<'_>,
    at: usize,
) -> Result<Option<&'r str>, StatsError> {
    Ok(row
        .get_ref(at)?
        .as_str_or_null()
        .map_err(rusqlite::Error::from)?)
}

/// `numerator / denominator`, or zero when there is nothing to divide.
pub(crate) fn ratio(numerator: i64, denominator: i64) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
}
