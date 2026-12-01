//! B2: compaction is capped by the store's headroom. A pass that compacts
//! more than the headroom less a reserve allows pushes `used` over the limit
//! (the output is charged without waiting), and the space comes back only
//! after two marks, which can be longer than `full_timeout`.

use std::sync::Arc;
use std::time::Duration;

use lunix_format::IdLen;
use lunix_iface::gc::{Collector, GcPassSummary};
use lunix_iface::space::{SpaceGate, SpaceKind, ThrottleState};
use lunix_iface::store::SegmentStore;

use super::sim::{Sim, SimCfg};
use crate::compact::headroom_cap;
use crate::config::GcConfig;

const CS: u32 = 16 << 10;
const GROUPS: u64 = 16;

/// `GROUPS` segments of four chunks, three of which are overwritten in later
/// segments and the window rolled: each is a compaction source with one live
/// chunk.
fn scene(cap_off: bool) -> Sim {
    scene_with(GcConfig {
        compact_headroom_cap_off: cap_off,
        ..GcConfig::default()
    })
}

fn scene_with(gc: GcConfig) -> Sim {
    let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
    cfg.chunk_count = 4 * GROUPS;
    // The region compaction output is charged from, past the limit (as the
    // engine's ledger): without it the fake refuses the charge at the limit.
    cfg.space_headroom = 1 << 30;
    cfg.gc = gc;
    let mut s = Sim::new(cfg);
    for g in 0..GROUPS {
        for i in 0..4 {
            s.write(4 * g + i, 10_000 + 4 * g + i);
        }
        s.commit().unwrap();
    }
    for g in 0..GROUPS {
        for i in 1..4 {
            s.write(4 * g + i, 20_000 + 4 * g + i);
        }
        s.commit().unwrap();
    }
    for _ in 0..4 {
        s.commit().unwrap();
    }
    s
}

/// Leaves `headroom` bytes below the limit by charging the rest to a kind no
/// pass touches.
fn fill_to(s: &Sim, headroom: u64) {
    let snap = s.space.snapshot();
    let free = snap.limit.saturating_sub(snap.used());
    let filler = free
        .checked_sub(headroom)
        .expect("the store has room for the filler");
    s.space.charge(SpaceKind::Cache, filler).unwrap();
}

fn over_limit(s: &Sim) -> u64 {
    let snap = s.space.snapshot();
    snap.used().saturating_sub(snap.limit)
}

fn segment_size(s: &Sim) -> u64 {
    SegmentStore::list(&s.store)
        .unwrap()
        .iter()
        .map(|x| x.size_bytes)
        .max()
        .expect("segments exist")
}

/// What a pass would compact now, by a dry run of a fresh collector.
fn dry(s: &mut Sim) -> GcPassSummary {
    let mut gc = std::mem::replace(
        &mut s.gc,
        crate::Gc::new(Arc::new(s.store.clone()), s.cfg.gc),
    );
    let r = s.with_view(|v| gc.dry_run(v)).unwrap();
    s.gc = gc;
    r
}

/// The sources and bytes of an uncapped pass, and the segment size.
fn full() -> (u64, u64, u64) {
    let mut s = scene(false);
    let d = dry(&mut s);
    assert!(
        d.segments_compacted >= 8,
        "the scene has many compaction sources: {}",
        d.segments_compacted
    );
    assert!(d.bytes_moved > 0);
    (d.segments_compacted, d.bytes_moved, segment_size(&s))
}

#[test]
fn compaction_runs_at_full_size_with_ample_headroom() {
    let (n, moved, _) = full();
    let mut s = scene(false);
    fill_to(&s, 1 << 30);
    let d = dry(&mut s);
    assert_eq!((d.segments_compacted, d.bytes_moved), (n, moved));
    s.pass().unwrap();
    assert_eq!(s.gc.stats().segments_compacted, n, "every source moved");
    assert!(s.gc.stats().compaction_written > 0);
    assert_eq!(over_limit(&s), 0);
}

