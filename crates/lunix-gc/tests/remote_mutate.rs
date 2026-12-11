//! The mutation gate of M14 (plan gate, C3, RC20): one switch per condition
//! of rule 3. For each gate the same scenario runs twice: with the gate on
//! nothing is sent, with it off the object goes. A gate whose test passes
//! with the switch off would be a gate nobody checks.
//!
//! Needs `--features mutate`; the shipped build has no switch.
#![cfg(feature = "mutate")]

mod remote_common;

use std::time::Duration;

use lunix_format::ObjId;
use lunix_gc::remote::commits::{CommitVerdict, Wait};
use lunix_gc::remote::epoch::{AboveMark, Protect};
use lunix_gc::remote::gate::{
    decide_gated, Authority, Condition, Decision, Gate, GraceState, Hints, Inputs, Listing,
    Recheck, Subject,
};
use lunix_iface::index::{ChunkIndex as _, IndexMode};
use lunix_iface::sync::FenceState;
use remote_common::{dead_segment, half_with_floor, pass_with, seg_key, Fake, Vol};
use std::sync::Arc;

/// As `remote_vol`, with one condition of rule 3 switched off.
fn remote_vol_gate_off(
    extents_per_segment: u64,
    gate: Gate,
    confirmed_at: Duration,
    floor: ObjId,
) -> (Vol, Arc<Fake>) {
    let mut v = Vol::new(extents_per_segment);
    v.index.set_dedup_scope(1);
    let fake = Fake::with_bucket(v.store.clone(), remote_common::fault::FaultStore::new(), 1);
    let half = half_with_floor(&fake, confirmed_at, floor).with_gate_off(gate);
    v.gc = lunix_gc::Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
    (v, fake)
}

const STEP: Duration = Duration::from_secs(100);

fn floor() -> ObjId {
    ObjId::new(1, 1).expect("id")
}

fn pass(v: &mut Vol) {
    v.clock.advance(Duration::from_secs(300));
    pass_with(v, STEP);
}

/// Runs passes and says whether any dead segment was queued.
fn queued_any(v: &mut Vol, fake: &Fake, passes: usize) -> bool {
    for _ in 0..passes {
        pass(v);
        if fake.queued().iter().any(|k| k.starts_with("segments/")) {
            return true;
        }
    }
    false
}

/// Both runs of one scenario: `setup` makes exactly one condition fail.
fn both(gate: Gate, confirmed_at: Duration, setup: impl Fn(&mut Vol, &Fake)) -> (bool, bool) {
    let mut out = [false; 2];
    for (i, off) in [false, true].into_iter().enumerate() {
        let g = if off { gate } else { Gate::CommitRule };
        // `CommitRule` is irrelevant to segments: the baseline keeps every
        // other gate on.
        let (mut v, fake) = remote_vol_gate_off(4, g, confirmed_at, floor());
        let _ = dead_segment(&mut v);
        setup(&mut v, &fake);
        out[i] = queued_any(&mut v, &fake, 6);
    }
    (out[0], out[1])
}

fn assert_gate(name: &str, (on, off): (bool, bool)) {
    assert!(!on, "{name}: with the gate on nothing is queued");
    assert!(
        off,
        "{name}: with the gate off the object goes: the gate is the barrier"
    );
}

#[test]
fn gate_epoch_token() {
    assert_gate(
        "EpochToken",
        both(Gate::EpochToken, Duration::ZERO, |_, f| {
            f.set_authority(Authority::NoToken)
        }),
    );
}

#[test]
fn gate_lease_live() {
    assert_gate(
        "LeaseLive",
        both(Gate::LeaseLive, Duration::ZERO, |_, f| {
            f.set_authority(Authority::NotLive(FenceState::Fenced));
        }),
    );
}

#[test]
fn gate_recheck_after_the_token() {
    assert_gate(
        "Recheck",
        both(Gate::Recheck, Duration::from_secs(10_000_000), |_, _| {}),
    );
}

#[test]
fn gate_index_complete() {
    assert_gate(
        "IndexComplete",
        both(Gate::IndexComplete, Duration::ZERO, |v, _| {
            lunix_iface::index::ChunkIndex::ensure_pending(&*v.index, &[], &[]).expect("lazy");
        }),
    );
}

