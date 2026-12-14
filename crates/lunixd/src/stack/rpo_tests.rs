//! `rpo_age_ms` of a volume with a bucket, over the fault-store bucket and a
//! clock whose wall time can be stepped (the monotonic time, which the lease
//! runs on, is the system's: a step of an hour on a manual clock would fence
//! the lease).
//!
//! `cargo test -p lunixd --features testsupport --lib stack::rpo`

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use lunix_format::TimeMs;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_s3fault::{Calls, Fault, OpKind};

use super::super::attach::tests::{attach_ok, world_on, World};
use super::super::*;
use crate::testsupport::{payload, Driver};

const CHUNK: u64 = 16 << 10;

/// The system clock with a wall time that can be moved by a step.
#[derive(Debug, Default)]
struct WallClock {
    step_ms: AtomicI64,
}

impl WallClock {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn step(&self, ms: i64) {
        self.step_ms.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for WallClock {
    fn now(&self) -> TimeMs {
        let base = SystemClock.now().0;
        let step = self.step_ms.load(Ordering::SeqCst);
        TimeMs(if step >= 0 {
            base.saturating_add(step.unsigned_abs())
        } else {
            base.saturating_sub(step.unsigned_abs())
        })
    }

    fn monotonic(&self) -> Duration {
        SystemClock.monotonic()
    }

    fn sleep(&self, d: Duration) {
        SystemClock.sleep(d);
    }
}

const HOUR_MS: i64 = 3_600_000;

fn rpo(stack: &VolumeStack) -> Option<u64> {
    backend_status(stack).expect("a backend volume").rpo_age_ms
}

fn write_cut(stack: &VolumeStack, n: u64) {
    let mut d = Driver::new(stack).expect("driver");
    for c in 0..n {
        let st = d.write(0, c * CHUNK, &payload(90 + c, CHUNK as usize), true);
        assert!(st.is_ok(), "write {c}: {st:?}");
    }
    drop(d);
    stack.engine.commit_now(true).expect("the cut");
}

/// Waits (bounded) until the authority holds the local tip.
fn wait_published(stack: &VolumeStack) {
    let t0 = Instant::now();
    loop {
        let st = backend_status(stack).expect("a backend volume");
        if st.authority_tip == stack.engine.tip().0 .0 {
            return;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the cut was not published: {st:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn hold_commits(w: &World) {
    w.host
        .store()
        .script(OpKind::Put, "commits/", Calls::Every, Fault::Status(503));
}

/// An idle volume reads 0, also after an hour of wall time, and the first cut
/// after the quiet hour reads its own age, not the idle time (review N-5 of
/// M8, carry 10).
#[test]
fn rpo_age_idle_hour_does_not_jump() {
    let clock = WallClock::new();
    let w = world_on("k-rpo-idle", 0, false, Some(clock.clone()));
    let a = attach_ok(&w);
    let stack = a.stack;
    write_cut(&stack, 2);
    wait_published(&stack);
    assert_eq!(rpo(&stack), Some(0), "everything is published");
    clock.step(HOUR_MS);
    assert_eq!(rpo(&stack), Some(0), "an idle hour is not an age");
    // The first cut after the hour, with the bucket refusing it.
    hold_commits(&w);
    write_cut(&stack, 1);
    let age = rpo(&stack).expect("a commit above the authority tip is known");
    assert!(
        age < 10_000,
        "the new commit is seconds old, not the idle hour: {age} ms"
    );
}

/// With the bucket held the figure is the age of the oldest unpublished commit
/// on the monotonic clock: it grows with real time, a step of the wall clock
/// (forward or back) moves nothing, and once the bucket answers and the commit
/// is published it is 0 again.
#[test]
fn rpo_age_grows_while_the_bucket_is_held_and_ignores_the_wall() {
    let clock = WallClock::new();
    let w = world_on("k-rpo-held", 0, false, Some(clock.clone()));
    let a = attach_ok(&w);
    let stack = a.stack;
    write_cut(&stack, 1);
    wait_published(&stack);
    assert_eq!(rpo(&stack), Some(0));
    hold_commits(&w);
    write_cut(&stack, 1);
    let first = rpo(&stack).expect("known");
    assert!(first < 10_000, "just cut: {first} ms");
    // An hour forward on the wall: not an age.
    clock.step(HOUR_MS);
    let stepped = rpo(&stack).expect("known");
    assert!(
        stepped < 60_000,
        "the wall step is not an age: {stepped} ms"
    );
    // Real time passes: the figure grows (bounded poll).
    let t0 = Instant::now();
    while rpo(&stack).expect("known") < first + 1_000 {
        assert!(t0.elapsed() < Duration::from_secs(30), "the age never grew");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A second, newer commit does not make the figure younger.
    let before = rpo(&stack).expect("known");
    write_cut(&stack, 1);
    let after = rpo(&stack).expect("known");
    assert!(
        after >= before,
        "the oldest still counts: {before} then {after}"
    );
    // A wall step back reads the same figure, not 0.
    clock.step(-3 * HOUR_MS);
    let back = rpo(&stack).expect("known");
    assert!(
        back >= after,
        "a wall step back is not a zero: {after} then {back}"
    );
    clock.step(2 * HOUR_MS);
    // The bucket answers again: the backlog is published.
    w.host.store().clear();
    wait_published(&stack);
    assert_eq!(rpo(&stack), Some(0), "nothing unpublished is 0");
}

/// Fable-kfix MUST 1: the driver's refresh prunes the track, so a volume no
/// one polls does not hold published commits (no `status` call is made here).
#[test]
fn rpo_track_is_pruned_by_the_driver_without_a_status_call() {
    let w = world_on("k-rpo-prune", 0, false, None);
    let a = attach_ok(&w);
    let stack = a.stack;
    write_cut(&stack, 2);
    let track = Arc::clone(
        stack
            .remote
            .as_ref()
            .expect("a backend volume")
            .shared()
            .status()
            .rpo()
            .expect("the track is armed at the attach"),
    );
    let t0 = Instant::now();
    let tip = stack.engine.tip().0;
    // Published, as the engine's own status says (not `backend_status`).
    while stack.engine.async_status().authority_tip != Some(tip) {
        assert!(t0.elapsed() < Duration::from_secs(30), "not published");
        std::thread::sleep(Duration::from_millis(20));
    }
    while track.held() != 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the published commits stay in the track: {}",
            track.held()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
