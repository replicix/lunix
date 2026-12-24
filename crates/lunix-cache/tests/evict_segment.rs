//! The whole-segment pass (M12 run C2): the policy diff against the disk, the
//! HEAD cap, the unproven memo (its time and the authority tip), the victims
//! set aside until the pass ends, the end of a pass on a HEAD error, Live
//! only, and the three facts the plan names for an evicted segment.

mod evict_common;
mod miss_common;

use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use evict_common::*;
use lunix_cache::evict::{Evidence, Role, SegmentConfig, SegmentEvictor};
use lunix_cache::tier::footer::object_name;
use lunix_format::segment::ContainerKind;
use lunix_format::{CommitSeq, Epoch, SegId, WriteSeq};
use lunix_iface::space::{Freed, LadderStep, LadderStepKind, SpaceGate, SpaceKind, Urgency};
use lunix_iface::store::SegmentStore;
use lunix_iface::store::{CommitStore, PinSource};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, OpKind};
use miss_common::real::{cells, Fixture};
use miss_common::MemDisk;

struct Rig {
    b: EvictBed,
    _dir: tempfile::TempDir,
    c: Commits,
}

fn rig(f: &Fixture) -> Rig {
    let dir = scratch();
    let root = dir.path().join("vol");
    let b = EvictBed::new(f, &root, Arc::new(MemDisk::new()));
    Rig {
        b,
        _dir: dir,
        c: Commits::new(),
    }
}

impl Rig {
    /// `n` sealed segments, all uploaded.
    fn published(&self, f: &Fixture, n: u64) -> Vec<SegId> {
        (1..=n)
            .map(|i| {
                let s = self.b.seal(f, i, 2);
                self.b.upload(s);
                s
            })
            .collect()
    }

    fn local(&self, segs: &[SegId]) -> usize {
        segs.iter().filter(|s| self.b.is_local(**s)).count()
    }
}

#[test]
fn evicted_segment_footer_for_gc_without_get() {
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f, 1);
        let footer = r.b.vol.footer(segs[0]).expect("footer");
        let ev = r.c.evictor(&r.b, pass_cfg());
        let Freed(n) = ev.evict(1, &|| true).expect("pass");
        assert!(n > 0, "{f:?}");
        assert!(!r.b.is_local(segs[0]), "{f:?}");
        let gets = r.b.count(OpKind::Get) + r.b.count(OpKind::GetRange);
        // GC's view reads the footer of an evicted segment from its sidecar.
        let got = r.b.tier.gc().footer(segs[0]).expect("footer for GC");
        assert_eq!(got, footer, "{f:?}");
        assert_eq!(
            r.b.count(OpKind::Get) + r.b.count(OpKind::GetRange),
            gets,
            "{f:?}: no GET for the footer"
        );
        assert_evict_invariant(&r.b, &segs);
    }
}

#[test]
fn evict_never_calls_delete() {
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f, 4);
        let before = r.b.bucket.ops().len();
        let ev = r.c.evictor(&r.b, pass_cfg());
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert_eq!(r.local(&segs), 0, "{f:?}: all were published and cold");
        assert_eq!(r.b.count(OpKind::Delete), 0, "{f:?}");
        assert_eq!(
            r.b.count(OpKind::Put),
            4,
            "{f:?}: only the test's own uploads"
        );
        let ops = r.b.bucket.ops();
        let after: Vec<_> = ops[before..].iter().map(|o| o.kind).collect();
        assert!(
            after.iter().all(|k| *k == OpKind::Head),
            "{f:?}: a pass sends HEADs only: {after:?}"
        );
        assert_eq!(after.len(), 4, "{f:?}: one HEAD per victim");
        assert_eq!(assert_evict_invariant(&r.b, &segs), 4);
    }
}

#[test]
fn write_only_volume_evicts() {
    // Segments that are sealed and published but never read: no event ever
    // told the policy of them, the diff against list_local does.
    let f = &cells()[0];
    let r = rig(f);
    let ev = r.c.evictor(&r.b, pass_cfg());
    assert_eq!(ev.tracked(), 0, "nothing was announced");
    let segs = r.published(f, 5);
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.local(&segs), 0);
    assert_eq!(ev.stats().tracked, 5);
    // A segment that vanishes from the disk leaves the policy.
    let extra = r.b.seal(f, 9, 2);
    ev.evict(1, &|| true).expect("pass");
    assert_eq!(ev.stats().tracked, 6);
    r.b.tier.delete(extra).expect("GC deletes it");
    ev.evict(1, &|| true).expect("pass");
    assert_eq!(ev.stats().untracked, 1);
    assert_evict_invariant(&r.b, &segs);
}

