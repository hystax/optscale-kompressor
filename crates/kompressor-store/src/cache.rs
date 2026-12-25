//! A write-through cache in front of another store.
//!
//! The retrieval that matters most is the one that arrives milliseconds after
//! the compression that minted the handle: the proxy hands the model a marker,
//! the model asks for it in the same turn, and the fragment's row may still be
//! in flight to disk (or, in a `sync`-mode deployment, contending with the
//! batch being committed). A miss there is the one failure the model actually
//! notices, because it was told the fragment was retrievable moments earlier.
//!
//! So a bounded number of the most recently *written* fragments are kept in
//! memory and consulted first. The window is short — a minute by default,
//! against an hour-long TTL — because this layer exists to cover the gap around
//! a write, not to be a second store with its own retention.
//!
//! Reads do not populate it. A record coming back from the inner store does not
//! carry its absolute lifetime, so a cached copy of it could only guess at the
//! one deadline a read is not allowed to extend; covering the write gap needs
//! no such guess, because the writer supplied the whole policy.

use crate::browse::{BrowsePage, BrowseQuery, RefBrowse, RefCensus, RefDetail};
use crate::clock::Clock;
use crate::types::{
    Lookup, PutMeta, RefRecord, RefStore, StoreError, StoreStats, Tenant, is_expired,
};
use kompressor_engine::refs::RefId;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};

/// How many fragments the cache holds by default.
pub const DEFAULT_CAPACITY: usize = 4_096;

/// How many fragment bytes the cache holds by default.
///
/// The entry cap alone does not bound memory: 4,096 entries at the default
/// `max_ref_bytes` of 1 MiB is 4 GiB of fragments before any copy or
/// bookkeeping. The window this cache covers is the milliseconds around a
/// write, so 64 MiB is still thousands of typical fragments.
pub const DEFAULT_MAX_BYTES: usize = 64 * 1024 * 1024;

/// How long a cached fragment is served without consulting the inner store.
pub const DEFAULT_CACHE_TTL_SECONDS: u64 = 60;

type Key = (String, RefId);

/// A cached fragment and everything needed to answer a read from it alone.
#[derive(Clone, Debug)]
struct Entry {
    record: RefRecord,
    max_lifetime_seconds: u64,
    /// When this copy entered the cache, for the cache's own short window.
    cached_at: u64,
    /// Which insertion this is, so a stale queue slot can be recognised.
    seq: u64,
}

/// Fixed-capacity, insertion-ordered fragment cache in front of `S`.
///
/// The eviction order is insertion, not access: an entry that keeps being read
/// is also an entry the inner store keeps answering for, so promoting it would
/// buy nothing and cost a second index. Both entries and eviction bookkeeping
/// remain bounded by the configured capacity.
#[derive(Debug)]
pub struct CachedRefStore<S: RefStore> {
    inner: S,
    state: Mutex<CacheState>,
    capacity: usize,
    /// Fragment bytes held, summed over live entries. Enforced alongside
    /// `capacity`; whichever binds first evicts.
    max_bytes: usize,
    cache_ttl_seconds: u64,
    clock: Clock,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<Key, Entry>,
    /// Fragment bytes of `entries`, kept in step by every insert and removal.
    bytes: usize,
    /// Entries pushed out by either bound, for the occupancy report.
    evictions: u64,
    /// Insertion order. A key re-inserted appears twice; the `seq` check on
    /// eviction drops the outdated slot instead of the live entry.
    order: VecDeque<(u64, Key)>,
    next_seq: u64,
}

impl CacheState {
    /// Drop one entry, keeping the byte count in step.
    fn remove(&mut self, key: &Key) -> Option<Entry> {
        let entry = self.entries.remove(key)?;
        self.bytes -= entry.record.fragment.len();
        Some(entry)
    }
}

