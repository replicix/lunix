//! Plan 02 M8 item 7, the gate half (G2; Fable review M-5, S-6): the unsynced
//! source `SpaceGate::set_pressure` registers. At `B_max` a journal
//! reservation waits with no deadline and never fails; from 3/4 of it the
//! source is a third pace input; a stall that ends restarts the wait clock of
//! what it held; holes wait only for the stall. Manual clock, no timer thread
//! unless the test says so.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::local::OnFull;
use lunix_iface::clock::{Clock, ManualClock, SystemClock};
use lunix_iface::contract::wait_until;
use lunix_iface::space::{
    ReserveClass, ReserveOutcome, SpaceEvents, SpaceGate, SpaceKind, SpacePressure, ThrottleState,
    Waiter, WaiterState,
};
use lunix_space::{LunixSpace, SpaceConfig, ThrottleConfig};

use common::{clock, config, gate_cfg, settings};

const K: SpaceKind = SpaceKind::JournalReserved;
const SEG: SpaceKind = SpaceKind::Segments;
const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// `B_max` of the fake source.
const CAP: u64 = 100 * MIB;
const FULL_TIMEOUT: Duration = Duration::from_secs(60);

/// A source whose figures the test sets.
struct Src {
    unsynced: AtomicU64,
    max: u64,
    drain: AtomicU64,
}

impl Src {
    fn new(unsynced: u64) -> Arc<Self> {
        Arc::new(Self {
            unsynced: AtomicU64::new(unsynced),
            max: CAP,
            drain: AtomicU64::new(0),
        })
    }

    fn set(&self, unsynced: u64) {
        self.unsynced.store(unsynced, Ordering::SeqCst);
    }

    fn drain(&self, rate: u64) {
        self.drain.store(rate, Ordering::SeqCst);
    }
}

impl SpacePressure for Src {
    fn unsynced_bytes(&self) -> u64 {
        self.unsynced.load(Ordering::SeqCst)
    }

    fn unsynced_max(&self) -> u64 {
        self.max
    }

    fn drain_rate(&self) -> Option<u64> {
        match self.drain.load(Ordering::SeqCst) {
            0 => None,
            r => Some(r),
        }
    }
}

fn cfg() -> SpaceConfig {
    config(settings(0, OnFull::Wait, Some(FULL_TIMEOUT)))
}

/// A gate of `capacity` bytes (limit = capacity) with `src` registered.
fn gate_with(
    capacity: u64,
    c: SpaceConfig,
    ck: &Arc<ManualClock>,
    src: &Arc<Src>,
) -> Arc<LunixSpace> {
    let (g, _fs) = gate_cfg(capacity, 0, c, ck.clone());
    g.set_pressure(src.clone());
    g
}

fn now(ck: &ManualClock) -> Duration {
    ck.monotonic()
}

fn reserved(o: ReserveOutcome) {
    assert!(matches!(o, ReserveOutcome::Reserved), "{o:?}");
}

fn paced(o: ReserveOutcome) -> Waiter {
    match o {
        ReserveOutcome::Paced(w) => w,
        other => panic!("expected Paced, got {other:?}"),
    }
}

fn hole(g: &LunixSpace, ck: &ManualClock) -> ReserveOutcome {
    g.reserve_since(K, 64, None, now(ck), ReserveClass::Hole)
        .expect("reserve")
}

fn held(g: &LunixSpace) -> u64 {
    g.snapshot().by_kind[K.index()]
}

#[test]
fn a_stall_holds_without_a_deadline_and_never_fails() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = gate_with(GIB, cfg(), &ck, &src);
    let w1 = paced(g.reserve(K, 64 * KIB, None).unwrap());
    // A FUA write waits too: the stall is a promise, not a band.
    let w2 = paced(
        g.reserve_since(K, 4 * KIB, None, now(&ck), ReserveClass::Sync)
            .unwrap(),
    );
    let t = g.snapshot().throttle;
    assert_eq!(held(&g), 0, "nothing is charged while it waits");
    assert_eq!(
        (t.stalled_waiters, t.paced_waiters, t.space_waiters),
        (2, 0, 0),
        "a stall is neither a pace wait nor a space wait"
    );
    assert_eq!(t.state, ThrottleState::Open, "the volume is not short");
    // Ten times the full timeout: nothing expires, nothing latches.
    for _ in 0..10 {
        ck.advance(FULL_TIMEOUT);
        assert_eq!(g.tick(), 0);
    }
    assert_eq!(w1.state(), WaiterState::Pending);
    assert_eq!(w2.state(), WaiterState::Pending);
    let t = g.snapshot().throttle;
    assert_eq!((g.fulls(), t.enospc), (0, 0));
    assert!(!g.is_full());
    // The source drops below the cap: they are granted, in order, charged.
    src.set(0);
    g.tick();
    assert_eq!(w1.state(), WaiterState::Granted);
    assert_eq!(w2.state(), WaiterState::Granted);
    assert_eq!(held(&g), 68 * KIB);
    // Their wait counts from the end of the stall, not from their arrival
    // ten minutes ago (review M-5).
    assert_eq!(g.snapshot().throttle.delay_max_ms, 0);
}

