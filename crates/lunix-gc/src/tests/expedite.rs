//! Milestone b2park: the space ladder's stepped urgent pass
//! (`Collector::expedite`, ADR-33 W8) and what it must not do.
//!
//! The rule under test (M1 of the review): the ladder deletes with the pass's
//! own mark only the objects whose grace ended **before that mark began**; the
//! others wait. Per (kind of pass, phase) `expedite` keeps, restarts or leaves
//! the pass in progress (the table in `docs/reference/gc.md`).
//!
//! Timeline of `scene` (seconds on the view's manual clock after `base`): a
//! regular pass at 1 condemns the dead segments `X` (grace 60 s, ended at 61);
//! a regular pass at 55 condemns `Z` (grace ended at 115). Pressure is on from
//! 62, where the first unit of a pass finds the recheck-only pass due.

use std::time::Duration;

use lunix_format::{IdLen, SegId};
use lunix_iface::clock::Clock;
use lunix_iface::gc::{Collector, GcBudget, GcState};
use lunix_iface::store::SegmentStore;

use super::recheck::{at, listed_segments, make_dead, pass_now, reclaim, segs};
use super::sim::{Sim, SimCfg};
use crate::collector::{MutantOn, PgraceMutant};
use crate::condemned::ObjectRef;
use crate::config::GcConfig;

const CS: u32 = 16 << 10;

/// One unit of work per call.
const ONE_UNIT: GcBudget = GcBudget {
    max_duration: Duration::ZERO,
    max_bytes: 4 << 20,
};

fn cfg() -> SimCfg {
    let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
    cfg.chunk_count = 64;
    cfg.gc = GcConfig {
        pass_interval: Duration::from_secs(30),
        busy_interval: Duration::from_secs(20),
        fast_recheck: Some(Duration::from_secs(1)),
        ..GcConfig::daemon()
    };
    cfg
}

struct Scene {
    s: Sim,
    base: Duration,
    x: Vec<ObjectRef>,
    z: Vec<ObjectRef>,
}

fn scene() -> Scene {
    let mut s = Sim::new(cfg());
    let base = s.clock.monotonic();
    make_dead(&mut s, 0, 6, 1_000);
    at(&mut s, base, 1_000);
    pass_now(&mut s);
    let x = listed_segments(&s);
    assert!(!x.is_empty(), "the first pass condemned X");
    at(&mut s, base, 54_000);
    make_dead(&mut s, 20, 3, 2_000);
    at(&mut s, base, 55_000);
    pass_now(&mut s);
    let z: Vec<ObjectRef> = listed_segments(&s)
        .into_iter()
        .filter(|o| !x.contains(o))
        .collect();
    assert!(!z.is_empty(), "the pass at 55 condemned Z");
    assert_eq!(s.gc.stats().passes, 2);
    assert_eq!(s.gc.stats().bytes_freed, 0, "nothing deleted yet");
    s.gc.set_pressure(true);
    Scene { s, base, x, z }
}

/// Calls `expedite` until it is over; returns the bytes freed and the calls.
fn to_end(s: &mut Sim, want: u64) -> (u64, u32) {
    let mut freed = 0;
    for n in 1..=100_000 {
        let p = s.expedite(want, ONE_UNIT).unwrap();
        freed += p.freed;
        if p.done {
            return (freed, n);
        }
    }
    panic!("an expedite did not end");
}

/// Units of the pass in progress until `state` is reached (first unit of a
/// pass included); the clock does not move.
fn units_until_marking(s: &mut Sim, n: u32) {
    for _ in 0..n {
        s.unit().unwrap();
    }
    assert_eq!(s.gc.state(), GcState::Marking, "the mark is open");
}

fn deleted(s: &Sim, objs: &[ObjectRef]) -> bool {
    objs.iter().all(|o| !s.gc.condemned().contains(o))
}

fn exist(s: &Sim, objs: &[ObjectRef]) -> bool {
    let all = segs(s);
    objs.iter().all(|o| match o {
        ObjectRef::Segment(g) => all.contains(g),
        _ => true,
    })
}