/// What the cache holds against its two bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheOccupancy {
    pub entries: usize,
    pub bytes: usize,
    pub evictions: u64,
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl<S: RefStore> CachedRefStore<S> {
    /// Wrap `inner` with the default capacity and window.
    pub fn new(inner: S) -> CachedRefStore<S> {
        CachedRefStore {
            inner,
            state: Mutex::new(CacheState::default()),
            capacity: DEFAULT_CAPACITY,
            max_bytes: DEFAULT_MAX_BYTES,
            cache_ttl_seconds: DEFAULT_CACHE_TTL_SECONDS,
            clock: Clock::system(),
        }
    }

    /// Hold at most `capacity` fragments.
    pub fn with_capacity(mut self, capacity: usize) -> CachedRefStore<S> {
        self.capacity = capacity;
        self
    }

    /// Hold at most `bytes` of fragment text. A fragment larger than this on
    /// its own is written through without being cached.
    pub fn with_max_bytes(mut self, bytes: usize) -> CachedRefStore<S> {
        self.max_bytes = bytes;
        self
    }

    /// Serve a cached copy for at most `seconds` after it was cached.
    pub fn with_cache_ttl(mut self, seconds: u64) -> CachedRefStore<S> {
        self.cache_ttl_seconds = seconds;
        self
    }

    /// Read time from `clock` instead of the host clock.
    pub fn with_clock(mut self, clock: Clock) -> CachedRefStore<S> {
        self.clock = clock;
        self
    }

    /// The wrapped store.
    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// How many fragments are cached, expired copies included.
    pub fn cached_len(&self) -> usize {
        self.state.lock().entries.len()
    }

    /// Fragment bytes cached right now, expired copies included.
    pub fn cached_bytes(&self) -> usize {
        self.state.lock().bytes
    }

    /// Entries, bytes and evictions so far, for an occupancy report.
    pub fn occupancy(&self) -> CacheOccupancy {
        let state = self.state.lock();
        CacheOccupancy {
            entries: state.entries.len(),
            bytes: state.bytes,
            evictions: state.evictions,
            max_entries: self.capacity,
            max_bytes: self.max_bytes,
        }
    }

    fn insert(&self, state: &mut CacheState, key: Key, entry: Entry) {
        let size = entry.record.fragment.len();
        if size > self.max_bytes {
            // Caching it would evict everything else and still break the
            // bound. The inner store answers for it; a stale copy under the
            // same key must not survive in its place.
            state.remove(&key);
            return;
        }
        state.order.push_back((entry.seq, key.clone()));
        if let Some(replaced) = state.entries.insert(key, entry) {
            state.bytes -= replaced.record.fragment.len();
        }
        state.bytes += size;
        // Repeated writes must also bound the eviction index, even when the
        // number of distinct fragments never reaches capacity.
        if state.order.len() > self.capacity.saturating_mul(2) {
            state.order.retain(|(seq, key)| {
                state
                    .entries
                    .get(key)
                    .is_some_and(|entry| entry.seq == *seq)
            });
        }
        while state.entries.len() > self.capacity || state.bytes > self.max_bytes {
            let Some((seq, evicted)) = state.order.pop_front() else {
                break;
            };
            // A key written twice left an older slot behind; dropping the
            // current entry for it would evict something still fresh.
            if state.entries.get(&evicted).is_some_and(|e| e.seq == seq) {
                state.remove(&evicted);
                state.evictions += 1;
            }
        }
    }

    /// Whether a cached copy may still answer a read at `now`.
    ///
    /// Two windows apply: the cache's own, and the record's real TTL. The
    /// second matters because a fragment the inner store has already let go
    /// must not come back out of the cache.
    fn is_servable(&self, entry: &Entry, now: u64) -> bool {
        let cache_deadline = entry.cached_at.saturating_add(self.cache_ttl_seconds);
        now <= cache_deadline && !is_expired(&entry.record, entry.max_lifetime_seconds, now)
    }
}

