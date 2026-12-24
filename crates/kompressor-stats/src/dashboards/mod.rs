//! The reports behind the second set of dashboards: long-horizon trends, the
//! engine, the upstreams, compression yield by content type, and the health of
//! the ref store.
//!
//! Every report reads tables the writer already fills; nothing here needs a
//! column or an index the schema does not have. The keep-warm return view
//! lives beside the cache report it shares a walk with
//! ([`crate::cache::keepwarm`]).
//!
//! The yield and store-health reports also describe the ref store, which is a
//! different database this crate cannot open. The caller hands them the
//! store's bookkeeping as [`StoredRef`]s — a census without fragment text — and
//! the joins happen here, where they can be tested.

mod engine;
mod store_health;
mod trends;
mod upstream;
mod yield_;

pub use engine::{EngineGroup, EnginePoint, EngineReport, MAX_SLOWEST, SIZE_BUCKETS, SlowRun};
pub use store_health::{
    AGE_BUCKETS, AgeBucket, EXPIRY_BUCKETS, KindHeld, MAX_SAMPLES, StoreHealth, StorePoint,
};
pub use trends::{BuildMarker, MAX_TREND_POINTS, TrendBucket, TrendPoint, TrendsReport};
pub use upstream::{
    BURST_GAP_MS, BURST_MIN_FAILURES, FailureBurst, MAX_BURSTS, MAX_FAILURES, StatusMix,
    UpstreamFailure, UpstreamGroup, UpstreamPoint, UpstreamReport,
};
pub use yield_::{KindAskBack, StoredRef, TypeYield, YieldReport};

const DAY_MS: i64 = 86_400_000;

/// The most rows a report reads, newest first. Past it the report says it
/// was truncated rather than silently describing a sample.
pub const MAX_ROWS: usize = 200_000;

// ---------------------------------------------------------------- calendar

/// Days since 1970-01-01 for a proleptic Gregorian date (Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date `days` after 1970-01-01, as (year, month, day).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `YYYY-MM-DD` of the UTC day holding `ms`.
pub fn utc_date(ms: i64) -> String {
    let (y, m, d) = civil_from_days(ms.div_euclid(DAY_MS));
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod db_tests;