#[test]
fn the_pass_frees_about_what_was_asked() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 6);
    let ev = r.c.evictor(&r.b, pass_cfg());
    let Freed(n) = ev.evict(1, &|| true).expect("pass");
    assert!(n > 0);
    assert_eq!(
        ev.stats().evicted,
        1,
        "one victim covers a want of one byte"
    );
    assert_eq!(r.local(&segs), 5);
}

#[test]
fn pinned_segments_stay_and_the_rest_go() {
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f, 4);
        // Commit 1 is above the tip (none confirmed) and names segment 2.
        r.c.put_full(1, &segs[1..2]);
        let ev = r.c.evictor(&r.b, pass_cfg());
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert!(r.b.is_local(segs[1]), "{f:?}: pinned");
        assert_eq!(r.local(&segs), 1, "{f:?}");
        assert_eq!(ev.evidence().stats().pinned_above_tip, 1, "{f:?}");
        // Once the commit is published it is not a pin any more.
        r.b.auth.set_published(Some(CommitSeq(1)), None);
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert_eq!(r.local(&segs), 0, "{f:?}");
    }
}

#[test]
fn a_404_is_not_asked_again_inside_its_time() {
    let f = &cells()[0];
    let r = rig(f);
    // Sealed, not uploaded: the bucket answers 404.
    let segs: Vec<_> = (1..=3).map(|i| r.b.seal(f, i, 2)).collect();
    let ev = r.c.evictor(&r.b, pass_cfg());
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 3);
    assert_eq!(r.local(&segs), 3);
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 3, "inside the memo: no request");
    assert_eq!(ev.stats().memo_skips, 3);
    r.b.clock.advance(Duration::from_secs(11));
    for s in &segs {
        r.b.upload(*s);
    }
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.local(&segs), 0, "after the memo they are asked again");
    assert_eq!(r.b.count(OpKind::Head), 6);
}

#[test]
fn a_publish_ends_the_memo_before_its_time() {
    let f = &cells()[0];
    let r = rig(f);
    // Asked too early: sealed, not uploaded.
    let seg = r.b.seal(f, 1, 2);
    let ev = r.c.evictor(&r.b, pass_cfg());
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 1);
    assert!(r.b.is_local(seg));
    // It lands and the publish moves the tip; the clock stands still.
    r.b.upload(seg);
    r.b.auth.set_published(Some(CommitSeq(1)), None);
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert!(!r.b.is_local(seg), "asked again after the publish");
    assert_eq!(r.b.count(OpKind::Head), 2);
}

#[test]
fn a_publish_without_the_object_costs_one_head_per_tip() {
    let f = &cells()[0];
    let r = rig(f);
    let segs: Vec<_> = (1..=3).map(|i| r.b.seal(f, i, 2)).collect();
    let ev = r.c.evictor(&r.b, pass_cfg());
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 3);
    for (tip, heads) in [(1, 6), (2, 9)] {
        r.b.auth.set_published(Some(CommitSeq(tip)), None);
        for _ in 0..2 {
            ev.evict(u64::MAX, &|| true).expect("pass");
            assert_eq!(r.b.count(OpKind::Head), heads, "tip {tip}");
        }
    }
    assert_eq!(ev.stats().evicted, 0);
    assert_eq!(r.local(&segs), 3);
}

/// An authority whose tip advances as soon as the bucket has seen a HEAD.
struct PublishAtHead {
    inner: Arc<lunix_testkit::authority::FakeAuthority>,
    bucket: Arc<lunix_s3fault::Bucket>,
}

impl AuthorityState for PublishAtHead {
    fn epoch(&self) -> Epoch {
        self.inner.epoch()
    }
    fn fence(&self) -> FenceState {
        self.inner.fence()
    }
    fn valid_until(&self) -> Option<Duration> {
        self.inner.valid_until()
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        (self.bucket.counters().count(OpKind::Head) > 0).then_some(CommitSeq(1))
    }
    fn published_cut_seq(&self) -> Option<WriteSeq> {
        self.inner.published_cut_seq()
    }
}

