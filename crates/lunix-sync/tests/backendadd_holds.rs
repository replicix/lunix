//! M9 C7: the copy's holds. Level-triggered `Unpublished` roots for the local
//! FULLs of the window, a window that is durable before it moves and only
//! rises, the S-8 bound, the peak of held bytes, and the space rule that ends
//! an add whose holds would drive the ladder (S-10).

#[path = "../../lunix-engine/tests/async_common/mod.rs"]
mod async_common;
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

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_common::{collector, gc_cfg};
use backendadd_common::*;
use common::{lock, pattern};
use flip::Local;
use lunix_engine::CondemnOnCut;
use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, CryptoMode, ObjId};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::space::ThrottleState;
use lunix_iface::store::{CommitStore, PinKind, PinSource, SegmentStore};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_sync::backendadd::holds::{check_space, INERT};
use lunix_sync::backendadd::{
    AddError, BackendAdd, HeldPeak, HoldPins, Intent, IntentError, IntentStore, Mark,
    MemIntentStore, Phase, Progress,
};
use world::W;

fn seqs(p: &HoldPins) -> Vec<u64> {
    p.roots()
        .expect("roots")
        .into_iter()
        .map(|r| {
            assert_eq!(r.kind, PinKind::Unpublished);
            assert_eq!(r.name, r.commit_seq.to_string());
            assert_eq!(r.deadline, None);
            r.commit_seq.0
        })
        .collect()
}

fn holds_of(rig: &Rig, lo: u64) -> HoldPins {
    HoldPins::new(
        Arc::new(rig.dir.inner.clone()),
        rig.vol.crypto.meta().clone(),
        lo,
    )
}

/// One root per local FULL of the window; a control commit is never a root.
#[test]
fn holds_pin_the_full_commits_of_the_window_and_no_control_commit() {
    for mode in all_modes() {
        // 0 genesis FULL, 1..=3 FULLs, 4 EPOCH, 5 CONFIG (class B has them).
        let rig = Rig::with_chain(mode, |b| {
            b.fulls(3, 0);
            b.epoch(5);
            b.config(5);
        });
        assert_eq!(rig.dir.inner.tip().expect("tip"), Some(CommitSeq(5)));
        assert!(
            seqs(&holds_of(&rig, INERT)).is_empty(),
            "inert pins nothing"
        );
        assert_eq!(seqs(&holds_of(&rig, 0)), vec![0, 1, 2, 3], "{mode:?}");
        assert_eq!(seqs(&holds_of(&rig, 2)), vec![2, 3], "{mode:?}");
        assert!(
            seqs(&holds_of(&rig, 4)).is_empty(),
            "{mode:?}: controls only"
        );
    }
}

/// S-8: from the barrier on the window ends at the mark's tip.
#[test]
fn holds_are_bounded_above_by_the_barriers_tip() {
    let rig = Rig::new(CryptoMode::Encrypted, 4);
    let h = holds_of(&rig, 1);
    assert_eq!(seqs(&h), vec![1, 2, 3, 4]);
    h.bound_to(2);
    assert_eq!(
        seqs(&h),
        vec![1, 2],
        "a FULL cut after the mark is not pinned"
    );
}

/// Nothing is installed per commit: a FULL that appears after the holds were
/// built is a root the moment it exists.
#[test]
fn holds_are_level_triggered_a_new_full_is_covered_at_once() {
    let rig = Rig::with_chain_local(CryptoMode::Integrity, 2, |b| b.fulls(3, 0));
    let h = holds_of(&rig, 1);
    assert_eq!(seqs(&h), vec![1, 2]);
    CommitStore::put(&rig.dir.inner, CommitSeq(3), &rig.items[3].bytes).expect("a new FULL");
    assert_eq!(seqs(&h), vec![1, 2, 3]);
}

