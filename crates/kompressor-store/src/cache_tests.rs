use super::*;
use crate::clock::ManualClock;
use crate::memory::MemoryRefStore;
use crate::types::PutMeta;
use kompressor_engine::refs::ref_for;
use kompressor_engine::types::Kind;
use std::sync::atomic::{AtomicUsize, Ordering};

/// An inner store that never finishes a write — the write-in-flight the
/// cache exists to cover, made total — and counts what it was asked.
#[derive(Debug, Default)]
struct StalledStore {
    gets: AtomicUsize,
    touches: AtomicUsize,
}

impl RefStore for StalledStore {
    fn put_many(&self, _: &Tenant, _: &[(RefId, String)], _: &PutMeta) -> Result<(), StoreError> {
        Ok(())
    }

    fn get(&self, _: &Tenant, _: &RefId, _: bool) -> Result<Lookup, StoreError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(Lookup::Miss)
    }

    fn touch_many(&self, _: &Tenant, ids: &[RefId]) -> Result<usize, StoreError> {
        self.touches.fetch_add(ids.len(), Ordering::SeqCst);
        Ok(0)
    }

    fn purge_expired(&self, _: u64) -> Result<u64, StoreError> {
        Ok(0)
    }

    fn stats(&self) -> Result<StoreStats, StoreError> {
        Ok(StoreStats::default())
    }

    fn stats_for(&self, _tenant: &Tenant) -> Result<StoreStats, StoreError> {
        Ok(StoreStats::default())
    }
}

fn meta() -> PutMeta {
    PutMeta::new(Kind::Json)
}

fn tenant(name: &str) -> Tenant {
    Tenant::new(name)
}

#[test]
fn repeated_writes_bound_the_eviction_index_and_keep_recent_entries() {
    let store = CachedRefStore::new(StalledStore::default()).with_capacity(2);
    let acme = tenant("acme");
    for i in 0..10_000 {
        let fragment = if i % 2 == 0 { "first" } else { "second" };
        store
            .put_many(&acme, &[(ref_for(fragment), fragment.to_owned())], &meta())
            .unwrap();
        let state = store.state.lock();
        assert!(state.entries.len() <= 2);
        assert!(state.order.len() <= 4);
    }
    store
        .put_many(&acme, &[(ref_for("third"), "third".into())], &meta())
        .unwrap();
    assert!(matches!(
        store.get(&acme, &ref_for("first"), false).unwrap(),
        Lookup::Miss
    ));
    assert_eq!(
        store
            .get(&acme, &ref_for("second"), false)
            .unwrap()
            .fragment(),
        Some("second")
    );
    assert_eq!(
        store
            .get(&acme, &ref_for("third"), false)
            .unwrap()
            .fragment(),
        Some("third")
    );
}

#[test]
fn the_cache_serves_a_fragment_the_inner_store_has_not_been_asked_for() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default()).with_clock(clock.clock());
    let id = ref_for("just compressed");
    store
        .put_many(
            &tenant("acme"),
            &[(id, "just compressed".to_owned())],
            &meta(),
        )
        .unwrap();

    assert_eq!(
        store.get(&tenant("acme"), &id, true).unwrap().fragment(),
        Some("just compressed"),
        "a retrieval landing on the heels of the compression must hit"
    );
    assert_eq!(
        store.inner().gets.load(Ordering::SeqCst),
        0,
        "the cache answered without consulting the inner store"
    );
}

#[test]
fn the_cache_does_not_serve_a_fragment_belonging_to_another_tenant() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default()).with_clock(clock.clock());
    let id = ref_for("tenant a's output");
    store
        .put_many(
            &tenant("acme"),
            &[(id, "tenant a's output".to_owned())],
            &meta(),
        )
        .unwrap();

    // The tenant is half of the cache key too, so the lookup falls through
    // to the inner store rather than matching on the handle alone.
    assert_eq!(store.get(&tenant("beta"), &id, true).unwrap(), Lookup::Miss);
    assert_eq!(store.inner().gets.load(Ordering::SeqCst), 1);
}

