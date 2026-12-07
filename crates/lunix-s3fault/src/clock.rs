//! A [`Clock`] on tokio's time, so a paused runtime gives a virtual clock.

use std::time::Duration;

use lunix_format::TimeMs;
use lunix_iface::clock::Clock;
use tokio::time::Instant;

/// Wall time every [`TokioClock`] starts from (a fixed constant, so op logs of
/// replayed runs are byte-identical).
const WALL_ORIGIN_MS: u64 = 1_800_000_000_000;

/// Monotonic time is tokio's: under `tokio::time::pause` (or `start_paused`) it
/// moves only when the runtime auto-advances to a timer, so latency faults
/// cost no real time and every timestamp is reproducible. Wall time is a
/// fixed origin plus the same elapsed time.
#[derive(Debug, Clone, Copy)]
pub struct TokioClock {
    origin: Instant,
}

impl TokioClock {
    /// A clock whose monotonic time starts at zero now.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for TokioClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for TokioClock {
    fn now(&self) -> TimeMs {
        let ms = u64::try_from(self.monotonic().as_millis()).unwrap_or(u64::MAX);
        TimeMs(WALL_ORIGIN_MS.saturating_add(ms))
    }

    fn monotonic(&self) -> Duration {
        Instant::now().saturating_duration_since(self.origin)
    }

    /// Refused: a thread cannot sleep on a (possibly paused) tokio clock, and
    /// a real sleep would not move [`monotonic`](Clock::monotonic). This clock
    /// cannot drive a lease timer; use `ManualClock` and `tokio::time::sleep`.
    fn sleep(&self, _d: Duration) {
        panic!("TokioClock::sleep: a tokio clock cannot be slept on from a thread");
    }
}
