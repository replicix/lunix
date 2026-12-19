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
use lunix_iface::store::{CommitStore, PinKind, PinSource};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{
    AddError, BackendAdd, IntentStore, LiveSet, LiveSetSource, MemIntentStore, Phase, Progress,
};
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

/// Steps a session (on the pumped clock) until its first copy round ended.
fn first_round(add: &mut BackendAdd, l: &Local) -> Progress {
    for _ in 0..16 {
        let p = l.pumped(|| add.step()).expect("step");
        if matches!(p, Progress::Copied { .. } | Progress::CopyDone { .. }) {
            return p;
        }
    }
    panic!("no copy round ended");
}

/// The cuts of churn that drive the gate out of `Open` while the holds keep
/// what the collector would free (the reference of the next tests).
fn held_cuts(mode: CryptoMode) -> u64 {
    let (l, real) = local_on(mode, true);
    let mut r = l.open();
    for k in 0..3 {
        write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
    }
    let host = l.rig.host("a");
    let deps = l.add_deps(
        &r,
        Arc::new(MemIntentStore::new()),
        &host,
        real.gate.clone(),
    );
    let mut add = open_run(&l, l.add_config(), deps);
    first_round(&mut add, &l);
    churn_until_not_open(&mut r, &l, &real)
}

/// A live-set source that fills the disk when the round marks, once: the gate
/// leaves `Open` after the round's start check and before its first object.
/// (A round's objects go up on up to 32 workers at once, so "mid-round" is the
/// moment before they are taken; the test needs no timing.)
struct FillOnMark {
    inner: Arc<dyn LiveSetSource>,
    fs: Arc<lunix_space::SimFs>,
    gate: Arc<lunix_space::LunixSpace>,
    fired: std::sync::atomic::AtomicBool,
}

impl LiveSetSource for FillOnMark {
    fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
        let set = self.inner.live_set(with_pins)?;
        if !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.fs.set_external(TOTAL);
            self.gate.refresh();
        }
        Ok(set)
    }
}

/// Review 27 M-2 (a): the space rule is judged before every object of a
/// round, not only at its start. The gate leaves `Open` after the round's
/// start check (the first round carries the whole volume while the holds keep
/// what churn frees): no object is sent, the add ends typed and lets go.
#[test]
fn add_round_stops_when_the_real_gate_leaves_open_mid_round() {
    for mode in all_modes() {
        let (l, real) = local_on(mode, false);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let mut deps = l.add_deps(&r, intents.clone(), &host, real.gate.clone());
        let total = expected_keys(&deps).len();
        assert!(total >= 6, "{mode:?}: a round of several objects: {total}");
        deps.live = Arc::new(FillOnMark {
            inner: deps.live.clone(),
            fs: real.fs.clone(),
            gate: real.gate.clone(),
            fired: std::sync::atomic::AtomicBool::new(false),
        });
        let mut add = open_run(&l, l.add_config(), deps);
        let mut ended = None;
        for _ in 0..16 {
            match l.pumped(|| add.step()) {
                Ok(_) => {}
                Err(e) => {
                    ended = Some(e);
                    break;
                }
            }
        }
        let err = ended.expect("the round ends typed");
        assert!(
            matches!(err, AddError::SpaceNotOpen { .. }),
            "{mode:?}: {err:?}"
        );
        let sent = data_keys(&host.backend).len();
        assert_eq!(
            sent, 0,
            "{mode:?}: the round stopped at the gate ({total} objects)"
        );
        assert_eq!(phase_of(&intents), Phase::Aborted, "{mode:?}");
        assert!(!l.w.pins.has_holds(), "{mode:?}: the holds are released");
        assert!(
            add.authority().is_none(),
            "{mode:?}: the lease is given back"
        );
    }
}

