//! M10 cache seams at the engine's call sites: the dedup confirmation reads
//! through `read_extent_cached` (G26: a hit whose extent is not on this host
//! is a miss), a map entry whose extent fails the open is reported with
//! `reject_extent` (never a failed read, never an index candidate), and the
//! startup ledger charges `list_local`, not `list`.

mod common;

use std::sync::atomic::Ordering;

use common::*;
use lunix_format::node::DataEntry;
use lunix_format::{ChunkId, IdLen};
use lunix_iface::block::BlockEngine;
use lunix_iface::crypto::ExtentCodec;
use lunix_iface::index::ChunkIndex;
use lunix_iface::map::{entry_hint, BlockMap, ChunkNo};
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::{CommitStore, PackRead, SegmentStore};
use lunix_testkit::{FlatMap, JournalMode, PlainCodec};
use std::sync::Arc;

const CS: u32 = 16 << 10;

fn tip_root(r: &Running) -> (lunix_format::commit::MapRoot, u64) {
    use lunix_format::commit::Commit;
    use lunix_iface::crypto::CommitCodec;
    let tip = CommitStore::tip(&r.store).unwrap().unwrap();
    let bytes = CommitStore::get(&r.store, tip).unwrap();
    match PlainCodec::new().open_commit(tip, &bytes).unwrap() {
        Commit::Full(f) => (f.map_root, f.size),
        _ => panic!("not a FULL"),
    }
}

fn entry(r: &Running, ci: u64) -> DataEntry {
    let (root, size) = tip_root(r);
    let ext: Arc<dyn ExtentCodec> = Arc::new(PlainCodec::new());
    let packs: Arc<dyn PackRead> = Arc::new(r.store.clone());
    let m = FlatMap::open(ext, packs, &root, size / u64::from(CS), IdLen::Sixteen).unwrap();
    m.get(ChunkNo(ci)).unwrap().expect("a stored chunk")
}

/// Three chunks in the map, the overlay empty, the read cache cold.
fn setup() -> (Vol, Running) {
    let v = Vol::create(CS, 16, 2, JournalMode::Mixed(3));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for c in 0..3u64 {
        assert!(r
            .write(0, c * u64::from(CS), &pattern(100 + c, CS as usize), false)
            .is_ok());
    }
    r.engine.commit_now(false).expect("commit");
    (v, r)
}

/// Chunk 0 stored and persisted, the engine reopened so the index answers a
/// dedup lookup with a hit that must be confirmed (`Confirm::Hinted`).
fn reopened_with_chunk_zero() -> (Vol, Running, DataEntry) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(5));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert!(r.write(0, 0, &pattern(7, CS as usize), false).is_ok());
    r.engine.commit_now(false).expect("commit");
    let first = entry(&r, 0);
    let p = r.stop();
    v.absorb(p, 1);
    let r = v.open().map_err(|e| e.0).expect("reopen");
    (v, r, first)
}

#[test]
fn a_dedup_confirmation_is_a_cached_read() {
    let (v, mut r, first) = reopened_with_chunk_zero();
    assert_eq!(v.read_faults.cached_reads.load(Ordering::SeqCst), 0);
    assert!(r
        .write(0, 2 * u64::from(CS), &pattern(7, CS as usize), false)
        .is_ok());
    r.engine.commit_now(false).expect("commit");
    assert_eq!(r.engine.stats().dedup_hits, 1, "the hit was adopted");
    assert_eq!(
        v.read_faults.cached_reads.load(Ordering::SeqCst),
        1,
        "its confirmation went through the cached seam"
    );
    assert_eq!(entry(&r, 2).seg, first.seg);
    assert_eq!(r.read(0, 2 * u64::from(CS), CS).1, pattern(7, CS as usize));
}

#[test]
fn a_hit_the_cache_does_not_hold_is_a_miss_and_is_stored_again() {
    let (v, mut r, first) = reopened_with_chunk_zero();
    v.read_faults.cached_miss.store(true, Ordering::SeqCst);
    assert!(r
        .write(0, 2 * u64::from(CS), &pattern(7, CS as usize), false)
        .is_ok());
    r.engine.commit_now(false).expect("commit");
    assert_eq!(r.engine.stats().dedup_hits, 0, "not confirmed: a miss");
    assert!(v.read_faults.cached_reads.load(Ordering::SeqCst) >= 1);
    assert_ne!(
        entry(&r, 2).seg,
        first.seg,
        "stored in a segment of its own"
    );
    v.read_faults.cached_miss.store(false, Ordering::SeqCst);
    assert_eq!(r.read(0, 2 * u64::from(CS), CS).1, pattern(7, CS as usize));
}

