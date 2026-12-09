//! M10 review M1: `SpaceGate::try_charge`, the cache's charge. It charges
//! only while the volume is outside the band (the headroom left stays at or
//! above the soft mark), not latched and with nobody waiting, and a call, a
//! refusal included, never parks, takes no pacing token, bumps no counter and
//! kicks no ladder step, so reads that fill the cache cannot slow or fail a
//! guest write. Manual clock; the ladder is a real thread, so its silence is
//! checked over a bounded real wait.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::local::OnFull;
use lunix_iface::clock::ManualClock;
use lunix_iface::space::{
    Freed, Ladder, LadderStep, LadderStepKind, ReserveOutcome, SpaceGate, SpaceKind, ThrottleState,
    Urgency,
};
use lunix_space::{LunixSpace, SpaceConfig, ThrottleConfig};

use common::{clock, config, gate_cfg, settings};

const CACHE: SpaceKind = SpaceKind::Cache;
const SEG: SpaceKind = SpaceKind::Segments;
const K: SpaceKind = SpaceKind::JournalReserved;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// A 10 GiB file system, no floor, no headroom: the soft mark is 15 % of the
/// limit, 1.5 GiB.
const LIMIT: u64 = 10 * GIB;
const SOFT: u64 = 3 * GIB / 2;

fn cfg(on_full: OnFull, timeout: Option<Duration>) -> SpaceConfig {
    let mut c = config(settings(0, on_full, timeout));
    c.throttle = ThrottleConfig::default();
    c
}

/// A gate whose headroom is `headroom` bytes (segments charged for the rest).
fn at_headroom(headroom: u64, c: SpaceConfig, ck: &Arc<ManualClock>) -> Arc<LunixSpace> {
    let (g, _fs) = gate_cfg(LIMIT, 0, c, ck.clone());
    assert_eq!(g.snapshot().limit, LIMIT);
    g.charge(SEG, LIMIT - headroom).expect("charge");
    g
}

/// A ladder step that counts its runs and frees nothing.
struct Counting(Arc<AtomicU64>);

impl LadderStep for Counting {
    fn run(&mut self, _want: u64, _urgency: Urgency) -> lunix_iface::Result<Freed> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Freed(0))
    }
}

fn count_steps(g: &LunixSpace) -> Arc<AtomicU64> {
    let runs = Arc::new(AtomicU64::new(0));
    for kind in [
        LadderStepKind::EvictCache,
        LadderStepKind::EvictSynced,
        LadderStepKind::Compact,
        LadderStepKind::ThrottleDestage,
    ] {
        g.register(kind, Box::new(Counting(Arc::clone(&runs))));
    }
    runs
}

/// How many 64 KiB bulk journal reservations the gate admits before it paces.
fn admitted_before_pacing(g: &LunixSpace) -> u64 {
    let mut n = 0;
    loop {
        match g.reserve(K, 64 << 10, None).expect("reserve") {
            ReserveOutcome::Reserved => n += 1,
            ReserveOutcome::Paced(_) => return n,
            other => panic!("expected Reserved or Paced, got {other:?}"),
        }
        assert!(n < 100_000, "the band never paced");
    }
}

#[test]
fn try_charge_leaves_the_gate_untouched() {
    let ck = clock();
    let g = at_headroom(
        SOFT + 100 * MIB,
        cfg(OnFull::Wait, Some(Duration::from_secs(60))),
        &ck,
    );
    let runs = count_steps(&g);
    let before = g.snapshot();
    assert_eq!(before.throttle.state, ThrottleState::Open);

    // Three that charge, then the ones that are refused: past the soft mark
    // and past the limit. None of them may be seen by anything but the
    // `Cache` figure.
    for _ in 0..3 {
        assert!(g.try_charge(CACHE, 10 * MIB).expect("try_charge"));
    }
    for bytes in [100 * MIB, 2 * GIB, u64::MAX] {
        assert!(!g.try_charge(CACHE, bytes).expect("try_charge"), "{bytes}");
    }
    ck.advance(Duration::from_secs(1));
    g.tick();
    let after = g.snapshot();

    assert_eq!(after.by_kind[CACHE.index()], 30 * MIB, "the charged bytes");
    let mut ex_cache = after.by_kind;
    ex_cache[CACHE.index()] = 0;
    let mut want = before.by_kind;
    want[CACHE.index()] = 0;
    assert_eq!(ex_cache, want, "no other kind moved");
    assert_eq!(after.waiters, 0);
    assert!(!after.full);
    let (b, a) = (before.throttle, after.throttle);
    assert_eq!(
        (
            a.paced_waiters,
            a.space_waiters,
            a.stalled_waiters,
            a.delayed_writes,
            a.delay_capped,
            a.bypassed_fua,
            a.enospc,
            a.stops,
            a.fulls,
            a.ingest_rate,
            a.state
        ),
        (
            b.paced_waiters,
            b.space_waiters,
            b.stalled_waiters,
            b.delayed_writes,
            b.delay_capped,
            b.bypassed_fua,
            b.enospc,
            b.stops,
            b.fulls,
            0,
            b.state
        ),
        "no counter, waiter or state of the write path moved"
    );

    // A kick is counted by the thread that asks, before the call returns, so
    // this needs no wait for the ladder thread (and so no real time).
    assert_eq!(g.ladder_kicks(), 0, "try_charge kicked the ladder");
    assert_eq!(g.ladder_runs(), 0);
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    // The oracle is live: a plain reservation does move the same figures.
    let ck2 = clock();
    let twin = at_headroom(
        SOFT + 100 * MIB,
        cfg(OnFull::Wait, Some(Duration::from_secs(60))),
        &ck2,
    );
    assert!(matches!(
        twin.reserve(K, MIB, None).expect("reserve"),
        ReserveOutcome::Reserved
    ));
    ck2.advance(Duration::from_secs(1));
    twin.tick();
    assert!(
        twin.snapshot().throttle.ingest_rate > 0,
        "a reservation shows in the ingest rate"
    );
    // ... and one that does not fit parks and kicks the ladder: the counter
    // the silence above was read from is live.
    assert_eq!(twin.ladder_kicks(), 0);
    assert!(matches!(
        twin.reserve(K, 4 * GIB, None).expect("reserve"),
        ReserveOutcome::Parked(_)
    ));
    assert_eq!(
        twin.ladder_kicks(),
        1,
        "a parked reservation kicks the ladder"
    );
}

