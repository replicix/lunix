//! `BackendStats`: lock-free counters of one backend (plan M3 step 8).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_iface::clock::Clock;

/// The pool a request went through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LaneKind {
    /// Commits, lease, keyring, head.
    Flush,
    /// Segments, packs, runs, deletes.
    Bulk,
    /// Demand reads.
    Demand,
    /// Prefetch reads.
    Prefetch,
    /// GC reads.
    Gc,
}

impl LaneKind {
    pub(crate) const ALL: [LaneKind; 5] = [
        LaneKind::Flush,
        LaneKind::Bulk,
        LaneKind::Demand,
        LaneKind::Prefetch,
        LaneKind::Gc,
    ];

    fn idx(self) -> usize {
        match self {
            LaneKind::Flush => 0,
            LaneKind::Bulk => 1,
            LaneKind::Demand => 2,
            LaneKind::Prefetch => 3,
            LaneKind::Gc => 4,
        }
    }

    /// A short name for logs and summaries.
    pub fn name(self) -> &'static str {
        match self {
            LaneKind::Flush => "flush",
            LaneKind::Bulk => "bulk",
            LaneKind::Demand => "demand",
            LaneKind::Prefetch => "prefetch",
            LaneKind::Gc => "gc",
        }
    }
}

/// The kind of one request to the bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReqKind {
    /// Whole-object GET.
    Get,
    /// Ranged GET.
    GetRange,
    /// HEAD.
    Head,
    /// PUT (single request).
    Put,
    /// DELETE.
    Delete,
    /// LIST (one per call; pages are not visible).
    List,
    /// Server-side copy.
    Copy,
    /// CreateMultipartUpload.
    MpCreate,
    /// UploadPart.
    MpPart,
    /// CompleteMultipartUpload.
    MpComplete,
    /// AbortMultipartUpload.
    MpAbort,
}

impl ReqKind {
    pub(crate) const ALL: [ReqKind; 11] = [
        ReqKind::Get,
        ReqKind::GetRange,
        ReqKind::Head,
        ReqKind::Put,
        ReqKind::Delete,
        ReqKind::List,
        ReqKind::Copy,
        ReqKind::MpCreate,
        ReqKind::MpPart,
        ReqKind::MpComplete,
        ReqKind::MpAbort,
    ];

    fn idx(self) -> usize {
        match self {
            ReqKind::Get => 0,
            ReqKind::GetRange => 1,
            ReqKind::Head => 2,
            ReqKind::Put => 3,
            ReqKind::Delete => 4,
            ReqKind::List => 5,
            ReqKind::Copy => 6,
            ReqKind::MpCreate => 7,
            ReqKind::MpPart => 8,
            ReqKind::MpComplete => 9,
            ReqKind::MpAbort => 10,
        }
    }

    /// A short name for logs and summaries.
    pub fn name(self) -> &'static str {
        match self {
            ReqKind::Get => "get",
            ReqKind::GetRange => "get_range",
            ReqKind::Head => "head",
            ReqKind::Put => "put",
            ReqKind::Delete => "delete",
            ReqKind::List => "list",
            ReqKind::Copy => "copy",
            ReqKind::MpCreate => "mp_create",
            ReqKind::MpPart => "mp_part",
            ReqKind::MpComplete => "mp_complete",
            ReqKind::MpAbort => "mp_abort",
        }
    }
}

const NK: usize = 11;
const NL: usize = 5;
/// `last_success_at` before any success.
const NEVER: u64 = u64::MAX;
/// Samples per latency block; each block's p50 and p95 feed an EWMA.
const BLOCK: usize = 32;

#[derive(Debug, Default)]
struct LaneLat {
    block: Vec<u64>,
    p50_us: Option<f64>,
    p95_us: Option<f64>,
}

impl LaneLat {
    fn push(&mut self, us: u64) {
        self.block.push(us);
        if self.block.len() < BLOCK {
            return;
        }
        self.block.sort_unstable();
        let at = |per_mille: usize| {
            self.block
                .get((self.block.len() - 1) * per_mille / 1000)
                .copied()
                .unwrap_or(0)
        };
        let (b50, b95) = (at(500), at(950));
        let mix = |old: Option<f64>, new: u64| {
            let new = u64_to_f64(new);
            Some(old.map_or(new, |o| o * 0.7 + new * 0.3))
        };
        self.p50_us = mix(self.p50_us, b50);
        self.p95_us = mix(self.p95_us, b95);
        self.block.clear();
    }
}

/// Microsecond counts are far below 2^53; the conversion is exact in practice.
fn u64_to_f64(v: u64) -> f64 {
    #[allow(clippy::cast_precision_loss)] // sample values stay far below 2^53
    {
        v as f64
    }
}

pub(crate) struct StatsCore {
    reqs: [[AtomicU64; NK]; NL],
    pub(crate) bytes_up: AtomicU64,
    pub(crate) bytes_down: AtomicU64,
    pub(crate) hedges_fired: AtomicU64,
    pub(crate) hedges_won: AtomicU64,
    pub(crate) hedges_denied: AtomicU64,
    pub(crate) retries: AtomicU64,
    pub(crate) s409: AtomicU64,
    pub(crate) s412: AtomicU64,
    pub(crate) s5xx: AtomicU64,
    pub(crate) in_flight: AtomicUsize,
    pub(crate) put_window: AtomicUsize,
    pub(crate) get_window: AtomicUsize,
    last_success_ms: AtomicU64,
    lat: [Mutex<LaneLat>; NL],
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for StatsCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatsCore").finish_non_exhaustive()
    }
}