#[test]
fn a_cache_hit_still_refreshes_the_entry_in_the_inner_store() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default()).with_clock(clock.clock());
    let id = ref_for("hot fragment");
    store
        .put_many(&tenant("acme"), &[(id, "hot fragment".to_owned())], &meta())
        .unwrap();

    store.get(&tenant("acme"), &id, true).unwrap();
    assert_eq!(
        store.inner().touches.load(Ordering::SeqCst),
        1,
        "reads served from the cache must not let the stored row idle out"
    );

    store.get(&tenant("acme"), &id, false).unwrap();
    assert_eq!(
        store.inner().touches.load(Ordering::SeqCst),
        1,
        "an untouching read forwards nothing"
    );
}

#[test]
fn a_write_through_put_reaches_the_inner_store() {
    let clock = ManualClock::at(1_000);
    let inner = MemoryRefStore::new().with_clock(clock.clock());
    let store = CachedRefStore::new(inner).with_clock(clock.clock());
    let id = ref_for("persisted");
    store
        .put_many(&tenant("acme"), &[(id, "persisted".to_owned())], &meta())
        .unwrap();

    assert_eq!(
        store
            .inner()
            .get(&tenant("acme"), &id, false)
            .unwrap()
            .fragment(),
        Some("persisted")
    );
    assert_eq!(
        store.stats().unwrap().live_refs,
        1,
        "stats come from the inner store"
    );
}

#[test]
fn a_cached_copy_stops_being_served_once_the_cache_window_closes() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default())
        .with_clock(clock.clock())
        .with_cache_ttl(60);
    let id = ref_for("briefly cached");
    store
        .put_many(
            &tenant("acme"),
            &[(id, "briefly cached".to_owned())],
            &meta(),
        )
        .unwrap();

    clock.advance(61);
    assert_eq!(store.get(&tenant("acme"), &id, true).unwrap(), Lookup::Miss);
    assert_eq!(
        store.inner().gets.load(Ordering::SeqCst),
        1,
        "past its window the cache defers to the store that knows"
    );
    assert_eq!(store.cached_len(), 0, "and it drops the stale copy");
}

#[test]
fn a_cached_copy_is_not_served_past_the_entrys_own_ttl() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default())
        .with_clock(clock.clock())
        .with_cache_ttl(10_000);
    let id = ref_for("short ttl");
    store
        .put_many(
            &tenant("acme"),
            &[(id, "short ttl".to_owned())],
            &meta().with_ttl(30),
        )
        .unwrap();

    clock.advance(31);
    assert_eq!(store.get(&tenant("acme"), &id, true).unwrap(), Lookup::Miss);
}

#[test]
fn the_cache_holds_no_more_than_its_capacity() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default())
        .with_clock(clock.clock())
        .with_capacity(2);
    let acme = tenant("acme");
    let fragments = ["one", "two", "three"];
    let ids: Vec<_> = fragments.iter().map(|f| ref_for(f)).collect();
    for (id, fragment) in ids.iter().zip(fragments) {
        store
            .put_many(&acme, &[(*id, fragment.to_owned())], &meta())
            .unwrap();
    }

    assert_eq!(store.cached_len(), 2);
    assert_eq!(store.get(&acme, &ids[0], false).unwrap(), Lookup::Miss);
    assert_eq!(
        store.get(&acme, &ids[2], false).unwrap().fragment(),
        Some("three")
    );
}

/// The entry cap does not bound memory on its own: 4,096 entries of a
/// 1 MiB fragment each is 4 GiB. Whichever bound binds first evicts.
#[test]
fn the_cache_holds_no_more_bytes_than_its_budget() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default())
        .with_clock(clock.clock())
        .with_capacity(1_000)
        .with_max_bytes(250);
    let acme = tenant("acme");
    let fragments: Vec<String> = (0..5).map(|i| format!("{i}").repeat(100)).collect();
    let ids: Vec<_> = fragments.iter().map(|f| ref_for(f)).collect();
    for (id, fragment) in ids.iter().zip(&fragments) {
        store
            .put_many(&acme, &[(*id, fragment.clone())], &meta())
            .unwrap();
        assert!(store.cached_bytes() <= 250, "{}", store.cached_bytes());
    }

    let occupancy = store.occupancy();
    assert_eq!((occupancy.entries, occupancy.bytes), (2, 200));
    assert_eq!(occupancy.evictions, 3);
    // the newest survive, insertion order as for the entry cap
    assert_eq!(store.get(&acme, &ids[0], false).unwrap(), Lookup::Miss);
    assert_eq!(
        store.get(&acme, &ids[4], false).unwrap().fragment(),
        Some(fragments[4].as_str())
    );
}

