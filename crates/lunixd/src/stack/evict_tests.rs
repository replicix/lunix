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
use lunix_iface::block::BlockEngine;
use lunix_iface::clock::{Clock, ManualClock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_iface::index::ChunkIndex;
use lunix_iface::space::{LadderStep, Urgency};
use lunix_iface::store::{GcStateStore, SegmentStore, VolumeDir};
use lunix_iface::sync::FenceState;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_testkit::FakeAuthority;

use super::super::attach::tests::{
    lease_now, refuse_commits, request, world, world_data, world_data_on, World,
};
use super::super::*;
use super::*;
use crate::testsupport::{payload, Driver, KeyKind, VolumeBuilder};

const CHUNK: u64 = 16 << 10;

/// The attach of these tests: the trickle is an hour long, so the only
/// eviction is the one a test asks for (no live 1 s trickle racing the
/// assertions).
fn attach_ok(w: &World) -> BackendAttached {
    let mut a = request(w, LeaseMode::Reclaim);
    a.evict.trickle = Duration::from_secs(3600);
    // The tests' leases last 20 s: the default margin would refuse them.
    a.evict.guard_margin = Duration::from_secs(1);
    attach_backend(a).expect("the attach")
}

// ------------------------------------------------------------------- guard

fn guard_of(lease_required: bool) -> (Arc<FakeAuthority>, Arc<ManualClock>, LeaseGuard) {
    let auth = Arc::new(FakeAuthority::new(3));
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    auth.set_valid_until(Some(Duration::from_secs(10)));
    let g = if lease_required {
        LeaseGuard::eviction(auth.clone(), clock.clone(), Duration::ZERO)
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

/// Review runF S7: the evictor's guard needs `margin` of lease time left, not
/// just some, because up to a HEAD batch lies between its proof and the unlink.
#[test]
fn the_eviction_guard_keeps_a_margin_of_lease_time() {
    let margin = Duration::from_secs(4);
    let auth = Arc::new(FakeAuthority::new(3));
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    let g = LeaseGuard::eviction(auth.clone(), clock.clone(), margin);
    let one = Duration::from_millis(1);
    auth.set_valid_until(Some(margin - one));
    assert!(g.check().is_err(), "margin - 1 ms left must refuse");
    auth.set_valid_until(Some(margin));
    assert!(g.check().is_ok(), "exactly the margin left is enough");
    auth.set_valid_until(Some(margin + one));
    assert!(g.check().is_ok(), "margin + 1 ms left must pass");
    // The margin counts from the engine's clock, not from zero.
    clock.advance(Duration::from_secs(1));
    assert!(g.check().is_err(), "the lease ran down to margin - 1 ms");
    // The ladder's compaction has none: any time left will do.
    let c = LeaseGuard::compaction(auth.clone(), clock.clone());
    auth.set_valid_until(Some(Duration::from_secs(1) + one));
    assert!(c.check().is_ok(), "compaction keeps its old predicate");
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

/// Design 4.9 (S13): the collector left the segment listed. With its bucket
/// copy gone (HEAD 404) the local copy is the last one and never leaves the
/// disk; with the bucket copy still there (a HEAD would answer) only the seed
/// keeps it, which is the case that tells a seeded evictor from an unseeded
/// one. A marked segment is skipped without a request.
#[test]
fn evictor_never_takes_the_last_copy_after_s13() {
    for gone in [true, false] {
        let w = cache_world(if gone {
            "f-evict-s13-gone"
        } else {
            "f-evict-s13-here"
        });
        let a = attach_ok(&w);
        let segs = local_segments(&a.stack);
        assert!(segs.len() >= 2, "{segs:?}");
        drop(a);
        let last = segs[0];
        condemn(&w, &[last]);
        let name = format!("{:016x}", last.raw());
        if gone {
            w.host.store().script(
                OpKind::Head,
                &format!("segments/{name}"),
                Calls::Every,
                Fault::Status(404),
            );
        }
        let a = attach_ok(&w);
        let freed = evict_all(&a.stack);
        assert!(freed > 0, "state exists: the other segments were evicted");
        assert!(
            local_segments(&a.stack).contains(&last),
            "the last copy was evicted (gone {gone})"
        );
        if !gone {
            // The bucket holds the object, so a HEAD would vouch for it, and
            // the copy stayed all the same: the seed is what kept it.
            let ops = w.bucket.ops();
            let has = |kind| {
                ops.iter()
                    .any(|r| r.kind == kind && r.applied && r.key.ends_with(&name))
            };
            assert!(
                has(OpKind::Put) && !has(OpKind::Delete),
                "the bucket lost the object: the test proves nothing"
            );
        }
        let evictor = a.stack.remote.as_ref().expect("remote").evictor();
        let skips = evictor.expect("evictor").stats().segments.condemned_skips;
        assert!(skips > 0, "the segment was not skipped for its mark");
    }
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
    let status = backend_status(&a.stack).expect("a backend volume has a status");
    assert_eq!(
        status.eviction,
        lunix_iface::ctl::EvictionStatus::NoEvictorCondemnedList,
        "the status says why there is no evictor: {status:?}"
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
        guard: Arc::new(LeaseGuard::compaction(
            auth,
            Arc::new(ManualClock::new(TimeMs(0))),
        )),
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

/// Review m16g H6, through the real lease and fence (no fake guard): a commit
/// lost to a successor fences the volume's own `Authority` at once, and the
/// evictor then frees nothing. The real lease reports no time left once it is
/// fenced, so the guard's fence arm and its time check are two walls here; the
/// test needs one. The same volume evicts without the fence
/// (`the_evictor_starts_after_the_attach_and_evicts_a_published_segment`).
#[test]
fn a_fenced_real_lease_stops_the_evictor() {
    use lunix_iface::sync::AuthorityState;
    let w = cache_world("f-evict-real-fence");
    let a = attach_ok(&w);
    let before = local_segments(&a.stack);
    assert!(!before.is_empty(), "the volume has local segments");
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    assert_eq!(sh.authority().fence(), FenceState::Live, "state exists");
    assert!(
        sh.authority().valid_until().is_some_and(|d| !d.is_zero()),
        "state exists: the lease has time left until it is fenced"
    );
    sh.authority()
        .note_commit_lost(lunix_format::Epoch(a.lease_epoch + 1));
    assert_eq!(sh.authority().fence(), FenceState::Fenced);
    let ev = sh.evictor().expect("the evictor runs");
    let refused = ev.stats().refused_guard;
    assert_eq!(evict_all(&a.stack), 0, "a fenced lease evicted");
    assert!(ev.stats().refused_guard > refused, "the guard refused");
    assert_eq!(local_segments(&a.stack), before);
}

/// Review runF S5(b): the evictor frees segment files only. Every local map
/// pack is still there after a pass that evicted segments, so no pack mark
/// needs seeding.
#[test]
fn the_evictor_never_unlinks_a_local_pack() {
    use lunix_iface::store::PackRead;
    let w = cache_world("f-evict-packs");
    let a = attach_ok(&w);
    let ids = |s: &VolumeStack| {
        let mut v: Vec<_> = PackRead::list_packs(&s.store)
            .expect("packs")
            .iter()
            .map(|p| p.pack)
            .collect();
        v.sort();
        v
    };
    let packs = ids(&a.stack);
    assert!(!packs.is_empty(), "state exists: the volume has map packs");
    let segments = local_segments(&a.stack);
    assert!(!segments.is_empty(), "state exists: and local segments");
    assert!(evict_all(&a.stack) > 0, "state exists: the pass evicted");
    assert!(
        local_segments(&a.stack).len() < segments.len(),
        "segments went"
    );
    assert_eq!(ids(&a.stack), packs, "a local map pack was unlinked");
}

/// Review runF S7, through the production start: the margin of the running
/// evictor's guard is the configured one. A margin the lease cannot cover frees
/// nothing and counts a guard refusal; the same volume with a small margin
/// evicts.
#[test]
fn the_started_evictor_uses_the_configured_margin() {
    for (margin, evicts) in [
        (Duration::from_secs(24 * 3600), false),
        (Duration::from_secs(1), true),
    ] {
        let w = cache_world("f-evict-margin");
        let mut req = request(&w, LeaseMode::Reclaim);
        req.evict.trickle = Duration::from_secs(3600);
        req.evict.guard_margin = margin;
        let a = attach_backend(req).expect("the attach");
        assert!(!local_segments(&a.stack).is_empty(), "state exists");
        let ev = a
            .stack
            .remote
            .as_ref()
            .expect("remote")
            .evictor()
            .expect("evictor");
        let refused = ev.stats().refused_guard;
        let freed = evict_all(&a.stack);
        if evicts {
            assert!(freed > 0, "a covered margin evicts");
        } else {
            assert_eq!(freed, 0, "the lease cannot cover {margin:?}");
            assert!(ev.stats().refused_guard > refused, "the guard refused");
        }
    }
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
        std::thread::sleep(Duration::from_millis(5));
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
    // C-S2: that cut names the evicted segments of the base FULL, which have
    // no local file; it is published all the same.
    wait_published(&a.stack);
}

/// Waits (bounded) until the authority's tip is the engine's tip.
fn wait_published(stack: &VolumeStack) {
    let want = stack.engine.tip_view().commit_seq;
    let remote = stack.remote.as_ref().expect("remote");
    let t0 = std::time::Instant::now();
    loop {
        let tip = remote.publish_status().and_then(|s| s.authority_tip);
        if tip.is_some_and(|t| t >= want) {
            return;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the cut {want:?} did not reach the bucket (authority tip {tip:?})"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A volume on a manual clock whose only newest FULL pins the data, tier
/// `Cache`.
fn cold_compaction_world(name: &str) -> (Arc<ManualClock>, World) {
    let clock = Arc::new(ManualClock::new(TimeMs(1_000_000)));
    // The add and the first cuts sleep on the manual clock too.
    let w = pumped(&clock, Duration::from_millis(500), || {
        world_data_on(name, Some(clock.clone()))
    });
    set_tier(&w, Tier::Cache);
    let probe = probe_volume(&w.tv.voldir, &w.tv.credential()).expect("probe");
    let meta = probe.unlocked.crypto().meta().clone();
    let store =
        lunix_store::LocalVolume::open(&w.tv.voldir, meta, lunix_store::StoreOptions::default())
            .expect("the volume opens");
    let mut json = store.volume_json().expect("volume.json");
    json.retain_last = 1;
    store
        .store_volume_json(&json)
        .expect("volume.json is stored");
    (clock, w)
}

/// The data goes cold (no local segment file), three rounds of writes make
/// the old segments garbage and the cuts are published; the daemon's half is
/// armed. Then regular passes, with the clock moving, until one compacted.
fn cold_then_compact(a: &BackendAttached) {
    use lunix_iface::gc::GcControl;
    cold_and_garbage(a, false);
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    let t0 = std::time::Instant::now();
    while !half.is_armed() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the half was never armed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // The first pass adopts the half; the grace runs on the manual clock, so a
    // later one is past it and compacts (bounded).
    for n in 0..40 {
        GcControl::run_pass(&*a.stack.engine, false)
            .unwrap_or_else(|e| panic!("regular pass {n}: {e}"));
        if GcControl::status(&*a.stack.engine).stats.segments_compacted > 0 {
            break;
        }
    }
    let gc = GcControl::status(&*a.stack.engine);
    assert!(
        gc.stats.segments_compacted > 0,
        "state exists: a pass compacted a segment without a local file: {:?}",
        gc.stats
    );
}

/// The data goes cold (no local segment file), then three rounds of writes make
/// the old segments garbage and the cuts are published. With `fill` the volume
/// first gets a fresh segment of eight chunks (a second round: the first
/// round's sources are gone), so the rounds leave it partly live.
fn cold_and_garbage(a: &BackendAttached, fill: bool) {
    if fill {
        let mut d = Driver::new(&a.stack).expect("driver");
        for c in 0..8u64 {
            let st = d.write(0, c * CHUNK, &payload(200 + c, CHUNK as usize), true);
            assert!(st.is_ok(), "fill {c}: {st:?}");
        }
        a.stack.engine.commit_now(true).expect("cut");
        wait_published(&a.stack);
    }
    assert!(evict_all(&a.stack) > 0, "state exists: the data went cold");
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        for round in 0..3u64 {
            for c in 0..7u64 {
                let st = d.write(
                    0,
                    c * CHUNK,
                    &payload(100 + round * 10 + c, CHUNK as usize),
                    true,
                );
                assert!(st.is_ok(), "write {c}: {st:?}");
            }
            a.stack.engine.commit_now(true).expect("cut");
        }
    }
    wait_published(&a.stack);
}

/// Runs `f` on this thread while another moves `clock` by `step` every few
/// milliseconds, until `f` returned or panicked (everything that sleeps on
/// the manual clock goes on).
///
/// Speed and its risk (m16hfix NIT): a step of 500 ms every 2 ms of real time
/// is about 250 times real time, so a thread of the volume that is starved for
/// `s` real milliseconds sees the clock move `250 * s` ms. The 90 s lease TTL
/// is lost by a renewer that is starved for a few hundred milliseconds; a world that does
/// that fails with a fenced or expired lease, not with a wrong answer. A
/// failure of a test that uses it with a lease error on a loaded host is this:
/// rerun it before reading it as a bug. The speed is what gets a 240 s remote
/// grace past in about a second.
///
/// The tests that run on this clock (review m16i F7; a rerun on a lease error
/// applies to these alone, never as a general policy):
/// `compaction_after_eviction_publishes_and_survives_a_restart`,
/// `a_bucket_only_source_is_read_through_the_armed_half`,
/// `an_unarmed_half_compacts_no_bucket_only_source` and the world builder
/// `cold_compaction_world` (every test that calls it).
fn pumped<R>(clock: &ManualClock, step: Duration, f: impl FnOnce() -> R) -> R {
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                clock.advance(step);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let _guard = Stop(&stop);
        f()
    })
}

/// C-S2 with a compaction: the data went cold, new writes make the old
/// segments garbage, a regular pass past the remote grace moves what is live
/// out of segments that have no local file (it reads them from the bucket;
/// the urgent pass takes no such source by design, so it is not the pass here),
/// and the cuts that name the outputs are published and survive a restart.
#[test]
fn compaction_after_eviction_publishes_and_survives_a_restart() {
    let (clock, w) = cold_compaction_world("f-evict-compact");
    pumped(&clock, Duration::from_millis(500), || {
        let a = attach_ok(&w);
        cold_then_compact(&a);
        a.stack
            .engine
            .commit_now(true)
            .expect("the cut that names the outputs");
        wait_published(&a.stack);
        drop(a);
        let a = attach_ok(&w);
        let mut d = Driver::new(&a.stack).expect("driver");
        for c in 0..8u64 {
            let want = if c < 7 { 120 + c } else { 7 + c };
            let got = d.read(0, c * CHUNK, CHUNK as u32).expect("read");
            assert_eq!(got, payload(want, CHUNK as usize), "chunk {c}");
        }
    });
}

/// The ranged reads of a half the driver built, counted.
struct CountReads {
    inner: Arc<dyn lunix_gc::remote::ports::SourceReads>,
    requests: Arc<AtomicU64>,
}

impl lunix_gc::remote::ports::SourceReads for CountReads {
    fn request(
        &self,
        seg: SegId,
        groups: Vec<Vec<lunix_format::Hint>>,
    ) -> lunix_gc::remote::ports::Asked {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.inner.request(seg, groups)
    }
    fn take(&self, seg: SegId) -> Option<lunix_gc::remote::ports::SourceAnswer> {
        self.inner.take(seg)
    }
    fn forget(&self, seg: SegId) {
        self.inner.forget(seg);
    }
    fn progress(&self) -> u64 {
        self.inner.progress()
    }
    fn take_dropped(&self) -> u64 {
        self.inner.take_dropped()
    }
}

/// Delegates everything to the real half; only `source_reads` is counted.
struct CountHalf {
    inner: Arc<dyn lunix_gc::remote::ports::RemoteHalf>,
    requests: Arc<AtomicU64>,
}

impl lunix_gc::remote::ports::RemoteHalf for CountHalf {
    fn config(&self) -> lunix_gc::remote::config::RemoteConfig {
        self.inner.config()
    }
    fn source_reads(&self) -> Arc<dyn lunix_gc::remote::ports::SourceReads> {
        Arc::new(CountReads {
            inner: self.inner.source_reads(),
            requests: Arc::clone(&self.requests),
        })
    }
    fn verify_source_ids(&self) -> bool {
        self.inner.verify_source_ids()
    }
    fn authority(&self) -> lunix_gc::remote::gate::Authority {
        self.inner.authority()
    }
    fn orphan_rule(
        &self,
        m: lunix_gc::remote::epoch::HighWaterMark,
    ) -> Option<lunix_gc::remote::epoch::OrphanRule> {
        self.inner.orphan_rule(m)
    }
    fn admit(
        &self,
        o: lunix_gc::ObjectRef,
        i: &lunix_gc::remote::gate::Inputs,
    ) -> lunix_gc::remote::ports::Admit {
        self.inner.admit(o, i)
    }
    fn token_epoch(&self) -> lunix_format::Epoch {
        self.inner.token_epoch()
    }
    fn mark_start(&self, s: Duration) -> lunix_gc::remote::vouch::MarkStart {
        self.inner.mark_start(s)
    }
    fn window(&self) -> Option<lunix_gc::remote::ports::WindowFacts> {
        self.inner.window()
    }
    fn commits_listed(&self) -> bool {
        self.inner.commits_listed()
    }
    fn kinds_closed(&self) -> bool {
        self.inner.kinds_closed()
    }
    fn commit_kind(&self, s: lunix_format::CommitSeq) -> lunix_gc::remote::ports::KindAnswer {
        self.inner.commit_kind(s)
    }
    fn forget_commit(&self, s: lunix_format::CommitSeq) {
        self.inner.forget_commit(s);
    }
    fn cancel(&self, o: lunix_gc::ObjectRef) {
        self.inner.cancel(o);
    }
    fn settled_elsewhere(&self, o: lunix_gc::ObjectRef) {
        self.inner.settled_elsewhere(o);
    }
    fn drain(&self) -> Vec<lunix_gc::remote::ports::Drained> {
        self.inner.drain()
    }
    fn finish_segment(&self, s: SegId) -> lunix_iface::Result<u64> {
        self.inner.finish_segment(s)
    }
    fn clear_mark(&self, o: lunix_gc::ObjectRef) -> bool {
        self.inner.clear_mark(o)
    }
    fn confirm_gone(&self, s: SegId) -> lunix_gc::remote::ports::Gone {
        self.inner.confirm_gone(s)
    }
    fn forget_scanned(&self, o: lunix_gc::ObjectRef) {
        self.inner.forget_scanned(o);
    }
    fn repair(
        &self,
        obj: lunix_gc::ObjectRef,
        gen: lunix_gc::remote::ports::Gen,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        self.inner.repair(obj, gen, not_before)
    }
    fn head_object(
        &self,
        obj: lunix_gc::ObjectRef,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        self.inner.head_object(obj, not_before)
    }
    fn repair_floor(&self) -> std::time::Duration {
        self.inner.repair_floor()
    }
    fn upload_floor(&self, bytes: u64) -> std::time::Duration {
        self.inner.upload_floor(bytes)
    }
    fn stats(&self) -> lunix_gc::remote::ports::RemoteStats {
        self.inner.stats()
    }
}

/// Review m16h S6 and m16hfix SHOULD 7: a bucket-only source compacted after
/// the half was armed is read through the half's own `source_reads`, not the
/// unarmed switch's refusing reader, and after a rebuild through the SECOND
/// half's reader (a reader taken when the collector was wired, or at the
/// first use, would be the first half's for good). The urgent pass skips such
/// sources by design; this is the regular pass, past the grace.
#[test]
fn a_bucket_only_source_is_read_through_the_armed_half() {
    use lunix_iface::gc::GcControl;
    let (clock, w) = cold_compaction_world("f-evict-source-reads");
    // One counter per half the driver builds (the wrap runs once per half).
    let halves: Arc<std::sync::Mutex<Vec<Arc<AtomicU64>>>> = Arc::default();
    let made = Arc::clone(&halves);
    let counts = move || -> Vec<u64> {
        halves
            .lock()
            .expect("halves")
            .iter()
            .map(|c| c.load(Ordering::SeqCst))
            .collect()
    };
    let rebuild = Arc::new(std::sync::atomic::AtomicBool::new(false));
    pumped(&clock, Duration::from_millis(500), || {
        let mut req = request(&w, LeaseMode::Reclaim);
        req.evict.trickle = Duration::from_secs(3600);
        req.evict.guard_margin = Duration::from_secs(1);
        req.half_hooks.rebuild = Some(Arc::clone(&rebuild));
        req.half_hooks.wrap = Some(Arc::new(move |inner| {
            let requests = Arc::new(AtomicU64::new(0));
            made.lock().expect("halves").push(Arc::clone(&requests));
            Arc::new(CountHalf { inner, requests })
        }));
        let a = attach_backend(req).expect("the attach");
        let half = a.stack.remote.as_ref().expect("remote").shared().half();
        assert_eq!(
            counts().iter().sum::<u64>(),
            0,
            "state exists: nothing read before the compaction"
        );
        cold_then_compact(&a);
        let first = counts();
        assert_eq!(first.len(), 1, "one half so far: {first:?}");
        assert!(
            first[0] > 0,
            "the compaction read no source through the half's reader"
        );
        // The rebuild: the next poll of the driver builds a second half and
        // offers it; the collector's next pass swaps it in.
        a.stack
            .engine
            .commit_now(true)
            .expect("the cut that names the outputs");
        wait_published(&a.stack);
        let before = half.confirmed_at().expect("adopted");
        rebuild.store(true, Ordering::SeqCst);
        let t0 = std::time::Instant::now();
        while half.confirmed_at() == Some(before) {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the second half was never swapped in"
            );
            // A pass steps the collector, whose first act is the swap.
            GcControl::run_pass(&*a.stack.engine, false).expect("a pass");
            std::thread::sleep(Duration::from_millis(10));
        }
        let second = counts();
        assert_eq!(second.len(), 2, "a second half was built: {second:?}");
        assert_eq!(
            second[1], 0,
            "state exists: the second half read nothing yet"
        );
        // Cold again, new garbage, and the passes compact a bucket-only
        // source: the request goes through the second half.
        let compacted = GcControl::status(&*a.stack.engine).stats.segments_compacted;
        cold_and_garbage(&a, true);
        for n in 0..100 {
            GcControl::run_pass(&*a.stack.engine, false)
                .unwrap_or_else(|e| panic!("regular pass {n} after the swap: {e}"));
            if counts()[1] > 0 {
                break;
            }
            // The grace and the marks of the new half run on the pumped clock.
            std::thread::sleep(Duration::from_millis(20));
        }
        let after = GcControl::status(&*a.stack.engine).stats.segments_compacted;
        assert!(
            after > compacted,
            "state exists: a pass compacted after the swap ({compacted} -> {after})"
        );
        let last = counts();
        assert!(
            last[1] > 0,
            "the second compaction did not read through the second half: {last:?}"
        );
        assert_eq!(last[0], first[0], "the first half was read again: {last:?}");
    });
}

/// m16hfix SHOULD 1: until the half is armed (the driver parked at its `half`
/// step, everything before it done) neither the urgent pass nor a regular
/// pass past the grace compacts a source that has no local file, and no
/// bucket GET of a segment goes out for one: the unarmed collector has no
/// reader for it (`NoSource`), so nothing can block under the coordinator
/// mutex on a bucket read. Commit 276b53af is what made this so: before it
/// the collector compacted such a source through the tier's own fetch path.
#[test]
fn an_unarmed_half_compacts_no_bucket_only_source() {
    use lunix_iface::gc::GcControl;
    let (clock, w) = cold_compaction_world("f-evict-unarmed");
    pumped(&clock, Duration::from_millis(500), || {
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let parked = std::sync::Mutex::new(parked);
        let at_half = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&at_half);
        let mut req = request(&w, LeaseMode::Reclaim);
        req.evict.trickle = Duration::from_secs(3600);
        req.evict.guard_margin = Duration::from_secs(1);
        req.half_hooks.trace = Some(Arc::new(move |step, armed| {
            if step == "half" {
                assert!(!armed, "armed at the half step");
                seen.fetch_add(1, Ordering::SeqCst);
                // Parked until the test drops the sender (a closed channel
                // answers at once).
                let _ = parked.lock().expect("park").recv();
            }
        }));
        let a = attach_backend(req).expect("the attach");
        // Dropped before the attach (declared after it) so the driver is
        // released even when an assertion below fails.
        let _release = release;
        cold_and_garbage(&a, false);
        let t0 = std::time::Instant::now();
        while at_half.load(Ordering::SeqCst) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the driver never reached its half step"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let half = a.stack.remote.as_ref().expect("remote").shared().half();
        assert!(!half.is_armed(), "state exists: the half is parked unarmed");
        let seg_gets = |w: &World| {
            w.bucket
                .ops()
                .iter()
                .filter(|r| {
                    matches!(r.kind, OpKind::Get | OpKind::GetRange) && r.key.contains("segments/")
                })
                .count()
        };
        let gets = seg_gets(&w);
        let passes = GcControl::status(&*a.stack.engine).stats.passes;
        for n in 0..12 {
            GcControl::run_urgent(&*a.stack.engine, 1 << 30)
                .unwrap_or_else(|e| panic!("urgent pass {n}: {e}"));
            GcControl::run_pass(&*a.stack.engine, false)
                .unwrap_or_else(|e| panic!("regular pass {n}: {e}"));
            // The grace runs on the manual clock the pump moves.
            std::thread::sleep(Duration::from_millis(50));
        }
        let gc = GcControl::status(&*a.stack.engine);
        assert!(
            gc.stats.passes > passes,
            "state exists: the passes ran ({passes} -> {})",
            gc.stats.passes
        );
        assert_eq!(
            gc.stats.segments_compacted, 0,
            "an unarmed half compacted a source without a local file: {:?}",
            gc.stats
        );
        assert_eq!(
            seg_gets(&w),
            gets,
            "a segment was read from the bucket while the half was unarmed"
        );
        assert!(!half.is_armed(), "still unarmed");
    });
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

/// M16 Ib item 7: the tier's figures reach the status through the driver's
/// refresh: after an eviction and the reads that fetch from the bucket, the
/// status shows the evicted segments, the slab bytes and a hit ratio below
/// one, each equal to the tier's own counters.
#[test]
fn the_status_shows_the_tiers_figures() {
    let w = cache_world("f-status-tier");
    let a = attach_ok(&w);
    let tier = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .tier()
        .expect("the tier");
    assert!(
        evict_all(&a.stack) > 0,
        "state exists: something was evicted"
    );
    // The first reads fetch from the bucket, the second are served by the slab.
    read_all(&a.stack, 8);
    // The engine's own read cache would answer the second reads.
    a.stack.engine.release_read_cache();
    read_all(&a.stack, 8);
    let t0 = std::time::Instant::now();
    let (s, m) = loop {
        let m = tier.status();
        let s = backend_status(&a.stack).expect("a backend volume has a status");
        if s.evicted_segments == m.miss.evicted_segments
            && s.evicted_segments > 0
            && s.slab_bytes > 0
            && s.cache_hit_ratio.is_some()
        {
            break (s, m);
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the status never showed the tier's figures: {s:?} against {m:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(s.slab_bytes, m.slab.expect("a slab").file_bytes);
    assert_eq!(s.remote_read_timeouts, m.miss.remote_read_timeouts);
    assert_eq!(s.remote_trusted, m.remote_trusted);
    assert!(s.remote_trusted, "a live lease trusts the bucket: {s:?}");
    // Review m16ifix NIT (F3): the hedge figure is the data client's own count
    // (it can only have grown since the status was read).
    let fired = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .data()
        .stats()
        .hedges_fired();
    assert!(
        s.hedges <= fired,
        "{} hedges shown, {fired} fired",
        s.hedges
    );
    // A write inside an evicted chunk reads the bucket first.
    a.stack.engine.release_read_cache();
    let mut d = Driver::new(&a.stack).expect("driver");
    let st = d.write(0, 4096, &[9u8; 4096], true);
    assert!(st.is_ok(), "{st:?}");
    a.stack
        .engine
        .commit_now(true)
        .expect("a cut destages the write");
    let cold = a.stack.engine.stats().cold_rmw;
    assert!(cold > 0, "state exists: the engine counted a cold RMW");
    assert_eq!(
        backend_status(&a.stack).expect("status").cold_rmw,
        cold,
        "the status shows the engine's count"
    );
    let ratio = s.cache_hit_ratio.expect("some reads were served");
    let served = m.miss.local_hits + m.miss.slab_hits;
    assert!(m.miss.slab_hits > 0 && m.miss.remote_reads > 0, "{m:?}");
    let want = served as f64 / (served + m.miss.remote_reads) as f64;
    assert!((ratio - want).abs() < 1e-9, "{ratio} against {want}");
    assert!(ratio > 0.0 && ratio < 1.0, "{ratio}");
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

// ------------------------------------------------- the role (Fable runF M2)

struct StopAfterConfig;

impl lunix_sync::backendadd::AddPoints for StopAfterConfig {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if name == "backendadd.after_config" {
            Err(Error::Io(std::io::Error::other("the process ended here")))
        } else {
            Ok(())
        }
    }
}

/// A volume with data whose add ended past its CONFIG, before step 6 made the
/// role durable (class C). The disk then says `cache` (an imported volume's
/// role), and the intent says `keep_store`.
fn finish_world(name: &str, keep_store: bool) -> World {
    use crate::testsupport::{HostId, Scratch, TestBucket};
    use lunix_sync::backendadd::AddConfig;
    let scratch = Scratch::new(name);
    let bucket = TestBucket::new();
    let tv = VolumeBuilder::new(scratch.path())
        .mode(lunix_format::CryptoMode::Integrity)
        .chunk_size(16 << 10)
        .size_bytes(4 << 20)
        .small_journal(4)
        .manual()
        .create()
        .expect("the volume");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    {
        let mut d = Driver::new(&stack).expect("driver");
        for k in 0..2u64 {
            for c in 0..4u64 {
                let at = (k * 4 + c) * CHUNK;
                let st = d.write(0, at, &payload(7 + k * 4 + c, CHUNK as usize), false);
                assert!(st.is_ok(), "write {c}: {st:?}");
            }
            stack.engine.commit_now(true).expect("cut");
        }
    }
    let host = bucket.host(HostId(0));
    let lease = host
        .lease_deps(
            "main",
            "s3://test-bucket/vol",
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    let mut cfg = AddConfig::new("main", "s3://test-bucket/vol", 1 << 20);
    cfg.keep_store = keep_store;
    let mut req = crate::stack::AddRequest::new(
        cfg,
        lease,
        Arc::new(crate::testsupport::AssumeAuthority),
        Arc::new(crate::stack::StackLiveSet::new(&stack)),
        Arc::new(lunix_sync::publish::FsLocalObjects::new(&stack.voldir)),
    );
    req.points = Arc::new(StopAfterConfig);
    assert!(stack.run_add(req).is_err(), "the add ended at its point");
    let restarted = tv
        .copy_as("restarted")
        .expect("the disk as the crash left it");
    drop(stack);
    let w = World {
        _scratch: scratch,
        bucket,
        tv: restarted,
        host: host.with_config(|c| c.call_cap = Duration::from_secs(1)),
        clock,
        slot: lunix_format::CommitSeq(0),
    };
    set_tier(&w, Tier::Cache);
    w
}

/// A class C finish writes the role after `volume.json` was loaded: the
/// evictor reads it from the store now. `--keep-store` finishes as `store`
/// and nothing is evicted; a plain add finishes as `cache` and does evict.
#[test]
fn a_finish_resume_gives_the_evictor_the_role_the_finish_wrote() {
    use lunix_cache::evict::Role;
    use lunix_sync::backendadd::OpenPlan;
    for keep in [true, false] {
        let w = finish_world(
            if keep {
                "f-finish-keep"
            } else {
                "f-finish-add"
            },
            keep,
        );
        let a = attach_ok(&w);
        assert_eq!(a.stack.add.plan, OpenPlan::Finish, "class C");
        assert_eq!(
            a.stack.json.tier,
            Tier::Cache,
            "state exists: the open-time snapshot is the pre-add role"
        );
        let want = if keep { Tier::Store } else { Tier::Cache };
        assert_eq!(a.stack.store.volume_json().expect("json").tier, want);
        let before = local_segments(&a.stack);
        assert!(!before.is_empty());
        let ev = a
            .stack
            .remote
            .as_ref()
            .expect("remote")
            .evictor()
            .expect("an evictor runs");
        assert_eq!(ev.role(), if keep { Role::Store } else { Role::Cache });
        drop(ev);
        let freed = evict_all(&a.stack);
        if keep {
            assert_eq!(freed, 0, "a keep-store volume evicted");
            assert_eq!(local_segments(&a.stack), before);
        } else {
            assert!(freed > 0, "a plain add's volume must evict");
        }
    }
}

/// An absent `tier` key reads as `store` (FZ2), and a volume with a backend
/// and that role never evicts.
#[test]
fn a_backend_volume_without_a_tier_key_never_evicts() {
    let w = world_data("f-evict-no-tier");
    let path = w.tv.voldir.join("volume.json");
    let text = std::fs::read_to_string(&path).expect("volume.json");
    let mut v: serde_json::Value = serde_json::from_str(&text).expect("json");
    let had = v.as_object_mut().expect("an object").remove("tier");
    assert!(had.is_some(), "state exists: the add wrote a tier");
    std::fs::write(&path, serde_json::to_vec_pretty(&v).expect("json")).expect("rewrite");
    let a = attach_ok(&w);
    let before = local_segments(&a.stack);
    assert!(!before.is_empty());
    assert_eq!(evict_all(&a.stack), 0, "no tier key must mean no eviction");
    assert_eq!(local_segments(&a.stack), before);
}

// -------------------------------------------- the readahead join (runF M1)

/// What the ublk layer does at a detach: the engine's quiesce, with a release.
fn quiesce_release(stack: &VolumeStack) {
    let sh = stack.remote.as_ref().expect("remote").shared();
    sh.set_mode(DetachMode::Detach {
        publish_bound: Some(Duration::from_secs(30)),
        release: true,
    });
    RemoteEngine::new(Arc::clone(&stack.engine), sh)
        .quiesce()
        .expect("quiesce");
}

/// The lease as the bucket holds it, read through the open stack's backend
/// (the volume's `LOCK` is held).
fn lease_of(stack: &VolumeStack) -> lunix_format::lease::Lease {
    let data = stack.remote.as_ref().expect("a remote half").data();
    let key = data
        .volume_key(&lunix_format::paths::lease())
        .expect("the lease key");
    let got = data.get(&key, 1024).expect("the lease object");
    stack
        .crypto
        .meta()
        .open_lease(&got.body)
        .expect("the lease opens")
}

fn parked_get(w: &World) -> bool {
    w.bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::Get && KeyKind::of(&h.key) == KeyKind::Segments)
}

/// A volume whose data is cold, a stream the readahead follows, and every
/// segment GET parked: a prefetch is in flight.
fn with_a_prefetch_held(w: &World, a: &BackendAttached) {
    assert!(evict_all(&a.stack) > 0, "state exists: the data went cold");
    let remote = a.stack.remote.as_ref().expect("remote");
    let ra = remote
        .shared()
        .readahead()
        .expect("the readahead runs")
        .ra
        .clone();
    w.host
        .store()
        .script(Select::AnyGet, "segments/", Calls::Every, Fault::Hold);
    for c in 0..6 {
        ra.observe(c);
    }
    remote.runtime().block_on(ra.flush());
    let t0 = std::time::Instant::now();
    while !parked_get(w) {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no prefetch was parked"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The detach answers with `LOCK` free: the readahead's pump and its held
/// fetch were ended by the stop, so no tier clone is left (no wait loop).
#[test]
fn detach_with_a_prefetch_held_frees_the_lock_at_once() {
    let w = cache_world("f-ra-lock");
    // No remote driver: this test holds every bucket read, which would park the
    // driver's too (a held bucket is a stop that is not idle, by design).
    let mut req = request(&w, LeaseMode::Reclaim);
    req.evict.trickle = Duration::from_secs(3600);
    req.evict.guard_margin = Duration::from_secs(1);
    req.half_hooks.disabled = true;
    let a = attach_backend(req).expect("the attach");
    with_a_prefetch_held(&w, &a);
    quiesce_release(&a.stack);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    assert!(sh.pre_release_idle(), "every stop proved its part idle");
    drop(a);
    crate::stack::probe_volume(&w.tv.voldir, &w.tv.credential())
        .expect("LOCK is free right after the stop");
    w.host.store().release_all();
}

/// The readahead's stop is idle only when the pump ended: with every worker of
/// the runtime busy it cannot, so the answer is `NotIdle` (and the detach
/// leaves the lease to expire). A stop that only aborted would say `Idle`.
#[test]
fn the_readahead_stop_is_not_idle_while_the_pump_cannot_end() {
    use std::sync::atomic::AtomicBool;
    for blocked in [false, true] {
        let w = cache_world(if blocked { "f-ra-stuck" } else { "f-ra-free" });
        let a = attach_ok(&w);
        let remote = a.stack.remote.as_ref().expect("remote");
        let sh = remote.shared();
        let rt = remote.runtime().clone();
        let release = Arc::new(AtomicBool::new(false));
        // Frees the held workers even when an assertion below fails.
        struct Free(Arc<AtomicBool>);
        impl Drop for Free {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _free = Free(Arc::clone(&release));
        let started = Arc::new(AtomicU64::new(0));
        let workers = u64::try_from(rt.metrics().num_workers()).expect("workers");
        assert!(workers > 0);
        if blocked {
            // Every worker is held by a task that never yields.
            for _ in 0..workers {
                let (release, started) = (Arc::clone(&release), Arc::clone(&started));
                rt.spawn(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    while !release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                });
            }
            let t0 = std::time::Instant::now();
            while started.load(Ordering::SeqCst) < workers {
                assert!(t0.elapsed() < Duration::from_secs(30), "workers not held");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let idle = sh.pre_release(Duration::from_millis(400));
        assert_eq!(idle, !blocked, "blocked {blocked}");
        release.store(true, Ordering::SeqCst);
        sh.post();
    }
}

// ------------------------------------------------ the stop's proof (runF S6)

struct Counting(Arc<AtomicU64>);

impl LadderStep for Counting {
    fn run(
        &mut self,
        _want: u64,
        _urgency: Urgency,
    ) -> lunix_iface::Result<lunix_iface::space::Freed> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(lunix_iface::space::Freed(1))
    }
}

/// The registered steps run only while the gate is open: a closed gate frees
/// nothing and does not call the inner step (the guard is not what stops it).
#[test]
fn a_gated_step_runs_only_while_its_gate_is_open() {
    let calls = Arc::new(AtomicU64::new(0));
    let gate = Arc::new(Borrows::default());
    let mut step = GatedStep {
        inner: Box::new(Counting(Arc::clone(&calls))),
        gate: Arc::clone(&gate),
    };
    assert_eq!(step.run(1, Urgency::Urgent).expect("run").0, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "state exists: it ran");
    assert!(gate.close_and_wait(Duration::from_secs(1)));
    assert_eq!(step.run(1, Urgency::Urgent).expect("run").0, 0);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a closed gate ran the step"
    );
}

struct Parked {
    entered: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<std::sync::atomic::AtomicBool>,
}

impl LadderStep for Parked {
    fn run(
        &mut self,
        _want: u64,
        _urgency: Urgency,
    ) -> lunix_iface::Result<lunix_iface::space::Freed> {
        self.entered.store(true, Ordering::SeqCst);
        while !self.release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(lunix_iface::space::Freed(0))
    }
}

/// A ladder step in flight when the stop comes: the stop is not idle within
/// its bound, and is idle once the step ended.
#[test]
fn the_evictor_stop_waits_for_a_ladder_step_in_flight() {
    use std::sync::atomic::AtomicBool;
    let w = cache_world("f-evict-inflight");
    let a = attach_ok(&w);
    let ev = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .evictor()
        .expect("evictor");
    let authority: Arc<dyn lunix_iface::sync::AuthorityState> =
        a.stack.add.switches.authority.clone();
    let guard = LeaseGuard::eviction(authority, Arc::clone(&a.stack.clock), Duration::ZERO);
    let gate = Arc::new(Borrows::default());
    let (entered, release) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let mut step = GatedStep {
        inner: Box::new(Parked {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }),
        gate: Arc::clone(&gate),
    };
    let runner = std::thread::spawn(move || step.run(1, Urgency::Urgent));
    let t0 = std::time::Instant::now();
    while !entered.load(Ordering::SeqCst) {
        assert!(t0.elapsed() < Duration::from_secs(30), "the step never ran");
        std::thread::sleep(Duration::from_millis(2));
    }
    let clock = SystemClock;
    assert_eq!(
        stop_evictor(
            Arc::clone(&ev),
            &guard,
            &gate,
            Duration::from_millis(200),
            &clock
        ),
        StepEnd::NotIdle,
        "a step in flight must keep the stop from claiming idle"
    );
    release.store(true, Ordering::SeqCst);
    runner.join().expect("runner").expect("the step ended");
    assert_eq!(
        stop_evictor(ev, &guard, &gate, Duration::from_secs(10), &clock),
        StepEnd::Idle
    );
}

/// The evictor really ends at the stop: after the stop and `post` nothing
/// holds it (the ladder steps and the feed hold it weakly; the stop closure and
/// the shared handle are dropped), so its tier clone is gone too.
#[test]
fn the_evictor_has_no_owner_left_after_the_stop() {
    let w = cache_world("f-evict-ends");
    let a = attach_ok(&w);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let ev = sh.evictor().expect("the evictor runs");
    let weak = Arc::downgrade(&ev);
    drop(ev);
    assert!(weak.upgrade().is_some(), "state exists: it runs");
    assert!(sh.pre_release(Duration::from_secs(30)), "idle");
    sh.post();
    assert!(
        weak.upgrade().is_none(),
        "something still owns the evictor after the stop"
    );
}

/// A detach while the real evictor is held in a HEAD (a ladder step in
/// flight): the stop is not idle, the answer is `LeftToExpire`, and no release
/// went out.
#[test]
fn a_detach_with_the_evictor_held_in_a_head_leaves_the_lease_to_expire() {
    use lunix_format::local::OnFull;
    use lunix_iface::space::{ReserveOutcome, SpaceGate, SpaceKind};
    let w = cache_world("f-evict-head-held");
    let mut req = request(&w, LeaseMode::Reclaim);
    req.evict.trickle = Duration::from_secs(3600);
    req.detach.stop_bound = Duration::from_millis(300);
    req.evict.guard_margin = Duration::from_secs(1);
    let a = attach_backend(req).expect("the attach");
    w.host
        .store()
        .script(OpKind::Head, "segments/", Calls::Every, Fault::Hold);
    // A refused reservation starts the ladder on the gate's thread: the
    // evictor's step runs and parks in its first HEAD.
    let mut tight = effective_space(
        &a.stack.json,
        lunix_iface::block::BlockEngine::size_bytes(&*a.stack.engine),
    );
    tight.on_full = OnFull::Error;
    tight.cache_max = Some(a.stack.space.snapshot().used().max(1));
    a.stack.space.reconfigure(&tight).expect("tight settings");
    let out = a
        .stack
        .space
        .reserve(SpaceKind::JournalReserved, 1 << 20, None)
        .expect("reserve");
    assert!(matches!(out, ReserveOutcome::NoSpace), "{out:?}");
    let t0 = std::time::Instant::now();
    while !w
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::Head && KeyKind::of(&h.key) == KeyKind::Segments)
    {
        assert!(t0.elapsed() < Duration::from_secs(30), "no HEAD was parked");
        std::thread::sleep(Duration::from_millis(5));
    }
    quiesce_release(&a.stack);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let body = sh.take_outcome().expect("the detach answered");
    let DetachBody::LeftToExpire { reason, .. } = body else {
        panic!("{body:?}")
    };
    assert!(reason.contains("did not stop idle"), "{reason}");
    assert!(
        !lease_of(&a.stack).released,
        "a release went out with the evictor in flight"
    );
    w.host.store().release_all();
}

/// An evictor that cannot start fails the attach (T1): nothing was released.
#[test]
fn a_failing_evictor_start_fails_the_attach_without_a_release() {
    let w = cache_world("f-evict-start-fails");
    let mut req = request(&w, LeaseMode::Reclaim);
    // A zero trickle is refused by the evictor's open.
    req.evict.trickle = Duration::ZERO;
    let e = match attach_backend(req) {
        Ok(_) => panic!("the attach succeeded with an evictor that cannot start"),
        Err(e) => e,
    };
    assert!(format!("{e}").contains("trickle"), "{e}");
    assert!(!lease_now(&w).released, "T1: an attach path released");
    // The slot is usable again.
    drop(attach_ok(&w));
}

// ---------------------------------------------- the lease guard (runF S7)

/// The guard is the engine's predicate narrowed to `Live`: it never allows
/// what the engine's own `evict_or_compact_ok` refuses, and differs from it
/// only in `Fencing`.
#[test]
fn the_lease_guard_is_the_engines_predicate_narrowed_to_live() {
    use lunix_engine::Engine;
    let (auth, _clock, g) = guard_of(true);
    for fence in [
        FenceState::Live,
        FenceState::Claiming,
        FenceState::Fencing {
            since: Duration::ZERO,
        },
        FenceState::Fenced,
    ] {
        auth.set_fence(fence);
        let guard_ok = g.check().is_ok();
        let engine_ok = Engine::fence_allows_evict_or_compact(fence);
        assert!(
            !guard_ok || engine_ok,
            "the guard allows {fence:?}, which the engine refuses"
        );
        assert_eq!(
            guard_ok,
            fence == FenceState::Live,
            "{fence:?}: the guard is Live only"
        );
        assert_eq!(
            engine_ok && !guard_ok,
            matches!(fence, FenceState::Fencing { .. }),
            "{fence:?}: the narrowing is Fencing and nothing else"
        );
    }
}

/// The production wiring of the compact step: with the lease out of time the
/// ladder runs but the compact step does not (a guard that always answers Ok
/// would count a run).
#[test]
fn the_ladder_compact_step_is_gated_by_the_volumes_lease() {
    use lunix_format::local::OnFull;
    use lunix_iface::space::{ReserveOutcome, SpaceGate, SpaceKind};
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
    let w = world_data_on("f-compact-wired", Some(clock.clone()));
    // A `Store` volume's evictor frees nothing, so the ladder goes on to the
    // compact step.
    set_tier(&w, Tier::Store);
    let a = attach_ok(&w);
    let stack = &a.stack;
    let mut tight = effective_space(
        &stack.json,
        lunix_iface::block::BlockEngine::size_bytes(&*stack.engine),
    );
    tight.on_full = OnFull::Error;
    tight.cache_max = Some(stack.space.snapshot().used().max(1));
    stack.space.reconfigure(&tight).expect("tight settings");
    let kick = || {
        let out = stack
            .space
            .reserve(SpaceKind::JournalReserved, 1 << 20, None)
            .expect("reserve");
        assert!(matches!(out, ReserveOutcome::NoSpace), "{out:?}");
    };
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let t0 = std::time::Instant::now();
        while !done() {
            assert!(t0.elapsed() < Duration::from_secs(60), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // A live lease: the ladder's compact step runs the urgent pass.
    let runs = stack.compact_runs.load(Ordering::Acquire);
    kick();
    wait("the compact step never ran with a live lease", &|| {
        stack.compact_runs.load(Ordering::Acquire) > runs
    });
    let runs = stack.compact_runs.load(Ordering::Acquire);
    // The lease is out of time: two more ladder runs (the second starts after
    // the first ended) and the compact step counted none.
    clock.0.fetch_add(3600 * 1_000_000_000, Ordering::SeqCst);
    let ladders = stack.space.ladder_runs();
    kick();
    wait("the ladder did not run", &|| {
        stack.space.ladder_runs() > ladders
    });
    kick();
    wait("the ladder did not run twice", &|| {
        stack.space.ladder_runs() > ladders + 1
    });
    assert_eq!(
        stack.compact_runs.load(Ordering::Acquire),
        runs,
        "a compact step ran with the lease out of time"
    );
}

// ---------------------------------------------- bucket-only packs (runF S8)

/// The engine's pack store lists the local packs only, and a delete of a
/// pack only the bucket holds reaches no bucket object: nothing of the
/// engine's own can remove it (the reaper alone deletes from the bucket).
#[test]
fn a_bucket_only_pack_is_neither_listed_nor_deleted_by_the_engines_pack_store() {
    use lunix_iface::store::{PackRead, PackStore};
    let w = cache_world("f-pack-only");
    let a = attach_ok(&w);
    let uploaded: Vec<String> = w
        .bucket
        .ops_of(KeyKind::Packs)
        .iter()
        .filter(|r| r.kind == OpKind::Put && r.applied)
        .map(|r| r.key.clone())
        .collect();
    let packs = PackRead::list_packs(&a.stack.store).expect("local packs");
    let pack = packs
        .iter()
        .map(|p| p.pack)
        .find(|p| {
            let name = format!("{:016x}", p.raw());
            uploaded.iter().any(|k| k.ends_with(&name))
        })
        .expect("state exists: a local pack the bucket holds");
    // Only the bucket holds it from here.
    PackStore::delete_pack(&a.stack.store, pack).expect("the local file goes");
    let switch = &a.stack.tier_switches.pack_store;
    assert!(
        PackRead::list_packs(&**switch)
            .expect("list")
            .iter()
            .all(|p| p.pack != pack),
        "the engine's pack store lists a pack it cannot read locally"
    );
    let seen = w.bucket.ops().len();
    let _ = PackStore::delete_pack(&**switch, pack);
    let deletes = w
        .bucket
        .ops()
        .iter()
        .skip(seen)
        .filter(|r| r.kind == OpKind::Delete)
        .count();
    assert_eq!(
        deletes, 0,
        "a delete of a bucket-only pack reached the bucket"
    );
    let name = format!("{:016x}", pack.raw());
    assert!(
        !w.bucket
            .ops_of(KeyKind::Packs)
            .iter()
            .any(|r| r.kind == OpKind::Delete && r.applied && r.key.ends_with(&name)),
        "the bucket's pack was deleted"
    );
}

/// The queue handlers of a cold, sequential read feed the readahead, which
/// prefetches ahead of the guest: the guest reads of the prefetched chunks are
/// counted `prefetch_used` (carry 42).
#[test]
fn cold_sequential_read_uses_prefetch() {
    let w = cache_world("f-cold-seq");
    let a = attach_ok(&w);
    assert!(evict_all(&a.stack) > 0, "state exists: the data went cold");
    let remote = a.stack.remote.as_ref().expect("remote");
    let sh = remote.shared();
    let ra = sh.readahead().expect("the readahead runs").ra.clone();
    let tier = remote.tier().expect("tier");
    let engine = RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh));
    let mut d = Driver::through(&a.stack, &engine, a.stack.json.max_io_buf_bytes)
        .expect("handlers behind the decorator");
    let read = |d: &mut Driver, c: u64| {
        let got = d.read(0, c * CHUNK, CHUNK as u32).expect("read");
        assert_eq!(got, payload(7 + c, CHUNK as usize), "chunk {c}");
    };
    // Four sequential reads make the stream; the prefetch goes ahead of it.
    for c in 0..4 {
        read(&mut d, c);
    }
    remote.runtime().block_on(ra.flush());
    let t0 = std::time::Instant::now();
    while tier.stats().prefetch_issued == 0 || ra.status().inflight_requests > 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no prefetch was made: {:?}",
            tier.stats()
        );
        std::thread::sleep(Duration::from_millis(5));
        remote.runtime().block_on(ra.flush());
    }
    for c in 4..8 {
        read(&mut d, c);
    }
    remote.runtime().block_on(ra.flush());
    assert!(
        tier.stats().prefetch_used > 0,
        "the guest read nothing the prefetch had fetched: {:?}",
        tier.stats()
    );
}

/// M17 c: the readahead's resolver follows the engine's tip. A chunk written
/// and cut after the attach resolves to its new hint, not to the hole the
/// attach-time map has for it (it would never be prefetched once evicted).
#[test]
fn the_readahead_resolver_follows_the_tip_after_a_cut() {
    let w = cache_world("c-ra-tip");
    let a = attach_ok(&w);
    let r = tip_resolver(&a.stack).expect("the resolver opens");
    let before = r.resolve(0).expect("lookup").expect("chunk 0 is mapped");
    let tip_before = a.stack.engine.tip().0;
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        let st = d.write(0, 0, &payload(900, CHUNK as usize), true);
        assert!(st.is_ok(), "the write: {st:?}");
    }
    a.stack.engine.commit_now(true).expect("the FULL cut");
    assert!(
        a.stack.engine.tip().0 > tip_before,
        "state exists: the tip moved"
    );
    let after = r.resolve(0).expect("lookup").expect("chunk 0 is mapped");
    assert_ne!(
        before, after,
        "the resolver still answers from the attach-time map"
    );
    // A second lookup at the same tip does not reopen (same answer).
    assert_eq!(r.resolve(0).expect("lookup"), Some(after));
}

/// A second start on a volume whose evictor runs is refused (two evictors
/// would each believe they own the tier's events).
#[test]
fn a_second_evictor_start_is_refused() {
    let w = cache_world("f-evict-twice");
    let a = attach_ok(&w);
    let err = start_evictor(&a.stack, &EvictSettings::default()).expect_err("a second start");
    assert!(format!("{err}").contains("already started"), "{err}");
}

// -------------------------------------------------------- the readahead map

fn commit_kinds(
    stack: &VolumeStack,
    codec: &Arc<dyn CommitCodec>,
) -> Vec<(lunix_format::CommitSeq, bool)> {
    use lunix_format::commit::Commit;
    use lunix_iface::store::CommitStore;
    CommitStore::list(&stack.store)
        .expect("list")
        .into_iter()
        .map(|i| {
            let bytes = CommitStore::get(&stack.store, i.seq).expect("a commit");
            let full = matches!(codec.open_commit(i.seq, &bytes), Ok(Commit::Full(_)));
            (i.seq, full)
        })
        .collect()
}

/// M17 c3 S6: under a tip that is not a FULL (the attach's EPOCH sits above
/// the newest FULL) the readahead finds the newest FULL by looking newest
/// first and stopping there, so a damaged commit below it does not matter.
#[test]
fn the_readahead_resolver_finds_the_newest_full_under_an_epoch_tip() {
    use lunix_format::paths::local as lpath;

    let w = cache_world("c3-tip-epoch");
    let a = attach_ok(&w);
    let codec: Arc<dyn CommitCodec> = a.stack.crypto.meta().clone();
    let kinds = commit_kinds(&a.stack, &codec);
    // The chain tip (the engine's own `tip()` names the newest FULL).
    let tip = kinds.iter().map(|(s, _)| *s).max().expect("commits");
    assert!(
        kinds.iter().any(|(s, full)| *s == tip && !*full),
        "state exists: the chain tip is not a FULL: {kinds:?}"
    );
    let newest_full = kinds
        .iter()
        .filter(|(_, full)| *full)
        .map(|(s, _)| *s)
        .max()
        .expect("a FULL commit");
    let below: Vec<_> = kinds
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| *s < newest_full)
        .collect();
    assert!(
        !below.is_empty(),
        "state exists: commits below the newest FULL"
    );
    // And the non-FULL commits between the newest FULL and the tip: the walk
    // reads those and skips them.
    let between: Vec<_> = kinds
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| *s > newest_full && *s < tip)
        .collect();
    assert!(
        !between.is_empty(),
        "state exists: commits between the newest FULL and the tip: {kinds:?}"
    );
    for seq in below.into_iter().chain(between) {
        let path = w.tv.voldir.join(lpath::commit(seq));
        let mut b = std::fs::read(&path).expect("read");
        let mid = b.len() / 2;
        b[mid] ^= 0xFF;
        std::fs::write(&path, b).expect("damage it");
    }
    let found = TipResolver::newest_full(&a.stack.store, &codec, tip)
        .expect("the newest FULL is found without reading the damaged ones");
    assert_eq!(found.common.commit_seq, newest_full);
}

/// M17 c3 S6: a tip published before its file exists is not cached under
/// that number: the next lookup reopens.
#[test]
fn the_readahead_resolver_retries_a_tip_whose_file_is_not_there_yet() {
    use lunix_format::paths::local as lpath;

    let w = cache_world("c3-tip-missing");
    let a = attach_ok(&w);
    let resolver = TipResolver::new(&a.stack).expect("the resolver");
    let (seen0, _) = resolver.held_with_tip();
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        let st = d.write(0, 0, &payload(400, CHUNK as usize), true);
        assert!(st.is_ok(), "write: {st:?}");
    }
    a.stack.engine.commit_now(true).expect("a FULL cut");
    let newest = a.stack.engine.tip().0;
    assert!(newest > seen0, "state exists: the tip moved");
    let file = w.tv.voldir.join(lpath::commit(newest));
    let stash = w.tv.voldir.join("c3-stash");
    std::fs::rename(&file, &stash).expect("the tip's file is not there yet");
    resolver.current();
    let held = resolver.held_with_tip().0;
    std::fs::rename(&stash, &file).expect("it appears");
    assert_eq!(held, seen0, "cached under a tip whose file is missing");
    resolver.current();
    assert_eq!(
        resolver.held_with_tip().0,
        newest,
        "the next lookup reopens"
    );
}