/// The mark in progress is finished, not started again: X is deleted by it;
/// Z, whose grace ended (115) after that mark began (62) while it was open
/// (the clock moved to 120), is not. One mark ran for the call (M1, M4).
fn keep_scenario() -> Result<(), String> {
    let mut sc = scene();
    at(&mut sc.s, sc.base, 62_000);
    units_until_marking(&mut sc.s, 4);
    let marks = sc.s.gc.status().mark.marks;
    at(&mut sc.s, sc.base, 120_000);
    let (freed, _) = to_end(&mut sc.s, 1);
    let s = &sc.s;
    if freed == 0 || !deleted(s, &sc.x) {
        return Err("X was not deleted by the mark in progress".into());
    }
    if !sc.z.iter().all(|o| s.gc.condemned().contains(o)) {
        return Err("Z (grace ended after the mark began) was deleted".into());
    }
    if !exist(s, &sc.z) {
        return Err("a segment of Z is gone".into());
    }
    let ran = s.gc.status().mark.marks - marks;
    if ran != 1 {
        return Err(format!("{ran} marks completed in the call, not 1"));
    }
    s.check_roots()?;
    s.check_ledger()
}

#[test]
fn expedite_finishes_the_mark_in_progress_and_deletes_only_what_its_mark_covers() {
    keep_scenario().unwrap();
}

/// The negative control: a grace compared with the time of the verdict
/// deletes Z and the scenario above fails.
#[test]
fn control_keep_fails_if_the_grace_is_compared_with_now() {
    let _m = MutantOn::new(PgraceMutant::GraceAgainstNow);
    let e = keep_scenario().expect_err("the control must fail");
    assert!(e.contains("Z"), "{e}");
}

/// A pass kept costs the rest of its mark: fewer units than the fresh pass of
/// the same volume (and the call does not chain a fresh mark behind it).
#[test]
fn a_kept_pass_costs_less_than_a_fresh_one() {
    let mut a = scene();
    at(&mut a.s, a.base, 62_000);
    units_until_marking(&mut a.s, 4);
    let before = a.s.gc.units();
    to_end(&mut a.s, 1);
    let kept = a.s.gc.units() - before;

    let mut b = scene();
    at(&mut b.s, b.base, 62_000);
    // The fresh pass the ladder starts: its idle unit, the whole mark.
    let before = b.s.gc.units();
    to_end(&mut b.s, u64::MAX);
    let fresh = b.s.gc.units() - before;
    assert!(kept < fresh, "kept {kept} units, fresh {fresh}");
}

/// A mark whose eligible set does not cover `want` is restarted: one fresh
/// mark (it began after Z's grace ended), so X and Z both go; still one mark.
#[test]
fn a_mark_that_cannot_cover_want_is_replaced_by_one_fresh_mark() {
    let mut sc = scene();
    at(&mut sc.s, sc.base, 62_000);
    units_until_marking(&mut sc.s, 4);
    let marks = sc.s.gc.status().mark.marks;
    at(&mut sc.s, sc.base, 120_000);
    // Out of reach for the old mark: only X was eligible at 62.
    let (freed, _) = to_end(&mut sc.s, u64::MAX);
    let s = &sc.s;
    assert!(freed > 0);
    assert!(deleted(s, &sc.x), "X is gone");
    assert!(deleted(s, &sc.z), "the fresh mark (120) covers Z (115)");
    assert_eq!(
        s.gc.status().mark.marks - marks,
        1,
        "the aborted mark never completed: one mark in the call"
    );
    s.check_roots().unwrap();
    s.check_ledger().unwrap();
}

/// No pass in progress: a fresh recheck-only pass starts at once, whatever the
/// duty gap (a last mark of 50 s ended the last pass 7 s ago), and no byte is
/// compacted or moved by the call.
#[test]
fn an_idle_collector_starts_a_pass_regardless_of_the_duty_gap_and_never_compacts() {
    let mut sc = scene();
    sc.s.gc.last_mark = Duration::from_secs(50);
    at(&mut sc.s, sc.base, 62_000);
    // The schedule would not start a pass for 50 s more.
    pass_now(&mut sc.s);
    assert_eq!(sc.s.gc.stats().passes, 2, "the duty gap holds the schedule");
    let (freed, _) = to_end(&mut sc.s, 1);
    let s = &sc.s;
    assert!(freed > 0, "X was deleted");
    assert!(deleted(s, &sc.x));
    assert_eq!(s.gc.stats().passes, 3);
    assert_eq!(s.gc.stats().compaction_read, 0);
    assert_eq!(s.gc.stats().compaction_written, 0);
    assert_eq!(s.gc.stats().segments_compacted, 0);
    assert!(s.moved.is_empty(), "no compaction output");
    assert!(s.gc.unnamed_outputs().is_empty());
    s.check_roots().unwrap();
}