/// A fragment over the whole budget is written through but never cached:
/// caching it would empty the cache and still break the bound.
#[test]
fn a_fragment_larger_than_the_budget_is_not_cached() {
    let inner = MemoryRefStore::new();
    let store = CachedRefStore::new(inner).with_max_bytes(10);
    let acme = tenant("acme");
    let small = "tiny";
    let large = "x".repeat(11);
    store
        .put_many(
            &acme,
            &[
                (ref_for(small), small.into()),
                (ref_for(&large), large.clone()),
            ],
            &meta(),
        )
        .unwrap();
    assert_eq!(store.cached_len(), 1);
    assert_eq!(store.cached_bytes(), small.len());
    // and still retrievable, from the inner store
    assert_eq!(
        store
            .get(&acme, &ref_for(&large), false)
            .unwrap()
            .fragment(),
        Some(large.as_str())
    );
}

/// Every way an entry leaves keeps the byte count honest; a drift here
/// would make the budget evict too much or too little forever after.
#[test]
fn the_byte_count_follows_replacement_removal_and_purge() {
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(MemoryRefStore::new())
        .with_clock(clock.clock())
        .with_cache_ttl(10);
    let acme = tenant("acme");
    let ids: Vec<_> = ["aaaa", "bbbbbb"].iter().map(|f| ref_for(f)).collect();
    store
        .put_many(
            &acme,
            &[(ids[0], "aaaa".into()), (ids[1], "bbbbbb".into())],
            &meta(),
        )
        .unwrap();
    assert_eq!(store.cached_bytes(), 10);
    // the same handle again: replaced, not double counted
    store
        .put_many(&acme, &[(ids[0], "aaaa".into())], &meta())
        .unwrap();
    assert_eq!(store.cached_bytes(), 10);
    RefBrowse::remove(&store, &acme, &ids[1..]).unwrap();
    assert_eq!(store.cached_bytes(), 4);
    clock.advance(60);
    store.purge_expired(clock.clock().now()).unwrap();
    assert_eq!(store.cached_bytes(), 0);
}

#[test]
fn re_writing_a_cached_handle_does_not_evict_the_entry_it_replaced() {
    // The insertion queue keeps a slot per write, so a handle written twice
    // leaves an outdated slot behind; evicting on it would throw away the
    // fresh copy under it.
    let clock = ManualClock::at(1_000);
    let store = CachedRefStore::new(StalledStore::default())
        .with_clock(clock.clock())
        .with_capacity(2);
    let acme = tenant("acme");
    let kept = ref_for("kept");
    let other = ref_for("other");

    store
        .put_many(&acme, &[(kept, "kept".to_owned())], &meta())
        .unwrap();
    store
        .put_many(&acme, &[(kept, "kept".to_owned())], &meta())
        .unwrap();
    store
        .put_many(&acme, &[(other, "other".to_owned())], &meta())
        .unwrap();

    assert_eq!(
        store.get(&acme, &kept, false).unwrap().fragment(),
        Some("kept")
    );
    assert_eq!(
        store.get(&acme, &other, false).unwrap().fragment(),
        Some("other")
    );
}

/// Even with a long cache window, put_many_created supplies the
/// original deadline after eviction without an extra backing read.
#[test]
fn a_re_stored_entry_does_not_restart_its_absolute_lifetime() {
    let clock = ManualClock::at(100);
    let inner = MemoryRefStore::new().with_clock(clock.clock());
    let store = CachedRefStore::new(inner)
        .with_clock(clock.clock())
        .with_cache_ttl(10_000)
        .with_capacity(1);
    let acme = tenant("acme");
    let a = ref_for("a");
    let b = ref_for("b");
    let meta = meta().with_ttl(100).with_max_lifetime(10);

    store
        .put_many(&acme, &[(a, "a".to_owned())], &meta)
        .unwrap();

    // One slot, so storing B evicts A from the cache. The durable row for A
    // keeps `created_at = 100`.
    clock.set(105);
    store
        .put_many(&acme, &[(b, "b".to_owned())], &meta)
        .unwrap();
    store
        .put_many(&acme, &[(a, "a".to_owned())], &meta)
        .unwrap();

    // Past A's absolute deadline of 100 + 10.
    clock.set(111);
    assert!(
        matches!(store.verify(&acme, &a).unwrap(), Lookup::Expired { .. }),
        "the durable row is past its absolute lifetime"
    );
    assert_eq!(
        store.get(&acme, &a, false).unwrap(),
        Lookup::Miss,
        "and the cache must not go on serving it"
    );
}

