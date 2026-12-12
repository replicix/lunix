//! M16 run F over the fault-store bucket: the guard, the skip set, the order
//! of the start, and eviction around a restart.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::evict`

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_cache::evict::{EvictGuard, EvictSyncedStep};
use lunix_format::local::Tier;
use lunix_format::{SegId, TimeMs};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::clock::{Clock, ManualClock, SystemClock};
use lunix_iface::index::ChunkIndex;
use lunix_iface::space::{LadderStep, Urgency};
use lunix_iface::store::{GcStateStore, SegmentStore, VolumeDir};
use lunix_iface::sync::FenceState;
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_testkit::FakeAuthority;

use super::super::attach::tests::{
    attach_ok, refuse_commits, world, world_data, world_data_on, World,
};
use super::super::*;
use super::*;
use crate::testsupport::{payload, Driver, KeyKind};

const CHUNK: u64 = 16 << 10;

// ------------------------------------------------------------------- guard

fn guard_of(lease_required: bool) -> (Arc<FakeAuthority>, Arc<ManualClock>, LeaseGuard) {
    let auth = Arc::new(FakeAuthority::new(3));
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    auth.set_valid_until(Some(Duration::from_secs(10)));
    let g = if lease_required {
        LeaseGuard::eviction(auth.clone(), clock.clone())
    } else {
        LeaseGuard::compaction(auth.clone(), clock.clone())
    };
    (auth, clock, g)
}

/// The predicate of design 4.9: `Live`, a lease epoch, and time left.
#[test]
fn the_lease_guard_needs_live_an_epoch_and_time_left() {
    let (auth, clock, g) = guard_of(true);
    assert!(g.check().is_ok(), "Live, epoch 3, ten seconds left");
    for fence in [
        FenceState::Claiming,
        FenceState::Fencing {
            since: Duration::ZERO,
        },
        FenceState::Fenced,
    ] {
        auth.set_fence(fence);
        assert!(g.check().is_err(), "{fence:?} must refuse");
    }
    auth.set_fence(FenceState::Live);
    assert!(g.check().is_ok());
    clock.advance(Duration::from_secs(10));
    assert!(g.check().is_err(), "the lease has no time left");
    auth.set_valid_until(None);
    assert!(g.check().is_err(), "no lease end is no time left");
    auth.set_valid_until(Some(Duration::from_secs(60)));
    assert!(g.check().is_ok());
    g.close();
    assert!(g.check().is_err(), "a closed guard refuses everything");
}

/// The evictor needs a lease; the ladder's compact step of a volume with no
/// backend (epoch 0) does not.
#[test]
fn epoch_zero_evicts_nothing_and_compacts() {
    let (auth, _clock, evict) = guard_of(true);
    auth.set_epoch(0);
    assert!(evict.check().is_err(), "no lease, no eviction");
    let local = Arc::new(FakeAuthority::new(0));
    let g = LeaseGuard::compaction(local.clone(), Arc::new(ManualClock::new(TimeMs(0))));
    assert!(g.check().is_ok(), "a local volume compacts");
    // A leased volume's compaction still needs the lease.
    let (a2, _c2, leased) = guard_of(false);
    a2.set_fence(FenceState::Fenced);
    assert!(leased.check().is_err());
}

// ----------------------------------------------------------------- helpers

fn set_tier(w: &World, tier: Tier) {
    let probe = probe_volume(&w.tv.voldir, &w.tv.credential()).expect("probe");
    let meta = probe.unlocked.crypto().meta().clone();
    let store =
        lunix_store::LocalVolume::open(&w.tv.voldir, meta, lunix_store::StoreOptions::default())
            .expect("the volume opens");
    let mut json = store.volume_json().expect("volume.json");
    json.tier = tier;
    store
        .store_volume_json(&json)
        .expect("volume.json is stored");
}

fn cache_world(name: &str) -> World {
    let w = world_data(name);
    set_tier(&w, Tier::Cache);
    w
}

fn local_segments(stack: &VolumeStack) -> Vec<SegId> {
    let mut v: Vec<SegId> = SegmentStore::list_local(&stack.store)
        .expect("list")
        .iter()
        .map(|i| i.seg)
        .collect();
    v.sort();
    v
}

/// One urgent `EvictSynced` pass asking for everything.
fn evict_all(stack: &VolumeStack) -> u64 {
    let ev = stack
        .remote
        .as_ref()
        .expect("remote")
        .evictor()
        .expect("the evictor runs");
    EvictSyncedStep::new(&ev)
        .run(u64::MAX / 4, Urgency::Urgent)
        .expect("the pass")
        .0
}

