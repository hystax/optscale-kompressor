//! The upkeep of a store's file, from the outside and in the order a backup
//! and a maintenance run take it: snapshot, facts, integrity check, vacuum,
//! optimize — on a real file, since every one of them is about the file.

use std::path::Path;

use kompressor_engine::refs::{RefId, ref_for};
use kompressor_engine::types::Kind;
use kompressor_store::sqlite::{
    checkpoint, facts, integrity_check, latest_version, on_disk, optimize, snapshot,
    snapshot_has_tables, vacuum,
};
use kompressor_store::{Lookup, PutMeta, RefBrowse, RefStore, SqliteRefStore, Tenant};

const FRAGMENTS: usize = 60;
const FRAGMENT_BYTES: usize = 8_000;

/// Store [`FRAGMENTS`] fragments, each at least [`FRAGMENT_BYTES`] long.
fn fill(store: &SqliteRefStore) -> Vec<RefId> {
    let refs: Vec<(RefId, String)> = (0..FRAGMENTS)
        .map(|index| {
            let text = format!("fragment {index} {}", "x".repeat(FRAGMENT_BYTES));
            (ref_for(&text), text)
        })
        .collect();
    let meta = PutMeta {
        kind: Kind::Log,
        request_id: None,
        ttl_seconds: 3_600,
        max_lifetime_seconds: 86_400,
    };
    store.put_many(&Tenant::anonymous(), &refs, &meta).unwrap();
    refs.into_iter().map(|(id, _)| id).collect()
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

#[test]
fn a_store_is_snapshotted_checked_vacuumed_and_optimized() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("refs.db");
    let copy = dir.path().join("copy.db");
    let store = SqliteRefStore::open(&live).unwrap();
    let ids = fill(&store);
    let payload = (FRAGMENTS * FRAGMENT_BYTES) as u64;

    // Taken while the store is open, its rows still in the write-ahead log.
    assert_eq!(snapshot(&live, &copy).unwrap(), latest_version());
    assert!(
        snapshot(&live, &copy).is_err(),
        "an existing file is not written over"
    );

    // The copy is one self-contained file that holds everything.
    let copied = facts(&copy).unwrap();
    assert_eq!(copied.schema_version, latest_version());
    assert_eq!(copied.page_size * copied.page_count, file_len(&copy));
    assert_eq!(on_disk(&copy), file_len(&copy), "no log beside it");
    assert!(file_len(&copy) > payload);
    assert_eq!(copied.free_pages, 0, "written without gaps");
    assert!(!copied.analyzed);
    assert_eq!(integrity_check(&copy).unwrap(), Vec::<String>::new());
    assert!(snapshot_has_tables(&copy, &["refs"]).unwrap());
    assert!(!snapshot_has_tables(&copy, &["refs", "proxy_requests"]).unwrap());

    // Most of it goes: the pages are free, and the file is as long as it was.
    let (gone, kept) = ids.split_at(FRAGMENTS - 5);
    assert_eq!(
        store.remove(&Tenant::anonymous(), gone).unwrap(),
        gone.len()
    );
    assert!(checkpoint(&live).unwrap().complete);
    let sparse = facts(&live).unwrap();
    assert!(sparse.wal);
    assert!(sparse.reclaimable_bytes() > payload / 2, "{sparse:?}");
    assert_eq!(sparse.page_size * sparse.page_count, file_len(&live));

    let done = vacuum(&live).unwrap();
    assert!(done.folded, "nobody was reading");
    assert_eq!(done.bytes_after, on_disk(&live));
    assert!(
        done.bytes_before - done.bytes_after >= sparse.reclaimable_bytes(),
        "{done:?} gave back less than was free in {sparse:?}"
    );
    let dense = facts(&live).unwrap();
    assert_eq!(dense.free_pages, 0);
    assert_eq!(dense.schema_version, latest_version());
    assert!(dense.wal, "and the file is in the mode it was in");
    assert_eq!(integrity_check(&live).unwrap(), Vec::<String>::new());

    assert!(!dense.analyzed);
    assert!(optimize(&live).unwrap() > 0, "the table has figures now");
    let analyzed = facts(&live).unwrap();
    assert!(analyzed.analyzed);
    assert_eq!(analyzed.schema_version, latest_version());

    // The store never stopped, and has what it should: the live file what was
    // left, the snapshot what was there when it was taken.
    let tenant = Tenant::anonymous();
    let copied = SqliteRefStore::open(&copy).unwrap();
    for (ids, live_has_it) in [(gone, false), (kept, true)] {
        for id in ids {
            let found = |store: &SqliteRefStore| {
                matches!(store.get(&tenant, id, false).unwrap(), Lookup::Hit(_))
            };
            assert_eq!(found(&store), live_has_it);
            assert!(found(&copied));
        }
    }
}

#[test]
fn a_damaged_copy_does_not_pass_its_check() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("refs.db");
    let copy = dir.path().join("copy.db");
    let store = SqliteRefStore::open(&live).unwrap();
    fill(&store);
    snapshot(&live, &copy).unwrap();

    // Past the header and the schema, where only a full read will look.
    let page = facts(&copy).unwrap().page_size as usize;
    let mut bytes = std::fs::read(&copy).unwrap();
    let middle = bytes.len() / page / 2 * page;
    bytes[middle..middle + page].fill(0xff);
    std::fs::write(&copy, bytes).unwrap();

    assert_eq!(facts(&copy).unwrap().schema_version, latest_version());
    let found = integrity_check(&copy).unwrap_or_else(|error| vec![error.to_string()]);
    assert!(!found.is_empty());
}
