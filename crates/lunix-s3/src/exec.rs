//! The request machinery shared by every operation: admission (lanes,
//! windows, byte cap, share limiter), the attempt timeout, the retry loop with
//! jittered backoff under the 30 s call cap, the AIMD feed and the hedge race.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::future::{select, BoxFuture, Either};
use futures::StreamExt;
use lunix_iface::gc::DeleteFence;
use lunix_iface::{Error, Result};
use object_store::path::Path;
use object_store::{GetOptions, GetRange, GetResult, ObjectStore, PutMode};
use replicix_objcas::cas::{classify, CasCode};
use replicix_upload_concurrency::{ConcurrencyGate, ConcurrencyPermit};
use tokio::runtime::Handle;
use tokio::time::Instant;

use crate::config::BackendConfig;
use crate::error::{map_store_error, retryable, timed_out, transient};
use crate::hedge::Hedger;
use crate::instrument::Instrumented;
use crate::stats::{BackendStats, LaneKind, StatsCore};
use crate::types::{ReadClass, Version};
use crate::window::{BudgetGuard, ByteBudget, ShareLimiter, Window};

/// The longest life of one call that moves `bytes`: the call cap plus the time
/// the bytes need at `min_rate`. It is the client's own deadline span (a
/// multipart upload has one such span for the whole upload, parts and
/// completion included), exported so the daemon's grace floor uses the same
/// number.
#[must_use]
pub fn call_span(cfg: &BackendConfig, bytes: u64) -> Duration {
    cfg.call_cap
        .saturating_add(Duration::from_secs(bytes / cfg.min_rate.max(1)))
}

/// The stores of a backend, one per pool, so that a bulk upload cannot hold a
/// connection a commit needs.
///
/// Outside the crate the only constructor is [`LaneStores::single`] (tests and
/// fake stores); a real client is built by `AsyncBackend::open`, which alone
/// builds the DELETE store: a client with no retry layer, a 5 s timeout, so
/// that nothing but the call's own fence-checked attempt can send a DELETE.
#[derive(Clone)]
pub struct LaneStores {
    /// Commits, lease, keyring, head.
    pub(crate) flush: Arc<dyn ObjectStore>,
    /// Segments, packs, runs.
    pub(crate) bulk: Arc<dyn ObjectStore>,
    /// DELETEs (see above).
    pub(crate) delete: Arc<dyn ObjectStore>,
    /// Demand reads.
    pub(crate) demand: Arc<dyn ObjectStore>,
    /// Prefetch reads.
    pub(crate) prefetch: Arc<dyn ObjectStore>,
    /// GC reads.
    pub(crate) gc: Arc<dyn ObjectStore>,
}

impl LaneStores {
    /// One store behind every pool, DELETE included: for fake stores, which
    /// have no retry layer of their own.
    pub fn single(store: Arc<dyn ObjectStore>) -> Self {
        Self {
            flush: store.clone(),
            bulk: store.clone(),
            delete: store.clone(),
            demand: store.clone(),
            prefetch: store.clone(),
            gc: store,
        }
    }
}

/// Which pool a request is admitted through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pool {
    Flush,
    Bulk,
    /// DELETEs: the bulk lane's window, a client that never retries on its own.
    Delete,
    Read(ReadClass),
}

/// How one attempt failed.
pub(crate) enum Fail {
    /// The store's answer: retried when transient, else mapped.
    Store(object_store::Error),
    /// A decision of ours (a cap, a mismatch): no retry.
    Final(Error),
    /// A conditional PUT's 409 that outlasted its retries.
    Busy,
}

impl From<object_store::Error> for Fail {
    fn from(e: object_store::Error) -> Self {
        Fail::Store(e)
    }
}

/// How a call ended without a value.
pub(crate) enum RunErr {
    Busy,
    Fenced { sent: bool },
    Failed(Error),
}

impl RunErr {
    /// For callers that never see `Busy` or `Fenced`.
    pub(crate) fn into_error(self, op: &'static str, key: &str) -> Error {
        match self {
            RunErr::Failed(e) => e,
            RunErr::Busy => transient(op, key, "conditional write conflict outlasted its retries"),
            RunErr::Fenced { .. } => Error::Refused {
                why: "delete fence expired",
            },
        }
    }
}