/// N-1 and D2: the first lowering comes from inert, every later move only
/// raises; the value is durable (the closure ran) before the memory moves.
#[test]
fn the_window_slides_up_never_down_and_is_durable_first() {
    let rig = Rig::new(CryptoMode::Encrypted, 4);
    let h = holds_of(&rig, INERT);
    assert_eq!(h.window_lo(), INERT);
    let moved = h
        .slide(2, |lo| {
            assert_eq!(lo, 2);
            assert_eq!(h.window_lo(), INERT, "the memory moves after the write");
            Ok(())
        })
        .expect("first lowering");
    assert!(moved);
    assert_eq!(h.window_lo(), 2);
    let called = AtomicBool::new(false);
    for to in [1, 2] {
        let moved = h
            .slide(to, |_| {
                called.store(true, Ordering::SeqCst);
                Ok(())
            })
            .expect("no-op");
        assert!(!moved, "{to}: a smaller or equal value is not a move");
    }
    assert!(!called.load(Ordering::SeqCst), "and nothing is written");
    assert!(h
        .slide(3, |lo| {
            assert_eq!(h.window_lo(), 2, "still the old value while it is written");
            assert_eq!(lo, 3);
            Ok(())
        })
        .expect("raise"));
    assert_eq!(h.window_lo(), 3);
    // A write that fails leaves the window where it was, for the raise and
    // for the lowering alike.
    let fail = |_| {
        Err(AddError::Intent(IntentError::Io(std::io::Error::other(
            "disk",
        ))))
    };
    assert!(h.slide(4, fail).is_err());
    assert_eq!(h.window_lo(), 3);
    let inert = holds_of(&rig, INERT);
    assert!(inert.slide(1, fail).is_err());
    assert_eq!(inert.window_lo(), INERT);
    assert_eq!(seqs(&inert), Vec::<u64>::new());
}

#[test]
fn the_peak_is_the_largest_difference_and_never_lowered() {
    let mut p = HeldPeak::default();
    assert_eq!(p.bytes(), 0);
    assert_eq!(p.record(10, 4), 6);
    assert_eq!(p.record(5, 5), 6);
    assert_eq!(p.record(3, 9), 6, "a mark without pins above the one with");
    assert_eq!(p.record(100, 1), 99);
    assert_eq!(HeldPeak::resume(7).record(1, 1), 7);
}

#[test]
fn the_space_rule_is_open_or_a_typed_refusal() {
    let space = open_space();
    check_space(&*space).expect("open");
    for state in [
        ThrottleState::Slowdown,
        ThrottleState::Stop,
        ThrottleState::Full,
    ] {
        space.set_throttle_state(state);
        assert!(
            matches!(check_space(&*space), Err(AddError::SpaceNotOpen { state: s }) if s == state)
        );
    }
}

// ------------------------------------------------- the session

fn epoch_put(tip_n: u64) -> Intent {
    let base = Intent::begun("s3-main", "s3://bucket/vol", false, [0; 32]).expect("intent");
    let mark = Mark::new(1, tip_n, [9; 32]).expect("mark");
    base.with_phase(Phase::EpochPut {
        mark,
        lease_epoch: 3,
    })
    .expect("phase")
}

/// An intent store that can be told to fail its writes.
struct Flaky {
    inner: MemIntentStore,
    fail: AtomicBool,
}

impl IntentStore for Flaky {
    fn load(&self) -> Result<Option<Intent>, IntentError> {
        self.inner.load()
    }
    fn store(&self, intent: &Intent) -> Result<(), IntentError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(IntentError::Io(std::io::Error::other("disk")));
        }
        self.inner.store(intent)
    }
    fn clear(&self) -> Result<(), IntentError> {
        self.inner.clear()
    }
}

fn phase_of(w: &W) -> Phase {
    w.local
        .intents
        .load()
        .expect("load")
        .expect("an intent")
        .phase()
}