impl<S: RefStore> RefStore for CachedRefStore<S> {
    fn put_many(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, String)],
        meta: &PutMeta,
    ) -> Result<(), StoreError> {
        self.put_many_created(tenant, refs, meta).map(|_| ())
    }

    fn put_many_created(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, String)],
        meta: &PutMeta,
    ) -> Result<Option<Vec<u64>>, StoreError> {
        let mut seqs = Vec::with_capacity(refs.len());
        {
            let mut state = self.state.lock();
            let now = self.clock.now();
            for (id, fragment) in refs {
                let key = (tenant.0.clone(), *id);
                // `created_at` decides the absolute lifetime cap. The cached
                // copy carries it when there is one; when there is not, this
                // assumes the fragment is new until the inner store says
                // otherwise below. That assumption is wrong after an eviction,
                // a restart or another writer: the durable row keeps its first
                // `created_at` through the upsert, and a cached copy stamped
                // "now" was served past the deadline the row enforced.
                let created_at = state
                    .entries
                    .get(&key)
                    .map(|existing| existing.record.created_at)
                    .unwrap_or(now);
                let accessed = state
                    .entries
                    .get(&key)
                    .map_or(now, |e| e.record.last_accessed.max(now));
                let seq = state.next_seq;
                state.next_seq += 1;
                seqs.push(seq);
                let entry = Entry {
                    record: RefRecord {
                        id: *id,
                        fragment: fragment.clone(),
                        kind: meta.kind.as_str().to_owned(),
                        request_id: meta.request_id.clone(),
                        created_at,
                        last_accessed: accessed,
                        ttl_seconds: meta.ttl_seconds,
                    },
                    max_lifetime_seconds: meta.max_lifetime_seconds,
                    cached_at: now,
                    seq,
                };
                self.insert(&mut state, key, entry);
            }
        }
        // Keep the cache ahead of a write in flight, but clear this batch if
        // the backing write fails so no temporary handles escape.
        let result = self.inner.put_many_created(tenant, refs, meta);
        match &result {
            Err(_) => {
                let mut state = self.state.lock();
                for (id, _) in refs {
                    state.remove(&(tenant.0.clone(), *id));
                }
            }
            // The row's own creation time, from the write that was happening
            // anyway, so the deadline is the authoritative one without the
            // read this type exists to avoid. Only the copies this call put
            // there are corrected: a newer write may have replaced one since.
            Ok(Some(created)) => {
                let mut state = self.state.lock();
                for (((id, _), seq), created_at) in refs.iter().zip(&seqs).zip(created) {
                    if let Some(entry) = state.entries.get_mut(&(tenant.0.clone(), *id))
                        && entry.seq == *seq
                    {
                        entry.record.created_at = *created_at;
                    }
                }
            }
            // An inner store that cannot say keeps the guess, bounded by the
            // cache window: past `cached_at + cache_ttl_seconds` the inner
            // store decides again.
            Ok(None) => {}
        }
        result
    }

    fn get(&self, tenant: &Tenant, id: &RefId, touch: bool) -> Result<Lookup, StoreError> {
        let key = (tenant.0.clone(), *id);
        let cached = {
            let mut state = self.state.lock();
            let now = self.clock.now();
            match state.entries.get_mut(&key) {
                Some(entry) if self.is_servable(entry, now) => {
                    if touch {
                        entry.record.last_accessed = entry.record.last_accessed.max(now);
                    }
                    Some(entry.record.clone())
                }
                Some(_) => {
                    // Past either window: drop the copy and let the inner store
                    // give the authoritative answer, which distinguishes an
                    // expiry from a miss.
                    state.remove(&key);
                    None
                }
                None => None,
            }
        };

        if let Some(record) = cached {
            if touch {
                // The inner entry must not be allowed to idle out while every
                // read is being answered from here. The result is discarded:
                // the inner store may not have the row yet, which is precisely
                // the case this cache covers.
                let _ = self.inner.touch_many(tenant, std::slice::from_ref(id));
            }
            return Ok(Lookup::Hit(record));
        }
        self.inner.get(tenant, id, touch)
    }

    fn verify(&self, tenant: &Tenant, id: &RefId) -> Result<Lookup, StoreError> {
        self.inner.verify(tenant, id)
    }

    fn first_unretained(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, String)],
    ) -> Result<Option<RefId>, StoreError> {
        self.inner.first_unretained(tenant, refs)
    }

    fn touch_many(&self, tenant: &Tenant, ids: &[RefId]) -> Result<usize, StoreError> {
        let mut cached_hits = 0;
        {
            let mut state = self.state.lock();
            let now = self.clock.now();
            for id in ids {
                let key = (tenant.0.clone(), *id);
                if let Some(entry) = state.entries.get_mut(&key)
                    && self.is_servable(entry, now)
                {
                    entry.record.last_accessed = entry.record.last_accessed.max(now);
                    cached_hits += 1;
                }
            }
        }
        let inner_hits = self.inner.touch_many(tenant, ids)?;
        // The two layers overlap and the inner store reports only a total, so
        // the size of the union is not knowable; the larger count is reported
        // because it never claims fewer live entries than there are.
        Ok(inner_hits.max(cached_hits))
    }

    fn purge_expired(&self, now: u64) -> Result<u64, StoreError> {
        {
            let mut state = self.state.lock();
            // Cached copies of rows the sweep is about to delete would outlive
            // them by up to the cache window otherwise.
            state
                .entries
                .retain(|_, entry| self.is_servable(entry, now));
            state.bytes = state
                .entries
                .values()
                .map(|entry| entry.record.fragment.len())
                .sum();
        }
        self.inner.purge_expired(now)
    }

    fn ping(&self) -> Result<(), StoreError> {
        self.inner.ping()
    }

    fn reclaim(&self) -> Result<u64, StoreError> {
        self.inner.reclaim()
    }

    fn stats(&self) -> Result<StoreStats, StoreError> {
        // Deliberately the inner store's numbers alone: the cache holds copies,
        // and counting them would double-count everything already written
        // through, which is all of them.
        self.inner.stats()
    }

    fn stats_for(&self, tenant: &Tenant) -> Result<StoreStats, StoreError> {
        // Same reasoning as `stats`: the inner store is the only count that is
        // not double counting the cache's own copies.
        self.inner.stats_for(tenant)
    }

    fn browser(&self) -> Option<&dyn RefBrowse> {
        // Browsable exactly when the inner store is. The wrapper itself is
        // what is handed out, so a removal also drops the cached copy.
        self.inner.browser().map(|_| self as &dyn RefBrowse)
    }
}