pub(crate) struct Call<'a> {
    pub(crate) op: &'static str,
    pub(crate) key: &'a str,
    pub(crate) pool: Pool,
    /// Bytes the request moves (the body, the range, or the caller's bound).
    pub(crate) bytes: u64,
    pub(crate) fence: Option<&'a DeleteFence>,
    /// When the call must be over: `Core::deadline` of the operation, shared
    /// by every request it makes (retries, read-backs, HEADs).
    pub(crate) deadline: Instant,
}

pub(crate) struct Admit<'a> {
    _slot: ConcurrencyPermit<'a>,
    _bytes: Option<BudgetGuard<'a>>,
    /// The request waited for the byte cap or the share limiter.
    pub(crate) held_back: bool,
}

pub(crate) struct Core {
    pub(crate) id: String,
    pub(crate) handle: Handle,
    pub(crate) cfg: BackendConfig,
    pub(crate) stats: Arc<StatsCore>,
    stores: LaneStores,
    flush_gate: ConcurrencyGate,
    put_win: Window,
    get_win: Window,
    bytes: ByteBudget,
    share: ShareLimiter,
    /// When a bulk request last waited for the byte cap or the share limiter.
    last_held: Mutex<Option<Instant>>,
    bulk_turn: tokio::sync::Mutex<()>,
    hedger: Hedger,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

fn mk_put_window(s: &StatsCore) -> &std::sync::atomic::AtomicUsize {
    &s.put_window
}

fn mk_get_window(s: &StatsCore) -> &std::sync::atomic::AtomicUsize {
    &s.get_window
}

impl Core {
    pub(crate) fn new(
        id: &str,
        handle: Handle,
        raw: LaneStores,
        cfg: BackendConfig,
    ) -> Result<Arc<Self>> {
        cfg.validate()?;
        let stats = StatsCore::new(cfg.clock.clone(), cfg.window_initial, cfg.window_initial);
        let wrap = |s: Arc<dyn ObjectStore>, lane| Instrumented::wrap(s, lane, stats.clone());
        let stores = LaneStores {
            flush: wrap(raw.flush, LaneKind::Flush),
            bulk: wrap(raw.bulk, LaneKind::Bulk),
            delete: wrap(raw.delete, LaneKind::Bulk),
            demand: wrap(raw.demand, LaneKind::Demand),
            prefetch: wrap(raw.prefetch, LaneKind::Prefetch),
            gc: wrap(raw.gc, LaneKind::Gc),
        };
        Ok(Arc::new(Self {
            id: id.to_string(),
            handle,
            flush_gate: ConcurrencyGate::new(cfg.flush_conns),
            put_win: Window::new(
                cfg.window_initial,
                cfg.window_min,
                cfg.window_max,
                stats.clone(),
                mk_put_window,
            ),
            get_win: Window::new(
                cfg.window_initial,
                cfg.window_min,
                cfg.window_max,
                stats.clone(),
                mk_get_window,
            ),
            last_held: Mutex::new(None),
            bulk_turn: tokio::sync::Mutex::new(()),
            bytes: ByteBudget::new(cfg.upload_inflight_max),
            share: ShareLimiter::new(cfg.upload_share, cfg.upload_inflight_max, cfg.goodput_hint),
            hedger: Hedger::new(cfg.hedge_min, cfg.hedge_budget, cfg.hedge_window),
            stats,
            stores,
            cfg,
        }))
    }

    pub(crate) fn stats(&self) -> BackendStats {
        BackendStats {
            core: self.stats.clone(),
        }
    }

    pub(crate) fn store(&self, pool: Pool) -> &Arc<dyn ObjectStore> {
        match pool {
            Pool::Flush => &self.stores.flush,
            Pool::Bulk => &self.stores.bulk,
            Pool::Delete => &self.stores.delete,
            Pool::Read(ReadClass::Demand) => &self.stores.demand,
            Pool::Read(ReadClass::Prefetch) => &self.stores.prefetch,
            Pool::Read(ReadClass::Gc) => &self.stores.gc,
        }
    }

