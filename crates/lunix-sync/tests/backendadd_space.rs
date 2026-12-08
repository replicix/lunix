//! M9 C14: the space rule on the real gate. The engine runs on `lunix-space`'s
//! `LunixSpace` over a simulated file system; nothing here scripts the throttle
//! state (`MemSpace::set_throttle_state` is not used). A long hold keeps what the
//! collector would reclaim, the ledger fills, and the real gate leaves `Open` by
//! itself: before the flip the add ends typed and lets go, from the `EpochPut`
//! intent on nothing is aborted and the add runs to its end.

#[path = "../../lunix-engine/tests/async_common/mod.rs"]
mod async_common;
mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "backendadd_common/realgate.rs"]
mod realgate;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::Arc;
use std::time::Duration;

use async_common::{collector, gc_cfg};
use backendadd_common::*;
use common::{lock, pattern};
use flip::*;
use lunix_engine::CondemnOnCut;
use lunix_format::{paths, CommitSeq, CryptoMode};
use lunix_iface::clock::ManualClock;
use lunix_iface::space::ThrottleState;
use lunix_iface::store::{CommitStore, PinSource};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_sync::backendadd::{AddError, BackendAdd, IntentStore, MemIntentStore, Phase, Progress};
use realgate::{Real, TOTAL};

/// A local volume opened on the real gate (and, for the churn, the real
/// collector).
fn local_on(mode: CryptoMode, with_collector: bool) -> (Local, Real) {
    let mut l = Local::new(mode, 64, 2);
    let real = Real::new(l.v.clock.clone());
    l.v.gate = Some(real.gate.clone());
    if with_collector {
        l.v.tweak_more = Some(Arc::new(|c| gc_cfg(c, CondemnOnCut::Off)));
        *lock(&l.v.collector) = Some(Box::new(collector()));
    }
    (l, real)
}

/// One FULL with the same four chunks rewritten, a grace later, one collector
/// step: what the older FULLs named is garbage unless something pins it.
fn churn(r: &mut common::Running, clock: &ManualClock, n: u64) {
    for c in 0..4u64 {
        let d = pattern(1_000 * n + c, CS as usize);
        assert!(r
            .write((c % 2) as usize, c * u64::from(CS), &d, false)
            .is_ok());
    }
    clock.advance(Duration::from_secs(11));
    assert!(matches!(
        r.engine.commit_now(true).expect("cut"),
        lunix_engine::CommitOutcome::Committed { .. }
    ));
    r.engine.tick().expect("tick");
}

/// Churns until the real gate leaves `Open`; the number of cuts it took.
fn churn_until_not_open(r: &mut common::Running, l: &Local, real: &Real) -> u64 {
    for n in 1..=400 {
        churn(r, &l.v.clock, n);
        if real.state() != ThrottleState::Open {
            return n;
        }
    }
    panic!(
        "the gate stayed open after 400 cuts: used {} of {TOTAL}",
        real.used()
    );
}

fn phase_of(intents: &MemIntentStore) -> Phase {
    intents.load().expect("load").expect("an intent").phase()
}

fn to_claiming(add: &mut BackendAdd, l: &Local, r: &common::Running) -> u64 {
    for _ in 0..256 {
        if let Progress::EpochClaimed { seq } = add.step_with(&l.eng(&r.engine)).expect("step") {
            return seq;
        }
    }
    panic!("the flip did not end");
}

fn run_done(add: &mut BackendAdd, l: &Local, r: &common::Running) -> u64 {
    for _ in 0..256 {
        match add.step_with(&l.eng(&r.engine)).expect("step") {
            Progress::Done { config_slot } => return config_slot,
            Progress::Stuck { reason } => panic!("stuck: {reason:?}"),
            _ => {}
        }
    }
    panic!("the add did not end in 256 steps");
}

fn is_busy(ctl: &dyn ControlCommits) -> bool {
    matches!(ctl.hold(), Err(e) if e.kind() == ErrorKind::Busy)
}

