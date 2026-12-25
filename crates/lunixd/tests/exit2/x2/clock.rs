//! Moving the shared manual clock for threads that sleep on it: the stacks'
//! renewers, publishers and attach waits all read the one clock of a
//! `TwoHosts`, so a test moves it from its own thread, in small steps, and
//! always with a real-time bound.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::TimeMs;
use lunix_iface::clock::{Clock, ManualClock};

/// Virtual time a pump moves per tick. A tick is [`TICK_REAL`] of real time, so
/// a renewal interval of the lease constants below is hundreds of real
/// milliseconds: a scheduling hiccup of a loaded host does not fence a live
/// owner.
pub const STEP: Duration = Duration::from_millis(100);
/// Real time between two pump ticks.
pub const TICK_REAL: Duration = Duration::from_millis(2);
/// The real-time bound of any pumped wait.
pub const REAL_BOUND: Duration = Duration::from_secs(120);

/// Runs `f` on a scoped thread while this thread moves `clock` by [`STEP`]
/// every [`TICK_REAL`] until `f` returned (bounded).
pub fn with_clock<R: Send>(clock: &ManualClock, what: &str, f: impl FnOnce() -> R + Send) -> R {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let h = s.spawn(|| {
            let r = f();
            done.store(true, Ordering::SeqCst);
            r
        });
        let t0 = Instant::now();
        while !done.load(Ordering::SeqCst) {
            clock.advance(STEP);
            std::thread::sleep(TICK_REAL);
            assert!(t0.elapsed() < REAL_BOUND, "{what} did not finish");
        }
        h.join().expect("the thread of the clock-driven call")
    })
}

/// Runs `f` on a scoped thread with the clock **still** for `real` of real
/// time: a call that must finish without virtual time passing (a takeover that
/// must not wait). If it has not finished by then it waited: the clock is
/// moved so that it can end, and `true` is returned with its result.
pub fn without_clock<R: Send>(
    clock: &ManualClock,
    real: Duration,
    what: &str,
    f: impl FnOnce() -> R + Send,
) -> (R, bool) {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let h = s.spawn(|| {
            let r = f();
            done.store(true, Ordering::SeqCst);
            r
        });
        let t0 = Instant::now();
        let mut waited = false;
        while !done.load(Ordering::SeqCst) {
            if t0.elapsed() >= real {
                waited = true;
                clock.advance(STEP);
            }
            std::thread::sleep(TICK_REAL);
            assert!(t0.elapsed() < REAL_BOUND, "{what} did not finish");
        }
        (
            h.join().expect("the thread of the still-clock call"),
            waited,
        )
    })
}

/// Moves `clock` by `total` in [`STEP`]s, pausing [`TICK_REAL`] after each so
/// the threads asleep on it run (a renewer wakes, renews, sleeps again).
pub fn pass(clock: &ManualClock, total: Duration) {
    let mut left = total;
    while !left.is_zero() {
        let by = left.min(STEP);
        clock.advance(by);
        left = left.saturating_sub(by);
        std::thread::sleep(TICK_REAL);
    }
}

/// Moves the clock, as [`pass`] does, until `done` holds (bounded by real time
/// and by `max` of virtual time); the virtual time spent.
pub fn pass_until(
    clock: &ManualClock,
    max: Duration,
    what: &str,
    mut done: impl FnMut() -> bool,
) -> Duration {
    let t0 = Instant::now();
    let mut spent = Duration::ZERO;
    while !done() {
        assert!(
            spent < max,
            "{what}: not done after {spent:?} of virtual time"
        );
        assert!(t0.elapsed() < REAL_BOUND, "{what}: not done in real time");
        clock.advance(STEP);
        spent += STEP;
        std::thread::sleep(TICK_REAL);
    }
    spent
}

/// A host's own clock: the shared manual clock shifted by `offset_ms`
/// (a host whose wall clock is wrong; the monotonic clock is not shifted).
#[derive(Debug)]
pub struct SkewedClock {
    inner: Arc<ManualClock>,
    offset_ms: i64,
}

impl SkewedClock {
    pub fn new(inner: Arc<ManualClock>, offset_ms: i64) -> Self {
        Self { inner, offset_ms }
    }
}

impl Clock for SkewedClock {
    fn now(&self) -> TimeMs {
        let base = i64::try_from(self.inner.now().0).expect("a wall time that fits");
        TimeMs(u64::try_from(base + self.offset_ms).expect("a positive wall time"))
    }
    fn monotonic(&self) -> Duration {
        self.inner.monotonic()
    }
    fn sleep(&self, d: Duration) {
        self.inner.sleep(d);
    }
}

/// The step and the total of virtual time a stop may be given.
const STOP_STEP: Duration = Duration::from_secs(2);
const STOP_BUDGET: Duration = Duration::from_secs(1200);

/// Moves `clock` by [`STOP_STEP`] for the threads asleep on it, only while
/// `done` is unset and only after they have slept a stretch of real time, at
/// most [`STOP_BUDGET`] in all and 60 s of real time. True when `done` was
/// set, false when a bound ran out.
fn bounded_advance(clock: &ManualClock, done: &AtomicBool) -> bool {
    let t0 = Instant::now();
    let mut spent = Duration::ZERO;
    let mut asleep_since: Option<Instant> = None;
    while !done.load(Ordering::SeqCst) {
        if clock.sleepers() > 0 {
            let since = *asleep_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(5) {
                if spent >= STOP_BUDGET {
                    return false;
                }
                clock.advance(STOP_STEP);
                spent += STOP_STEP;
                asleep_since = None;
            }
        } else {
            asleep_since = None;
        }
        if t0.elapsed() >= Duration::from_secs(60) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// Drops `v` (a stack stops its renewer and publisher, which sleep on the
/// manual clock) while the clock moves by [`bounded_advance`]. A drop that
/// does not end is a failure, except while a panic unwinds.
pub fn drop_with_clock<T: Send + 'static>(v: T, clock: &ManualClock) {
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let th = std::thread::spawn(move || {
        drop(v);
        flag.store(true, Ordering::SeqCst);
    });
    if !bounded_advance(clock, &done) {
        assert!(
            std::thread::panicking(),
            "a drop on the manual clock did not finish within its time budget"
        );
        return;
    }
    th.join().expect("the drop thread");
}

/// Owns a value whose drop stops threads asleep on the manual clock; its
/// `Drop` is [`drop_with_clock`] on every exit path, a failing assert
/// included.
pub struct OnClock<T: Send + 'static> {
    v: Option<T>,
    clock: Arc<ManualClock>,
}

impl<T: Send + 'static> OnClock<T> {
    pub fn new(v: T, clock: &Arc<ManualClock>) -> Self {
        Self {
            v: Some(v),
            clock: clock.clone(),
        }
    }

    /// Ends the tenure now: the value is dropped with the clock moving. A
    /// kill (`kill -9`) as far as an in-process stack can be killed: no
    /// detach, the lease and the files stay as they were.
    pub fn kill(mut self) {
        if let Some(v) = self.v.take() {
            drop_with_clock(v, &self.clock);
        }
    }
}

impl<T: Send + 'static> std::ops::Deref for OnClock<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.v.as_ref().expect("held until drop")
    }
}

impl<T: Send + 'static> Drop for OnClock<T> {
    fn drop(&mut self) {
        if let Some(v) = self.v.take() {
            drop_with_clock(v, &self.clock);
        }
    }
}