#[test]
fn a_publish_during_the_pass_is_not_missed() {
    let f = &cells()[0];
    let r = rig(f);
    let seg = r.b.seal(f, 1, 2);
    let auth = Arc::new(PublishAtHead {
        inner: r.b.auth.clone(),
        bucket: r.b.bucket.clone(),
    });
    let evidence = Evidence::new(
        r.b.tier.clone(),
        auth.clone(),
        Arc::new(r.c.store.clone()),
        Arc::new(r.c.store.clone()),
        Arc::new(r.c.codec),
    );
    let ev = SegmentEvictor::open(
        r.b.tier.clone(),
        evidence,
        auth.clone(),
        r.b.clock.clone(),
        pass_cfg(),
        Role::Cache,
    )
    .expect("open the pass");
    assert_eq!(auth.authority_tip(), None, "no publish before the HEAD");
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 1);
    assert_eq!(auth.authority_tip(), Some(CommitSeq(1)));
    r.b.upload(seg);
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert!(!r.b.is_local(seg), "asked again: the tip moved mid-pass");
}

#[test]
fn the_head_cap_ends_the_pass() {
    let f = &cells()[0];
    let r = rig(f);
    let segs: Vec<_> = (1..=5).map(|i| r.b.seal(f, i, 2)).collect();
    let cfg = SegmentConfig {
        head_cap: 2,
        ..pass_cfg()
    };
    let ev = r.c.evictor(&r.b, cfg);
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 2);
    assert_eq!(ev.stats().head_cap_hits, 1);
    assert_eq!(r.local(&segs), 5);
}

#[test]
fn fencing_never_evicts() {
    let f = &cells()[0];
    for state in [
        FenceState::Fencing {
            since: Duration::ZERO,
        },
        FenceState::Claiming,
        FenceState::Fenced,
    ] {
        let r = rig(f);
        let segs = r.published(f, 3);
        r.b.auth.set_fence(state);
        let ev = r.c.evictor(&r.b, pass_cfg());
        let heads = r.b.count(OpKind::Head);
        let writes = r.b.tier.inventory().expect("inventory").stats().writes;
        assert_eq!(
            ev.evict(u64::MAX, &|| true).expect("pass"),
            Freed(0),
            "{state:?}"
        );
        assert_eq!(r.local(&segs), 3, "{state:?}");
        assert_eq!(r.b.count(OpKind::Head), heads, "{state:?}: no request");
        assert_eq!(
            r.b.tier.inventory().expect("inventory").stats().writes,
            writes,
            "{state:?}: no record"
        );
        assert!(r.b.tier.sidecars().expect("sidecars").ids().is_empty());
        assert_eq!(ev.stats().refused_not_live, 1, "{state:?}");
    }
    // Live, but the clock is past the lease end before the state caught up:
    // the door refuses before it writes anything.
    let r = rig(f);
    let segs = r.published(f, 2);
    r.b.clock.advance(LEASE + Duration::from_secs(1));
    let ev = r.c.evictor(&r.b, pass_cfg());
    assert_eq!(ev.evict(u64::MAX, &|| true).expect("pass"), Freed(0));
    assert_eq!(r.local(&segs), 2);
    assert!(r.b.tier.sidecars().expect("sidecars").ids().is_empty());
}

/// Adapts the pass as the ladder's `EvictSynced` step (the daemon's steps are
/// a later run; this is the same call).
struct PassStep(Arc<lunix_cache::evict::SegmentEvictor>);

impl LadderStep for PassStep {
    fn run(&mut self, want: u64, _: Urgency) -> lunix_iface::Result<Freed> {
        self.0.evict(want, &|| true)
    }
}

/// Reports when it runs, as the ladder's `Compact` step.
struct Recording(mpsc::Sender<Instant>);

impl LadderStep for Recording {
    fn run(&mut self, _: u64, _: Urgency) -> lunix_iface::Result<Freed> {
        self.0.send(Instant::now()).ok();
        Ok(Freed(0))
    }
}