/// A long hold drives the real gate out of `Open`, and the add, at its next
/// space check, ends typed and lets go. The same churn with no hold (the
/// control) leaves the gate open: it is the hold that keeps what the collector
/// would free, so the stop is the add's own rule (S-10) and not an accident of
/// the sizes. The abort frees what the holds kept: the gate returns to `Open`.
#[test]
fn add_aborts_when_a_long_hold_drives_the_real_gate_out_of_open() {
    for mode in all_modes() {
        // The hold: the first copy round pins the window, then the volume churns.
        let (l, real) = local_on(mode, true);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        assert_eq!(real.state(), ThrottleState::Open, "{mode:?}: starts open");
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents.clone(), &host, real.gate.clone());
        let mut add = open_run(&l, l.add_config(), deps);
        loop {
            // A young volume converges in one round (CopyDone), which has moved
            // the window all the same.
            if matches!(
                add.step().expect("step"),
                Progress::Copied { .. } | Progress::CopyDone { .. }
            ) {
                break;
            }
        }
        assert!(l.w.pins.has_holds(), "{mode:?}: the window is held");
        assert_ne!(
            l.holds().window_lo(),
            u64::MAX,
            "{mode:?}: the first round moved the window"
        );
        assert!(
            !l.holds().roots().expect("roots").is_empty(),
            "{mode:?}: the window names FULLs"
        );
        add.check_space().expect("open: nothing happens");
        let cuts = churn_until_not_open(&mut r, &l, &real);
        let held_state = real.state();
        let held_used = real.used();
        assert_ne!(held_state, ThrottleState::Open, "{mode:?}");
        // The add's next space check reads the gate as it is.
        let authority = add.authority().expect("lease").clone();
        let err = l
            .pumped(|| add.check_space())
            .expect_err("the gate is not open");
        assert!(
            matches!(err, AddError::SpaceNotOpen { state } if state == held_state),
            "{mode:?}: {err:?}"
        );
        assert_eq!(phase_of(&intents), Phase::Aborted, "{mode:?}");
        assert!(!l.w.pins.has_holds(), "{mode:?}: the holds are released");
        assert_eq!(authority.fence(), FenceState::Fenced, "{mode:?}");
        assert!(
            !is_busy(&l.eng(&r.engine)),
            "{mode:?}: the engine hold is let go"
        );
        drop(add);

        // What the abort freed: with no root the collector reclaims, and the
        // real gate comes back to `Open` (bounded).
        let mut n = 1_000;
        while real.state() != ThrottleState::Open {
            n += 1;
            assert!(n < 1_400, "{mode:?}: the gate never reopened");
            churn(&mut r, &l.v.clock, n);
        }
        drop(r);

        // The control: the same cuts, no hold. The collector keeps the ledger
        // low and the gate open, below where the held run was.
        let (l2, real2) = local_on(mode, true);
        let mut r2 = l2.open();
        for k in 0..3 {
            write_and_cut(&mut r2, k * 8, 8, 100 * (k + 1));
        }
        for n in 1..=cuts {
            churn(&mut r2, &l2.v.clock, n);
            assert_eq!(
                real2.state(),
                ThrottleState::Open,
                "{mode:?}: without a hold the gate stays open (cut {n} of {cuts})"
            );
        }
        assert!(
            real2.used() < held_used,
            "{mode:?}: the hold kept {held_used}, the control {}",
            real2.used()
        );
    }
}

/// The space leaves `Open` after the barrier's hold would be taken: nothing is
/// held yet, so the step ends typed, the intent says `Aborted`, the engine is
/// not held.
#[test]
fn add_barrier_refuses_when_the_real_gate_is_not_open() {
    for mode in all_modes() {
        let (l, real) = local_on(mode, false);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents.clone(), &host, real.gate.clone());
        let mut add = open_run(&l, l.add_config(), deps);
        run_copy(&mut add).expect("the copy");
        // Someone else fills the disk: the real gate reads it at the next
        // refresh and judges it by its own band.
        real.fs.set_external(TOTAL);
        real.gate.refresh();
        let state = real.state();
        assert_ne!(state, ThrottleState::Open, "{mode:?}");
        let err = l
            .pumped(|| add.step_with(&l.eng(&r.engine)))
            .expect_err("not open");
        assert!(
            matches!(err, AddError::SpaceNotOpen { state: s } if s == state),
            "{mode:?}: {err:?}"
        );
        assert_eq!(phase_of(&intents), Phase::Aborted, "{mode:?}");
        assert!(!is_busy(&l.eng(&r.engine)), "{mode:?}: no hold was taken");
        assert!(!l.w.pins.has_holds(), "{mode:?}");
        // The lease went with it: nothing of the add runs on.
        assert!(add.authority().is_none(), "{mode:?}");
    }
}

/// From the `EpochPut` intent on a gate that leaves `Open` aborts nothing: the
/// space check is refused typed (no abort past the point of no return), the
/// hold, the fence and the intent stay, and the add runs to its end.
#[test]
fn add_past_the_flip_does_not_abort_when_the_real_gate_leaves_open() {
    for mode in all_modes() {
        let (l, real) = local_on(mode, false);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents.clone(), &host, real.gate.clone());
        let mut add = open_run(&l, l.add_config(), deps);
        let epoch_slot = to_claiming(&mut add, &l, &r);

        real.fs.set_external(TOTAL);
        real.gate.refresh();
        assert_ne!(real.state(), ThrottleState::Open, "{mode:?}");
        let err = add.check_space().expect_err("past the point of no return");
        assert!(matches!(err, AddError::AbortRefused), "{mode:?}: {err:?}");
        // Nothing was let go.
        assert!(
            matches!(phase_of(&intents), Phase::EpochPut { .. }),
            "{mode:?}: the EpochPut intent stands"
        );
        assert!(is_busy(&l.eng(&r.engine)), "{mode:?}: still held");
        assert_eq!(l.w.authority.fence(), FenceState::Claiming, "{mode:?}");
        assert!(add.authority().is_some(), "{mode:?}");
        assert_eq!(
            CommitStore::tip(&r.store).expect("tip"),
            Some(CommitSeq(epoch_slot)),
            "{mode:?}: the EPOCH is the tip"
        );

        // The add goes on, with the gate still not open, to the CONFIG.
        let config_slot = run_done(&mut add, &l, &r);
        assert_ne!(real.state(), ThrottleState::Open, "{mode:?}");
        assert_eq!(config_slot, epoch_slot + 1, "{mode:?}");
        let on_bucket = host
            .backend
            .volume_key(&paths::commit(CommitSeq(config_slot)))
            .ok()
            .and_then(|k| host.backend.get(&k, 1 << 24).ok());
        assert!(on_bucket.is_some(), "{mode:?}: the CONFIG is on the bucket");
        assert!(
            intents.load().expect("load").is_none(),
            "{mode:?}: the intent is cleared"
        );
        let f = add.finish().expect("done");
        stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
        l.pumped(|| f.authority.stop_renewer());
    }
}