/// A requested whole pass in its grace is not waited for: it is replaced by
/// the fresh pass, the clock does not move.
#[test]
fn a_whole_pass_in_its_grace_is_not_waited_for() {
    let mut sc = scene();
    at(&mut sc.s, sc.base, 62_000);
    assert!(sc.s.gc.request_pass());
    for _ in 0..100_000 {
        if sc.s.step().unwrap().state == GcState::Grace {
            break;
        }
    }
    assert_eq!(sc.s.gc.state(), GcState::Grace, "the whole pass waits");
    let t = sc.s.clock.monotonic();
    let (freed, _) = to_end(&mut sc.s, 1);
    assert_eq!(sc.s.clock.monotonic(), t, "no grace was waited");
    assert!(freed > 0);
    assert!(deleted(&sc.s, &sc.x));
    sc.s.check_roots().unwrap();
}

/// A whole pass in its recheck mark may finish: it deletes at its end and the
/// call stops where the pass would compact: nothing is moved.
#[test]
fn a_whole_pass_in_its_recheck_finishes_and_does_not_compact() {
    let mut sc = scene();
    at(&mut sc.s, sc.base, 62_000);
    assert!(sc.s.gc.request_pass());
    for _ in 0..100_000 {
        if sc.s.step().unwrap().state == GcState::Grace {
            break;
        }
    }
    // The grace of the whole pass ended: its recheck mark begins at 116.
    at(&mut sc.s, sc.base, 116_000);
    for _ in 0..100_000 {
        sc.s.unit().unwrap();
        if sc.s.gc.state() == GcState::Rechecking {
            break;
        }
    }
    assert_eq!(sc.s.gc.state(), GcState::Rechecking);
    sc.s.unit().unwrap();
    let (freed, _) = to_end(&mut sc.s, 1);
    assert!(freed > 0);
    assert!(deleted(&sc.s, &sc.x) && deleted(&sc.s, &sc.z));
    assert_eq!(
        sc.s.gc.state(),
        GcState::Compacting,
        "left before compaction"
    );
    assert_eq!(sc.s.gc.stats().compaction_read, 0);
    assert!(sc.s.moved.is_empty());
    // A pass in its compaction is left to the background steps: nothing to do.
    let units = sc.s.gc.units();
    let p = sc.s.expedite(1, ONE_UNIT).unwrap();
    assert!(p.done && p.freed == 0);
    assert_eq!(sc.s.gc.units(), units, "no unit ran");
    sc.s.check_roots().unwrap();
}

/// The pressure onset between the mark's start and the call (the segment
/// grace 30 s -> 5 s): a segment flagged at least 5 s before the mark began
/// goes, one flagged less does not; packs and commits keep the 30 s.
#[test]
fn a_short_grace_that_began_after_the_mark_deletes_only_what_it_covers() {
    const FLOOR: Duration = Duration::from_secs(30);
    const G: Duration = Duration::from_secs(5);
    fn pressure(s: &mut Sim, short: Option<Duration>) {
        s.grace = FLOOR;
        s.gc.set_pressure(true);
        s.gc.set_segment_grace(short);
    }
    let mut c = cfg();
    c.gc.segment_grace_min = Duration::ZERO;
    c.gc.busy_interval = Duration::from_secs(1);
    c.gc.pass_interval = Duration::from_secs(1);
    let mut s = Sim::new(c);
    let base = s.clock.monotonic();
    pressure(&mut s, None);
    make_dead(&mut s, 0, 6, 1_000);
    at(&mut s, base, 1_000);
    pass_now(&mut s);
    let segs_old = listed_segments(&s);
    let others: Vec<ObjectRef> =
        s.gc.condemned()
            .into_iter()
            .filter(|o| !matches!(o, ObjectRef::Segment(_)))
            .collect();
    assert!(!segs_old.is_empty(), "segments condemned at 1 s");
    assert!(
        !others.is_empty(),
        "a pack or a commit object was condemned"
    );
    // 3 s later more segments are flagged: 1 s before the mark below.
    at(&mut s, base, 10_000);
    make_dead(&mut s, 20, 3, 2_000);
    at(&mut s, base, 10_000);
    pass_now(&mut s);
    let segs_young: Vec<ObjectRef> = listed_segments(&s)
        .into_iter()
        .filter(|o| !segs_old.contains(o))
        .collect();
    assert!(!segs_young.is_empty(), "segments condemned at 10 s");
    // A mark begins at 11 s (a new tip makes the regular pass due).
    at(&mut s, base, 11_000);
    s.write(40, 9_000);
    s.commit().unwrap();
    for _ in 0..4 {
        s.unit().unwrap();
    }
    assert_eq!(s.gc.state(), GcState::Marking);
    // The short grace comes into force now (the onset), mid-mark.
    pressure(&mut s, Some(G));
    to_end(&mut s, 1);
    for o in &segs_old {
        assert!(
            !s.gc.condemned().contains(o),
            "{o} (flagged 10 s before the mark) goes"
        );
    }
    for o in &segs_young {
        assert!(
            s.gc.condemned().contains(o),
            "{o} (flagged 1 s before the mark) stays"
        );
    }
    for o in &others {
        assert!(s.gc.condemned().contains(o), "{o} keeps the grace in force");
    }
    let r = reclaim(&s);
    assert!(r.pgrace_deletes > 0);
    assert!(
        r.pgrace_min_wait_ms >= G.as_millis() as u64,
        "least wait {} ms is under the key",
        r.pgrace_min_wait_ms
    );
    s.check_roots().unwrap();
    s.check_ledger().unwrap();
}