impl StatsCore {
    pub(crate) fn new(clock: Arc<dyn Clock>, put_window: usize, get_window: usize) -> Arc<Self> {
        Arc::new(Self {
            reqs: Default::default(),
            bytes_up: AtomicU64::new(0),
            bytes_down: AtomicU64::new(0),
            hedges_fired: AtomicU64::new(0),
            hedges_won: AtomicU64::new(0),
            hedges_denied: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            s409: AtomicU64::new(0),
            s412: AtomicU64::new(0),
            s5xx: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
            put_window: AtomicUsize::new(put_window),
            get_window: AtomicUsize::new(get_window),
            last_success_ms: AtomicU64::new(NEVER),
            lat: Default::default(),
            clock,
        })
    }

    pub(crate) fn request(&self, lane: LaneKind, kind: ReqKind) {
        // Counters carry no ordering duty: they are read for reports.
        if let Some(c) = self.reqs.get(lane.idx()).and_then(|l| l.get(kind.idx())) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn add(&self, counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn success(&self, lane: LaneKind, latency: Duration) {
        let now = self.clock.monotonic();
        let ms = u64::try_from(now.as_millis()).unwrap_or(NEVER - 1);
        self.last_success_ms.store(ms, Ordering::Relaxed);
        let us = u64::try_from(latency.as_micros()).unwrap_or(u64::MAX);
        if let Some(m) = self.lat.get(lane.idx()) {
            m.lock().unwrap_or_else(|p| p.into_inner()).push(us);
        }
    }
}

/// A handle on the counters of a backend. Cheap to clone.
#[derive(Clone, Debug)]
pub struct BackendStats {
    pub(crate) core: Arc<StatsCore>,
}

impl BackendStats {
    /// Requests of `kind` sent through `lane`, failed ones included.
    pub fn requests(&self, lane: LaneKind, kind: ReqKind) -> u64 {
        self.core
            .reqs
            .get(lane.idx())
            .and_then(|l| l.get(kind.idx()))
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    /// Requests of `kind` over all lanes.
    pub fn requests_of(&self, kind: ReqKind) -> u64 {
        LaneKind::ALL.iter().map(|l| self.requests(*l, kind)).sum()
    }

    /// All requests.
    pub fn total_requests(&self) -> u64 {
        ReqKind::ALL.iter().map(|k| self.requests_of(*k)).sum()
    }

    /// Payload bytes sent in PUTs and parts.
    pub fn bytes_up(&self) -> u64 {
        self.core.bytes_up.load(Ordering::Relaxed)
    }

    /// Object bytes announced by successful GET responses.
    pub fn bytes_down(&self) -> u64 {
        self.core.bytes_down.load(Ordering::Relaxed)
    }

    /// Hedge requests sent.
    pub fn hedges_fired(&self) -> u64 {
        self.core.hedges_fired.load(Ordering::Relaxed)
    }

    /// Hedges whose response arrived before the original's.
    pub fn hedges_won(&self) -> u64 {
        self.core.hedges_won.load(Ordering::Relaxed)
    }

    /// Hedges the budget refused.
    pub fn hedges_budget_denied(&self) -> u64 {
        self.core.hedges_denied.load(Ordering::Relaxed)
    }

    /// Attempts repeated after a transient failure.
    pub fn retries(&self) -> u64 {
        self.core.retries.load(Ordering::Relaxed)
    }

    /// Requests answered 409.
    pub fn conflicts_409(&self) -> u64 {
        self.core.s409.load(Ordering::Relaxed)
    }

    /// Requests answered 412.
    pub fn precondition_412(&self) -> u64 {
        self.core.s412.load(Ordering::Relaxed)
    }

    /// Requests answered 5xx.
    pub fn server_5xx(&self) -> u64 {
        self.core.s5xx.load(Ordering::Relaxed)
    }

    /// Requests on the wire now.
    pub fn in_flight(&self) -> usize {
        self.core.in_flight.load(Ordering::Relaxed)
    }

    /// The PUT window (AIMD target).
    pub fn put_window(&self) -> usize {
        self.core.put_window.load(Ordering::Relaxed)
    }

    /// The GET window (AIMD target).
    pub fn get_window(&self) -> usize {
        self.core.get_window.load(Ordering::Relaxed)
    }

    /// EWMA of the p50 and p95 request latency of `lane`; `None` before 32 samples.
    pub fn latency(&self, lane: LaneKind) -> Option<(Duration, Duration)> {
        let m = self.core.lat.get(lane.idx())?;
        let g = m.lock().unwrap_or_else(|p| p.into_inner());
        let (p50, p95) = (g.p50_us?, g.p95_us?);
        Some((
            Duration::from_secs_f64(p50.max(0.0) / 1e6),
            Duration::from_secs_f64(p95.max(0.0) / 1e6),
        ))
    }

    /// Monotonic time (the backend clock) of the last success.
    pub fn last_success_at(&self) -> Option<Duration> {
        match self.core.last_success_ms.load(Ordering::Relaxed) {
            NEVER => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }

    /// One line for reports: requests per kind, bytes, hedges, retries, statuses.
    pub fn summary(&self) -> String {
        let kinds: Vec<String> = ReqKind::ALL
            .iter()
            .filter_map(|k| {
                let n = self.requests_of(*k);
                (n > 0).then(|| format!("{}={n}", k.name()))
            })
            .collect();
        format!(
            "requests {} [{}] up={}B down={}B hedges fired={} won={} denied={} retries={} 409={} 412={} 5xx={}",
            self.total_requests(),
            kinds.join(" "),
            self.bytes_up(),
            self.bytes_down(),
            self.hedges_fired(),
            self.hedges_won(),
            self.hedges_budget_denied(),
            self.retries(),
            self.conflicts_409(),
            self.precondition_412(),
            self.server_5xx(),
        )
    }
}
