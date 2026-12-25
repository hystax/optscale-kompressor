//! Tenant-scoped, TTL-bounded storage for the fragments behind CCR handles.
//!
//! In recoverable mode the engine replaces an elided span with a marker that
//! names a handle, and the model can ask for what was removed. That promise is
//! only as good as this crate: a handle whose fragment is gone is an invitation
//! to spend a turn asking for something that cannot be returned.
//!
//! # The TTL is an idle window
//!
//! An entry's clock restarts on every successful read (`get` with `touch`, or
//! [`RefStore::touch_many`]), and an absolute lifetime measured from
//! `created_at` bounds how long that can go on, so constant access cannot pin a
//! fragment forever.
//!
//! The sliding window closes a specific gap. Refreshing a fragment's TTL only
//! as a side effect of *re-compressing* the message that carries its marker
//! sounds sufficient and is not: a marker that drifts into content the request
//! declines to re-compress — a frozen prefix, or the model quoting the marker
//! back in its own turn — stops being refreshed. The marker lives on in the
//! conversation while its fragment ages out underneath
//! it. Refreshing on *access* fixes that directly, and
//! [`RefStore::touch_many`] lets a caller refresh handles it merely saw.
//!
//! [`Lookup::Expired`] is kept distinct from [`Lookup::Miss`] for the same
//! reason: "we held this and let it go" and "this was never ours" deserve
//! different answers to the model and different rows in the stats.
//!
//! # Backends
//!
//! - [`SqliteRefStore`] — the production default; one WAL file.
//! - [`MemoryRefStore`] — the test default, and what `--ephemeral` runs.
//! - [`CachedRefStore`] — a write-through cache to wrap either, covering the
//!   retrieval that lands while a write is still in flight.
//!
//! # Security
//!
//! The tenant is part of every key, so a handle that leaks across tenants
//! addresses a row that does not exist — there is no read-then-compare step for
//! a refactor to lose. Fragments are tool output and may contain secrets:
//! nothing here logs a fragment body at any level, and [`RefRecord`]'s `Debug`
//! renders the fragment's size instead of its bytes so no error chain or trace
//! field can leak one by accident.

#![forbid(unsafe_code)]

pub mod browse;
pub mod cache;
pub mod clock;
pub mod memory;
pub mod sqlite;
pub mod types;

pub use browse::{
    BrowseOrder, BrowsePage, BrowseQuery, MAX_CENSUS_ENTRIES, RefBrowse, RefCensus, RefCensusEntry,
    RefDetail, RefSummary,
};
pub use cache::CachedRefStore;
pub use clock::{Clock, ManualClock};
pub use memory::MemoryRefStore;
pub use sqlite::{SqliteOptions, SqliteRefStore};
pub use types::{
    DEFAULT_LIFETIME_MULTIPLIER, DEFAULT_MAX_LIFETIME_SECONDS, DEFAULT_TTL_SECONDS, Lookup,
    PutMeta, RefRecord, RefStore, StoreError, StoreStats, Tenant, expires_at, is_expired,
};

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