#[test]
fn head_errors_do_not_stall_the_ladder() {
    use lunix_format::local::OnFull;
    use lunix_iface::space::Ladder;
    let f = &cells()[0];
    let r = rig(f);
    // Many published segments, but every HEAD fails. A pass that went on
    // would send one request per segment, each with its own timeout.
    let segs = r.published(f, 8);
    r.b.fault
        .script(OpKind::Head, "", Calls::Every, Fault::Status(503));
    let ev = Arc::new(r.c.evictor(&r.b, pass_cfg()));
    // The real ladder: a refused reservation kicks it.
    let (gate, _clock) = miss_common::lunix_gate(1 << 20, 1 << 10, OnFull::Error, None);
    let (tx, rx) = mpsc::channel();
    gate.register(LadderStepKind::EvictSynced, Box::new(PassStep(ev.clone())));
    gate.register(LadderStepKind::Compact, Box::new(Recording(tx)));
    let t0 = Instant::now();
    // Refused (OnFull::Error) or parked: either way the ladder is kicked.
    let _ = gate.reserve(SpaceKind::Segments, 1 << 19, None);
    let ran = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("Compact ran after the failing EvictSynced step");
    // One HEAD failed and ended the pass; Compact ran within about one
    // request's timeouts, not eight.
    assert_eq!(
        ev.evidence().stats().heads,
        1,
        "the pass ended on the first error"
    );
    assert!(
        ran.duration_since(t0) < Duration::from_secs(20),
        "{:?}",
        ran.duration_since(t0)
    );
    assert_eq!(ev.stats().failed_passes, 1);
    assert_eq!(r.local(&segs), 8);
    assert!(gate.step_errors() >= 1, "the gate counted the failed step");
    gate.shutdown();
}

/// Counts `roots()` calls: one per pin-set read.
struct CountingPins {
    inner: lunix_testkit::MemStore,
    reads: std::sync::atomic::AtomicUsize,
}

impl PinSource for CountingPins {
    fn roots(&self) -> lunix_iface::Result<Vec<lunix_iface::store::PinRoot>> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.roots()
    }
}

/// A pass over `r` whose pin reads are counted.
fn counting_pass(r: &Rig, cfg: SegmentConfig) -> (SegmentEvictor, Arc<CountingPins>) {
    let pins = Arc::new(CountingPins {
        inner: r.c.store.clone(),
        reads: std::sync::atomic::AtomicUsize::new(0),
    });
    let evidence = Evidence::new(
        r.b.tier.clone(),
        r.b.auth.clone(),
        pins.clone(),
        Arc::new(r.c.store.clone()),
        Arc::new(r.c.codec),
    );
    let ev = SegmentEvictor::open(
        r.b.tier.clone(),
        evidence,
        r.b.auth.clone(),
        r.b.clock.clone(),
        cfg,
        Role::Cache,
    )
    .expect("open the pass");
    (ev, pins)
}

fn reads(p: &CountingPins) -> usize {
    p.reads.load(std::sync::atomic::Ordering::SeqCst)
}

#[test]
fn the_pin_set_is_read_once_per_pass_and_once_per_batch() {
    // Fable C-S1: six victims in two batches of three read the pins three
    // times (the start, after each batch), not twelve.
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 6);
    let (ev, pins) = counting_pass(
        &r,
        SegmentConfig {
            batch: 3,
            ..pass_cfg()
        },
    );
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.local(&segs), 0);
    assert_eq!(reads(&pins), 3, "one at the start, one per batch");
}

#[test]
fn pinned_victims_are_bounded_per_pass() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 6);
    r.c.put_full(1, &segs);
    let cfg = SegmentConfig {
        pin_cap: 2,
        ..pass_cfg()
    };
    let (ev, pins) = counting_pass(&r, cfg);
    assert_eq!(ev.evict(u64::MAX, &|| true).expect("pass"), Freed(0));
    assert_eq!(ev.stats().pin_cap_hits, 1);
    assert_eq!(ev.evidence().stats().pinned_above_tip, 2, "two looked at");
    assert_eq!(r.b.count(OpKind::Head), 0, "a pinned victim costs no HEAD");
    assert_eq!(reads(&pins), 1, "and no pin read of its own");
}

