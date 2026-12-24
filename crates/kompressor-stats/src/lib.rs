//! Append-only analytics for the compressor, and an honest savings report.
//!
//! Every surface records what it did — what it compressed, what it retrieved,
//! what it was not allowed to touch, what the provider billed — into one
//! SQLite file, off the request path. Reports are then plain SQL over those
//! rows.
//!
//! # Two things this crate is careful about
//!
//! **Recording is never allowed to cost a request.** [`StatsSink::send`] cannot
//! block and cannot fail: it pushes onto a bounded queue and, if that queue is
//! full, drops the event and increments a counter. One thread owns the
//! connection and commits a batch every [`DEFAULT_FLUSH_INTERVAL`] or every
//! [`DEFAULT_BATCH_MAX`] events. A lost row makes a report slightly wrong; a
//! blocked compression makes the product slightly broken, and the first is
//! always the better failure.
//!
//! **Savings are reported net, not gross.** Gross savings —
//! `Σ(tokens_in - tokens_out)` — ignore that in
//! [`Mode::Recoverable`](kompressor_engine::types::Mode::Recoverable) every
//! retrieval re-injects a fragment the model pays for again. [`StatsReader`]
//! reports both, and net can come out negative. The reasoning, and the
//! over-counting that net still does not fix, are written out in the [`reader`]
//! module documentation; anything that renders these numbers should read it
//! before deciding which one to put in large type.
//!
//! # Example
//!
//! ```no_run
//! use kompressor_engine::types::{Kind, Mode};
//! use kompressor_stats::{spawn, Event, OptimizationEvent, StatsConfig, StatsReader, Surface};
//!
//! let config = StatsConfig::at("/var/lib/kompressor/stats.db");
//! let (sink, handle) = spawn(&config)?;
//!
//! let mut event = OptimizationEvent::new(1_700_000_000_000, "acme", "req-1", Surface::Api, Mode::Recoverable);
//! event.tokens_in = 9_000;
//! event.tokens_out = 3_000;
//! event.record_type(Kind::Json, 2);
//! sink.send(Event::Optimization(event));
//!
//! sink.flush()?;
//! let reader = StatsReader::open(&config.path)?;
//! let summary = reader.summary("acme", 0, i64::MAX)?;
//! println!("net {} (gross {})", summary.saved_net, summary.saved_gross);
//! handle.shutdown()?;
//! # Ok::<(), kompressor_stats::StatsError>(())
//! ```

#![forbid(unsafe_code)]

pub mod advisor;
pub mod analysis;
pub mod breakdown;
pub mod cache;
pub mod config;
pub mod context;
pub mod dashboards;
pub mod error;
pub mod events;
pub mod footprint;
pub mod health;
pub mod history;
pub mod insights;
pub mod live;
pub mod prefix;
pub mod purge;
pub mod quality;
pub mod reader;
pub mod retention;
pub mod schema;
pub mod scorecards;
pub mod traffic;
pub mod writer;

pub use config::{
    DEFAULT_BATCH_MAX, DEFAULT_CHANNEL_CAPACITY, DEFAULT_FLUSH_INTERVAL, DEFAULT_RETENTION_DAYS,
    StatsConfig,
};
pub use error::StatsError;
pub use events::{
    BackupEvent, Event, MaintenanceEvent, OptimizationEvent, ProtectedRefEvent, ProxyRequestEvent,
    RetrievalEvent, StoreSample, Surface,
};
pub use reader::{
    Bucket, BucketRow, DailyRollup, ModeTotals, ProviderCoverage, ProxyRow, RefCount,
    RequestEconomy, RetrievalSummary, SessionOutcome, StatsReader, Summary, SurfaceTotals,
    TypeCoverage,
};
pub use retention::PruneCounts;
pub use writer::{StatsHandle, StatsSink, StatsWriter, Upkeep, null_sink, spawn};

#[cfg(test)]
mod advisor_tests;
#[cfg(test)]
mod analysis_tests;
#[cfg(test)]
mod prefix_tests;
#[cfg(test)]
mod query_bench;
#[cfg(test)]
mod report_bench;