#[test]
fn add_window_is_in_the_intent_before_the_holds_move() {
    let w = W::new(CryptoMode::Encrypted);
    let flaky = Arc::new(Flaky {
        inner: MemIntentStore::new(),
        fail: AtomicBool::new(false),
    });
    let mut deps = w.add_deps();
    deps.ports.intents = flaky.clone();
    let holds = deps.holds.clone();
    let mut add = BackendAdd::open(w.local.config(), deps).expect("open");
    add.preflight().expect("preflight");
    assert_eq!(holds.window_lo(), INERT);
    flaky.fail.store(true, Ordering::SeqCst);
    let err = add
        .slide_window(1)
        .expect_err("the record cannot be written");
    assert!(matches!(err, AddError::Intent(_)), "{err:?}");
    assert_eq!(holds.window_lo(), INERT, "the window did not move");
    assert_eq!(
        flaky.load().expect("load").expect("intent").phase(),
        Phase::Begun
    );
    // The session was not consumed: the same call succeeds once the disk is back.
    flaky.fail.store(false, Ordering::SeqCst);
    assert!(add.slide_window(1).expect("slides"));
    assert_eq!(holds.window_lo(), 1);
    assert_eq!(
        flaky.load().expect("load").expect("intent").phase(),
        Phase::Copying { window_lo: 1 }
    );
    assert!(!add.slide_window(1).expect("same value"));
    assert!(add.slide_window(2).expect("raise"));
    assert!(!add.slide_window(1).expect("never down"));
    assert_eq!(
        flaky.load().expect("load").expect("intent").phase(),
        Phase::Copying { window_lo: 2 }
    );
}

#[test]
fn add_records_the_peak_in_the_status_and_the_intent_and_a_restart_keeps_it() {
    let w = W::new(CryptoMode::Plain);
    let mut add = w.session();
    add.preflight().expect("preflight");
    assert_eq!(add.status().peak_held_bytes, 0);
    assert_eq!(add.record_held(10, 4).expect("record"), 6);
    assert_eq!(add.record_held(5, 5).expect("record"), 6);
    assert_eq!(add.status().peak_held_bytes, 6);
    assert_eq!(
        w.local
            .intents
            .load()
            .expect("load")
            .expect("intent")
            .peak_held(),
        6
    );
    let again = w.session();
    assert_eq!(
        again.status().peak_held_bytes,
        6,
        "a restart starts from it"
    );
}

/// S-10: when the gate leaves `Open` the add ends: `Aborted` is durable, the
/// pins are out of the volume's source, the lease is given back (a released
/// authority reads `Fenced`), and the session does nothing more.
#[test]
fn add_aborts_when_space_leaves_open() {
    for mode in all_modes() {
        let w = W::new(mode);
        let space = open_space();
        let mut deps = w.add_deps();
        deps.space = space.clone();
        let (pins, holds) = (deps.pins.clone(), deps.holds.clone());
        let mut add = BackendAdd::open(w.local.config(), deps).expect("open");
        assert!(pins.has_holds(), "the session installs the holds");
        while !matches!(add.step().expect("step"), Progress::Leased) {}
        add.slide_window(1).expect("first round");
        let authority = add.authority().expect("lease").clone();
        add.check_space().expect("open: nothing happens");
        assert_eq!(authority.fence(), FenceState::Claiming);

        space.set_throttle_state(ThrottleState::Stop);
        let err = w.pumped(|| add.check_space()).expect_err("not open");
        assert!(
            matches!(
                err,
                AddError::SpaceNotOpen {
                    state: ThrottleState::Stop
                }
            ),
            "{mode:?}: {err:?}"
        );
        assert_eq!(phase_of(&w), Phase::Aborted);
        assert!(!pins.has_holds(), "the pins are gone");
        assert!(pins.roots().expect("roots").is_empty());
        assert_eq!(
            holds.window_lo(),
            1,
            "the intent, not the memory, is the record"
        );
        assert_eq!(
            authority.fence(),
            FenceState::Fenced,
            "the lease is released"
        );
        assert!(add.authority().is_none());
        assert!(matches!(add.step(), Err(AddError::Aborted)));
        assert_eq!(
            add.status().phase,
            lunix_sync::backendadd::StatusPhase::Idle
        );
        // Again is harmless.
        add.abort().expect("idempotent");
    }
}