#[test]
fn the_pass_refuses_under_role_store_and_an_unknown_role() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 3);
    let ev = r.c.evictor(&r.b, pass_cfg());
    for name in ["store", "bogus", ""] {
        ev.set_role(Role::from_name(name));
        assert_eq!(
            ev.evict(u64::MAX, &|| true).expect("pass"),
            Freed(0),
            "{name:?}"
        );
    }
    assert_eq!(ev.stats().refused_role, 3);
    assert_eq!(r.local(&segs), 3);
    assert_eq!(r.b.count(OpKind::Head), 0, "no request");
    ev.set_role(Role::from_name("cache"));
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.local(&segs), 0);
}

#[test]
fn a_head_error_after_some_proofs_ends_the_pass_and_keeps_the_invariant() {
    // Fable C-S3: batch of three, the third HEAD fails. The two proven
    // members are still evicted (their proofs stand), the third stays, and
    // the pass is an error.
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f, 3);
        let name = object_name(ContainerKind::Segment, segs[2]);
        r.b.fault
            .script(OpKind::Head, &name, Calls::Every, Fault::Status(503));
        let ev = r.c.evictor(
            &r.b,
            SegmentConfig {
                batch: 3,
                ..pass_cfg()
            },
        );
        ev.evict(u64::MAX, &|| true)
            .expect_err("the pass ends in an error");
        assert_eq!(ev.stats().failed_passes, 1, "{f:?}");
        assert_eq!(r.local(&segs[..2]), 0, "{f:?}: proven members are evicted");
        assert!(r.b.is_local(segs[2]), "{f:?}");
        assert_eq!(assert_evict_invariant(&r.b, &segs), 2, "{f:?}");
    }
}

/// A commit store that runs `hook` at its second `list()`: the pin read that
/// follows the batch's last HEAD, before the door. The first `list()` is the
/// pass's start.
struct HookedCommits {
    inner: lunix_testkit::MemStore,
    lists: std::sync::atomic::AtomicUsize,
    hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl lunix_iface::store::CommitStore for HookedCommits {
    fn put(&self, seq: CommitSeq, object: &[u8]) -> lunix_iface::Result<()> {
        self.inner.put(seq, object)
    }
    fn get(&self, seq: CommitSeq) -> lunix_iface::Result<Vec<u8>> {
        self.inner.get(seq)
    }
    fn list(&self) -> lunix_iface::Result<Vec<lunix_iface::store::CommitInfo>> {
        let n = self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if n == 2 {
            if let Some(h) = self.hook.lock().expect("hook").take() {
                h();
            }
        }
        CommitStore::list(&self.inner)
    }
    fn tip(&self) -> lunix_iface::Result<Option<CommitSeq>> {
        self.inner.tip()
    }
    fn delete(&self, seq: CommitSeq, floor: CommitSeq) -> lunix_iface::Result<u64> {
        CommitStore::delete(&self.inner, seq, floor)
    }
    fn set_aside(&self, seq: CommitSeq) -> lunix_iface::Result<()> {
        self.inner.set_aside(seq)
    }
}

/// A batch-of-three pass whose confirming pin read runs `mid` first, which is
/// exactly between the proofs and the door.
fn hooked_pass(r: &Rig, mid: impl FnOnce() + Send + 'static) -> SegmentEvictor {
    let commits = Arc::new(HookedCommits {
        inner: r.c.store.clone(),
        lists: std::sync::atomic::AtomicUsize::new(0),
        hook: std::sync::Mutex::new(Some(Box::new(mid))),
    });
    let evidence = Evidence::new(
        r.b.tier.clone(),
        r.b.auth.clone(),
        Arc::new(r.c.store.clone()),
        commits,
        Arc::new(r.c.codec),
    );
    SegmentEvictor::open(
        r.b.tier.clone(),
        evidence,
        r.b.auth.clone(),
        r.b.clock.clone(),
        SegmentConfig {
            batch: 3,
            ..pass_cfg()
        },
        Role::Cache,
    )
    .expect("open the pass")
}

#[test]
fn a_pin_or_a_delete_in_the_middle_of_a_batch_is_seen() {
    // Fable C-S3: all three members are proven when GC deletes one and a
    // commit above the tip names another. The re-read pins keep that one, the
    // door skips the condemned one, the third goes.
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 3);
    let (tier, store) = (r.b.tier.clone(), r.c.store.clone());
    let (s0, s1) = (segs[0], segs[1]);
    let c = Commits {
        store,
        codec: r.c.codec,
    };
    let ev = hooked_pass(&r, move || {
        tier.delete(s0).expect("GC deletes the first");
        c.put_full(1, &[s1]);
    });
    ev.evict(u64::MAX, &|| true).expect("the pass");
    assert!(r.b.is_local(segs[1]), "pinned after its HEAD: stays");
    assert!(!r.b.is_local(segs[2]), "the third was evicted");
    let st = ev.stats();
    assert_eq!(st.evicted, 1);
    assert_eq!(st.victim_gone, 1, "the deleted one is dropped");
    assert_eq!(ev.evidence().stats().pinned_after_head, 1);
    let inv = r.b.tier.inventory().expect("inventory");
    assert!(
        inv.get(segs[0]).is_none(),
        "no record for a deleted segment"
    );
    assert_eq!(assert_evict_invariant(&r.b, &segs[1..]), 1);
}