    pub(crate) async fn admit(&self, pool: Pool, bytes: u64) -> Admit<'_> {
        match pool {
            Pool::Flush => Admit {
                _slot: self.flush_gate.acquire().await,
                _bytes: None,
                held_back: false,
            },
            Pool::Bulk | Pool::Delete => {
                // First come, first served: the gate wakes every waiter and a
                // task that just released a slot can take it again before any
                // of them runs, which starves the queue. One turn at a time
                // through slot, byte cap and limiter makes the order fair.
                let _turn = self.bulk_turn.lock().await;
                let slot = self.put_win.gate.acquire().await;
                let (guard, waited_bytes) = self.bytes.acquire(bytes).await;
                let waited_share = self.share.throttle(bytes).await;
                let held_back = waited_bytes || waited_share;
                if held_back {
                    *self.last_held.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(Instant::now());
                }
                Admit {
                    _slot: slot,
                    _bytes: Some(guard),
                    held_back,
                }
            }
            Pool::Read(ReadClass::Demand) => Admit {
                _slot: self
                    .get_win
                    .gate
                    .acquire_priority(self.cfg.demand_reserve)
                    .await,
                _bytes: None,
                held_back: false,
            },
            Pool::Read(ReadClass::Prefetch | ReadClass::Gc) => Admit {
                _slot: self.get_win.gate.acquire().await,
                _bytes: None,
                held_back: false,
            },
        }
    }

    /// The end of a call that moves `bytes`: the call cap plus the time the
    /// bytes need at `min_rate` (a 16 MiB body cannot move in 30 s on a slow
    /// link; bodies of a few KiB get the plain cap).
    pub(crate) fn deadline(&self, bytes: u64) -> Instant {
        Instant::now() + call_span(&self.cfg, bytes)
    }

    pub(crate) fn attempt_limit(&self, bytes: u64) -> Duration {
        self.cfg
            .request_timeout
            .saturating_add(Duration::from_secs(bytes / self.cfg.min_rate.max(1)))
    }

    pub(crate) fn congestion(&self, pool: Pool) {
        match pool {
            Pool::Bulk | Pool::Delete => {
                self.put_win.error();
                self.share.congestion();
            }
            Pool::Read(_) => self.get_win.error(),
            Pool::Flush => {}
        }
    }

    /// Whether the window was what limited the pool when a request that has
    /// not released its slot yet completed: the window was full, and nothing
    /// else (byte cap, share limiter) has held uploads back for a second.
    pub(crate) fn window_bound(&self, pool: Pool, held_back: bool) -> bool {
        let recently_held = self
            .last_held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
        match pool {
            Pool::Bulk | Pool::Delete => {
                !held_back
                    && !recently_held
                    && self.put_win.gate.in_flight() >= self.put_win.target()
            }
            Pool::Read(_) => self.get_win.gate.in_flight() >= self.get_win.target(),
            Pool::Flush => false,
        }
    }

    pub(crate) fn feed(
        &self,
        pool: Pool,
        bytes: u64,
        took: Duration,
        window_bound: bool,
        held_back: bool,
    ) {
        if bytes == 0 {
            return;
        }
        match pool {
            Pool::Bulk | Pool::Delete => {
                self.put_win.success(bytes, took, window_bound);
                self.share
                    .observe(bytes, window_bound || held_back, self.put_win.target());
            }
            Pool::Read(_) => self.get_win.success(bytes, took, window_bound),
            Pool::Flush => {}
        }
    }