/// Review 27 M-2 (b): a session that stops with an error before the flip does
/// not leave the copy's pins behind. After a `Store` error in a round the pins
/// are gone, and the churn that drives the gate out of `Open` while they hold
/// (the reference) leaves it open: the collector reclaims.
#[test]
fn add_error_before_the_flip_lets_the_collector_reclaim() {
    for mode in all_modes() {
        let cuts = held_cuts(mode);
        let (l, real) = local_on(mode, true);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let deps = l.add_deps(
            &r,
            Arc::new(MemIntentStore::new()),
            &host,
            real.gate.clone(),
        );
        // A round that uploads more than a byte is not the last one.
        let mut cfg = l.add_config();
        cfg.barrier_bytes = 1;
        let mut add = open_run(&l, cfg, deps);
        let p = first_round(&mut add, &l);
        assert!(matches!(p, Progress::Copied { .. }), "{mode:?}: {p:?}");
        assert!(l.w.pins.has_holds(), "{mode:?}: the window is held");
        // A new FULL, so the next round has an object to send; the bucket
        // refuses every PUT with a status no retry lifts.
        churn(&mut r, &l.v.clock, 1);
        host.handle.script(
            Select::Kind(OpKind::Put),
            "",
            Calls::Every,
            Fault::Status(403),
        );
        let err = l
            .pumped(|| add.step_with(&l.eng(&r.engine)))
            .expect_err("the round fails");
        assert!(matches!(err, AddError::Store(_)), "{mode:?}: {err:?}");
        assert!(
            !l.w.pins.has_holds(),
            "{mode:?}: the error let go of the pins"
        );
        assert!(
            l.w.pins
                .roots()
                .expect("roots")
                .iter()
                .all(|p| p.kind != PinKind::Unpublished),
            "{mode:?}"
        );
        // The same churn that left `Open` under the holds.
        for n in 2..=cuts {
            churn(&mut r, &l.v.clock, n);
            assert_eq!(
                real.state(),
                ThrottleState::Open,
                "{mode:?}: the collector reclaims (cut {n} of {cuts})"
            );
        }
        // The retry installs them again and the round goes on.
        host.handle.clear();
        assert!(matches!(
            l.pumped(|| add.step_with(&l.eng(&r.engine)))
                .expect("the retry"),
            Progress::Copied { .. } | Progress::CopyDone { .. }
        ));
        assert!(l.w.pins.has_holds(), "{mode:?}: the retry holds again");
    }
}

/// Review 27 M-2 (b): a session dropped before the flip, in the copy or in
/// the barrier, takes the copy's pins and its control hold with it.
#[test]
fn add_session_dropped_before_the_flip_lets_go_of_the_pins() {
    for in_barrier in [false, true] {
        let (l, real) = local_on(CryptoMode::Integrity, false);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let deps = l.add_deps(
            &r,
            Arc::new(MemIntentStore::new()),
            &host,
            real.gate.clone(),
        );
        let mut add = open_run(&l, l.add_config(), deps);
        first_round(&mut add, &l);
        if in_barrier {
            run_barrier(&mut add, &l.eng(&r.engine)).expect("5a");
            assert!(is_busy(&l.eng(&r.engine)), "the barrier holds");
        }
        assert!(l.w.pins.has_holds(), "barrier {in_barrier}: pins installed");
        drop(add);
        assert!(!l.w.pins.has_holds(), "barrier {in_barrier}: the pins went");
        assert!(!is_busy(&l.eng(&r.engine)), "barrier {in_barrier}: no hold");
    }
}

/// Review 27 S-5 (F-E1): the held figure is the difference of a mark taken
/// before the slide of the window and one taken after it, so it reads what the
/// holds kept of the last round's window. The first round reads 0 (inert
/// pins); after churn the next round's figure is non-zero, durable in the
/// intent.
#[test]
fn add_peak_held_bytes_is_non_zero_under_churn() {
    for mode in all_modes() {
        let (l, real) = local_on(mode, false);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents.clone(), &host, real.gate.clone());
        let mut cfg = l.add_config();
        cfg.barrier_bytes = 1;
        let mut add = open_run(&l, cfg, deps);
        let p = first_round(&mut add, &l);
        assert!(matches!(p, Progress::Copied { .. }), "{mode:?}: {p:?}");
        assert_eq!(
            add.status().peak_held_bytes,
            0,
            "{mode:?}: the first round: the holds were inert"
        );
        for n in 1..=3 {
            churn(&mut r, &l.v.clock, n);
        }
        let p = l
            .pumped(|| add.step_with(&l.eng(&r.engine)))
            .expect("round 2");
        assert!(
            matches!(p, Progress::Copied { round: 2, .. }),
            "{mode:?}: {p:?}"
        );
        let peak = add.status().peak_held_bytes;
        assert!(
            peak > 0,
            "{mode:?}: the holds kept bytes the window dropped"
        );
        assert_eq!(
            intents.load().expect("load").expect("intent").peak_held(),
            peak,
            "{mode:?}: durable"
        );
    }
}
