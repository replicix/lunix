//! Concurrency control of the bulk and read paths: the AIMD window, the
//! in-flight byte cap and the share limiter of the bulk lane.

use std::collections::VecDeque;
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
/// runs alone. Admission is first come, first served: a request that does
/// not fit blocks the ones behind it, so a large request cannot be starved
/// by a stream of small ones that always fit.
pub(crate) struct ByteBudget {
    cap: u64,
    st: Mutex<BudgetState>,
    freed: Notify,
}

struct BudgetState {
    used: u64,
    next_ticket: u64,
    queue: VecDeque<u64>,
}

pub(crate) struct BudgetGuard<'a> {
    budget: &'a ByteBudget,
    n: u64,
}

/// A place in the queue; leaving it (also by cancellation) lets the next one in.
struct Ticket<'a> {
    budget: &'a ByteBudget,
    id: u64,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        lock(&self.budget.st).queue.retain(|t| *t != self.id);
        self.budget.freed.notify_waiters();
    }
}

impl ByteBudget {
    pub(crate) fn new(cap: u64) -> Self {
        Self {
            cap,
            st: Mutex::new(BudgetState {
                used: 0,
                next_ticket: 0,
                queue: VecDeque::new(),
            }),
            freed: Notify::new(),
        }
    }

    /// The guard, and whether the call had to wait for room.
    pub(crate) async fn acquire(&self, n: u64) -> (BudgetGuard<'_>, bool) {
        let ticket = {
            let mut st = lock(&self.st);
            let id = st.next_ticket;
            st.next_ticket += 1;
            st.queue.push_back(id);
            Ticket { budget: self, id }
        };
        let mut waited = false;
        loop {
            // Register before checking so a release in between is not missed.
            let notified = self.freed.notified();
            {
                let mut st = lock(&self.st);
                let first = st.queue.front() == Some(&ticket.id);
                let fits = st.used == 0 || st.used.saturating_add(n) <= self.cap;
                // Only a full cap counts as held back; waiting for a turn
                // behind a request that will fit as well is not a limit.
                waited |= !fits;
                if first && fits {
                    st.used = st.used.saturating_add(n);
                    drop(st);
                    // Leaves the queue and wakes the next in line.
                    drop(ticket);
                    return (BudgetGuard { budget: self, n }, waited);
                }
            }
            notified.await;
        }
    }
}

impl Drop for BudgetGuard<'_> {
    fn drop(&mut self) {
        {
            let mut st = lock(&self.budget.st);
            st.used = st.used.saturating_sub(self.n);
        }
        self.budget.freed.notify_waiters();
    }
}

#[derive(Debug)]
struct Share {
    /// The highest aggregate rate delivered over a `PEAK_BUCKET` in which the
    /// lane always had work queued (0: none yet).
    peak: f64,
    buckets_done: u32,
    bucket_start: Instant,
    bucket_bytes: f64,
    /// Every completion of the bucket so far was backlogged.
    bucket_clean: bool,
    /// The window target the lane last saw, and since when it has held it.
    target: usize,
    target_since: Instant,
    tokens: f64,
    last: Instant,
}

/// Length of the buckets the delivered rate is measured over.
const PEAK_BUCKET: Duration = Duration::from_secs(5);
/// How long the window must have held still before the limiter engages: longer
/// than an upward probe takes to be judged (it is settled, measured and
/// reverted within about nine to eleven seconds), shorter than the stretches
/// the window then holds (about fourteen).
const WINDOW_SETTLE: Duration = Duration::from_secs(12);
/// Buckets measured before the limiter starts to limit.
const LEARN_BUCKETS: u32 = 2;

/// A token bucket at `share` of the goodput (ADR-28): the configured hint
/// (what `doctor` measured) or the lane's own measurement, the best aggregate
/// rate it delivered over a bucket while it had work queued. The lane does not
/// limit itself while it learns (two buckets, and until the window has held
/// still for one), and it never learns from a lightly loaded
/// bucket (it would then hold a later burst to a fraction of an idle rate).
/// `share >= 1` turns it off.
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
                peak: 0.0,
                buckets_done: 0,
                bucket_start: Instant::now(),
                bucket_bytes: 0.0,
                bucket_clean: true,
                target: 0,
                target_since: Instant::now(),
                tokens: burst,
                last: Instant::now(),
            }),
        }
    }

    fn enabled(&self) -> bool {
        self.share < 1.0
    }

    /// A congestion signal: the peak is stale until proven again.
    pub(crate) fn congestion(&self) {
        lock(&self.st).peak *= 0.5;
    }

    /// An upload of `bytes` completed; `backlogged` when work was queued
    /// behind it (the window or the limiter, not a lack of work, was the limit).
    pub(crate) fn observe(&self, bytes: u64, backlogged: bool, target: usize) {
        if !self.enabled() {
            return;
        }
        let mut st = lock(&self.st);
        if st.target != target {
            st.target = target;
            st.target_since = Instant::now();
        }
        st.bucket_bytes += to_f64(bytes);
        st.bucket_clean &= backlogged;
        let now = Instant::now();
        let span = now.saturating_duration_since(st.bucket_start);
        if span >= PEAK_BUCKET {
            if st.bucket_clean {
                let rate = st.bucket_bytes / span.as_secs_f64();
                st.peak = st.peak.max(rate);
                st.buckets_done = st.buckets_done.saturating_add(1);
            }
            st.bucket_bytes = 0.0;
            st.bucket_clean = true;
            st.bucket_start = now;
        }
    }

    /// Waits until `bytes` may be sent; true when it had to wait.
    pub(crate) async fn throttle(&self, bytes: u64) -> bool {
        if !self.enabled() {
            return false;
        }
        let wait = {
            let mut st = lock(&self.st);
            let cap = match self.hint {
                Some(h) => h,
                // Learned, and the window has stopped moving: a limiter that
                // engaged while the window was still probing would freeze it
                // wherever the probe happened to be (a window with queued work
                // held back by the limiter is not fed to the policy).
                None if st.buckets_done >= LEARN_BUCKETS
                    && Instant::now().saturating_duration_since(st.target_since)
                        >= WINDOW_SETTLE =>
                {
                    st.peak
                }
                None => 0.0,
            };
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

    /// Eight uploaders pipeline 16 MiB bodies under a 32 MiB cap; a 24 MiB
    /// request must still get in.
    #[tokio::test(start_paused = true)]
    async fn a_large_request_is_not_starved_by_a_stream_of_small_ones() {
        let b = std::sync::Arc::new(ByteBudget::new(32 << 20));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let (b, stop) = (b.clone(), stop.clone());
            workers.push(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let (g, _) = b.acquire(16 << 20).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    drop(g);
                }
            }));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        let big = tokio::time::timeout(Duration::from_secs(10), b.acquire(24 << 20)).await;
        stop.store(true, Ordering::Relaxed);
        assert!(big.is_ok(), "the 24 MiB request waited for ever");
        drop(big);
        for w in workers {
            w.await.expect("worker");
        }
    }

    /// A request that leaves the queue (is cancelled) does not block the ones behind it.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_waiter_leaves_the_queue() {
        let b = ByteBudget::new(10);
        let (held, _) = b.acquire(10).await;
        let giving_up = tokio::time::timeout(Duration::from_secs(1), b.acquire(10)).await;
        assert!(giving_up.is_err());
        drop(held);
        let (_g, _) = tokio::time::timeout(Duration::from_secs(1), b.acquire(10))
            .await
            .expect("the cancelled waiter no longer blocks");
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
