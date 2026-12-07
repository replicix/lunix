//! Hedging policy for demand reads (M3 step 6): when to fire, and the budget.

use std::sync::Mutex;
use std::time::Duration;

use crate::ring::Ring;

/// The p95 estimate is recomputed every this many samples.
const RECALC_EVERY: u32 = 32;
/// Samples before the estimate is trusted.
const MIN_SAMPLES: usize = 20;
/// Smallest read that says something about bandwidth.
const MEASURE_MIN_BYTES: u64 = 256 << 10;

struct State {
    ring: Ring,
    since_calc: u32,
    /// EWMA of the size-normalised p95, microseconds.
    p95_us: Option<f64>,
    /// EWMA of bytes per second of large reads (0: unknown).
    goodput: f64,
    tokens: f64,
}

pub(crate) struct Hedger {
    min: Duration,
    ratio: f64,
    cap: f64,
    st: Mutex<State>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn f(v: u64) -> f64 {
    // Microsecond and byte counts stay far below 2^53.
    #[allow(clippy::cast_precision_loss)]
    {
        v as f64
    }
}

impl Hedger {
    /// `ratio` extra requests per request, at most `window * ratio` banked.
    pub(crate) fn new(min: Duration, ratio: f64, window: usize) -> Self {
        Self {
            min,
            ratio,
            cap: f(u64::try_from(window).unwrap_or(1000)) * ratio,
            st: Mutex::new(State {
                ring: Ring::new(window),
                since_calc: 0,
                p95_us: None,
                goodput: 0.0,
                tokens: 0.0,
            }),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.ratio > 0.0
    }

    /// A demand GET starts: refills the budget.
    pub(crate) fn on_request(&self) {
        let mut st = lock(&self.st);
        st.tokens = (st.tokens + self.ratio).min(self.cap);
    }

    /// Takes one hedge from the budget.
    pub(crate) fn try_spend(&self) -> bool {
        let mut st = lock(&self.st);
        if st.tokens >= 1.0 {
            st.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn transfer_time(goodput: f64, size: u64) -> Duration {
        if goodput <= 0.0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64((f(size) / goodput).min(3600.0))
    }

    /// How long a read of `size` bytes may be outstanding before a hedge:
    /// the normalised p95 plus the transfer time of this size, never below
    /// `hedge_min`.
    pub(crate) fn delay(&self, size: u64) -> Duration {
        let st = lock(&self.st);
        let est = match st.p95_us {
            Some(p) if st.ring.len() >= MIN_SAMPLES => {
                Duration::from_secs_f64(p.max(0.0) / 1e6) + Self::transfer_time(st.goodput, size)
            }
            _ => Duration::ZERO,
        };
        est.max(self.min)
    }

    /// A read of `size` bytes took `latency` end to end.
    pub(crate) fn record(&self, size: u64, latency: Duration) {
        let mut st = lock(&self.st);
        if size >= MEASURE_MIN_BYTES && !latency.is_zero() {
            let rate = f(size) / latency.as_secs_f64();
            st.goodput = if st.goodput == 0.0 {
                rate
            } else {
                st.goodput * 0.9 + rate * 0.1
            };
        }
        let norm = latency.saturating_sub(Self::transfer_time(st.goodput, size));
        st.ring
            .push(u64::try_from(norm.as_micros()).unwrap_or(u64::MAX));
        st.since_calc += 1;
        if st.since_calc >= RECALC_EVERY && st.ring.len() >= MIN_SAMPLES {
            st.since_calc = 0;
            if let Some(p) = st.ring.quantile(950) {
                let p = f(p);
                st.p95_us = Some(st.p95_us.map_or(p, |o| o * 0.7 + p * 0.3));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_is_five_percent() {
        let h = Hedger::new(Duration::from_millis(20), 0.05, 1000);
        let mut spent = 0;
        for _ in 0..2000 {
            h.on_request();
            if h.try_spend() {
                spent += 1;
            }
        }
        assert!((99..=100).contains(&spent), "{spent}");
    }

    #[test]
    fn zero_budget_never_spends() {
        let h = Hedger::new(Duration::from_millis(20), 0.0, 1000);
        for _ in 0..100 {
            h.on_request();
            assert!(!h.try_spend());
        }
        assert!(!h.enabled());
    }

    #[test]
    fn delay_follows_the_tail_and_has_a_floor() {
        let h = Hedger::new(Duration::from_millis(20), 0.05, 1000);
        assert_eq!(h.delay(1000), Duration::from_millis(20));
        for i in 0..200u64 {
            h.record(1000, Duration::from_millis(30 + i % 10));
        }
        let d = h.delay(1000);
        assert!(
            d >= Duration::from_millis(30) && d <= Duration::from_millis(40),
            "{d:?}"
        );
    }
}