/// A reference made after the mark began (a write that deduplicates onto a
/// dead segment the mark found dead): this pass condemns the segment (its
/// stale mark says dead), does not delete it, and the next mark un-condemns.
#[test]
fn a_reference_made_after_the_mark_began_is_condemned_not_deleted_and_then_kept() {
    let mut s = Sim::new(cfg());
    let base = s.clock.monotonic();
    s.gc.set_pressure(true);
    // X: a segment that holds only the chunk of seed 77, dead.
    s.write(0, 77);
    s.commit().unwrap();
    let x_seg: SegId = {
        let e = s
            .map
            .get(lunix_iface::map::ChunkNo(0))
            .unwrap()
            .expect("populated");
        lunix_iface::map::entry_hint(&e).seg
    };
    s.write(0, 78);
    s.commit().unwrap();
    for _ in 0..4 {
        s.commit().unwrap();
    }
    at(&mut s, base, 5_000);
    // Start the ladder's pass and run it to the end of its mark.
    for _ in 0..100_000 {
        let p = s.expedite(1, ONE_UNIT).unwrap();
        if s.gc.state() == GcState::Condemning || p.done {
            break;
        }
    }
    assert_eq!(s.gc.state(), GcState::Condemning, "the mark is done");
    // A cut that deduplicates onto the not-yet-condemned segment.
    s.write(5, 77);
    s.commit().unwrap();
    {
        let e = s
            .map
            .get(lunix_iface::map::ChunkNo(5))
            .unwrap()
            .expect("populated");
        assert_eq!(
            lunix_iface::map::entry_hint(&e).seg,
            x_seg,
            "the write deduplicated"
        );
    }
    to_end(&mut s, 1);
    assert!(
        s.gc.condemned().contains(&ObjectRef::Segment(x_seg)),
        "condemned by the stale mark"
    );
    assert!(
        SegmentStore::list(&s.store)
            .unwrap()
            .iter()
            .any(|i| i.seg == x_seg),
        "not deleted"
    );
    // The next mark (after its grace) un-condemns it.
    at(&mut s, base, 5_000 + 61_000);
    s.write(30, 4_242);
    s.commit().unwrap();
    s.pass().unwrap();
    assert!(
        !s.gc.condemned().contains(&ObjectRef::Segment(x_seg)),
        "un-condemned"
    );
    assert!(
        SegmentStore::list(&s.store)
            .unwrap()
            .iter()
            .any(|i| i.seg == x_seg),
        "still there"
    );
    s.check_roots().unwrap();
    s.check_ledger().unwrap();
}

/// An error in a unit of the ladder's pass: the pass is abandoned (its
/// evidence written, nothing queued), the error is reported, and the next
/// pass starts over.
#[test]
fn an_error_in_a_unit_abandons_the_pass_and_the_next_call_starts_over() {
    let mut sc = scene();
    at(&mut sc.s, sc.base, 62_000);
    sc.s.arm_fault("segment.delete.before", 1, false);
    let mut failed = false;
    for _ in 0..100_000 {
        match sc.s.expedite(1, ONE_UNIT) {
            Err(_) => {
                failed = true;
                break;
            }
            Ok(p) if p.done => break,
            Ok(_) => {}
        }
    }
    sc.s.disarm_faults();
    assert!(failed, "the delete failed");
    assert_eq!(sc.s.gc.state(), GcState::Idle, "the pass was abandoned");
    // The objects stay listed; the next call runs a whole new pass.
    let (freed, _) = to_end(&mut sc.s, 1);
    assert!(freed > 0, "the retry deleted");
    assert!(deleted(&sc.s, &sc.x));
    sc.s.check_roots().unwrap();
    sc.s.check_ledger().unwrap();
}