#[test]
fn a_cold_base_read_is_not_a_cached_read() {
    let (v, mut r, _first) = reopened_with_chunk_zero();
    v.read_faults.cached_miss.store(true, Ordering::SeqCst);
    // A partial overwrite of chunk 0: its base is read with the full read,
    // which a store with a remote tier may serve from the bucket.
    assert!(r.write(0, 4096, &pattern(8, 4096), false).is_ok());
    r.engine.commit_now(false).expect("commit");
    assert_eq!(r.engine.stats().cold_rmw, 1);
    assert_eq!(v.read_faults.cached_reads.load(Ordering::SeqCst), 0);
    v.read_faults.cached_miss.store(false, Ordering::SeqCst);
    let mut want = pattern(7, CS as usize);
    want[4096..8192].copy_from_slice(&pattern(8, 4096));
    assert_eq!(r.read(0, 0, CS).1, want);
}

#[test]
fn a_map_entry_whose_extent_fails_the_open_is_rejected() {
    let (v, mut r) = setup();
    let a = entry_hint(&entry(&r, 0));
    let b = entry_hint(&entry(&r, 1));
    lock(&v.read_faults.swap).insert(a, b);
    let (st, data) = r.read(0, 0, CS);
    assert_eq!(st.errno(), Some(5), "EIO, never B's bytes");
    assert!(data.is_empty());
    let rejected = lock(&v.read_faults.rejected).clone();
    assert!(!rejected.is_empty(), "the failed open was reported");
    assert!(
        rejected.iter().all(|h| *h == a),
        "only the hint of the map entry: {rejected:?}"
    );
}

#[test]
fn a_flipped_extent_is_rejected_and_a_clean_read_is_not() {
    let (v, mut r) = setup();
    let c = entry_hint(&entry(&r, 2));
    assert_eq!(r.read(0, u64::from(CS), 4096).0.errno(), None);
    assert!(
        lock(&v.read_faults.rejected).is_empty(),
        "a read that verifies rejects nothing"
    );
    lock(&v.read_faults.flip).insert(c);
    assert_eq!(r.read(0, 2 * u64::from(CS), 4096).0.errno(), Some(5));
    assert_eq!(*lock(&v.read_faults.rejected), vec![c]);
}

#[test]
fn a_read_that_itself_fails_is_not_rejected() {
    let (v, mut r) = setup();
    let e = entry(&r, 0);
    SegmentStore::delete(&r.store, e.seg).unwrap();
    let (st, _) = r.read(0, 0, 4096);
    assert_eq!(st.errno(), Some(5), "the segment is gone");
    assert!(
        lock(&v.read_faults.rejected).is_empty(),
        "NotFound is the read's failure, not the extent's"
    );
}

#[test]
fn full_id_failure_does_not_reject() {
    let (v, mut r) = setup();
    // Chunk 3 in a second segment.
    assert!(r
        .write(0, 3 * u64::from(CS), &pattern(103, CS as usize), false)
        .is_ok());
    r.engine.commit_now(false).expect("commit");
    let e0 = entry(&r, 0);
    let e3 = entry(&r, 3);
    assert_ne!(e0.seg, e3.seg);
    // The index claims chunk 0's id now lives where chunk 3 is, and chunk 0's
    // segment is gone: the map entry's own read fails (NotFound), and the
    // candidate the index names fails its open against the full id.
    let id0: ChunkId =
        PlainCodec::new().chunk_id(lunix_format::ExtentKind::Data, &pattern(100, CS as usize));
    assert!(r
        .index
        .relocate(&id0, &entry_hint(&e0), &entry_hint(&e3))
        .unwrap());
    SegmentStore::delete(&r.store, e0.seg).unwrap();
    let (st, data) = r.read(0, 0, 4096);
    assert_eq!(st.errno(), Some(5));
    assert!(data.is_empty());
    assert!(
        lock(&v.read_faults.rejected).is_empty(),
        "an index candidate must not evict a valid entry: {:?}",
        lock(&v.read_faults.rejected)
    );
}

#[test]
fn startup_charges_the_local_segments_only() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(9));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for c in 0..4u64 {
        assert!(r
            .write(0, c * u64::from(CS), &pattern(50 + c, CS as usize), false)
            .is_ok());
    }
    r.engine.commit_now(false).expect("commit");
    let segs = SegmentStore::list(&r.store).unwrap();
    assert!(!segs.is_empty());
    let all: u64 = segs.iter().map(|s| s.size_bytes).sum();
    let p = r.stop();
    v.absorb(p, 2);

    let r = v.open().map_err(|e| e.0).expect("reopen");
    assert_eq!(
        r.space.snapshot().by_kind[SpaceKind::Segments.index()],
        all,
        "with every segment local the ledger holds them all"
    );
    let p = r.stop();
    v.absorb(p, 3);

    lock(&v.read_faults.not_local).extend(segs.iter().map(|s| s.seg));
    let r = v.open().map_err(|e| e.0).expect("reopen");
    assert_eq!(
        r.space.snapshot().by_kind[SpaceKind::Segments.index()],
        0,
        "segments only the bucket holds are not charged to this disk"
    );
}
