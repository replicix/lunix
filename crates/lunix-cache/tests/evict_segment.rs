//! The whole-segment pass (M12 run C2): the policy diff against the disk, the
//! HEAD cap and the unproven memo, the end of a pass on a HEAD error, Live
//! only, and the three facts the plan names for an evicted segment.

mod evict_common;
mod miss_common;

use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use evict_common::*;
use lunix_cache::evict::SegmentConfig;
use lunix_format::{CommitSeq, SegId};
use lunix_iface::space::{Freed, LadderStep, LadderStepKind, SpaceGate, SpaceKind, Urgency};
use lunix_iface::store::SegmentStore;
use lunix_iface::sync::FenceState;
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
        let Freed(n) = ev.evict(1).expect("pass");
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
        ev.evict(u64::MAX).expect("pass");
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
    ev.evict(u64::MAX).expect("pass");
    assert_eq!(r.local(&segs), 0);
    assert_eq!(ev.stats().tracked, 5);
    // A segment that vanishes from the disk leaves the policy.
    let extra = r.b.seal(f, 9, 2);
    ev.evict(1).expect("pass");
    assert_eq!(ev.stats().tracked, 6);
    r.b.tier.delete(extra).expect("GC deletes it");
    ev.evict(1).expect("pass");
    assert_eq!(ev.stats().untracked, 1);
    assert_evict_invariant(&r.b, &segs);
}

#[test]
fn the_pass_frees_about_what_was_asked() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 6);
    let ev = r.c.evictor(&r.b, pass_cfg());
    let Freed(n) = ev.evict(1).expect("pass");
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
        ev.evict(u64::MAX).expect("pass");
        assert!(r.b.is_local(segs[1]), "{f:?}: pinned");
        assert_eq!(r.local(&segs), 1, "{f:?}");
        assert_eq!(ev.evidence().stats().pinned_above_tip, 1, "{f:?}");
        // Once the commit is published it is not a pin any more.
        r.b.auth.set_published(Some(CommitSeq(1)), None);
        ev.evict(u64::MAX).expect("pass");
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
    ev.evict(u64::MAX).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 3);
    assert_eq!(r.local(&segs), 3);
    ev.evict(u64::MAX).expect("pass");
    assert_eq!(r.b.count(OpKind::Head), 3, "inside the memo: no request");
    assert_eq!(ev.stats().memo_skips, 3);
    r.b.clock.advance(Duration::from_secs(11));
    for s in &segs {
        r.b.upload(*s);
    }
    ev.evict(u64::MAX).expect("pass");
    assert_eq!(r.local(&segs), 0, "after the memo they are asked again");
    assert_eq!(r.b.count(OpKind::Head), 6);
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
    ev.evict(u64::MAX).expect("pass");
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
        assert_eq!(ev.evict(u64::MAX).expect("pass"), Freed(0), "{state:?}");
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
    assert_eq!(ev.evict(u64::MAX).expect("pass"), Freed(0));
    assert_eq!(r.local(&segs), 2);
    assert!(r.b.tier.sidecars().expect("sidecars").ids().is_empty());
}

/// Adapts the pass as the ladder's `EvictSynced` step (the daemon's steps are
/// a later run; this is the same call).
struct PassStep(Arc<lunix_cache::evict::SegmentEvictor>);

impl LadderStep for PassStep {
    fn run(&mut self, want: u64, _: Urgency) -> lunix_iface::Result<Freed> {
        self.0.evict(want)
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