/// R8: a retained root still hints into the dead segment (the compaction
/// scenario of `stale_hint_blocks_remote_delete`): in lock step the gate-on
/// run holds the segment where the gate-off run sends it.
#[test]
fn gate_stale_hint() {
    fn script(v: &mut Vol) -> lunix_format::SegId {
        for ci in 0..5 {
            v.write(ci, 200 + ci);
        }
        v.commit().expect("commit");
        let s = v.hint(0).seg;
        for ci in 2..5 {
            v.discard(ci);
        }
        v.commit().expect("commit");
        for _ in 0..3 {
            v.commit().expect("commit");
        }
        v.passes(1).expect("compaction pass");
        v.commit().expect("the moves are applied");
        s
    }
    let (mut on, fon) = remote_vol_gate_off(8, Gate::CommitRule, Duration::ZERO, floor());
    let (mut off, foff) = remote_vol_gate_off(8, Gate::StaleHint, Duration::ZERO, floor());
    let (s_on, s_off) = (script(&mut on), script(&mut off));
    let mut barrier = false;
    for _ in 0..8 {
        pass(&mut on);
        pass(&mut off);
        let held = on.gc.remote_stats().expect("stats").deferred_stale_hint > 0
            && !fon.queued().contains(&seg_key(s_on));
        if held && foff.queued().contains(&seg_key(s_off)) {
            barrier = true;
        }
        fon.pump(remote_common::Policy::Deleted);
        foff.pump(remote_common::Policy::Deleted);
        on.commit().expect("commit");
        off.commit().expect("commit");
    }
    assert!(barrier, "the stale-hint gate held what the open gate sent");
}

fn open_inputs(subject: Subject) -> Inputs {
    Inputs {
        authority: Authority::Confirmed,
        listing: Listing::Condemned,
        grace: GraceState::Done,
        recheck: Recheck::BeganAfterGraceEnd,
        index: IndexMode::Complete,
        subject,
    }
}

/// The conditions the collector cannot present as failing (its judge keeps
/// an id above the mark and a commit without a verdict before the half sees
/// it, and it passes `Condemned` and `Done` by construction) are the second
/// layer: checked at the decision itself.
#[test]
fn gates_above_mark_condemned_remote_grace_commit_rule_and_hints_unknown() {
    let seg = |hints| Subject::Segment {
        above: AboveMark::NotAbove,
        hints,
    };
    let cases: [(Gate, Inputs, Condition); 6] = [
        (
            Gate::AboveMark,
            open_inputs(Subject::Segment {
                above: AboveMark::Protected(Protect::OwnOpen),
                hints: Hints::Free,
            }),
            Condition::AboveMark,
        ),
        (
            Gate::Condemned,
            Inputs {
                listing: Listing::NotListed,
                ..open_inputs(seg(Hints::Free))
            },
            Condition::Condemned,
        ),
        (
            Gate::RemoteGrace,
            Inputs {
                grace: GraceState::Pending,
                ..open_inputs(seg(Hints::Free))
            },
            Condition::RemoteGrace,
        ),
        (
            Gate::CommitRule,
            open_inputs(Subject::Commit(CommitVerdict::Wait(Wait::KindUnread))),
            Condition::CommitRule,
        ),
        (
            Gate::StaleHint,
            open_inputs(seg(Hints::Unknown)),
            Condition::HintsUnknown,
        ),
        (
            Gate::StaleHint,
            open_inputs(seg(Hints::HintedByRoot)),
            Condition::StaleHint,
        ),
    ];
    for (gate, i, cond) in cases {
        assert_eq!(decide_gated(&i, None), Decision::Defer(cond), "{gate:?}");
        assert_eq!(
            decide_gated(&i, Some(gate)),
            Decision::Delete,
            "{gate:?} off"
        );
        // Another gate off does not open it.
        let other = if gate == Gate::Condemned {
            Gate::Recheck
        } else {
            Gate::Condemned
        };
        assert_eq!(
            decide_gated(&i, Some(other)),
            Decision::Defer(cond),
            "{gate:?} vs {other:?}"
        );
    }
}

/// R1, design 10: the extents a compaction reads from the bucket are opened
/// with `verify_id`. With the gate on, an extent that does not hash to its id
/// skips and reports its source; with it off the extent is accepted and moved.
#[test]
fn gate_source_verify_id() {
    use remote_common::compact::{aged_source, pass_over, swap_content, Evicting};
    let run = |off: bool| -> (usize, usize) {
        let g = if off {
            Gate::SourceVerifyId
        } else {
            Gate::CommitRule
        };
        let (mut v, fake) = remote_vol_gate_off(8, g, Duration::ZERO, floor());
        let s = aged_source(&mut v);
        swap_content(&v, &fake);
        let ev = Evicting::new(v.store.clone());
        ev.evict(s);
        v.clock.advance(Duration::from_secs(300));
        pass_over(&mut v, &ev, Duration::from_millis(100)).expect("a pass");
        assert!(
            !fake.source_requests().is_empty(),
            "state exists: it was read"
        );
        let swapped = v.id_of(200);
        (
            v.moved.iter().filter(|m| m.id == swapped).count(),
            v.gc.skipped_sources().len(),
        )
    };
    let (moved_on, skipped_on) = run(false);
    assert_eq!((moved_on, skipped_on), (0, 1), "on: reported, not moved");
    let (moved_off, skipped_off) = run(true);
    assert!(
        moved_off > 0 && skipped_off == 0,
        "off: the extent is accepted ({moved_off} moved, {skipped_off} skipped): the gate is the barrier"
    );
}