fn read_all(stack: &VolumeStack, chunks: u64) {
    let mut d = Driver::new(stack).expect("driver");
    for c in 0..chunks {
        let got = d.read(0, c * CHUNK, CHUNK as u32).expect("read");
        assert_eq!(got, payload(7 + c, CHUNK as usize), "chunk {c}");
    }
}

fn condemn(w: &World, segs: &[SegId]) {
    let probe = probe_volume(&w.tv.voldir, &w.tv.credential()).expect("probe");
    let meta = probe.unlocked.crypto().meta().clone();
    let store =
        lunix_store::LocalVolume::open(&w.tv.voldir, meta, lunix_store::StoreOptions::default())
            .expect("the volume opens");
    let mut list = CondemnedList::default();
    for s in segs {
        list.entries.insert(
            ObjectRef::Segment(*s),
            CondemnedEntry {
                condemned_at: TimeMs(1),
                bytes: 1,
            },
        );
    }
    store
        .store_condemned(&list.to_file().expect("encodes"))
        .expect("the list is stored");
}

// ------------------------------------------------------------- the evictor

/// The evictor runs after the attach with the volume's role, and frees a
/// segment the bucket holds; a `Store` volume's evictor frees nothing.
#[test]
fn the_evictor_starts_after_the_attach_and_evicts_a_published_segment() {
    let w = cache_world("f-evict-basic");
    let a = attach_ok(&w);
    let before = local_segments(&a.stack);
    assert!(!before.is_empty(), "the volume has local segments");
    let freed = evict_all(&a.stack);
    assert!(freed > 0, "a Cache volume's evictor freed nothing");
    let after = local_segments(&a.stack);
    assert!(after.len() < before.len(), "{before:?} -> {after:?}");
    read_all(&a.stack, 8);
}

#[test]
fn a_store_volume_never_evicts() {
    let w = world_data("f-evict-store");
    // A plain add makes the store a cache; `--keep-store` keeps it a store.
    set_tier(&w, Tier::Store);
    let a = attach_ok(&w);
    let before = local_segments(&a.stack);
    assert!(!before.is_empty());
    assert_eq!(evict_all(&a.stack), 0);
    assert_eq!(local_segments(&a.stack), before);
}

/// Design 4.9 (O13): the persisted condemned list is seeded before the first
/// eviction, so a restart does not lose the mark.
#[test]
fn evictor_skips_condemned_after_restart() {
    let w = cache_world("f-evict-skip");
    let a = attach_ok(&w);
    let segs = local_segments(&a.stack);
    assert!(segs.len() >= 2, "{segs:?}");
    drop(a);
    let doomed = segs[0];
    condemn(&w, &[doomed]);
    let a = attach_ok(&w);
    assert!(
        local_segments(&a.stack).contains(&doomed),
        "the segment is local after the restart"
    );
    let freed = evict_all(&a.stack);
    assert!(
        freed > 0,
        "state exists: the pass evicted the other segments"
    );
    let left = local_segments(&a.stack);
    assert!(
        left.contains(&doomed),
        "a condemned segment was evicted after a restart: {left:?}"
    );
    assert!(left.len() < segs.len(), "something else was evicted");
}

/// Design 4.9 (S13): the collector left the segment listed because its bucket
/// copy is gone and the local copy is the last one: it never leaves the disk.
#[test]
fn evictor_never_takes_the_last_copy_after_s13() {
    let w = cache_world("f-evict-s13");
    let a = attach_ok(&w);
    let segs = local_segments(&a.stack);
    assert!(segs.len() >= 2, "{segs:?}");
    drop(a);
    let last = segs[0];
    condemn(&w, &[last]);
    // The bucket answers 404 for that object: no copy to prove.
    w.host.store().script(
        OpKind::Head,
        &format!("segments/{:016x}", last.raw()),
        Calls::Every,
        Fault::Status(404),
    );
    let a = attach_ok(&w);
    let freed = evict_all(&a.stack);
    assert!(freed > 0, "state exists: the other segments were evicted");
    assert!(
        local_segments(&a.stack).contains(&last),
        "the last copy was evicted"
    );
}

