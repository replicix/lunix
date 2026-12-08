//! M9 C6 (S-3, S-2): the one-way wrappers the stack opens every local volume
//! with, and what the engine does while the lease reads `Claiming` before the
//! flip. The engine is the real one (the bench of `lunix-engine/tests`).

mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
mod lease_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use lunix_engine::CommitOutcome;
use lunix_format::{CommitSeq, CryptoMode, Epoch, WriteSeq};
use lunix_iface::block::IoOp;
use lunix_iface::space::{PressureLevel, SpacePressure};
use lunix_iface::store::{PinKind, PinRoot, PinSource};
use lunix_iface::sync::{AuthorityState, CommitObserver, CommitPublished, FenceState};
use lunix_sync::backendadd::{
    EngineAdmitted, SwitchAuthority, SwitchError, SwitchObserver, SwitchPins, SwitchPressure,
};
use lunix_sync::lease::{AcquireMode, Authority, LeaseConfig};
use lunix_sync::publish::AdmittedBytes;
use lunix_testkit::JournalMode;

const CS: u32 = 16 << 10;

fn store_tip(store: &lunix_testkit::MemStore) -> CommitSeq {
    lunix_iface::store::CommitStore::tip(store)
        .expect("tip")
        .expect("a commit")
}

/// Counts the reads of the epoch (every other call is forwarded).
struct CountEpoch {
    inner: Arc<dyn AuthorityState>,
    reads: AtomicU64,
}

impl CountEpoch {
    fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }
}

impl AuthorityState for CountEpoch {
    fn epoch(&self) -> Epoch {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.epoch()
    }
    fn fence(&self) -> FenceState {
        self.inner.fence()
    }
    fn valid_until(&self) -> Option<Duration> {
        self.inner.valid_until()
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        self.inner.authority_tip()
    }
    fn published_cut_seq(&self) -> Option<WriteSeq> {
        self.inner.published_cut_seq()
    }
}

fn held(c: &mut lunix_engine::EngineConfig) {
    c.start_held = true;
}

/// S-2: a held class A open reads `Claiming` at epoch 0. Every path the engine
/// runs in `Claiming` must decide from the fence alone: if one read the epoch
/// it would see 0 and behave as a local volume (floor at commit, a FULL of
/// epoch 0 cut over the lease that is about to start).
#[test]
fn held_open_class_a_parks_writes_without_epoch() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Immediate);
    v.store_floor = true;
    let mut r = v.open().map_err(|e| e.0).expect("a local volume opens");
    let d = pattern(1, CS as usize);
    assert!(r.write(0, 0, &d, true).is_ok());
    assert!(matches!(
        r.engine.commit_now(true).expect("a local cut"),
        CommitOutcome::Committed { .. }
    ));
    v.absorb(r.stop(), 1);

    let auth = Arc::new(CountEpoch {
        inner: Arc::new(SwitchAuthority::held_open()),
        reads: AtomicU64::new(0),
    });
    v.authority = auth.clone();
    v.tweak = held;
    v.no_auto_epoch = true;
    let mut r = v.open().map_err(|e| e.0).expect("a held open");
    let hold = r.engine.take_initial_hold().expect("the open is held");
    let after_open = auth.reads();
    assert!(
        after_open > 0,
        "the open reads the epoch: the counter works"
    );
    let tip_before = store_tip(&r.store);

    // Held: nothing cuts, whatever the fence is.
    assert_eq!(
        r.engine.commit_now(true).expect("held"),
        CommitOutcome::Held
    );
    // A write parks: not completed, not failed.
    let t = r.submit(
        1,
        IoOp::Write,
        true,
        u64::from(CS),
        CS,
        &pattern(2, CS as usize),
    );
    for _ in 0..50 {
        r.pump();
        std::thread::yield_now();
    }
    assert!(!r.is_done(t), "a write under Claiming parks");
    // The hold gone, `Claiming` alone keeps the cut out.
    drop(hold);
    assert_eq!(
        r.engine.commit_now(true).expect("claiming"),
        CommitOutcome::Claiming
    );
    let _ = r.engine.tick();
    r.engine.background_tick();
    let _ = r.engine.async_status();
    assert!(!r.is_done(t), "still parked");
    assert_eq!(store_tip(&r.store), tip_before, "no commit was cut");
    assert_eq!(
        auth.reads(),
        after_open,
        "a Claiming path read the epoch (it would read 0 here): stop and report"
    );
    // The read side is untouched.
    let (st, data) = r.read(0, 0, CS);
    assert!(st.is_ok());
    assert_eq!(data, d);
}

// ------------------------------------------------- the wrappers

