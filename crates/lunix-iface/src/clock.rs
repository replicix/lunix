//! Clock and random-number traits so that time and chance are injectable.
//!
//! Anything that waits, expires or timestamps (the space gate's waiters, GC's
//! grace, the commit cadence, `created_at`) reads a [`Clock`]; tests drive a
//! [`ManualClock`]. [`Rng`] is for tests and non-secret choices only: it must
//! never produce a salt, nonce or key (ADR-11; the seal functions draw their
//! own salt from the OS).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lunix_format::TimeMs;

/// A source of wall-clock and monotonic time. Thread: any. Never blocks.
pub trait Clock: Send + Sync {
    /// Wall-clock time in milliseconds since the Unix epoch (for `created_at`).
    fn now(&self) -> TimeMs;
    /// Monotonic time since an arbitrary origin (for deadlines and grace).
    fn monotonic(&self) -> Duration;
    /// Blocks the calling thread until `d` has passed on this clock's
    /// [`monotonic`](Self::monotonic) time. The one place a lease timer waits,
    /// so that tests run on virtual time with no wall sleeps. Has no default:
    /// an implementation that forgot it must not spin.
    fn sleep(&self, d: Duration);
}

/// The real clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> TimeMs {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        TimeMs(u64::try_from(ms).unwrap_or(u64::MAX))
    }

    /// `CLOCK_BOOTTIME`: unlike `Instant` (`CLOCK_MONOTONIC`) it keeps running
    /// while the host is suspended, so a lease owner that wakes from a suspend
    /// finds its validity over and a grace that protects another host counts
    /// the sleep. A hypervisor pause that stops the guest's clocks is not
    /// visible from inside the guest (the lease's renewal and the commit chain
    /// bound it, see `lunix-sync::lease`).
    fn monotonic(&self) -> Duration {
        static START: OnceLock<Duration> = OnceLock::new();
        let start = *START.get_or_init(boottime);
        boottime().saturating_sub(start)
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

fn boottime() -> Duration {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    // Impossible values saturate high (a clock that looks far ahead is the
    // safe side for a lease; zero would look valid forever).
    Duration::new(
        u64::try_from(t.tv_sec).unwrap_or(u64::MAX),
        u32::try_from(t.tv_nsec).map_or(0, |n| n.min(999_999_999)),
    )
}

/// A clock that only moves when told to; wall and monotonic advance together.
#[derive(Debug)]
pub struct ManualClock {
    wall_ms: AtomicU64,
    mono_ns: AtomicU64,
    /// Sleepers wait here; [`advance`](Self::advance) wakes them.
    wake: Mutex<()>,
    cv: Condvar,
    asleep: AtomicUsize,
    ended: AtomicUsize,
}

impl ManualClock {
    /// A clock showing `wall` and monotonic zero.
    pub fn new(wall: TimeMs) -> Self {
        Self {
            wall_ms: AtomicU64::new(wall.0),
            mono_ns: AtomicU64::new(0),
            wake: Mutex::new(()),
            cv: Condvar::new(),
            asleep: AtomicUsize::new(0),
            ended: AtomicUsize::new(0),
        }
    }

    /// Moves both clocks forward.
    pub fn advance(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        let ns = u64::try_from(by.as_nanos()).unwrap_or(u64::MAX);
        self.wall_ms.fetch_add(ms, Ordering::SeqCst);
        self.mono_ns.fetch_add(ns, Ordering::SeqCst);
        // Taking the lock orders this wake after a sleeper's check, so a
        // sleeper that just read the old time is already waiting.
        drop(self.wake.lock().unwrap_or_else(|p| p.into_inner()));
        self.cv.notify_all();
    }

    /// How many sleeps have returned. A test that advanced the clock waits
    /// until this rose (the sleeper saw the advance) and `sleepers()` is back
    /// to one (it went to sleep again) before it looks at the sleeper's work.
    pub fn sleeps_ended(&self) -> usize {
        self.ended.load(Ordering::SeqCst)
    }

    /// Threads blocked in [`Clock::sleep`] right now. A test spins on this
    /// (with `yield_now`, bounded) until its thread is asleep, then advances.
    pub fn sleepers(&self) -> usize {
        self.asleep.load(Ordering::SeqCst)
    }

    /// Sets the wall clock only (to model a clock step backwards, D17).
    pub fn set_wall(&self, wall: TimeMs) {
        self.wall_ms.store(wall.0, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TimeMs {
        TimeMs(self.wall_ms.load(Ordering::SeqCst))
    }

    fn monotonic(&self) -> Duration {
        Duration::from_nanos(self.mono_ns.load(Ordering::SeqCst))
    }

    /// Virtual time: returns once [`advance`](ManualClock::advance) has moved
    /// the monotonic time `d` past the moment of the call; a sleeper never
    /// advances time itself.
    fn sleep(&self, d: Duration) {
        let step = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let target = self.mono_ns.load(Ordering::SeqCst).saturating_add(step);
        let mut guard = self.wake.lock().unwrap_or_else(|p| p.into_inner());
        self.asleep.fetch_add(1, Ordering::SeqCst);
        while self.mono_ns.load(Ordering::SeqCst) < target {
            guard = self.cv.wait(guard).unwrap_or_else(|p| p.into_inner());
        }
        self.asleep.fetch_sub(1, Ordering::SeqCst);
        self.ended.fetch_add(1, Ordering::SeqCst);
    }
}

/// A source of non-secret random bytes. Thread: any.
pub trait Rng: Send + Sync {
    /// Fills `buf`.
    fn fill(&self, buf: &mut [u8]);

    /// The next 64 random bits.
    fn next_u64(&self) -> u64 {
        let mut b = [0u8; 8];
        self.fill(&mut b);
        u64::from_le_bytes(b)
    }
}

/// A deterministic generator (splitmix64) for reproducible tests.
#[derive(Debug)]
pub struct SeededRng(Mutex<u64>);

impl SeededRng {
    /// A generator with the given seed.
    pub fn new(seed: u64) -> Self {
        Self(Mutex::new(seed))
    }
}

impl Rng for SeededRng {
    fn fill(&self, buf: &mut [u8]) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        for chunk in buf.chunks_mut(8) {
            *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = *state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let bytes = z.to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use super::*;

    /// Spins (yielding) until `clock` has `n` sleepers; bounded by iterations,
    /// not by wall time.
    fn wait_for_sleepers(clock: &ManualClock, n: usize) {
        for _ in 0..50_000_000u64 {
            if clock.sleepers() == n {
                return;
            }
            std::thread::yield_now();
        }
        panic!("sleepers never reached {n}");
    }

    #[test]
    fn manual_sleep_wakes_exactly_at_the_target_and_not_before() {
        let clock = Arc::new(ManualClock::new(TimeMs(0)));
        let done = Arc::new(AtomicBool::new(false));
        let t = {
            let (clock, done) = (clock.clone(), done.clone());
            std::thread::spawn(move || {
                clock.sleep(Duration::from_secs(10));
                done.store(true, Ordering::SeqCst);
            })
        };
        wait_for_sleepers(&clock, 1);
        clock.advance(Duration::from_millis(9_999));
        // Give a sleeper that wrongly returns every chance to do so.
        for _ in 0..300_000u64 {
            std::thread::yield_now();
        }
        assert!(!done.load(Ordering::SeqCst), "one ms short must not wake");
        assert_eq!(clock.sleepers(), 1);
        assert_eq!(clock.sleeps_ended(), 0);
        clock.advance(Duration::from_millis(1));
        t.join().expect("sleeper thread");
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(clock.sleepers(), 0);
    }

    #[test]
    fn manual_sleepers_wake_in_target_order() {
        let clock = Arc::new(ManualClock::new(TimeMs(0)));
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut threads = Vec::new();
        for secs in [30u64, 10, 20] {
            let (sleeper, order) = (clock.clone(), order.clone());
            threads.push(std::thread::spawn(move || {
                sleeper.sleep(Duration::from_secs(secs));
                order.lock().unwrap_or_else(|p| p.into_inner()).push(secs);
            }));
            wait_for_sleepers(&clock, threads.len());
        }
        for step in [10u64, 20, 30] {
            let want = usize::try_from(step / 10).expect("small");
            clock.advance(Duration::from_secs(10));
            for _ in 0..50_000_000u64 {
                if order.lock().unwrap_or_else(|p| p.into_inner()).len() == want {
                    break;
                }
                std::thread::yield_now();
            }
            assert_eq!(
                order.lock().unwrap_or_else(|p| p.into_inner()).len(),
                want,
                "after {step} s"
            );
        }
        for t in threads {
            t.join().expect("sleeper thread");
        }
        assert_eq!(
            *order.lock().unwrap_or_else(|p| p.into_inner()),
            vec![10, 20, 30]
        );
    }

    #[test]
    fn manual_zero_sleep_returns_at_once() {
        ManualClock::new(TimeMs(0)).sleep(Duration::ZERO);
    }

    #[test]
    fn system_clock_is_monotonic_and_sleep_moves_it() {
        let c = SystemClock;
        let a = c.monotonic();
        c.sleep(Duration::from_millis(5));
        let b = c.monotonic();
        assert!(b >= a + Duration::from_millis(5), "{a:?} -> {b:?}");
    }
}