/// A condemned list that does not decode cannot say what to skip: no evictor
/// runs, and the local copies stay.
#[test]
fn an_undecodable_condemned_list_means_no_evictor() {
    let w = cache_world("f-evict-lost-list");
    let a = attach_ok(&w);
    drop(a);
    let probe = probe_volume(&w.tv.voldir, &w.tv.credential()).expect("probe");
    let meta = probe.unlocked.crypto().meta().clone();
    let store =
        lunix_store::LocalVolume::open(&w.tv.voldir, meta, lunix_store::StoreOptions::default())
            .expect("the volume opens");
    store
        .store_condemned(&lunix_format::gcfile::Condemned {
            body_ver: 99,
            body: vec![1, 2, 3],
        })
        .expect("stored");
    drop(store);
    drop(probe);
    let a = attach_ok(&w);
    let before = local_segments(&a.stack);
    assert!(!before.is_empty());
    assert!(
        a.stack.remote.as_ref().expect("remote").evictor().is_none(),
        "an evictor runs over a list that cannot be read"
    );
}

/// The evictor never starts under a scope that is not the lease's epoch.
#[test]
fn the_evictor_refuses_a_foreign_dedup_scope() {
    let w = cache_world("f-evict-scope");
    let a = attach_ok(&w);
    let epoch = a.lease_epoch;
    assert_eq!(a.stack.index.dedup_scope(), epoch, "the attach raised it");
    a.stack.index.set_dedup_scope(epoch + 5);
    let err = start_evictor(&a.stack, &EvictSettings::default()).expect_err("a foreign scope");
    assert!(format!("{err}").contains("dedup scope"), "{err}");
}

/// The ladder's compact step frees nothing while the lease does not allow it,
/// and counts no run.
#[test]
fn compact_step_idle_while_fenced() {
    let w = world("f-compact-fenced", 0);
    let a = attach_ok(&w);
    let runs = Arc::new(AtomicU64::new(0));
    let auth = Arc::new(FakeAuthority::new(3));
    auth.set_valid_until(Some(Duration::from_secs(3600)));
    let mk = |auth: Arc<FakeAuthority>| CompactStep {
        engine: Arc::downgrade(&a.stack.engine),
        runs: Arc::clone(&runs),
        borrows: Arc::clone(&a.stack.borrows),
        guard: Arc::new(LeaseGuard::compaction(auth, Arc::new(SystemClock))),
    };
    auth.set_fence(FenceState::Fenced);
    let freed = mk(auth.clone())
        .run(1 << 20, Urgency::Urgent)
        .expect("idle");
    assert_eq!(freed.0, 0);
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "a fenced lease ran a compact step"
    );
    auth.set_fence(FenceState::Live);
    mk(auth).run(1 << 20, Urgency::Urgent).expect("runs");
    assert_eq!(runs.load(Ordering::SeqCst), 1, "a live lease runs it");
}

/// The guard is wired to the volume's own lease and clock: after the lease ran
/// out on the engine's clock the evictor frees nothing and counts the refusal.
#[test]
fn the_evictor_frees_nothing_after_the_lease_ran_out() {
    struct Jump(AtomicU64);
    impl Clock for Jump {
        fn now(&self) -> TimeMs {
            SystemClock.now()
        }
        fn monotonic(&self) -> Duration {
            SystemClock.monotonic() + Duration::from_nanos(self.0.load(Ordering::SeqCst))
        }
        fn sleep(&self, d: Duration) {
            SystemClock.sleep(d);
        }
    }
    let clock = Arc::new(Jump(AtomicU64::new(0)));
    let w = world_data_on("f-evict-expired", Some(clock.clone()));
    set_tier(&w, Tier::Cache);
    let a = attach_ok(&w);
    let before = local_segments(&a.stack);
    assert!(!before.is_empty());
    clock.0.fetch_add(3600 * 1_000_000_000, Ordering::SeqCst);
    let ev = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .evictor()
        .expect("evictor");
    let refused = ev.stats().refused_guard;
    assert_eq!(evict_all(&a.stack), 0, "an hour later the lease is over");
    assert!(
        ev.stats().refused_guard > refused,
        "the refusal is the guard's"
    );
    assert_eq!(local_segments(&a.stack), before);
}