fn real_authority() -> (lease_common::Rig, Authority) {
    let lr = lease_common::Rig::new(CryptoMode::Encrypted);
    let host = lr.host("a");
    let cfg = LeaseConfig {
        ttl: Duration::from_secs(10_000),
        renew: Duration::from_secs(3_000),
        skew_allowance: Duration::from_secs(10),
        fence_grace: Duration::from_secs(30),
    };
    let auth = lr
        .acquirer_on(&host, cfg, lr.clock.clone())
        .acquire(
            lease_common::floor(0, 0),
            AcquireMode::Normal,
            host.own.clone(),
            &host.audit,
        )
        .expect("acquire");
    (lr, auth)
}

#[test]
fn switch_authority_unarmed_is_a_local_volume() {
    let s = SwitchAuthority::new();
    assert_eq!(s.epoch(), Epoch(0));
    assert_eq!(s.fence(), FenceState::Live);
    assert_eq!(s.valid_until(), None);
    assert_eq!(s.authority_tip(), None);
    assert_eq!(s.published_cut_seq(), None);
    assert!(!s.is_armed());
}

#[test]
fn switch_authority_held_open_reads_claiming_at_epoch_zero() {
    let s = SwitchAuthority::held_open();
    assert_eq!(s.epoch(), Epoch(0));
    assert_eq!(s.fence(), FenceState::Claiming);
    assert!(!s.fence().admits_writes());
}

#[test]
fn switch_authority_arm_forwards_and_never_goes_back() {
    let (_lr, auth) = real_authority();
    let s = SwitchAuthority::held_open();
    s.arm(&auth).expect("arm");
    assert!(s.is_armed());
    assert_eq!(s.epoch(), auth.epoch());
    assert_ne!(s.epoch(), Epoch(0));
    assert_eq!(s.fence(), auth.fence());
    assert_eq!(s.valid_until(), auth.valid_until());
    // N-2: the same authority arms again (a retried step).
    s.arm(&auth.clone()).expect("idempotent");
    // Another one never replaces it.
    let (_lr2, other) = real_authority();
    assert_eq!(s.arm(&other), Err(SwitchError::AlreadyArmed));
    assert_eq!(s.epoch(), auth.epoch());
    // A released authority reads `Fenced` through the switch (R-3): the
    // wrapper has no way back to the local state.
    let _ = auth.release();
    assert_eq!(s.fence(), FenceState::Fenced);
    assert_ne!(s.epoch(), Epoch(0));
}

/// The flip arms the authority last: before the pins, the pressure and the
/// observer are armed, `arm_last` is refused and arms nothing.
#[test]
fn switch_authority_arm_last_needs_the_other_three_armed() {
    use lunix_iface::space::NoPressure;
    use lunix_iface::store::PinUnion;
    let (_lr, auth) = real_authority();
    let s = SwitchAuthority::new();
    let pins = SwitchPins::new(Arc::new(PinUnion::default()));
    let pressure = SwitchPressure::new();
    let observer = SwitchObserver::new();
    let refused =
        |s: &SwitchAuthority, pins: &SwitchPins, pr: &SwitchPressure, ob: &SwitchObserver| {
            assert_eq!(s.arm_last(&auth, pins, pr, ob), Err(SwitchError::NotLast));
            assert!(!s.is_armed(), "a refused arm arms nothing");
            assert_eq!(s.fence(), FenceState::Live);
        };
    refused(&s, &pins, &pressure, &observer);
    pins.arm(Arc::new(PinUnion::default())).expect("pins");
    refused(&s, &pins, &pressure, &observer);
    pressure.arm(Arc::new(NoPressure)).expect("pressure");
    refused(&s, &pins, &pressure, &observer);
    observer
        .arm(Arc::new(Tell(Mutex::new(Vec::new()))))
        .expect("observer");
    s.arm_last(&auth, &pins, &pressure, &observer)
        .expect("all three armed");
    assert!(s.is_armed());
    // Idempotent for the same authority (N-2).
    s.arm_last(&auth, &pins, &pressure, &observer)
        .expect("again");
}

struct Tell(Mutex<Vec<CommitSeq>>);

impl CommitObserver for Tell {
    fn committed(&self, info: &CommitPublished) {
        self.0.lock().expect("lock").push(info.commit_seq);
    }
}

fn published(seq: u64) -> CommitPublished {
    CommitPublished {
        commit_seq: CommitSeq(seq),
        cut_seq: WriteSeq(seq),
        epoch: Epoch(1),
        created_at: lunix_format::TimeMs(0),
        new_segments: Vec::new(),
        map_packs: Vec::new(),
        index_runs: Vec::new(),
        commit_bytes: 1,
        object_bytes: 1,
        bytes_admitted: 0,
    }
}