/// The point of no return: from `EpochPut` on nothing may be abandoned.
#[test]
fn abort_is_refused_from_epoch_put_on() {
    let w = W::new(CryptoMode::Encrypted);
    let intent = epoch_put(3);
    w.local.intents.store(&intent).expect("store");
    let mut add = w.session();
    assert!(matches!(add.abort(), Err(AddError::AbortRefused)));
    assert_eq!(phase_of(&w), intent.phase(), "the intent is untouched");
    let cfg = lunix_sync::backendadd::AddConfig::new("s3-main", "s3://bucket/vol", 1 << 20);
    let _ = cfg;
    // Before it, from any copy phase, an abort is allowed.
    for phase in [
        Phase::Begun,
        Phase::Copying { window_lo: 1 },
        Phase::Aborted,
    ] {
        let w = W::new(CryptoMode::Encrypted);
        let begun = Intent::begun("s3-main", "s3://bucket/vol", false, w.local.volume_hash())
            .expect("intent");
        w.local
            .intents
            .store(&begun.with_phase(phase).expect("phase"))
            .expect("store");
        let mut add = w.session();
        add.abort().expect("allowed");
        assert_eq!(phase_of(&w), Phase::Aborted);
    }
}

// ------------------------------------------------- the real engine

/// The engine's hold goes with the abort (before `EpochPut`).
#[test]
fn an_abort_releases_the_control_hold_of_the_engine() {
    let l = Local::new(CryptoMode::Integrity, 16, 2);
    let mut r = l.open();
    flip::write_and_cut(&mut r, 0, 4, 10);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let space = open_space();
    let deps = l.add_deps(&r, intents, &host, space.clone());
    let mut cfg = lunix_sync::backendadd::AddConfig::new("s3-main", "s3://bucket/vol", 1 << 20);
    cfg.ack_plain = true;
    let mut add = BackendAdd::open(cfg, deps).expect("open");
    add.adopt_hold(r.engine.hold().expect("hold"));
    assert!(r.engine.hold().is_err(), "held");
    space.set_throttle_state(ThrottleState::Full);
    assert!(add.check_space().is_err());
    let again = r.engine.hold().expect("released by the abort");
    drop(again);
    assert!(!add.status().held);
}

fn segments(r: &common::Running) -> BTreeSet<ObjId> {
    SegmentStore::list(&r.store)
        .expect("list")
        .iter()
        .map(|s| s.seg)
        .collect()
}

/// The segments the FULLs `from..` of the local store name.
fn named_from(r: &common::Running, codec: &dyn CommitCodec, from: u64) -> BTreeSet<ObjId> {
    let mut out = BTreeSet::new();
    for info in CommitStore::list(&r.store).expect("list") {
        if info.seq.0 < from {
            continue;
        }
        let bytes = CommitStore::get(&r.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            out.extend(f.new_segments.iter().copied());
        }
    }
    out
}

/// One FULL with the same four chunks rewritten, a grace later, one collector
/// step: the older segments die unless something pins them.
fn churn(r: &mut common::Running, clock: &lunix_iface::clock::ManualClock, n: u64) {
    for c in 0..4u64 {
        let d = pattern(1_000 * n + c, flip::CS as usize);
        assert!(r
            .write((c % 2) as usize, c * u64::from(flip::CS), &d, false)
            .is_ok());
    }
    clock.advance(Duration::from_secs(11));
    assert!(matches!(
        r.engine.commit_now(true).expect("cut"),
        lunix_engine::CommitOutcome::Committed { .. }
    ));
    r.engine.tick().expect("tick");
}

