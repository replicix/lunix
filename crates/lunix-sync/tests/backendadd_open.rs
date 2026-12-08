//! M9: what an open does with the intent it finds, on the real engine. The
//! plan (`open_plan`, pure over the record and the chain) says which opens are
//! held; the engine's `take_initial_hold` must agree: `Some` exactly for
//! `EpochPut` and `ConfigPut` (S-3), `None` for every other phase, and a held
//! open parks writes and cuts nothing until the hold is dropped.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use backendadd_common::*;
use flip::*;
use lunix_engine::CommitOutcome;
use lunix_format::CryptoMode;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_sync::backendadd::{open_plan, ChainFacts, HeldClass, Intent, Mark, OpenPlan, Phase};
use lunix_sync::lease::AcquireMode;
use lunix_testkit::MemStore;

const ID: &str = "b1";

/// The stopped volume: three FULLs at epoch 0, as a local volume is.
fn stopped(mode: CryptoMode) -> Local {
    let (mut l, r) = Local::with_data(mode);
    l.v.absorb(r.stop(), 1);
    l
}

struct Facts {
    plan_of: Box<dyn Fn(&Intent) -> OpenPlan>,
    tip: u64,
    tip_hash: [u8; 32],
}

fn facts(l: &Local) -> Facts {
    let store = MemStore::from_image(&l.v.store);
    let floor = VolumeDir::rollback_floor(&store).expect("floor");
    let codec = l.codec();
    let chain = ChainFacts::scan(&store, &*codec, floor)
        .expect("scan")
        .expect("a chain");
    let vh = *blake3::hash(&VolumeDir::volume_bytes(&store).expect("descriptor")).as_bytes();
    let (tip, tip_hash) = (chain.tip_seq.0, chain.tip_hash);
    Facts {
        plan_of: Box::new(move |i| open_plan(&vh, Some(i), &chain).expect("a plan")),
        tip,
        tip_hash,
    }
}

fn intent(l: &Local, phase: Phase) -> Intent {
    let store = MemStore::from_image(&l.v.store);
    let vh = *blake3::hash(&VolumeDir::volume_bytes(&store).expect("descriptor")).as_bytes();
    Intent::begun(ID, "s3://bucket/vol", false, vh)
        .expect("intent")
        .with_phase(phase)
        .expect("phase")
}

/// A real authority at an epoch above `chain_epoch` (the lease of a restart).
fn lease(l: &Local, chain_epoch: u64) -> lunix_sync::lease::Authority {
    let host = l.rig.host("a");
    l.rig
        .acquirer_on(&host, l.lease_config(), l.rig.clock.clone())
        .acquire(
            lease_common::floor(chain_epoch, 0),
            AcquireMode::Normal,
            host.own.clone(),
            &host.audit,
        )
        .expect("acquire")
}

/// Not held: the plan says so and the engine has no initial hold.
fn open_unheld(mode: CryptoMode, phase: impl Fn(&Facts) -> Phase, want: OpenPlan) {
    let mut l = stopped(mode);
    let f = facts(&l);
    let i = intent(&l, phase(&f));
    let plan = (f.plan_of)(&i);
    assert_eq!(plan, want, "{mode:?} {:?}", i.phase());
    assert!(!plan.start_held());
    l.rewire(false);
    let mut r = l.open();
    assert!(
        r.engine.take_initial_hold().is_none(),
        "{mode:?} {:?}: an unheld open takes no hold",
        i.phase()
    );
    // Writes and cuts go on.
    assert!(r
        .write(0, 0, &common::pattern(9, CS as usize), true)
        .is_ok());
    assert!(matches!(
        r.engine.commit_now(true).expect("cut"),
        CommitOutcome::Committed { .. }
    ));
}

