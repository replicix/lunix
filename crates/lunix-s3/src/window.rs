//! Concurrency control of the bulk and read paths: the AIMD window, the
//! in-flight byte cap and the share limiter of the bulk lane.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::stats::StatsCore;
use std::time::Duration;

use replicix_upload_concurrency::{AdaptiveConcurrency, ConcurrencyGate};
use tokio::sync::Notify;
use tokio::time::Instant;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// An AIMD policy and the gate that enforces its target.
pub(crate) struct Window {
    pub(crate) gate: ConcurrencyGate,
    aimd: Mutex<AdaptiveConcurrency>,
    stats: Arc<StatsCore>,
    slot: fn(&StatsCore) -> &AtomicUsize,
}

impl Window {
    /// `slot` picks the counter of `stats` that publishes the target.
    pub(crate) fn new(
        initial: usize,
        min: usize,
        max: usize,
        stats: Arc<StatsCore>,
        slot: fn(&StatsCore) -> &AtomicUsize,
    ) -> Self {
        let aimd = AdaptiveConcurrency::new(initial, min, max);
        let start = aimd.current();
        slot(&stats).store(start, Ordering::Relaxed);
        Self {
            gate: ConcurrencyGate::new(start),
            aimd: Mutex::new(aimd),
            stats,
            slot,
        }
    }

    pub(crate) fn target(&self) -> usize {
        self.gate.target()
    }

    fn apply(&self, target: usize) {
        if target != self.gate.target() {
            self.gate.set_target(target);
        }
        (self.slot)(&self.stats).store(target, Ordering::Relaxed);
    }

    /// A request of `bytes` finished in `latency` (service time, not queueing).
    ///
    /// `window_bound` says whether the window itself was what limited the
    /// uploads (work was queued behind a full window, and neither the share
    /// limiter nor the byte cap held anything back). An app-limited
    /// completion says nothing about whether more concurrency would help, so
    /// it does not feed the policy and the window cannot grow on it (the rule
    /// of TCP's congestion window validation, RFC 7661). Decreases are
    /// unaffected: `error` always applies.
    pub(crate) fn success(&self, bytes: u64, latency: Duration, window_bound: bool) {
        if !window_bound {
            return;
        }
        // The policy takes a std `Instant`; tokio's converts and follows a
        // paused test clock.
        let now = Instant::now().into_std();
        let target = lock(&self.aimd).on_success(now, bytes, latency);
        self.apply(target);
    }

    /// A request failed in a way that signals congestion.
    pub(crate) fn error(&self) {
        let now = Instant::now().into_std();
        let target = lock(&self.aimd).on_error(now);
        self.apply(target);
    }
}

/// Caps the bytes of bulk uploads in flight. A request larger than the cap
/// runs alone, so it can never wait forever.
pub(crate) struct ByteBudget {
    cap: u64,
    used: Mutex<u64>,
    freed: Notify,
}

pub(crate) struct BudgetGuard<'a> {
    budget: &'a ByteBudget,
    n: u64,
}

impl ByteBudget {
    pub(crate) fn new(cap: u64) -> Self {
        Self {
            cap,
            used: Mutex::new(0),
            freed: Notify::new(),
        }
    }

    /// The guard, and whether the call had to wait for room.
    pub(crate) async fn acquire(&self, n: u64) -> (BudgetGuard<'_>, bool) {
        let mut waited = false;
        loop {
            // Register before checking so a release in between is not missed.
            let notified = self.freed.notified();
            {
                let mut used = lock(&self.used);
                if *used == 0 || used.saturating_add(n) <= self.cap {
                    *used = used.saturating_add(n);
                    return (BudgetGuard { budget: self, n }, waited);
                }
            }
            waited = true;
            notified.await;
        }
    }
}

impl Drop for BudgetGuard<'_> {
    fn drop(&mut self) {
        {
            let mut used = lock(&self.budget.used);
            *used = used.saturating_sub(self.n);
        }
        self.budget.freed.notify_waiters();
    }
}

/// Smallest upload that says something about the link's bandwidth: smaller
/// ones are dominated by latency.
const MEASURE_MIN_BYTES: u64 = 1 << 20;

#[derive(Debug)]
struct Share {
    /// Estimated link capacity in bytes per second (0: not measured yet).
    capacity: f64,
    tokens: f64,
    last: Instant,
}

/// A token bucket at `share` of the measured goodput (ADR-28). The goodput is
/// the configured hint or the lane's own estimate: window target times the
/// per-upload rate of large uploads. `share >= 1` turns it off.
pub(crate) struct ShareLimiter {
    share: f64,
    burst: f64,
    hint: Option<f64>,
    st: Mutex<Share>,
}

