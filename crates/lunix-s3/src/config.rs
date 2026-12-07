//! Tunables of one backend. Every default is the plan's (M3 steps 3-7).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use lunix_iface::clock::{Clock, Rng, SeededRng, SystemClock};
use lunix_iface::{Error, Result};
use object_store::PutMultipartOptions;

/// Adds provider-specific options to a multipart upload (the request that asks
/// for a conditional `CompleteMultipartUpload`). `object_store` 0.14 cannot
/// express it, so a caller that found the provider honours it supplies the
/// hook; the fault store's tests do.
pub type MultipartHook = Arc<dyn Fn(&mut PutMultipartOptions) + Send + Sync>;

/// Configuration of a [`crate::AsyncBackend`].
#[derive(Clone)]
pub struct BackendConfig {
    /// Objects above this size go multipart (`put_large`). Default 32 MiB.
    pub multipart_threshold: u64,
    /// Multipart part size. Default 16 MiB.
    pub part_size: u64,
    /// Parts of one upload in flight at once. Default 4.
    pub part_concurrency: usize,
    /// Connections of the flush lane. Default 3.
    pub flush_conns: usize,
    /// In-flight bytes of the bulk PUT lane. Default 32 MiB.
    pub upload_inflight_max: u64,
    /// Share of the measured goodput the bulk lane may use; 1.0 or more turns
    /// the limiter off. Default 0.8.
    pub upload_share: f64,
    /// Goodput in bytes per second measured elsewhere (doctor); `None`
    /// uses the lane's own estimate.
    pub goodput_hint: Option<u64>,
    /// First, smallest and largest window of the PUT and GET AIMD windows.
    pub window_initial: usize,
    /// See `window_initial`.
    pub window_min: usize,
    /// See `window_initial`.
    pub window_max: usize,
    /// Slots of the GET window that only `Demand` reads may use.
    pub demand_reserve: usize,
    /// A hedge fires after at least this long. Default 20 ms.
    pub hedge_min: Duration,
    /// Extra requests hedging may add, as a fraction of demand GETs. Default
    /// 0.05; 0 turns hedging off.
    pub hedge_budget: f64,
    /// Requests the hedge budget and the p95 estimate look back over. Default 1000.
    pub hedge_window: usize,
    /// Longest one call retries. Default 30 s.
    pub call_cap: Duration,
    /// Time limit of one attempt, before the size allowance. Default 30 s.
    pub request_timeout: Duration,
    /// Slowest transfer rate an attempt is allowed (bytes per second); the
    /// attempt limit grows by `bytes / min_rate`. Default 1 MiB/s.
    pub min_rate: u64,
    /// First retry backoff and its cap. Defaults 100 ms and 5 s.
    pub backoff_base: Duration,
    /// See `backoff_base`.
    pub backoff_max: Duration,
    /// Retries of a conditional PUT answered 409. Default `objcas::busy_retries()` (5).
    pub busy_retries: u32,
    /// Largest LIST page. Default 1000.
    pub list_max: usize,
    /// Largest ranged GET. Default 64 MiB.
    pub range_max: u64,
    /// Ask for `If-None-Match: *` on `CompleteMultipartUpload` (needs
    /// `multipart_hook`); off sends a plain complete.
    pub conditional_complete: bool,
    /// See [`MultipartHook`].
    pub multipart_hook: Option<MultipartHook>,
    /// `DeleteFence::permits` margin: no DELETE is sent from `valid_until` minus
    /// this on, and a fenced attempt is dropped there. Default 5 s (the spec's depth
    /// rule); `validate` refuses a margin below `delete_timeout`.
    pub delete_margin: Duration,
    /// Time limit of one DELETE attempt, and the timeout of the DELETE client.
    /// Default 5 s.
    pub delete_timeout: Duration,
    /// Time source (fences, `last_success_at`).
    pub clock: Arc<dyn Clock>,
    /// Jitter source.
    pub rng: Arc<dyn Rng>,
}

impl Default for BackendConfig {
    fn default() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self {
            multipart_threshold: 32 << 20,
            part_size: 16 << 20,
            part_concurrency: 4,
            flush_conns: 3,
            upload_inflight_max: 32 << 20,
            upload_share: 0.8,
            goodput_hint: None,
            window_initial: 4,
            window_min: 1,
            window_max: 128,
            demand_reserve: 4,
            hedge_min: Duration::from_millis(20),
            hedge_budget: 0.05,
            hedge_window: 1000,
            call_cap: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
            min_rate: 1 << 20,
            backoff_base: Duration::from_millis(100),
            backoff_max: Duration::from_secs(5),
            busy_retries: replicix_objcas::cas::busy_retries(),
            list_max: 1000,
            range_max: 64 << 20,
            conditional_complete: false,
            multipart_hook: None,
            delete_margin: Duration::from_secs(5),
            delete_timeout: Duration::from_secs(5),
            clock: Arc::new(SystemClock),
            // Jitter only: not secret, so a time-derived seed is enough.
            rng: Arc::new(SeededRng::new(
                u64::try_from(seed & u128::from(u64::MAX)).unwrap_or(1),
            )),
        }
    }
}

impl fmt::Debug for BackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackendConfig")
            .field("multipart_threshold", &self.multipart_threshold)
            .field("part_size", &self.part_size)
            .field("flush_conns", &self.flush_conns)
            .field("upload_inflight_max", &self.upload_inflight_max)
            .field("upload_share", &self.upload_share)
            .field("hedge_budget", &self.hedge_budget)
            .field("call_cap", &self.call_cap)
            .finish_non_exhaustive()
    }
}

impl BackendConfig {
    /// Refuses a configuration that cannot work (fail closed at open).
    pub fn validate(&self) -> Result<()> {
        let bad = |why: &'static str| Err(Error::Invalid { why });
        if self.window_min == 0 || self.window_min > self.window_max {
            return bad("AIMD window bounds are empty");
        }
        if !(self.window_min..=self.window_max).contains(&self.window_initial) {
            return bad("AIMD initial window is outside its bounds");
        }
        if self.flush_conns == 0 || self.part_concurrency == 0 {
            return bad("a lane or an upload needs at least one connection");
        }
        if self.upload_share.is_nan() || self.upload_share <= 0.0 || self.upload_share.is_infinite()
        {
            return bad("upload_share must be a positive number");
        }
        if !(0.0..=1.0).contains(&self.hedge_budget) {
            return bad("hedge_budget must be within 0 and 1");
        }
        if self.hedge_window == 0 || self.min_rate == 0 || self.list_max == 0 {
            return bad("hedge_window, min_rate and list_max must be positive");
        }
        if self.part_size < (5 << 20) {
            return bad("multipart parts below 5 MiB are refused by providers");
        }
        if self.multipart_threshold < self.part_size {
            return bad("multipart_threshold is below the part size");
        }
        if self.delete_timeout.is_zero() || self.delete_margin < self.delete_timeout {
            return bad("delete_margin must be at least delete_timeout, and both above zero");
        }
        if self.conditional_complete && self.multipart_hook.is_none() {
            return bad("conditional_complete needs a multipart_hook");
        }
        Ok(())
    }
}