#[test]
fn a_file_that_vanishes_before_the_door_is_dropped_and_the_batch_goes_on() {
    // The first member's file vanishes behind the pass's back (not a
    // delete): the door skips it, the pass drops it from the policy, and the
    // other two members are evicted. (The door reports every member it was
    // given; a member it did not report would go back with `requeue`.)
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 3);
    let file =
        r.b.root
            .join(lunix_format::paths::local::segment_sealed(segs[0]));
    let ev = hooked_pass(&r, move || {
        std::fs::remove_file(file).expect("remove the file");
    });
    ev.evict(u64::MAX, &|| true).expect("the pass");
    assert!(!r.b.is_local(segs[2]));
    assert!(!r.b.is_local(segs[1]));
    assert_eq!(ev.stats().evicted, 2);
    assert_eq!(ev.stats().victim_gone, 1);
    assert_eq!(ev.tracked(), 0, "nothing is left to track");
}

/// Three published segments the policy holds in main (the pass was opened over
/// them) and three newer ones in small: half of the bytes, far over a tenth.
fn old_in_main_new_in_small(
    r: &Rig,
    f: &Fixture,
    cfg: SegmentConfig,
) -> (SegmentEvictor, Vec<SegId>, Vec<SegId>) {
    let old = r.published(f, 3);
    let ev = r.c.evictor(&r.b, cfg);
    let new = (10..13).map(|i| r.b.seal(f, i, 2)).collect();
    (ev, old, new)
}

#[test]
fn pinned_small_segments_do_not_hide_main() {
    for f in cells() {
        let r = rig(&f);
        let (ev, old, new) = old_in_main_new_in_small(&r, &f, pass_cfg());
        r.c.put_full(1, &new);
        let Freed(n) = ev.evict(1, &|| true).expect("pass");
        assert!(n > 0, "{f:?}");
        assert_eq!(r.local(&old), 2, "{f:?}: one went from main");
        assert_eq!(r.local(&new), 3, "{f:?}");
        assert_eq!(ev.tracked(), 5, "{f:?}");
    }
}

#[test]
fn unproven_small_segments_do_not_hide_main() {
    let f = &cells()[0];
    let r = rig(f);
    let (ev, old, new) = old_in_main_new_in_small(&r, f, pass_cfg());
    let Freed(n) = ev.evict(1, &|| true).expect("pass");
    assert!(n > 0);
    assert_eq!(r.local(&old), 2, "one went from main");
    assert_eq!(r.local(&new), 3);
    assert_eq!(ev.tracked(), 5);
}

#[test]
fn a_pass_looks_at_each_segment_once() {
    let f = &cells()[0];
    let r = rig(f);
    // Sealed, never uploaded: three in main, three in small.
    let mut segs: Vec<_> = (1..=3).map(|i| r.b.seal(f, i, 2)).collect();
    let ev = r.c.evictor(&r.b, pass_cfg());
    segs.extend((10..13).map(|i| r.b.seal(f, i, 2)));
    assert_eq!(ev.evict(u64::MAX, &|| true).expect("pass"), Freed(0));
    assert_eq!(r.b.count(OpKind::Head), 6, "one HEAD each");
    assert_eq!(ev.stats().memo_skips, 0, "none was popped twice");
    assert_eq!(ev.tracked(), 6);
    assert_eq!(r.local(&segs), 6);
}