#[test]
fn a_refused_try_charge_in_the_band_takes_no_token() {
    let band = |ck: &Arc<ManualClock>| at_headroom(SOFT / 2, cfg(OnFull::Wait, None), ck);
    let (ck_a, ck_b) = (clock(), clock());
    let (a, b) = (band(&ck_a), band(&ck_b));
    assert_eq!(a.snapshot().throttle.state, ThrottleState::Slowdown);
    // The bucket starts at the first reservation inside the band: start both,
    // so that tokens a refused call took would show.
    for g in [&a, &b] {
        assert!(matches!(
            g.reserve(K, 64 << 10, None).expect("reserve"),
            ReserveOutcome::Reserved
        ));
    }
    for _ in 0..1000 {
        assert!(!a.try_charge(CACHE, 1).expect("try_charge"));
    }
    assert_eq!(a.snapshot().by_kind[CACHE.index()], 0, "refused charges");
    assert_eq!(a.snapshot().waiters, 0);
    let (na, nb) = (admitted_before_pacing(&a), admitted_before_pacing(&b));
    assert!(nb > 0, "the bucket admits something before it paces");
    assert_eq!(na, nb, "the refused calls took tokens");
}

#[test]
fn try_charge_stops_at_the_soft_mark() {
    let ck = clock();
    let g = at_headroom(SOFT + 10 * MIB, cfg(OnFull::Error, None), &ck);
    assert_eq!(g.soft_mark(), SOFT);
    assert!(
        !g.try_charge(CACHE, 10 * MIB + 1).expect("try_charge"),
        "one byte past the mark"
    );
    assert_eq!(g.snapshot().by_kind[CACHE.index()], 0);
    assert!(
        g.try_charge(CACHE, 10 * MIB).expect("try_charge"),
        "down to the mark exactly"
    );
    assert_eq!(g.snapshot().throttle.headroom, SOFT);
    assert_eq!(g.snapshot().throttle.state, ThrottleState::Open);
    assert!(!g.try_charge(CACHE, 1).expect("try_charge"), "at the mark");
    assert_eq!(g.snapshot().throttle.enospc, 0, "a refusal is no ENOSPC");
}

#[test]
fn with_the_band_off_try_charge_stops_at_the_limit() {
    let ck = clock();
    let mut c = config(settings(0, OnFull::Error, None));
    c.throttle.enabled = false;
    let (g, _fs) = gate_cfg(LIMIT, 0, c, ck);
    assert_eq!(g.soft_mark(), 0);
    assert!(g.try_charge(CACHE, LIMIT).expect("try_charge"));
    assert!(!g.try_charge(CACHE, 1).expect("try_charge"));
    assert_eq!(g.snapshot().throttle.enospc, 0);
}

#[test]
fn a_latched_volume_refuses_until_the_headroom_is_back() {
    let ck = clock();
    let mut c = config(settings(0, OnFull::Wait, Some(Duration::from_secs(1))));
    c.throttle.enabled = false;
    let (g, _fs) = gate_cfg(100 * MIB, 0, c, ck.clone());
    assert!(g.try_charge(CACHE, 100 * MIB).expect("try_charge"));
    let ReserveOutcome::Parked(_) = g.reserve(K, MIB, None).expect("reserve") else {
        panic!("expected a parked request");
    };
    ck.advance(Duration::from_secs(2));
    assert_eq!(g.tick(), 1, "the wait expired");
    assert!(g.is_full(), "the volume is latched");
    let enospc = g.snapshot().throttle.enospc;
    // 512 KiB of headroom fits one byte but is below the resume mark (1 % of
    // the limit): still latched.
    g.release(CACHE, MIB / 2);
    assert!(
        !g.try_charge(CACHE, 1).expect("try_charge"),
        "latched: below the resume mark"
    );
    g.release(CACHE, 99 * MIB + MIB / 2);
    assert!(!g.is_full());
    assert!(g.try_charge(CACHE, MIB).expect("try_charge"));
    assert_eq!(g.snapshot().throttle.enospc, enospc, "no ENOSPC counted");
}