#[test]
fn add_intent_open_holds_until_slot_read() {
    for mode in all_modes() {
        let mark = |f: &Facts| Mark::new(1, f.tip, f.tip_hash).expect("mark");
        // The phases a restart runs as `Copying` (S-3): not held.
        open_unheld(
            mode,
            |_| Phase::Begun,
            OpenPlan::Unheld {
                window_lo: u64::MAX,
            },
        );
        open_unheld(
            mode,
            |_| Phase::Copying { window_lo: 1 },
            OpenPlan::Unheld { window_lo: 1 },
        );
        open_unheld(
            mode,
            |f| Phase::Barrier(mark(f)),
            OpenPlan::Unheld { window_lo: 1 },
        );
        open_unheld(
            mode,
            |_| Phase::Aborted,
            OpenPlan::Unheld {
                window_lo: u64::MAX,
            },
        );

        // `EpochPut`, class A: the chain is local still. The open is held, the
        // lease reads `Claiming` at epoch 0: a write parks, nothing cuts.
        let mut l = stopped(mode);
        let f = facts(&l);
        let m = mark(&f);
        let i = intent(
            &l,
            Phase::EpochPut {
                mark: m,
                lease_epoch: 1,
            },
        );
        let plan = (f.plan_of)(&i);
        assert_eq!(
            plan,
            OpenPlan::Held {
                class: HeldClass::A,
                mark: m,
                lease_epoch: 1
            }
        );
        assert!(plan.start_held());
        l.rewire(true);
        let mut r = l.open();
        let hold = r
            .engine
            .take_initial_hold()
            .unwrap_or_else(|| panic!("{mode:?}: class A opens held"));
        assert!(r.engine.take_initial_hold().is_none(), "taken once");
        assert!(r.engine.hold().is_err(), "the hold is the only one");
        assert_eq!(
            r.engine.commit_now(true).expect("held"),
            CommitOutcome::Held
        );
        assert_eq!(l.w.authority.fence(), FenceState::Claiming);
        let t = r.submit(
            0,
            lunix_iface::block::IoOp::Write,
            true,
            0,
            CS,
            &common::pattern(3, CS as usize),
        );
        for _ in 0..50 {
            r.pump();
        }
        assert!(!r.is_done(t), "a write parks while the slot is unread");
        // The slot read, the hold goes; `Claiming` alone still keeps cuts out.
        drop(hold);
        assert_eq!(
            r.engine.commit_now(true).expect("claiming"),
            CommitOutcome::Claiming
        );
        let _ = r.stop();

        // `ConfigPut`, class B: an EPOCH of the dead tenure is the local tip.
        // The lease is won again at a higher epoch and armed at open.
        let mut l = stopped(mode);
        let f = facts(&l);
        let m = mark(&f);
        l.v.put_control(false, 1);
        let f2 = facts(&l);
        let i = intent(
            &l,
            Phase::ConfigPut {
                mark: m,
                lease_epoch: 1,
                config_slot: f2.tip + 1,
            },
        );
        let plan = (f2.plan_of)(&i);
        assert_eq!(
            plan,
            OpenPlan::Held {
                class: HeldClass::B,
                mark: m,
                lease_epoch: 1
            },
            "{mode:?}"
        );
        let auth = lease(&l, 1);
        assert_eq!(auth.epoch().0, 2);
        l.rewire(false);
        l.w.authority.arm(&auth).expect("armed at open");
        l.v.tweak = held_tweak;
        let r = l.open();
        let hold = r
            .engine
            .take_initial_hold()
            .unwrap_or_else(|| panic!("{mode:?}: class B opens held"));
        assert_eq!(
            r.engine.commit_now(true).expect("held"),
            CommitOutcome::Held
        );
        drop(hold);
        let _ = r.stop();
        l.pumped(|| auth.stop_renewer());

        // `Finishing`, class C: a local CONFIG names the backend. The attach
        // path takes over; this open is not held.
        let mut l = stopped(mode);
        let f = facts(&l);
        let m = mark(&f);
        l.v.put_control(false, 1);
        l.v.put_control_with(true, 1, true);
        let f3 = facts(&l);
        let i = intent(
            &l,
            Phase::Finishing {
                mark: m,
                lease_epoch: 1,
                config_slot: f3.tip,
            },
        );
        let plan = (f3.plan_of)(&i);
        assert_eq!(plan, OpenPlan::Finish, "{mode:?}");
        assert!(!plan.start_held());
        let auth = lease(&l, 1);
        l.rewire(false);
        l.w.authority.arm(&auth).expect("armed at open");
        let r = l.open();
        assert!(r.engine.take_initial_hold().is_none(), "{mode:?}: class C");
        let _ = r.stop();
        l.pumped(|| auth.stop_renewer());
    }
}

/// An intent that no chain fits is refused, never guessed (N-5): a held phase
/// over a chain of the wrong tip opens nothing.
#[test]
fn an_intent_the_chain_does_not_fit_is_refused_not_guessed() {
    let l = stopped(CryptoMode::Encrypted);
    let f = facts(&l);
    let m = Mark::new(1, f.tip + 5, [1; 32]).expect("mark");
    let i = intent(
        &l,
        Phase::EpochPut {
            mark: m,
            lease_epoch: 1,
        },
    );
    let store = MemStore::from_image(&l.v.store);
    let chain = ChainFacts::scan(&store, &*l.codec(), None)
        .expect("scan")
        .expect("chain");
    let vh = *i.volume_hash();
    assert!(open_plan(&vh, Some(&i), &chain).is_err());
    let _ = CommitStore::tip(&store);
}