/// L4 / C-S5: with the tier the engine's segment store, an eviction before a
/// new commit reaches the bucket, a pass while it is unpublished, a restart and
/// more writes lose nothing; what the unpublished commit names stays local.
#[test]
fn eviction_between_upload_and_publish_survives_restart() {
    let w = cache_world("f-evict-restart");
    let a = attach_ok(&w);
    let old = local_segments(&a.stack);
    assert!(!old.is_empty());
    // The published segments go from the disk.
    let freed = evict_all(&a.stack);
    assert!(
        freed > 0,
        "state exists: the published segments were evicted"
    );
    assert!(
        local_segments(&a.stack).iter().all(|s| !old.contains(s)),
        "the published segments are gone from the disk"
    );
    // New data whose commit the bucket refuses: its segment is uploaded and
    // its commit is above the authority's tip.
    refuse_commits(&w.host);
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        for c in 8..12u64 {
            let st = d.write(0, c * CHUNK, &payload(7 + c, CHUNK as usize), true);
            assert!(st.is_ok(), "write {c}: {st:?}");
        }
    }
    a.stack.engine.commit_now(true).expect("the cut");
    let fresh = local_segments(&a.stack);
    assert!(!fresh.is_empty(), "the new data is in a new segment");
    let puts = |w: &World| {
        w.bucket
            .ops_of(KeyKind::Segments)
            .iter()
            .filter(|r| r.kind == OpKind::Put && r.applied)
            .count()
    };
    let t0 = std::time::Instant::now();
    while puts(&w) < old.len() + fresh.len() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the segment was not uploaded"
        );
        std::thread::yield_now();
    }
    // A pass between the upload and the publish takes nothing of the new commit.
    evict_all(&a.stack);
    assert_eq!(
        local_segments(&a.stack),
        fresh,
        "a segment of an unpublished commit was evicted"
    );
    // A restart: the tail is replayed, the evicted data comes from the bucket.
    drop(a);
    w.host.store().clear();
    let a = attach_ok(&w);
    read_all(&a.stack, 8);
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        for c in 12..14u64 {
            let st = d.write(0, c * CHUNK, &payload(7 + c, CHUNK as usize), true);
            assert!(st.is_ok(), "dispatch goes on: write {c}: {st:?}");
        }
        for c in 8..14u64 {
            let got = d.read(0, c * CHUNK, CHUNK as u32).expect("read");
            assert_eq!(got, payload(7 + c, CHUNK as usize), "chunk {c}");
        }
    }
    a.stack
        .engine
        .commit_now(true)
        .expect("a cut after the restart");
}

/// The stop of a detach: the evictor's stop is registered, runs in
/// `pre_release`, and the evictor is gone after the stop.
#[test]
fn the_detach_stops_the_evictor_before_it_releases() {
    let w = cache_world("f-evict-detach");
    let a = attach_ok(&w);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let ev = sh.evictor().expect("the evictor runs");
    assert!(sh.pre_release(Duration::from_secs(30)), "the stop is idle");
    // The ladder step finds the gate closed and the guard shut: nothing frees.
    assert_eq!(
        EvictSyncedStep::new(&ev)
            .run(u64::MAX / 4, Urgency::Urgent)
            .expect("pass")
            .0,
        0
    );
    drop(ev);
    sh.post();
    assert!(sh.evictor().is_none(), "post dropped the evictor");
}

/// The queue handlers of a backend volume tell the readahead which chunks a
/// read touches, once per read however long (carry 42).
#[test]
fn the_queue_handler_tells_the_readahead_once_per_read() {
    let w = cache_world("f-readahead-observe");
    let a = attach_ok(&w);
    let remote = a.stack.remote.as_ref().expect("remote");
    let sh = remote.shared();
    let ra = sh.readahead().expect("the readahead runs").ra.clone();
    let engine = RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh));
    let mut d = Driver::through(&a.stack, &engine, a.stack.json.max_io_buf_bytes)
        .expect("handlers behind the decorator");
    // One read of four chunks is one access, ending at chunk 3.
    d.read(0, 0, (4 * CHUNK) as u32).expect("read");
    remote.runtime().block_on(ra.flush());
    let streams = ra.status().streams;
    assert_eq!(streams.len(), 1, "{streams:?}");
    assert_eq!(streams[0].last, 3, "{streams:?}");
    assert_eq!(
        streams[0].hits, 0,
        "a long read counted per chunk: {streams:?}"
    );
}

/// Step 6 of the add makes the role durable: `--keep-store` is `store`, the
/// default is `cache`, and the next attach reads it.
#[test]
fn the_add_persists_the_store_role() {
    use crate::testsupport::{BackendOpts, HostId, TestBucket, VolumeBuilder};
    for keep in [false, true] {
        let scratch = crate::testsupport::Scratch::new("f-add-role");
        let bucket = TestBucket::new();
        let vol = VolumeBuilder::new(scratch.path())
            .mode(lunix_format::CryptoMode::Integrity)
            .chunk_size(16 << 10)
            .size_bytes(4 << 20)
            .small_journal(4)
            .manual()
            .with_backend(
                &bucket,
                HostId(0),
                BackendOpts {
                    keep_store: keep,
                    ..BackendOpts::default()
                },
            )
            .expect("the add");
        let json = vol.stack.store.volume_json().expect("volume.json");
        let want = if keep { Tier::Store } else { Tier::Cache };
        assert_eq!(json.tier, want, "keep_store {keep}");
    }
}