#[test]
fn switch_observer_ignores_until_armed_then_forwards() {
    let o = SwitchObserver::new();
    let t = Arc::new(Tell(Mutex::new(Vec::new())));
    o.committed(&published(1));
    o.arm(t.clone()).expect("arm");
    o.arm(t.clone()).expect("idempotent");
    o.committed(&published(2));
    assert_eq!(*t.0.lock().expect("lock"), vec![CommitSeq(2)]);
    let other = Arc::new(Tell(Mutex::new(Vec::new())));
    assert_eq!(o.arm(other), Err(SwitchError::AlreadyArmed));
}

struct Capped;

impl SpacePressure for Capped {
    fn unsynced_bytes(&self) -> u64 {
        90
    }
    fn unsynced_max(&self) -> u64 {
        100
    }
    fn drain_rate(&self) -> Option<u64> {
        Some(7)
    }
}

#[test]
fn switch_pressure_is_uncapped_until_armed() {
    let p = SwitchPressure::new();
    assert_eq!(p.unsynced_max(), 0);
    assert_eq!(p.level(), PressureLevel::Clear);
    let c = Arc::new(Capped);
    p.arm(c.clone()).expect("arm");
    p.arm(c).expect("idempotent");
    assert_eq!(p.unsynced_max(), 100);
    assert_eq!(p.unsynced_bytes(), 90);
    assert_eq!(p.drain_rate(), Some(7));
    assert_eq!(p.level(), PressureLevel::Paced);
    assert_eq!(p.arm(Arc::new(Capped)), Err(SwitchError::AlreadyArmed));
}

struct Roots(Result<Vec<u64>, ()>);

impl PinSource for Roots {
    fn roots(&self) -> lunix_iface::Result<Vec<PinRoot>> {
        match &self.0 {
            Ok(v) => Ok(v
                .iter()
                .map(|&s| PinRoot {
                    kind: PinKind::Unpublished,
                    name: s.to_string(),
                    commit_seq: CommitSeq(s),
                    deadline: None,
                })
                .collect()),
            Err(()) => Err(lunix_iface::Error::Closed),
        }
    }
}

fn seqs(p: &SwitchPins) -> Vec<u64> {
    let mut v: Vec<u64> = p
        .roots()
        .expect("roots")
        .into_iter()
        .map(|r| r.commit_seq.0)
        .collect();
    v.sort_unstable();
    v
}

#[test]
fn switch_pins_unite_local_holds_and_the_armed_source() {
    let p = SwitchPins::new(Arc::new(Roots(Ok(vec![1]))));
    assert_eq!(seqs(&p), vec![1]);
    p.set_holds(Arc::new(Roots(Ok(vec![2, 3]))));
    assert_eq!(seqs(&p), vec![1, 2, 3]);
    let publisher = Arc::new(Roots(Ok(vec![9])));
    p.arm(publisher.clone()).expect("arm");
    p.arm(publisher).expect("idempotent");
    assert_eq!(seqs(&p), vec![1, 2, 3, 9]);
    // The holds end with the add; the publisher's stay.
    p.drop_holds();
    assert!(!p.has_holds());
    assert_eq!(seqs(&p), vec![1, 9]);
    assert_eq!(
        p.arm(Arc::new(Roots(Ok(vec![])))),
        Err(SwitchError::AlreadyArmed)
    );
}

#[test]
fn switch_pins_never_skip_an_unreadable_source() {
    let p = SwitchPins::new(Arc::new(Roots(Ok(vec![1]))));
    p.set_holds(Arc::new(Roots(Err(()))));
    assert!(p.roots().is_err());
    let q = SwitchPins::new(Arc::new(Roots(Ok(vec![1]))));
    q.arm(Arc::new(Roots(Err(())))).expect("arm");
    assert!(q.roots().is_err());
    let r = SwitchPins::new(Arc::new(Roots(Err(()))));
    assert!(r.roots().is_err());
}

#[test]
fn engine_admitted_reads_zero_until_bound_and_binds_once() {
    let a = EngineAdmitted::new();
    assert_eq!(a.admitted(), 0);
    let n = Arc::new(AtomicU64::new(5));
    let n2 = n.clone();
    a.bind(Arc::new(move || n2.load(Ordering::SeqCst)))
        .expect("bind");
    assert_eq!(a.admitted(), 5);
    n.store(9, Ordering::SeqCst);
    assert_eq!(a.admitted(), 9);
    assert_eq!(
        a.bind(Arc::new(|| 1)),
        Err(SwitchError::AlreadyArmed),
        "the first binding wins"
    );
}

#[test]
fn engine_admitted_baseline_reads_admitted_first_and_never_underflows() {
    let order = Mutex::new(Vec::new());
    let b = EngineAdmitted::baseline(
        || {
            order.lock().expect("lock").push("admitted");
            100
        },
        || {
            order.lock().expect("lock").push("charged");
            30
        },
    );
    assert_eq!(b, 70);
    assert_eq!(*order.lock().expect("lock"), vec!["admitted", "charged"]);
    assert_eq!(EngineAdmitted::baseline(|| 10, || 30), 0);
}