/// The real collector over a volume whose pin source is the switch wrapper:
/// with the holds in place every segment the FULLs of the window name stays
/// though the retained window moved on (two FULLs); without them it does not
/// (the control, so the check is not vacuous); dropping the holds lets the
/// collector reclaim what no root names.
#[test]
fn holds_keep_what_the_window_names_against_the_real_collector() {
    for held in [true, false] {
        let mut l = Local::new(CryptoMode::Encrypted, 16, 2);
        l.v.tweak_more = Some(Arc::new(|c| gc_cfg(c, CondemnOnCut::Off)));
        *lock(&l.v.collector) = Some(Box::new(collector()));
        let codec = l.codec();
        let clock = l.v.clock.clone();
        let mut r = l.open();
        churn(&mut r, &clock, 0);
        if held {
            l.holds().slide(1, |_| Ok(())).expect("the first round");
        }
        // What the FULLs of the window named, as each one was cut.
        let mut named = BTreeSet::new();
        for n in 1..=10 {
            churn(&mut r, &clock, n);
            named.extend(named_from(&r, codec.as_ref(), 1));
        }
        assert!(
            named.len() >= 10,
            "the FULLs name segments: {}",
            named.len()
        );
        let here = segments(&r);
        let kept = named.iter().filter(|s| here.contains(s)).count();
        if held {
            assert_eq!(kept, named.len(), "every named segment is pinned");
            assert!(!l.holds().roots().expect("roots").is_empty());
        } else {
            assert!(
                kept < named.len(),
                "without the holds the collector reclaims (the control)"
            );
            continue;
        }
        // The add is over: the holds leave the pin source, the collector frees.
        l.w.pins.drop_holds();
        let start = std::time::Instant::now();
        let mut n = 100;
        loop {
            n += 1;
            churn(&mut r, &clock, n);
            let here = segments(&r);
            if named.iter().all(|s| !here.contains(s)) {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60) && n < 160,
                "the segments were never reclaimed"
            );
        }
    }
}

struct NoLocalPins;

impl PinSource for NoLocalPins {
    fn roots(&self) -> lunix_iface::Result<Vec<lunix_iface::store::PinRoot>> {
        Ok(Vec::new())
    }
}

/// M17 c8 F1, F3: the collector's "an add executes" signal is live. Holds built
/// from an intent (a parked or resumed session, a restart) say nothing; the
/// guard says it for as long as it lives and ends on a drop, also on a panic;
/// the generation moves after every change of the roots (the window slides, the
/// barrier bounds it and lifts the bound) and not without one; and the
/// switch the collector reads answers the installed holds' signal, nothing once
/// they are dropped.
/// Mutations: `ExecGuard::drop` not clearing the flag (the drop and panic
/// assertions fail); `slide`, `bound_to` or `unbound` not moving the
/// generation (the matching `assert_ne!` fails); `SwitchPins` not delegating
/// (the switch assertions fail).
#[test]
fn the_exec_signal_is_live_under_its_guard_and_the_generation_follows_the_roots() {
    let rig = Rig::new(CryptoMode::Encrypted, 4);
    let h = Arc::new(holds_of(&rig, 1));
    assert!(!seqs(&h).is_empty(), "state exists: the rebuilt holds pin");
    assert_eq!(h.add_generation(), None, "rebuilt holds are not executing");
    let switch = lunix_sync::backendadd::SwitchPins::new(Arc::new(NoLocalPins));
    switch.set_holds(h.clone());
    assert_eq!(switch.add_generation(), None);
    {
        let _guard = h.exec_guard();
        let g0 = h.add_generation().expect("executing under the guard");
        assert_eq!(switch.add_generation(), Some(g0), "the switch answers it");
        assert!(h.slide(2, |_| Ok(())).expect("slide"));
        let g1 = h.add_generation().expect("executing");
        assert_ne!(g1, g0, "a slide moves the generation");
        assert!(!h.slide(2, |_| Ok(())).expect("no move"));
        assert_eq!(h.add_generation(), Some(g1), "no change, no move");
        h.bound_to(3);
        let g2 = h.add_generation().expect("executing");
        assert_ne!(g2, g1, "the bound moves the generation");
        h.unbound();
        assert_ne!(h.add_generation(), Some(g2), "so does lifting it");
        switch.drop_holds();
        assert_eq!(switch.add_generation(), None, "dropped holds keep nothing");
        switch.set_holds(h.clone());
        assert!(switch.add_generation().is_some());
    }
    assert_eq!(h.add_generation(), None, "the guard's drop ends the signal");
    assert_eq!(switch.add_generation(), None);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = h.exec_guard();
        assert!(h.add_generation().is_some());
        panic!("a hook point panics");
    }));
    assert!(panicked.is_err(), "state exists: the panic happened");
    assert_eq!(h.add_generation(), None, "a panic ends the signal");
}