fn to_f64(v: u64) -> f64 {
    // Byte counts below 2^53 convert exactly; larger ones are not real.
    #[allow(clippy::cast_precision_loss)]
    {
        v as f64
    }
}

impl ShareLimiter {
    pub(crate) fn new(share: f64, burst: u64, hint: Option<u64>) -> Self {
        let burst = to_f64(burst);
        Self {
            share,
            burst,
            hint: hint.map(to_f64),
            st: Mutex::new(Share {
                capacity: 0.0,
                tokens: burst,
                last: Instant::now(),
            }),
        }
    }

    fn enabled(&self) -> bool {
        self.share < 1.0
    }

    pub(crate) fn observe(&self, bytes: u64, latency: Duration, window: usize) {
        if !self.enabled() || bytes < MEASURE_MIN_BYTES || latency.is_zero() {
            return;
        }
        let per_stream = to_f64(bytes) / latency.as_secs_f64();
        let inst = per_stream * to_f64(u64::try_from(window).unwrap_or(1));
        let mut st = lock(&self.st);
        st.capacity = if st.capacity == 0.0 {
            inst
        } else {
            st.capacity * 0.9 + inst * 0.1
        };
    }

    /// Waits until `bytes` may be sent; true when it had to wait.
    pub(crate) async fn throttle(&self, bytes: u64) -> bool {
        if !self.enabled() {
            return false;
        }
        let wait = {
            let mut st = lock(&self.st);
            let cap = self.hint.unwrap_or(st.capacity);
            if cap <= 0.0 {
                return false;
            }
            let rate = cap * self.share;
            let now = Instant::now();
            let dt = now.saturating_duration_since(st.last).as_secs_f64();
            st.last = now;
            st.tokens = (st.tokens + dt * rate).min(self.burst);
            st.tokens -= to_f64(bytes);
            if st.tokens >= 0.0 {
                return false;
            }
            Duration::from_secs_f64((-st.tokens / rate).min(3600.0))
        };
        tokio::time::sleep(wait).await;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn budget_lets_one_oversized_request_run_alone() {
        let b = ByteBudget::new(10);
        let (big, _) = b.acquire(100).await;
        let small = tokio::time::timeout(Duration::from_secs(1), b.acquire(1)).await;
        assert!(
            small.is_err(),
            "a second request waits behind the oversized one"
        );
        drop(big);
        let (g1, _) = b.acquire(6).await;
        let (g2, _) = b.acquire(4).await;
        let third = tokio::time::timeout(Duration::from_secs(1), b.acquire(1)).await;
        assert!(third.is_err(), "the cap holds");
        drop((g1, g2));
    }

    #[tokio::test(start_paused = true)]
    async fn limiter_spaces_uploads_at_the_share() {
        let l = ShareLimiter::new(0.5, 1 << 20, Some(10 << 20));
        // 5 MiB/s allowed, 1 MiB burst: 6 MiB take about one second.
        let t0 = Instant::now();
        for _ in 0..6 {
            l.throttle(1 << 20).await;
        }
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(900) && took <= Duration::from_millis(1300),
            "{took:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn share_of_one_is_off() {
        let l = ShareLimiter::new(1.0, 1 << 20, Some(1));
        let t0 = Instant::now();
        assert!(!l.throttle(1 << 30).await);
        assert_eq!(t0.elapsed(), Duration::ZERO);
    }

    fn put_slot(s: &StatsCore) -> &AtomicUsize {
        &s.put_window
    }

    fn window() -> Window {
        let stats = StatsCore::new(std::sync::Arc::new(lunix_iface::clock::SystemClock), 4, 4);
        Window::new(4, 1, 128, stats, put_slot)
    }

    /// Drives 40 virtual seconds of 1 MiB uploads at a fixed service time.
    async fn drive(w: &Window, window_bound: bool) {
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            for _ in 0..8 {
                w.success(1 << 20, Duration::from_millis(100), window_bound);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_app_limited_completion_does_not_raise_the_window() {
        let limited = window();
        drive(&limited, false).await;
        assert_eq!(limited.target(), 4, "app-limited completions never grow it");
        let bound = window();
        drive(&bound, true).await;
        assert!(
            bound.target() > 4,
            "window-bound completions do: {}",
            bound.target()
        );
        // Decreases are unchanged by the rule.
        limited.error();
        assert_eq!(limited.target(), 2);
    }
}