#[test]
fn compaction_stops_at_the_cap_near_the_limit() {
    let (n, moved, seg) = full();
    // The cap is half of what a full pass moves.
    let headroom = seg + moved / 2;
    let mut s = scene(false);
    fill_to(&s, headroom);
    let d = dry(&mut s);
    assert!(d.segments_compacted > 0, "something still fits");
    assert!(d.segments_compacted < n, "but not everything");
    assert!(d.bytes_moved <= moved / 2, "the plan is within the cap");
    s.pass().unwrap();
    let st = s.gc.stats();
    assert!(st.segments_compacted > 0);
    assert!(st.segments_compacted < n);
    // Deletes of the pass may add to the headroom before the compaction
    // starts: allow what it freed.
    assert!(
        st.compaction_read <= moved / 2 + st.bytes_freed,
        "read {} of at most {}",
        st.compaction_read,
        moved / 2 + st.bytes_freed
    );
    assert_eq!(over_limit(&s), 0, "the pass did not take the store over");
}

#[test]
fn compaction_is_skipped_when_the_headroom_is_under_a_segment_beyond_the_reserve() {
    let (_, moved, seg) = full();
    assert!(moved > 0);
    // The reserve is one segment; one more segment of cap is needed.
    let mut s = scene(false);
    fill_to(&s, seg + seg / 8);
    let d = dry(&mut s);
    assert_eq!(d.segments_compacted, 0);
    assert_eq!(d.bytes_moved, 0);
    s.pass().unwrap();
    // The pass deletes before it compacts and the cap reads the headroom
    // after that: what it read is at most what the deletes freed and the
    // headroom there was, less the reserve.
    let st = s.gc.stats();
    assert!(
        st.compaction_read <= (seg + seg / 8 + st.bytes_freed).saturating_sub(seg),
        "read {} with {} freed",
        st.compaction_read,
        st.bytes_freed
    );
    assert_eq!(over_limit(&s), 0);
    // The sources stay: they move when a delete frees space.
    let mut s2 = scene(false);
    assert!(dry(&mut s2).segments_compacted > 0);
}

/// The urgent pass runs because something is stuck for space: it compacts at
/// a headroom of 0 (its output comes from the reserved region).
#[test]
fn the_urgent_pass_is_not_capped() {
    let mut s = scene(false);
    fill_to(&s, 0);
    let p = s.urgent(u64::MAX / 2).unwrap();
    assert!(!p.moved.is_empty(), "the urgent pass compacted");
    assert!(s.gc.stats().compaction_read > 0);
}

/// The negative control: the same store without the cap compacts the full
/// size and the output takes `used` over the limit. The pass deletes first
/// (commit objects and packs below the chain floor), so the headroom is set
/// from what an uncapped pass writes and frees.
#[test]
fn without_the_cap_compaction_overshoots_the_limit() {
    let (n, _, _) = full();
    let mut base = scene(true);
    let before = base.space.snapshot().used();
    base.pass().unwrap();
    let (written, freed) = (
        base.gc.stats().compaction_written,
        base.gc.stats().bytes_freed,
    );
    let net = base.space.snapshot().used().saturating_sub(before);
    assert!(
        net > 0,
        "the scene is compaction-dominated: wrote {written}, freed {freed}, net {net}"
    );
    let headroom = net / 2;
    let mut s = scene(true);
    fill_to(&s, headroom);
    s.pass().unwrap();
    assert_eq!(s.gc.stats().segments_compacted, n, "no cap, every source");
    assert!(
        over_limit(&s) > 0,
        "the net {net} bytes (wrote {written}, freed {freed}) went past the {headroom} bytes of headroom",
    );
    // The same store with the cap stays inside.
    let mut c = scene(false);
    fill_to(&c, headroom);
    c.pass().unwrap();
    assert_eq!(over_limit(&c), 0);
}

/// The engine's ledger is never charged past the limit by compaction, at any
/// headroom from two segments up to twice a full pass.
#[test]
fn the_ledger_is_never_charged_past_the_limit_by_compaction() {
    let (n, moved, seg) = full();
    let heads = [
        2 * seg,
        2 * seg + moved / 4,
        seg + moved / 2,
        seg + moved,
        seg + moved + moved / 2,
        2 * moved + seg,
    ];
    let mut counts = Vec::new();
    for h in heads {
        let mut s = scene(false);
        fill_to(&s, h);
        s.pass().unwrap();
        assert_eq!(over_limit(&s), 0, "headroom {h}");
        counts.push(s.gc.stats().segments_compacted);
    }
    assert!(counts.windows(2).all(|w| w[0] <= w[1]), "{counts:?}");
    assert!(counts.iter().any(|&c| c > 0), "{counts:?}");
    assert!(counts.iter().any(|&c| c < n), "{counts:?}");
}