/// Reads go to the inner store, the only one holding every row; the cache is
/// a subset of it, written through. A removal clears both layers, or the
/// deleted fragment would stay servable for the rest of the cache window.
impl<S: RefStore> RefBrowse for CachedRefStore<S> {
    fn census(&self, tenant: &Tenant) -> Result<RefCensus, StoreError> {
        match self.inner.browser() {
            Some(inner) => inner.census(tenant),
            None => Ok(RefCensus::default()),
        }
    }

    fn browse(&self, tenant: &Tenant, query: &BrowseQuery) -> Result<BrowsePage, StoreError> {
        match self.inner.browser() {
            Some(inner) => inner.browse(tenant, query),
            None => Ok(BrowsePage::default()),
        }
    }

    fn inspect(&self, tenant: &Tenant, id: &RefId) -> Result<Option<RefDetail>, StoreError> {
        match self.inner.browser() {
            Some(inner) => inner.inspect(tenant, id),
            None => Ok(None),
        }
    }

    fn remove(&self, tenant: &Tenant, ids: &[RefId]) -> Result<usize, StoreError> {
        {
            let mut state = self.state.lock();
            for id in ids {
                state.remove(&(tenant.0.clone(), *id));
            }
        }
        match self.inner.browser() {
            Some(inner) => inner.remove(tenant, ids),
            None => Ok(0),
        }
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