/// Without `pipeline` (a pass waits out its grace in the middle) the ladder
/// has only the synchronous urgent pass: each call is over in one call.
#[test]
fn without_pipeline_expedite_is_the_synchronous_urgent_pass() {
    let mut c = cfg();
    c.gc = GcConfig {
        pipeline: false,
        ..c.gc
    };
    let mut s = Sim::new(c);
    make_dead(&mut s, 0, 6, 1_000);
    // The first call condemns (the urgent grace floor, 30 s, starts); the
    // second, after it, deletes.
    let p = s.expedite(1, ONE_UNIT).unwrap();
    assert!(p.done, "one call");
    s.clock.advance(Duration::from_secs(31));
    let p = s.expedite(1, ONE_UNIT).unwrap();
    assert!(p.done, "one call");
    assert!(
        p.freed > 0,
        "the urgent pass deleted what its grace allowed"
    );
    s.check_roots().unwrap();
}

/// A kill at each crash point the ladder's pass passes (the mark's end, before
/// the recheck's deletes, around an unlink, the evidence object), entered
/// through `expedite`: the volume reopens like a restart, every root reads
/// back, the ledger equals the files after the next pass, and the work
/// converges. The existing sweeps reach these points only through `step`.
#[test]
fn a_kill_in_the_ladders_pass_leaves_a_volume_that_recovers() {
    use super::oracle::check_quiescent;
    use super::sim::GRACE;

    for (i, point) in [
        "gc.mark.end",
        "gc.recheck.before_delete",
        "gc.delete.before_unlink",
        "gc.delete.after_unlink",
        "gc.delete.after_dirsync",
        "gc.evidence.after_put",
    ]
    .into_iter()
    .enumerate()
    {
        let mut sc = scene();
        at(&mut sc.s, sc.base, 62_000);
        sc.s.hooks.arm(point, 1);
        let mut crashed = false;
        for _ in 0..100_000 {
            match sc.s.expedite(1, ONE_UNIT) {
                Err(_) => {
                    crashed = true;
                    break;
                }
                Ok(p) if p.done => break,
                Ok(_) => {}
            }
        }
        assert!(crashed, "{point} was not reached through expedite");
        assert_eq!(sc.s.hooks.crashed(), Some(point));
        let s = &mut sc.s;
        s.crash_reopen(7 + i as u64).unwrap();
        s.check_roots()
            .unwrap_or_else(|e| panic!("after a crash at {point}: {e}"));
        s.hooks.arm("none", 1);
        s.clock.advance(GRACE * 2);
        s.commit().unwrap();
        s.pass().unwrap();
        s.check_roots()
            .unwrap_or_else(|e| panic!("after the pass that follows {point}: {e}"));
        s.check_ledger()
            .unwrap_or_else(|e| panic!("after the pass that follows {point}: {e}"));
        check_quiescent(s).unwrap_or_else(|e| panic!("convergence after {point}: {e}"));
    }
}

/// A ladder restart (the mark in progress cannot cover `want`) aborts the pass
/// without moving the regular pass's clock: its duty gap still counts from the
/// last regular pass that completed, and the abort does not make the next
/// regular pass wait `pass_interval` (B2 review M2). Repeated restarts change
/// nothing.
#[test]
fn repeated_ladder_restarts_do_not_delay_the_regular_pass() {
    let mut sc = scene();
    let clock = (sc.s.gc.last_full_end, sc.s.gc.last_aborted);
    assert!(clock.0.is_some(), "a regular pass completed");
    assert!(!clock.1);
    for round in 0..3u64 {
        at(&mut sc.s, sc.base, 62_000 + round * 20_000);
        units_until_marking(&mut sc.s, 4);
        let marks = sc.s.gc.status().mark.marks;
        // The first call restarts the pass (nothing eligible covers `want`).
        sc.s.expedite(u64::MAX, ONE_UNIT).unwrap();
        assert_eq!(
            (sc.s.gc.last_full_end, sc.s.gc.last_aborted),
            clock,
            "round {round}: the restart moved the regular pass's clock"
        );
        to_end(&mut sc.s, u64::MAX);
        assert!(sc.s.gc.status().mark.marks > marks, "a fresh mark ran");
        assert_eq!(
            (sc.s.gc.last_full_end, sc.s.gc.last_aborted),
            clock,
            "round {round}: the expedited pass moved it"
        );
    }
}
