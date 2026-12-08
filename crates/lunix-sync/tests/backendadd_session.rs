//! M9: the session. An error never consumes it, the authority handed to the
//! flip is never replaced, and a drop past the point of no return leaks the
//! control hold.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;
#[path = "backendadd_common/world.rs"]
mod world;

use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use flip::Local;
use lunix_engine::CommitOutcome;
use lunix_format::CryptoMode;
use lunix_iface::space::ThrottleState;
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_sync::backendadd::{
    AddError, BackendAdd, Intent, IntentStore, Mark, MemIntentStore, Phase, Progress,
};
use world::{Leased, W};

/// An error of a step leaves the session as it was: the same session retries
/// the same step and goes on.
#[test]
fn add_error_never_consumes_the_session() {
    let w = W::new(CryptoMode::Encrypted);
    let space = open_space();
    space.set_throttle_state(ThrottleState::Slowdown);
    let mut deps = w.add_deps();
    deps.space = space.clone();
    let mut add = BackendAdd::open(w.local.config(), deps).expect("open");
    let err = add.step().expect_err("the gate is not open");
    assert!(matches!(err, AddError::SpaceNotOpen { .. }), "{err:?}");
    assert!(add.preflight_result().is_none());
    assert!(add.authority().is_none());
    space.set_throttle_state(ThrottleState::Open);
    assert_eq!(
        add.step().expect("the same session retries"),
        Progress::Preflighted { resumed: false }
    );
    assert_eq!(add.step().expect("bucket"), Progress::BucketReady);
    // A kill at the lease point: the lease is the session's already, and a
    // retry does not acquire again.
    w.local.points.kill_at("backendadd.after_lease", 1);
    let err = add.step().expect_err("killed");
    assert!(matches!(err, AddError::Point(_)), "{err:?}");
    let epoch = add.authority().expect("the lease is held").epoch();
    assert_eq!(add.step().expect("retry"), Progress::Leased);
    assert_eq!(add.authority().expect("lease").epoch(), epoch);
    assert_eq!(w.local.points.count("backendadd.after_lease"), 1);
    w.stop(&Leased { add });
}

/// `reacquire_if_fenced` is a typed error once the authority is handed to the
/// flip, even when the authority is fenced: the holder is consumed by the
/// hand-off, so there is nothing left that could replace it.
#[test]
fn reacquire_after_arming_is_a_typed_error() {
    let w = W::new(CryptoMode::Integrity);
    let mut h = w.acquire().expect("lease");
    assert!(!h.add.is_armed());
    let a = h.add.arm_authority().expect("hand-off");
    assert!(h.add.is_armed());
    // Idempotent: a retried flip step gets the same authority.
    let again = h.add.arm_authority().expect("again");
    assert_eq!(a.epoch(), again.epoch());
    // Fence it: no renewer, validity and grace pass.
    w.stop(&h);
    w.lr.clock.advance(Duration::from_secs(111));
    assert_eq!(a.fence(), FenceState::Fenced);
    let err = h.add.reacquire_if_fenced().expect_err("armed");
    assert!(matches!(err, AddError::ReacquireAfterArming), "{err:?}");
    assert_eq!(h.add.reacquires(), 0);
    // Not leased: a typed error too, never a panic.
    let mut s = w.session();
    assert!(matches!(s.reacquire_if_fenced(), Err(AddError::NotLeased)));
    assert!(matches!(s.arm_authority(), Err(AddError::NotLeased)));
}

fn epoch_put_intent(tip_n: u64) -> Intent {
    let base = Intent::begun("s3-main", "s3://bucket/vol", false, [0; 32]).expect("intent");
    let mark = Mark::new(1, tip_n, [9; 32]).expect("mark");
    base.with_phase(Phase::EpochPut {
        mark,
        lease_epoch: 3,
    })
    .expect("phase")
}

/// M-3: a session dropped from `EpochPut` on never releases the control hold
/// (a late EPOCH may still land at the slot; no FULL may take it); before
/// `EpochPut` a drop releases it.
#[test]
fn add_session_drop_past_epoch_put_leaks_the_hold() {
    for (phase_past, mode) in [true, false]
        .into_iter()
        .flat_map(|p| all_modes().into_iter().map(move |m| (p, m)))
    {
        let l = Local::new(mode, 16, 2);
        let mut r = l.open();
        flip::write_and_cut(&mut r, 0, 4, 10);
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let intent = if phase_past {
            epoch_put_intent(1)
        } else {
            Intent::begun("s3-main", "s3://bucket/vol", false, [0; 32]).expect("intent")
        };
        intents.store(&intent).expect("store");
        let deps = l.add_deps(&r, intents, &host, open_space());
        let mut cfg = lunix_sync::backendadd::AddConfig::new("s3-main", "s3://bucket/vol", 1 << 20);
        cfg.ack_plain = true;
        let mut add = BackendAdd::open(cfg, deps).expect("open");
        add.adopt_hold(r.engine.hold().expect("hold"));
        assert!(add.status().held);
        assert!(matches!(r.engine.hold(), Err(e) if e.kind() == lunix_iface::ErrorKind::Busy));
        drop(add);
        if phase_past {
            assert!(
                matches!(r.engine.hold(), Err(e) if e.kind() == lunix_iface::ErrorKind::Busy),
                "{mode:?}: the hold is leaked, not released"
            );
            assert_eq!(
                r.engine.commit_now(true).expect("held"),
                CommitOutcome::Held,
                "{mode:?}: nothing cuts"
            );
        } else {
            let again = r.engine.hold().expect("released by the drop");
            drop(again);
            assert!(matches!(
                r.engine.commit_now(true).expect("cut"),
                CommitOutcome::Committed { .. }
            ));
        }
        // The engine owns the leaked guard until the process ends; the test
        // stops the engine (the process end of the test).
        let _ = r.stop();
    }
}