#[test]
fn the_reserve_is_one_segment_plus_two_marks_of_ingest() {
    let mib = 1u64 << 20;
    let secs = Duration::from_secs;
    // No ingest, no mark: the reserve is one segment.
    assert_eq!(
        headroom_cap(10 * mib, 4 * mib, 0, secs(0), 0),
        Some(6 * mib)
    );
    // Under one segment beyond the reserve: none.
    assert_eq!(headroom_cap(7 * mib, 4 * mib, 0, secs(30), 0), None);
    assert_eq!(
        headroom_cap(8 * mib, 4 * mib, 0, secs(30), 0),
        Some(4 * mib)
    );
    // 4 MiB/s over two marks of 30 s: 240 MiB and a segment.
    assert_eq!(headroom_cap(200 * mib, 4 * mib, 4 * mib, secs(30), 0), None);
    assert_eq!(
        headroom_cap(600 * mib, 4 * mib, 4 * mib, secs(30), 0),
        Some(600 * mib - 244 * mib)
    );
    // The same headroom with a shorter mark compacts.
    assert_eq!(
        headroom_cap(300 * mib, 4 * mib, 4 * mib, secs(10), 0),
        Some(300 * mib - 84 * mib)
    );
}

#[test]
fn the_reserve_is_bounded_by_the_soft_mark_and_never_overflows() {
    let mib = 1u64 << 20;
    // A burst's ingest rate cannot ask for more than the soft mark.
    assert_eq!(
        headroom_cap(
            10_000 * mib,
            4 * mib,
            1 << 40,
            Duration::from_secs(60),
            7_000 * mib
        ),
        Some(3_000 * mib)
    );
    // A reserve that overflows saturates: no cap, no panic.
    assert_eq!(
        headroom_cap(
            u64::MAX,
            4 * mib,
            u64::MAX,
            Duration::from_secs(u64::MAX / 4),
            0
        ),
        None
    );
    assert_eq!(headroom_cap(0, 0, 0, Duration::ZERO, 0), Some(0));
}

/// B2 review M1 (liveness): a store at its limit whose garbage is only in
/// partly-live segments (nothing is dead) must get its room back through the
/// ladder and the background passes, as it did when the ladder's urgent pass
/// compacted. The daemon's schedule (pipelined, recheck-only passes under
/// pressure), the ladder asked repeatedly with cuts and a grace in between.
#[test]
fn a_store_at_its_limit_with_only_partly_live_garbage_gets_room_back() {
    use lunix_iface::gc::GcBudget;
    let mut s = scene_with(GcConfig {
        pass_interval: Duration::from_secs(1),
        busy_interval: Duration::from_secs(1),
        fast_recheck: Some(Duration::from_secs(1)),
        ..GcConfig::daemon()
    });
    s.gc.set_pressure(true);
    let seg = segment_size(&s);
    fill_to(&s, 0);
    // The gate's state at the limit: a write is parked.
    s.space.set_throttle_state(ThrottleState::Stop);
    let room = |s: &Sim| {
        let snap = s.space.snapshot();
        snap.limit.saturating_sub(snap.used())
    };
    assert_eq!(room(&s), 0, "the store sits at its limit");
    let one_unit = GcBudget {
        max_duration: Duration::ZERO,
        max_bytes: 4 << 20,
    };
    let mut got_back = None;
    for round in 0..40 {
        for _ in 0..10_000 {
            if s.expedite(2 * seg, one_unit).unwrap().done {
                break;
            }
        }
        s.pass().unwrap();
        s.commit().unwrap();
        s.clock.advance(Duration::from_secs(70));
        if room(&s) >= 2 * seg {
            got_back = Some(round);
            break;
        }
    }
    assert!(
        got_back.is_some(),
        "the store never got room back: room {} of {} wanted; compacted {}",
        room(&s),
        2 * seg,
        s.gc.stats().segments_compacted
    );
}