#[test]
fn a_stall_with_on_full_error_waits_and_is_not_a_refusal() {
    let ck = clock();
    let src = Src::new(CAP);
    let (g, _fs) = gate_cfg(GIB, 0, config(settings(0, OnFull::Error, None)), ck.clone());
    g.set_pressure(src.clone());
    let w = paced(g.reserve(K, 64 * KIB, None).unwrap());
    ck.advance(FULL_TIMEOUT * 5);
    g.tick();
    assert_eq!(w.state(), WaiterState::Pending);
    assert_eq!(g.snapshot().throttle.enospc, 0);
    src.set(0);
    g.tick();
    assert_eq!(w.state(), WaiterState::Granted);
}

/// M-5: a gate with 8 KiB of room, less than most of the requests, so that
/// when the stall ends the request waits for space with a deadline of its
/// own (and a latch stays closed: the room is below the resume mark).
fn tight(ck: &Arc<ManualClock>, src: &Arc<Src>) -> Arc<LunixSpace> {
    let g = gate_with(MIB, cfg(), ck, src);
    g.charge(SEG, MIB - 8 * KIB).expect("charge");
    g
}

#[test]
fn a_stall_end_restarts_the_deadline() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = tight(&ck, &src);
    let w = paced(g.reserve(K, 64 * KIB, None).unwrap());
    // Five minutes stalled: far above `full_timeout`.
    ck.advance(Duration::from_secs(300));
    assert_eq!(g.tick(), 0);
    assert_eq!(w.state(), WaiterState::Pending);
    // The stall ends; the request does not fit, so it waits for space, on a
    // fresh deadline: not failed at once with an arrival of five minutes ago.
    src.set(0);
    assert_eq!(g.tick(), 0, "nothing expires at the instant the stall ends");
    assert_eq!(w.state(), WaiterState::Pending);
    let t = g.snapshot().throttle;
    assert_eq!((t.space_waiters, t.stalled_waiters), (1, 0));
    assert_eq!(g.fulls(), 0);
    ck.advance(FULL_TIMEOUT - Duration::from_secs(1));
    assert_eq!(g.tick(), 0);
    assert_eq!(w.state(), WaiterState::Pending, "one second left");
    ck.advance(Duration::from_secs(1));
    assert_eq!(
        g.tick(),
        1,
        "the new deadline, `full_timeout` after the end"
    );
    assert_eq!(w.state(), WaiterState::TimedOut);
    assert_eq!(g.fulls(), 1);
}

#[test]
fn a_stall_end_restarts_the_delay_clock() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = tight(&ck, &src);
    let w = paced(g.reserve(K, 64 * KIB, None).unwrap());
    ck.advance(Duration::from_secs(300));
    g.tick();
    src.set(0);
    g.tick();
    // Ten seconds of waiting for space, then the space is there.
    ck.advance(Duration::from_secs(10));
    g.tick();
    assert_eq!(w.state(), WaiterState::Pending);
    g.release(SEG, 64 * KIB);
    assert_eq!(w.state(), WaiterState::Granted);
    assert_eq!(
        g.snapshot().throttle.delay_max_ms,
        10_000,
        "the wait of the stall is not in the delay figure"
    );
}

#[test]
fn the_expiry_latch_does_not_fail_a_stalled_request() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = tight(&ck, &src);
    // A stalled journal request, then a request for space of another kind
    // that cannot fit and expires.
    let stalled = paced(g.reserve(K, 4 * KIB, None).unwrap());
    let space = match g.reserve(SEG, 512 * KIB, None).unwrap() {
        ReserveOutcome::Parked(w) => w,
        other => panic!("{other:?}"),
    };
    ck.advance(FULL_TIMEOUT);
    assert_eq!(g.tick(), 1, "the space waiter expires");
    assert_eq!(space.state(), WaiterState::TimedOut);
    assert!(g.is_full(), "and latches the volume");
    assert_eq!(
        stalled.state(),
        WaiterState::Pending,
        "the stall is not a wait for space: the latch does not fail it"
    );
    src.set(0);
    g.tick();
    assert_eq!(stalled.state(), WaiterState::Granted, "it fits");
}