#[test]
fn removing_through_the_cache_stops_the_cached_copy_being_served() {
    let store = CachedRefStore::new(MemoryRefStore::new());
    let fragment = "a secret that should not have been stored";
    let id = ref_for(fragment);
    store
        .put_many(&tenant("t"), &[(id, fragment.to_owned())], &meta())
        .unwrap();
    assert_eq!(store.cached_len(), 1);

    let browser = store.browser().expect("browsable through the cache");
    assert_eq!(browser.remove(&tenant("t"), &[id]).unwrap(), 1);
    assert_eq!(store.cached_len(), 0);
    assert_eq!(store.get(&tenant("t"), &id, false).unwrap(), Lookup::Miss);
}

#[test]
fn a_cache_over_an_unbrowsable_store_is_not_browsable() {
    let store = CachedRefStore::new(StalledStore::default());
    assert!(store.browser().is_none());
}

#[test]
fn purging_drops_cached_copies_of_the_rows_it_deletes() {
    let clock = ManualClock::at(1_000);
    let inner = MemoryRefStore::new().with_clock(clock.clock());
    let store = CachedRefStore::new(inner)
        .with_clock(clock.clock())
        .with_cache_ttl(10_000);
    let acme = tenant("acme");
    let id = ref_for("swept");
    store
        .put_many(&acme, &[(id, "swept".to_owned())], &meta().with_ttl(30))
        .unwrap();

    clock.advance(31);
    assert_eq!(store.purge_expired(clock.now()).unwrap(), 1);
    assert_eq!(store.cached_len(), 0);
    assert_eq!(store.get(&acme, &id, false).unwrap(), Lookup::Miss);
}

fn short_lived() -> PutMeta {
    PutMeta {
        ttl_seconds: 100,
        max_lifetime_seconds: 10,
        ..meta()
    }
}

/// The durable row keeps its first `created_at` through an upsert, so the
/// absolute deadline is set then. A re-store after an eviction must not
/// give the cached copy a later one than the row it copies.
fn a_re_store_after_eviction_keeps_the_original_deadline_on<S: RefStore>(
    inner: impl FnOnce(Clock) -> S,
) {
    let clock = ManualClock::at(100);
    let store = CachedRefStore::new(inner(clock.clock()))
        .with_capacity(1)
        .with_clock(clock.clock());
    let acme = tenant("acme");
    let a = ref_for("fragment a");
    store
        .put_many(&acme, &[(a, "fragment a".into())], &short_lived())
        .unwrap();
    store
        .put_many(
            &acme,
            &[(ref_for("fragment b"), "fragment b".into())],
            &short_lived(),
        )
        .unwrap();

    clock.set(105);
    store
        .put_many(&acme, &[(a, "fragment a".into())], &short_lived())
        .unwrap();

    clock.set(111);
    assert!(
        matches!(store.verify(&acme, &a).unwrap(), Lookup::Expired { .. }),
        "the inner store's verdict"
    );
    assert!(
        !matches!(store.get(&acme, &a, false).unwrap(), Lookup::Hit(_)),
        "the cache must agree with it, not serve past the deadline"
    );
}

#[test]
fn a_re_store_after_eviction_keeps_the_original_deadline_in_sqlite() {
    a_re_store_after_eviction_keeps_the_original_deadline_on(|clock| {
        crate::sqlite::SqliteRefStore::open_in_memory(crate::sqlite::SqliteOptions {
            clock,
            ..Default::default()
        })
        .unwrap()
    });
}

#[test]
fn a_re_store_after_eviction_keeps_the_original_deadline_in_memory() {
    a_re_store_after_eviction_keeps_the_original_deadline_on(|clock| {
        MemoryRefStore::new().with_clock(clock)
    });
}