#[test]
fn a_pass_that_ends_early_keeps_every_segment_tracked() {
    let f = &cells()[0];
    // A HEAD error, after a pinned victim was set aside.
    {
        let r = rig(f);
        let segs = r.published(f, 3);
        r.c.put_full(1, &segs[..1]);
        let ev = r.c.evictor(&r.b, pass_cfg());
        let name = object_name(ContainerKind::Segment, segs[1]);
        r.b.fault
            .script(OpKind::Head, &name, Calls::Every, Fault::Status(503));
        ev.evict(u64::MAX, &|| true).expect_err("the HEAD fails");
        assert_eq!(ev.tracked(), 3, "HEAD error");
        r.b.fault.clear();
        r.b.auth.set_published(Some(CommitSeq(1)), None);
        ev.evict(u64::MAX, &|| true).expect("a good pass");
        assert_eq!(r.local(&segs), 0, "HEAD error");
    }
    // The HEAD cap.
    {
        let r = rig(f);
        let segs: Vec<_> = (1..=3).map(|i| r.b.seal(f, i, 2)).collect();
        let ev = r.c.evictor(
            &r.b,
            SegmentConfig {
                head_cap: 2,
                ..pass_cfg()
            },
        );
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert_eq!(ev.stats().head_cap_hits, 1);
        assert_eq!(ev.tracked(), 3, "HEAD cap");
        for s in &segs {
            r.b.upload(*s);
        }
        r.b.auth.set_published(Some(CommitSeq(1)), None);
        for _ in 0..2 {
            ev.evict(u64::MAX, &|| true).expect("a good pass");
        }
        assert_eq!(r.local(&segs), 0, "HEAD cap");
    }
    // The guard refuses before the unlink.
    {
        let r = rig(f);
        let segs = r.published(f, 3);
        r.c.put_full(1, &segs[..1]);
        let ev = r.c.evictor(&r.b, pass_cfg());
        ev.evict(u64::MAX, &|| false).expect("pass");
        assert_eq!(ev.stats().refused_guard, 1);
        assert_eq!(ev.tracked(), 3, "guard");
        r.b.auth.set_published(Some(CommitSeq(1)), None);
        ev.evict(u64::MAX, &|| true).expect("a good pass");
        assert_eq!(r.local(&segs), 0, "guard");
    }
}

#[test]
fn a_segment_removed_during_the_pass_does_not_stay_tracked() {
    let f = &cells()[0];
    let r = rig(f);
    // Asked first and unproven; the other one is published.
    let gone = r.b.seal(f, 1, 2);
    let other = r.b.seal(f, 2, 2);
    r.b.upload(other);
    let ev = r.c.evictor(&r.b, pass_cfg());
    r.b.fault
        .script(OpKind::Head, "", Calls::Nth(1), Fault::Hold);
    std::thread::scope(|s| {
        let pass = s.spawn(|| ev.evict(u64::MAX, &|| true));
        r.b.rt.block_on(r.b.bucket.wait_held(1));
        r.b.tier.delete(gone).expect("GC deletes it");
        ev.removed_segment(gone);
        r.b.bucket.release_all();
        pass.join().expect("the pass thread").expect("pass");
    });
    assert_eq!(ev.tracked(), 0, "one evicted, the removed one not put back");
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(ev.tracked(), 0);
    assert_eq!(ev.stats().victim_gone, 0, "it was never popped again");
    assert!(!r.b.is_local(other));
}

#[test]
fn condemned_segments_cost_no_head() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 4);
    assert_eq!(r.b.tier.seed_delete_marks(segs[..3].iter().copied()), 3);
    let ev = r.c.evictor(
        &r.b,
        SegmentConfig {
            head_cap: 2,
            ..pass_cfg()
        },
    );
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 1);
    assert!(!r.b.is_local(segs[3]), "the one behind them went");
    assert_eq!(r.local(&segs[..3]), 3);
    assert_eq!(ev.stats().condemned_skips, 3);
    assert_eq!(ev.stats().head_cap_hits, 0);
    assert_eq!(ev.tracked(), 3);
}