#[test]
fn a_read_only_volume_fails_a_stalled_request() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = gate_with(GIB, cfg(), &ck, &src);
    let w = paced(g.reserve(K, 64 * KIB, None).unwrap());
    g.fatal_io("test");
    assert_eq!(
        w.state(),
        WaiterState::TimedOut,
        "answered EIO by the queue"
    );
}

#[test]
fn a_quiesce_ends_the_stall() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = gate_with(GIB, cfg(), &ck, &src);
    let w = paced(g.reserve(K, 64 * KIB, None).unwrap());
    g.begin_close();
    assert_eq!(
        w.state(),
        WaiterState::Granted,
        "the queues must drain: what fits is granted"
    );
    // And nothing stalls afterwards.
    reserved(g.reserve(K, 4 * KIB, None).unwrap());
}

#[test]
fn registering_a_source_below_the_cap_grants_what_was_stalled() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = gate_with(GIB, cfg(), &ck, &src);
    let w = paced(g.reserve(K, 64 * KIB, None).unwrap());
    g.set_pressure(Src::new(0));
    assert_eq!(w.state(), WaiterState::Granted);
}

#[test]
fn a_hole_is_charged_whatever_the_space_says() {
    let ck = clock();
    let src = Src::new(0);
    // 1 MiB limit, 8 KiB of room: a 64 KiB write does not fit.
    let g = tight(&ck, &src);
    reserved(hole(&g, &ck));
    assert_eq!(held(&g), 64);
    // A latched full volume refuses writes; a hole is still charged.
    let w = match g.reserve(K, 64 * KIB, None).unwrap() {
        ReserveOutcome::Parked(w) => w,
        other => panic!("{other:?}"),
    };
    ck.advance(FULL_TIMEOUT);
    assert_eq!(g.tick(), 1);
    assert_eq!(w.state(), WaiterState::TimedOut);
    assert!(g.is_full(), "latched");
    assert!(matches!(
        g.reserve(K, 4 * KIB, None).unwrap(),
        ReserveOutcome::NoSpace
    ));
    reserved(hole(&g, &ck));
    assert_eq!(held(&g), 128);
}

#[test]
fn a_hole_waits_for_the_stall_and_goes_first() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = tight(&ck, &src);
    let wr = paced(g.reserve(K, 64 * KIB, None).unwrap());
    let h = paced(hole(&g, &ck));
    ck.advance(Duration::from_secs(300));
    g.tick();
    assert_eq!(wr.state(), WaiterState::Pending);
    assert_eq!(h.state(), WaiterState::Pending, "no deadline either");
    assert_eq!(held(&g), 0);
    // The stall ends: the hole is granted ahead of the write, which does not
    // fit and waits for space.
    src.set(0);
    g.tick();
    assert_eq!(h.state(), WaiterState::Granted);
    assert_eq!(wr.state(), WaiterState::Pending);
    assert_eq!(held(&g), 64, "the hole's 64 bytes only");
}

#[test]
fn a_hole_is_not_paced() {
    let ck = clock();
    let src = Src::new(80 * MIB);
    src.drain(4 * MIB);
    let g = gate_with(GIB, cfg(), &ck, &src);
    // Drain the bucket: 1 MiB records at 4 MiB/s.
    reserved(g.reserve(K, MIB, None).unwrap());
    let _ = paced(g.reserve(K, MIB, None).unwrap());
    for _ in 0..100 {
        reserved(hole(&g, &ck));
    }
    assert_eq!(held(&g), MIB + 100 * 64);
}

/// The first record is free (a fresh bucket holds a record); a 512 KiB one
/// waits for its tokens at `rate`.
fn token_wait(g: &LunixSpace, ck: &ManualClock) -> Duration {
    reserved(g.reserve(K, MIB, None).unwrap());
    let w = paced(g.reserve(K, 512 * KIB, None).unwrap());
    let start = now(ck);
    let mut waited = Duration::ZERO;
    while w.state() == WaiterState::Pending {
        ck.advance(Duration::from_millis(1));
        g.tick();
        waited = now(ck) - start;
        assert!(waited < Duration::from_secs(10), "never granted");
    }
    waited
}