    pub(crate) fn jittered(&self, backoff: Duration) -> Duration {
        let ms = u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX);
        let half = ms / 2;
        let extra = self.cfg.rng.next_u64() % half.saturating_add(1);
        Duration::from_millis(half.saturating_add(extra))
    }

    /// Runs `f` until it succeeds, fails for good, or the call cap is spent.
    /// `f` returns the value and the bytes it moved (for the AIMD feed).
    pub(crate) async fn run<'a, T, F>(
        &'a self,
        call: Call<'a>,
        mut f: F,
    ) -> std::result::Result<T, RunErr>
    where
        F: FnMut(&'a Arc<dyn ObjectStore>) -> BoxFuture<'a, std::result::Result<(T, u64), Fail>>,
    {
        let mut backoff = self.cfg.backoff_base;
        let mut sent = false;
        let mut last: Option<Error> = None;
        let store = self.store(call.pool);
        loop {
            let slot =
                match tokio::time::timeout_at(call.deadline, self.admit(call.pool, call.bytes))
                    .await
                {
                    Ok(slot) => slot,
                    Err(_) => {
                        return Err(RunErr::Failed(
                            last.unwrap_or_else(|| timed_out(call.op, call.key)),
                        ))
                    }
                };
            if let Some(fence) = call.fence {
                if !fence.permits(self.cfg.clock.monotonic(), self.cfg.delete_margin) {
                    return Err(RunErr::Fenced { sent });
                }
            }
            sent = true;
            let t0 = Instant::now();
            let base = if call.pool == Pool::Delete {
                self.cfg.delete_timeout
            } else {
                self.attempt_limit(call.bytes)
            };
            let mut limit = base.min(call.deadline.saturating_duration_since(t0));
            if let Some(fence) = call.fence {
                // The request is dropped at the fence, whatever it is still
                // doing (connecting, following a redirect, waiting for a reply).
                let left = fence
                    .valid_until
                    .saturating_sub(self.cfg.delete_margin)
                    .saturating_sub(self.cfg.clock.monotonic());
                limit = limit.min(left);
            }
            if limit.is_zero() {
                return Err(RunErr::Failed(
                    last.unwrap_or_else(|| timed_out(call.op, call.key)),
                ));
            }
            let res = tokio::time::timeout(limit, f(store)).await;
            let took = t0.elapsed();
            let slot_held = slot.held_back;
            let bound = self.window_bound(call.pool, slot_held);
            drop(slot);
            let err = match res {
                Ok(Ok((v, moved))) => {
                    self.feed(call.pool, moved, took, bound, slot_held);
                    return Ok(v);
                }
                Ok(Err(Fail::Final(e))) => return Err(RunErr::Failed(e)),
                Ok(Err(Fail::Busy)) => return Err(RunErr::Busy),
                Ok(Err(Fail::Store(e))) => {
                    if !retryable(&e) {
                        return Err(RunErr::Failed(map_store_error(call.op, call.key, &e)));
                    }
                    self.congestion(call.pool);
                    map_store_error(call.op, call.key, &e)
                }
                Err(_elapsed) => {
                    self.congestion(call.pool);
                    timed_out(call.op, call.key)
                }
            };
            if call.fence.is_some() {
                // One attempt per fenced call: whether the lease is still
                // `Live` is the caller's to re-check before it asks again
                // (the outcome is ambiguous: the request may have landed).
                return Err(RunErr::Failed(err));
            }
            if (Instant::now() + backoff) >= call.deadline {
                tracing::warn!(backend = %self.id, op = call.op, "call cap reached; giving up for now");
                return Err(RunErr::Failed(err));
            }
            last = Some(err);
            self.stats.add(&self.stats.retries, 1);
            tokio::time::sleep(self.jittered(backoff)).await;
            backoff = backoff.saturating_mul(2).min(self.cfg.backoff_max);
        }
    }

    /// One request, or for a demand read a race of the request and a hedge.
    pub(crate) async fn hedged<'a, T: Send + 'a>(
        &'a self,
        class: ReadClass,
        size: u64,
        mk: &(dyn Fn() -> BoxFuture<'a, std::result::Result<T, Fail>> + Send + Sync),
    ) -> std::result::Result<T, Fail> {
        if class != ReadClass::Demand || !self.hedger.enabled() {
            return mk().await;
        }
        self.hedger.on_request();
        let t0 = Instant::now();
        let mut first = mk();
        let delay = self.hedger.delay(size);
        if let Ok(r) = tokio::time::timeout(delay, &mut first).await {
            if r.is_ok() {
                self.hedger.record(size, t0.elapsed());
            }
            return r;
        }
        if !self.hedger.try_spend() {
            self.stats.add(&self.stats.hedges_denied, 1);
            let r = first.await;
            if r.is_ok() {
                self.hedger.record(size, t0.elapsed());
            }
            return r;
        }
        self.stats.add(&self.stats.hedges_fired, 1);
        let second = mk();
        let (res, hedge_won) = match select(first, second).await {
            Either::Left((r1, other)) => match r1 {
                Ok(_) => (r1, false),
                Err(_) => match other.await {
                    Ok(v) => (Ok(v), true),
                    Err(_) => (r1, false),
                },
            },
            Either::Right((r2, other)) => match r2 {
                Ok(_) => (r2, true),
                Err(_) => (other.await, false),
            },
        };
        if res.is_ok() {
            if hedge_won {
                self.stats.add(&self.stats.hedges_won, 1);
            }
            self.hedger.record(size, t0.elapsed());
        }
        res
    }

    pub(crate) fn busy_or_store(err: object_store::Error, mode: &PutMode) -> Fail {
        if classify(&err, mode) == Some(CasCode::Busy) {
            Fail::Busy
        } else {
            Fail::Store(err)
        }
    }
}

fn corrupt(detail: &'static str) -> Fail {
    Fail::Final(Error::Corrupt {
        what: "object",
        detail,
    })
}

/// Collects a response body, never holding more than `cap` bytes.
async fn collect_capped(res: GetResult, cap: u64) -> std::result::Result<Bytes, Fail> {
    let announced = res.range.end.saturating_sub(res.range.start);
    let cap_usize =
        usize::try_from(cap).map_err(|_| corrupt("response cap does not fit memory"))?;
    let mut out = BytesMut::with_capacity(usize::try_from(announced.min(cap)).unwrap_or(0));
    let mut stream = res.into_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if out.len().saturating_add(chunk.len()) > cap_usize {
            return Err(corrupt("response longer than expected"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.freeze())
}

/// A whole-object GET, bounded by `max_len`; the body must match the size the
/// response announced.
pub(crate) async fn fetch_all(
    store: &Arc<dyn ObjectStore>,
    path: &Path,
    max_len: u64,
) -> std::result::Result<(Bytes, Version), Fail> {
    let res = store.get_opts(path, GetOptions::default()).await?;
    if res.meta.size > max_len {
        return Err(corrupt("object larger than its limit"));
    }
    let version = Version::from_parts(res.meta.e_tag.clone(), res.meta.version.clone());
    let announced = res.meta.size;
    let body = collect_capped(res, max_len).await?;
    if u64::try_from(body.len()).ok() != Some(announced) {
        return Err(corrupt("body length differs from the announced size"));
    }
    Ok((body, version))
}

/// A ranged GET that must return exactly the bytes asked for.
pub(crate) async fn fetch_range(
    store: &Arc<dyn ObjectStore>,
    path: &Path,
    range: std::ops::Range<u64>,
) -> std::result::Result<Bytes, Fail> {
    let expected = range.end.saturating_sub(range.start);
    let opts = GetOptions {
        range: Some(GetRange::Bounded(range.clone())),
        ..GetOptions::default()
    };
    let res = store.get_opts(path, opts).await?;
    if res.range != range {
        return Err(corrupt("response range differs from the request"));
    }
    let body = collect_capped(res, expected).await?;
    if u64::try_from(body.len()).ok() != Some(expected) {
        return Err(corrupt("short read"));
    }
    Ok(body)
}

pub(crate) fn boxed_all<'a>(
    store: &'a Arc<dyn ObjectStore>,
    path: &'a Path,
    max_len: u64,
) -> BoxFuture<'a, std::result::Result<(Bytes, Version), Fail>> {
    Box::pin(fetch_all(store, path, max_len))
}

pub(crate) fn boxed_range<'a>(
    store: &'a Arc<dyn ObjectStore>,
    path: &'a Path,
    range: std::ops::Range<u64>,
) -> BoxFuture<'a, std::result::Result<Bytes, Fail>> {
    Box::pin(fetch_range(store, path, range))
}
