//! M14 run F2: crash tests of the remote half on the fault store, with the
//! independent oracle after every kill (design 12 and 15). The rig's own
//! tests are in `remote_rig.rs`.

mod remote_common;

use std::collections::BTreeSet;

use remote_common::fault::Fault;
use remote_common::oracle;
use remote_common::world::World;

// ------------------------------------------------------------ the sweeps

use std::sync::Arc;
use std::time::Duration;

use lunix_gc::condemned::ObjectRef;
use lunix_gc::config::{GcHooks, NoHooks};
use lunix_iface::gc::GcState;
use remote_common::compact::{aged_source, pass_over, Evicting};
use remote_common::{half_over, seg_key, Policy};

/// Stops the collector at one crash point, as a kill would, and remembers
/// that it did (49 S2: an error from anywhere else is not "the point was
/// reached").
struct StopAt {
    point: &'static str,
    fired: std::sync::atomic::AtomicBool,
}

impl StopAt {
    fn new(point: &'static str) -> Arc<Self> {
        Arc::new(Self {
            point,
            fired: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn fired(&self) -> bool {
        self.fired.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl GcHooks for StopAt {
    fn crash_at(&self, point: &'static str) -> bool {
        let hit = point == self.point;
        if hit {
            self.fired.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        hit
    }
}

/// One pass cycle as the sweeps run it: steps until the pass is done, then
/// the reaper's answers by the bucket's own script, then stage C. `Err` when
/// the collector was stopped at its crash point.
fn cycle(w: &mut World) -> lunix_iface::Result<()> {
    w.v.clock.advance(Duration::from_secs(300));
    // A cap far above the need (the units of a pass are cut by wall-clock
    // time, so the count varies by host); hitting it is a failure that names
    // the count, never a silent end of the cycle (49 N5).
    const CAP: u32 = 20_000;
    let mut finished = false;
    for _ in 0..CAP {
        let p = w.v.step()?;
        if p.done || p.state == GcState::Idle {
            finished = true;
            break;
        }
        w.v.clock.advance(Duration::from_millis(100_000));
    }
    assert!(finished, "a pass needed more than {CAP} steps");
    w.fake.pump(Policy::Store);
    w.v.step().map(|_| ())
}

/// A crash point of the collector's repair of a referenced object.
fn is_repair_point(point: &str) -> bool {
    point.starts_with("gc.remote.repair.")
}

/// The condemned list never keeps an object gone from both sides (S6).
fn assert_no_dead_entries(w: &World, what: &str) {
    let present = w.present();
    for obj in w.v.gc.condemned() {
        let key = match obj {
            ObjectRef::Segment(s) => oracle::segment_key(s),
            ObjectRef::Pack(p) => oracle::pack_key(p),
            ObjectRef::Run(r) => oracle::run_key(r),
            ObjectRef::Commit(c) => oracle::commit_key(c),
        };
        assert!(
            present.contains(&key),
            "{what}: {key} is condemned and gone from both sides"
        );
    }
}

/// Design 12 and R1 on the fault store: killed at each point the collector
/// hits, the oracle sees no object a root names missing from both sides, no
/// object is gone locally unless its DELETE was sent first, and a restarted
/// collector converges. Every point runs once with a clean bucket and once
/// with the DELETE of the dead segment "applied, then an error" (the sender
/// cannot tell). `gc.remote.after_forget` is the tier prep's point, hit in
/// `lunix-sync` (`tests/reap_real.rs`).
#[test]
fn remote_first_then_local() {
    for fault in [None, Some(Fault::AppliedThen)] {
        for point in lunix_gc::remote::CRASH_POINTS {
            if *point == "gc.remote.after_forget" || is_repair_point(point) {
                // The tier prep's point, and the repair points, which a plain
                // delete never reaches: `repair_points_crash_sweep` below.
                continue;
            }
            let what = format!("{point} fault={fault:?}");
            let mut w = World::new(4);
            w.write(0, 1);
            w.commit().expect("commit");
            let x = w.hint(0).seg;
            w.overwrite(2, 6);
            w.publish();
            let key = seg_key(x);
            if let Some(f) = fault {
                w.bucket.script_delete(Some(&key), f);
            }
            let before = oracle::local_keys(&w.v);
            assert!(
                before.len() >= 8,
                "state exists before the property: {before:?}"
            );
            let stop = StopAt::new(point);
            w.restart_gc(stop.clone());
            let mut crashed = false;
            for _ in 0..200 {
                if let Err(e) = cycle(&mut w) {
                    assert!(
                        stop.fired(),
                        "{what}: the pass failed before the point: {e}"
                    );
                    assert!(
                        e.to_string().contains("crash point"),
                        "{what}: not the crash error: {e}"
                    );
                    crashed = true;
                    break;
                }
            }
            assert!(crashed && stop.fired(), "{what}: the point was reached");
            let sent = w.fake.sent();
            for gone in before.difference(&oracle::local_keys(&w.v)) {
                assert!(
                    sent.contains(gone),
                    "{what}: {gone} is gone locally and was never sent"
                );
            }
            let roots = w.retained_seqs();
            w.recount(&roots)
                .assert_clean(&format!("{what}: after the kill"));
            // The restart.
            w.restart_gc(Arc::new(NoHooks));
            for _ in 0..200 {
                cycle(&mut w).expect("a restarted pass");
            }
            let sent = w.fake.sent();
            for gone in before.difference(&oracle::local_keys(&w.v)) {
                assert!(
                    sent.contains(gone),
                    "{what}: {gone} is gone locally and was never sent"
                );
            }
            w.recount(&roots)
                .assert_clean(&format!("{what}: after the restart"));
            assert_no_dead_entries(&w, &what);
            assert!(
                !w.bucket.has(&key),
                "{what}: the dead segment left the bucket"
            );
            assert!(
                !oracle::local_keys(&w.v).contains(&key),
                "{what}: and the local store"
            );
        }
    }
}

/// Design 12, `compact.fetch.after_get`: stopped right after the ranged GETs
/// of a source that is only in the bucket came back. The oracle sees nothing
/// missing (the source is in the bucket, the volume is untouched), and after
/// a restart and a cut the roots still name nothing that is gone.
#[test]
fn compact_fetch_crash_sweep_keeps_every_named_object() {
    for point in lunix_gc::remote::source::CRASH_POINTS {
        let mut w = World::new(8);
        let s = aged_source(&mut w.v);
        w.publish();
        let ev = Evicting::new(w.v.store.clone());
        ev.evict(s);
        // The evicted source is in the bucket only.
        let hidden: BTreeSet<String> = [oracle::segment_key(s)].into();
        let present = |w: &World| -> BTreeSet<String> {
            let mut p = oracle::local_keys(&w.v);
            for h in &hidden {
                p.remove(h);
            }
            p.extend(w.bucket.keys());
            p
        };
        assert!(w.bucket.has(&hidden.iter().next().expect("one").clone()));
        let stop = StopAt::new(point);
        w.v.gc = lunix_gc::Gc::with_hooks(Arc::new(w.v.store.clone()), w.v.cfg, stop.clone())
            .with_remote(Arc::new(half_over(&w.fake, Duration::ZERO)));
        w.v.clock.advance(Duration::from_secs(300));
        let died = pass_over(&mut w.v, &ev, Duration::from_millis(100));
        assert!(died.is_err() && stop.fired(), "{point} was reached");
        assert_eq!(w.fake.source_requests().len(), 1, "the bytes had come back");
        let roots = w.retained_seqs();
        let r = oracle::recount(
            &w.v,
            &w.v.store,
            &roots,
            &present(&w),
            Some(&*w.v.index),
            Some(&w.bucket),
        );
        r.assert_clean(&format!("{point}: after the kill"));
        // The restart, then the cut that applies the moves.
        w.restart_gc(Arc::new(NoHooks));
        w.v.clock.advance(Duration::from_secs(300));
        pass_over(&mut w.v, &ev, Duration::from_millis(100)).expect("the restarted pass");
        assert!(
            w.v.moved.iter().any(|m| m.old.seg == s),
            "{point}: compacted after the restart"
        );
        w.v.commit().expect("the cut that names the outputs");
        w.publish();
        let roots = w.retained_seqs();
        let r = oracle::recount(
            &w.v,
            &w.v.store,
            &roots,
            &present(&w),
            Some(&*w.v.index),
            Some(&w.bucket),
        );
        r.assert_clean(&format!("{point}: after the restart and the cut"));
    }
}

// ------------------------------------------------- N14: results after a cancel

use lunix_format::CommitSeq;
use lunix_iface::store::{PinKind, PinRoot};
use remote_common::{dead_segment, pass_with, remote_vol, Vol};

fn pass(v: &mut Vol) {
    v.clock.advance(Duration::from_secs(300));
    pass_with(v, Duration::from_secs(100));
}

/// Review 47 N14, parts 2 and 3: an object whose latest verdict is
/// "un-condemn" and whose request was already on the wire may settle
/// `Ambiguous` or `AlreadyGone` as well as `Deleted`. None of them is a
/// decision to delete: each is the integrity event, the local copy and the
/// list entry stay, and the event is counted.
#[test]
fn ambiguous_and_already_gone_after_an_uncondemn_cancel_keep_the_local_copy() {
    for policy in [Policy::Ambiguous, Policy::AlreadyGone, Policy::Deleted] {
        let (mut v, fake) = remote_vol(4);
        let dead = dead_segment(&mut v);
        let key = seg_key(dead);
        let mut queued = false;
        for _ in 0..8 {
            if fake.queued().contains(&key) {
                queued = true;
                break;
            }
            pass(&mut v);
        }
        assert!(queued, "{policy:?}: the dead segment is queued");
        fake.put_on_wire();
        // The first FULL names the segment again: the next mark finds it live.
        v.store.set_pins(vec![PinRoot {
            kind: PinKind::Snapshot,
            name: CommitSeq(1).to_string(),
            commit_seq: CommitSeq(1),
            deadline: None,
        }]);
        for _ in 0..3 {
            pass(&mut v);
        }
        assert!(
            fake.cancels() >= 1,
            "{policy:?}: the un-condemn set the flag"
        );
        let before = v.gc.remote_stats().expect("stats").uncondemn_after_send;
        assert_eq!(before, 0, "{policy:?}: the un-condemn waits for the result");
        fake.pump(policy);
        v.step().expect("stage C");
        assert!(
            v.gc.remote_stats().expect("stats").uncondemn_after_send >= 1,
            "{policy:?}: the integrity event was counted"
        );
        assert!(
            v.segments().contains(&dead) && !fake.unlinked().contains(&dead.raw()),
            "{policy:?}: the local copy of an object found referenced is kept"
        );
        assert!(
            v.gc.condemned().contains(&ObjectRef::Segment(dead)),
            "{policy:?}: and its entry"
        );
    }
}

/// M17 A1, I-R1: killed at each repair point of the collector, an object the
/// bucket's chain still names is never absent from the bucket and absent from
/// the stored list while its local copy exists; a restarted collector
/// converges (entry and flag gone, the object on the bucket, the local copy
/// kept). Every repair point of `CRASH_POINTS` is swept, and each must be
/// reached.
#[test]
fn repair_points_crash_sweep() {
    use remote_common::repair_scene::{
        flagged, landed_after_a_lost_cancel, listed, listed_on_disk, pass, restart_collector,
        StopAt,
    };
    use remote_common::RepairMode;
    let points: Vec<&'static str> = lunix_gc::remote::CRASH_POINTS
        .iter()
        .copied()
        .filter(|p| is_repair_point(p))
        .collect();
    assert!(
        points.len() >= 2,
        "the repair points are listed in CRASH_POINTS: {points:?}"
    );
    for point in points {
        let (mut v, fake) = remote_vol(4);
        let dead = landed_after_a_lost_cancel(&mut v, &fake);
        let key = seg_key(dead);
        fake.set_repair(RepairMode::PutDone);
        restart_collector(&mut v, &fake, Arc::new(StopAt(point)));
        let mut crashed = false;
        for _ in 0..40 {
            v.clock.advance(Duration::from_secs(300));
            if v.step().is_err() {
                crashed = true;
                break;
            }
        }
        assert!(crashed, "{point}: the collector reached the point");
        // I-R1 at the kill: the object is on the bucket or still listed, and
        // its local copy stands.
        assert!(
            fake.in_bucket(&key) || listed_on_disk(&v, dead),
            "{point}: the object is neither on the bucket nor listed"
        );
        assert!(
            v.segments().contains(&dead),
            "{point}: the local copy stands"
        );
        // The restart converges.
        restart_collector(&mut v, &fake, Arc::new(NoHooks));
        for _ in 0..10 {
            pass(&mut v);
        }
        assert!(!listed(&v, dead), "{point}: no entry after the restart");
        assert!(!flagged(&v, dead), "{point}: no flag after the restart");
        assert!(fake.in_bucket(&key), "{point}: the object is on the bucket");
        assert!(
            v.segments().contains(&dead),
            "{point}: the local copy is kept"
        );
    }
}