#[test]
fn the_source_is_a_third_pace_input_even_with_the_band_off() {
    let ck = clock();
    let src = Src::new(80 * MIB);
    src.drain(8 * MIB);
    let g = gate_with(GIB, cfg(), &ck, &src);
    // 512 KiB at 8 MiB/s is 62.5 ms.
    let waited = token_wait(&g, &ck);
    assert!(
        (Duration::from_millis(62)..=Duration::from_millis(64)).contains(&waited),
        "{waited:?}"
    );
    // Below 3/4 of the cap nothing is paced.
    src.set(10 * MIB);
    g.tick();
    for _ in 0..8 {
        reserved(g.reserve(K, 512 * KIB, None).unwrap());
    }
}

#[test]
fn an_unknown_drain_rate_paces_at_the_minimum() {
    let ck = clock();
    let src = Src::new(80 * MIB);
    let g = gate_with(GIB, cfg(), &ck, &src);
    // The band's minimum, 4 MiB/s: 125 ms for 512 KiB.
    let waited = token_wait(&g, &ck);
    assert!(
        (Duration::from_millis(124)..=Duration::from_millis(126)).contains(&waited),
        "{waited:?}"
    );
}

#[test]
fn the_slowest_of_the_pace_inputs_governs() {
    let ck = clock();
    let src = Src::new(80 * MIB);
    src.drain(64 * MIB);
    let mut c = cfg();
    c.throttle = ThrottleConfig::default();
    let g = gate_with(10 * GIB, c, &ck, &src);
    // The ring pace, 8 MiB/s, is slower than the source's 64 MiB/s.
    g.set_ring_pace(Some(8 * MIB));
    let waited = token_wait(&g, &ck);
    assert!(
        (Duration::from_millis(62)..=Duration::from_millis(64)).contains(&waited),
        "{waited:?}"
    );
}

#[test]
fn a_fua_write_goes_through_the_pace_at_once_but_waits_in_a_stall() {
    let ck = clock();
    let src = Src::new(80 * MIB);
    src.drain(4 * MIB);
    let g = gate_with(GIB, cfg(), &ck, &src);
    reserved(g.reserve(K, MIB, None).unwrap());
    let _ = paced(g.reserve(K, 512 * KIB, None).unwrap());
    // Paced, the bucket empty and a write waiting: the FUA write is admitted.
    reserved(
        g.reserve_since(K, 4 * KIB, None, now(&ck), ReserveClass::Sync)
            .unwrap(),
    );
    src.set(CAP);
    g.tick();
    let w = paced(
        g.reserve_since(K, 4 * KIB, None, now(&ck), ReserveClass::Sync)
            .unwrap(),
    );
    assert_eq!(w.state(), WaiterState::Pending, "stalled: it waits");
}

#[test]
fn the_timer_thread_ends_a_stall() {
    let src = Src::new(CAP);
    let mut c = cfg();
    c.background_timers = true;
    let (g, _fs) = gate_cfg(GIB, 0, c, Arc::new(SystemClock));
    g.set_pressure(src.clone());
    let w = paced(g.reserve(K, 64 * KIB, None).unwrap());
    // Still stalled: the source says so, whatever the timer does meanwhile.
    assert_eq!(w.state(), WaiterState::Pending);
    src.set(0);
    // Real threads and real time: a generous bound (review S6). The timing of
    // one refresh interval is the manual-clock tests' (`tick`).
    wait_until(
        "the timer re-judges the source",
        Duration::from_secs(30),
        || w.state() == WaiterState::Granted,
    );
    g.shutdown();
}

/// Review S1: a request that arrives right after the stall ended, before any
/// tick or release, finds the ex-stalled waiters granted first. It used to be
/// parked behind them as a space wait (`Parked`: the volume reads as refusing
/// writes) although everything fit.
#[test]
fn a_request_after_the_stall_ends_is_not_parked_behind_waiters_that_fit() {
    let ck = clock();
    let src = Src::new(CAP);
    let g = gate_with(GIB, cfg(), &ck, &src);
    let w1 = paced(g.reserve(K, 64 * KIB, None).unwrap());
    assert_eq!(w1.state(), WaiterState::Pending);
    src.set(0);
    // No tick, no release: the next reserve reads the source itself.
    match g.reserve(K, 64 * KIB, None).unwrap() {
        ReserveOutcome::Reserved | ReserveOutcome::Paced(_) => {}
        other => panic!("a space wait for a request that fits: {other:?}"),
    }
    assert_eq!(
        w1.state(),
        WaiterState::Granted,
        "the ex-stalled head went first"
    );
    assert_eq!(g.snapshot().throttle.space_waiters, 0);
}
