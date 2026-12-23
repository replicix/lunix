//! Stream detection and prefetch (M11).
//!
//! The engine tells [`Readahead`] which chunks the guest reads
//! ([`Readahead::observe`]); a per-volume [`detect::Detector`] finds the
//! sequential streams among them, and a background task fetches the chunks
//! ahead of the stream through the tier's [`prefetch`] view, as coalesced
//! ranged GETs (the planner of M10 merges neighbours of one segment) of class
//! `Prefetch`: never hedged, behind demand in the backend's GET window (a
//! demand read may exceed the window by `demand_reserve`; prefetch may not), and
//! inserted in the slab with an in-memory prefetch tag that M12 reads to admit
//! the entry to the small queue only ([`Slab::is_prefetched`]).
//!
//! # The decision never blocks the caller
//!
//! [`Readahead::observe`] is one `try_send` on a bounded queue: no lock the
//! issuer holds, no await, no I/O, no allocation beyond the message. It is safe
//! on the engine's queue thread. A full queue drops the observation and counts
//! it (`events_dropped`): a lost observation can only make a stream look
//! broken, which costs speed, never correctness. Detection, the map lookups
//! that turn chunk numbers into hints (blocking, on `spawn_blocking`
//! threads) and the requests all run on the tier's runtime.
//!
//! # Bounds
//!
//! At most [`ReadaheadConfig::inflight_max_bytes`] (the plan: 64 MiB) and
//! [`ReadaheadConfig::inflight_max_requests`] (the plan: 8) of prefetch are in
//! flight per volume; a request is a run of at most [`detect::WINDOW_MAX`]
//! chunks of one stream, counted at its chunk count times the chunk size until
//! it ends. What does not fit waits in its stream's queue, where a seek
//! cancels it.
//!
//! # Integrity mode
//!
//! Readahead is a throughput feature, not a check. Prefetched bytes take the
//! same road as demand bytes: the tier's single flight, the pre-insert verify
//! of M10 (tag, length, id against the codec; a refusal is never cached), and
//! the engine's R1 check when the guest reads them from the slab. It adds no
//! read-back after a write and no read whose purpose is to detect anything: a
//! chunk is fetched only because a stream says the guest will read it, and
//! only when it is not already local or in the slab. Every guest read is one
//! access to the detector, however long (a 1 MiB read is one access, not
//! sixteen hits), and a stream needs four accesses in a row, each within two
//! chunks above the last, so a random pattern makes no prefetch at all at any
//! read size and the `integrity_no_extra_reads` tests of M10 are not affected.
//!
//! [`prefetch`]: crate::tier::TieredSegments::prefetch
//! [`Slab::is_prefetched`]: crate::slab::Slab::is_prefetched

pub mod detect;
mod pump;

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use lunix_format::Hint;
use lunix_iface::map::{entry_hint, BlockMap, ChunkNo};
use lunix_iface::Result;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::tier::TieredSegments;

pub use self::detect::StreamView;

/// Turns a chunk number into where its extent is. Blocking: it may read map
/// nodes, so the issuer calls it on `spawn_blocking` threads only.
pub trait Resolver: Send + Sync + 'static {
    /// The hint of `chunk`, or `None` for a hole or a chunk past the end.
    ///
    /// # Errors
    /// The map's own; the chunk is then not prefetched.
    fn resolve(&self, chunk: u64) -> Result<Option<Hint>>;
}

/// A [`Resolver`] over the volume's block map (the tip, dirty overlay first).
pub struct MapResolver {
    map: Arc<dyn BlockMap>,
}

impl MapResolver {
    /// Resolves through `map`.
    pub fn new(map: Arc<dyn BlockMap>) -> Self {
        Self { map }
    }
}

impl std::fmt::Debug for MapResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MapResolver")
    }
}

impl Resolver for MapResolver {
    fn resolve(&self, chunk: u64) -> Result<Option<Hint>> {
        if chunk >= self.map.chunk_count() {
            return Ok(None);
        }
        Ok(self.map.get(ChunkNo(chunk))?.as_ref().map(entry_hint))
    }
}

/// What a [`Readahead`] is tuned with. None of it has a default: the caller
/// names each ([`plan`](Self::plan) names the plan's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadaheadConfig {
    /// The volume's chunk size.
    pub chunk_size: u32,
    /// Bytes of prefetch in flight at once.
    pub inflight_max_bytes: u64,
    /// Prefetch requests in flight at once.
    pub inflight_max_requests: usize,
    /// Observations the queue holds before it drops (see the module
    /// documentation).
    pub event_queue: usize,
}

impl ReadaheadConfig {
    /// `prefetch_inflight_max` of the plan: 64 MiB in flight.
    pub const PLAN_INFLIGHT_BYTES: u64 = 64 << 20;
    /// The plan's cap on requests in flight.
    pub const PLAN_INFLIGHT_REQUESTS: usize = 8;
    /// Room for the observations of a burst of reads: one per guest read, and
    /// the issuer drains them as fast as it receives them.
    pub const PLAN_EVENT_QUEUE: usize = 1024;

    /// The plan's bounds for a volume of `chunk_size`.
    pub fn plan(chunk_size: u32) -> Self {
        Self {
            chunk_size,
            inflight_max_bytes: Self::PLAN_INFLIGHT_BYTES,
            inflight_max_requests: Self::PLAN_INFLIGHT_REQUESTS,
            event_queue: Self::PLAN_EVENT_QUEUE,
        }
    }

    fn check(&self) -> std::result::Result<(), ReadaheadError> {
        if self.chunk_size == 0 {
            return Err(ReadaheadError::Config("chunk_size is zero"));
        }
        if self.inflight_max_requests == 0 {
            return Err(ReadaheadError::Config("inflight_max_requests is zero"));
        }
        if self.inflight_max_bytes < u64::from(self.chunk_size) {
            return Err(ReadaheadError::Config(
                "inflight_max_bytes holds less than one chunk",
            ));
        }
        if self.event_queue == 0 {
            return Err(ReadaheadError::Config("event_queue is zero"));
        }
        Ok(())
    }
}

/// Why a [`Readahead`] cannot be built.
#[derive(Debug, thiserror::Error)]
pub enum ReadaheadError {
    /// The configuration is not usable.
    #[error("readahead configuration: {0}")]
    Config(&'static str),
}

/// The issuer's figures at one moment. The three counters of the plan
/// (`prefetch_issued`, `prefetch_used`, `prefetch_wasted`) are in
/// [`MissStats`](crate::tier::MissStats), in the tier's status; these are the
/// rest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadaheadStatus {
    /// The streams, most recently touched first.
    pub streams: Vec<StreamView>,
    /// Prefetch requests in flight now.
    pub inflight_requests: usize,
    /// Bytes counted in flight now (chunks times chunk size).
    pub inflight_bytes: u64,
    /// The most requests in flight at once so far.
    pub peak_requests: usize,
    /// The most bytes in flight at once so far.
    pub peak_bytes: u64,
    /// Chunks asked for and not yet handed to a request.
    pub queued_chunks: u64,
    /// Requests started.
    pub requests: u64,
    /// Chunks dropped from a queue before they were issued (a seek, a stream
    /// that ended, the guest getting there first).
    pub cancelled_chunks: u64,
    /// Chunks that were already local or in the slab when their turn came.
    pub present_chunks: u64,
    /// Chunks whose fetch or lookup failed.
    pub failed_chunks: u64,
    /// Fetch tasks that panicked.
    pub tasks_panicked: u64,
    /// Observations dropped because the queue was full.
    pub events_dropped: u64,
}

pub(crate) enum Event {
    Observe {
        first: u64,
        count: u32,
    },
    /// Answers once every earlier event is handled and its requests started.
    Flush(oneshot::Sender<()>),
    /// Ends every stream and answers once the requests in flight are over.
    Drain(oneshot::Sender<()>),
    /// Ends every stream, drops the requests in flight, and answers.
    Finish(oneshot::Sender<()>),
}

pub(crate) struct Shared {
    pub(crate) status: Mutex<ReadaheadStatus>,
    pub(crate) events_dropped: AtomicU64,
    /// How many of the pump, its requests and their lookups still hold a tier
    /// clone and the resolver ([`pump::Held`]).
    pub(crate) holders: AtomicUsize,
}

/// The readahead of one volume. Clones of the tier's [`TieredSegments`] and
/// of the engine's block map are all it holds.
pub struct Readahead {
    /// `None` when the tier has no backend: nothing to prefetch from.
    tx: Option<mpsc::Sender<Event>>,
    shared: Arc<Shared>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Readahead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Readahead")
            .field("enabled", &self.tx.is_some())
            .finish_non_exhaustive()
    }
}

impl Readahead {
    /// Starts the issuer on `runtime`, reading through `tier`'s prefetch view.
    /// A tier with no backend gets a readahead that does nothing.
    ///
    /// # Errors
    /// [`ReadaheadError::Config`] for an unusable configuration.
    pub fn new(
        tier: &TieredSegments,
        resolver: Arc<dyn Resolver>,
        runtime: &Handle,
        cfg: ReadaheadConfig,
    ) -> std::result::Result<Self, ReadaheadError> {
        cfg.check()?;
        let shared = Arc::new(Shared {
            status: Mutex::new(ReadaheadStatus::default()),
            events_dropped: AtomicU64::new(0),
            holders: AtomicUsize::new(0),
        });
        if tier.slab().is_none() {
            return Ok(Self {
                tx: None,
                shared,
                task: Mutex::new(None),
            });
        }
        let (tx, rx) = mpsc::channel(cfg.event_queue);
        let held = pump::Held::new(tier.prefetch(), resolver, &shared);
        let task = runtime.spawn(pump::Pump::new(held, cfg, Arc::clone(&shared)).run(rx));
        Ok(Self {
            tx: Some(tx),
            shared,
            task: Mutex::new(Some(task)),
        })
    }

    /// The guest read chunk `chunk`. Never blocks and never fails.
    pub fn observe(&self, chunk: u64) {
        self.observe_range(chunk, 1);
    }

    /// The guest read `count` consecutive chunks from `first`: one access.
    pub fn observe_range(&self, first: u64, count: u32) {
        let Some(tx) = &self.tx else {
            return;
        };
        if count == 0 {
            return;
        }
        if tx.try_send(Event::Observe { first, count }).is_err() {
            // Full (the issuer is behind) or closed (shut down).
            self.shared.events_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Waits until the observations made before this call are handled and the
    /// requests they asked for have started. For tests and for callers that
    /// want to look at the status.
    pub async fn flush(&self) {
        self.ask(Event::Flush).await;
    }

    /// Ends every stream and **drops** the requests in flight: for a detach,
    /// which must not wait on bytes nobody will read. Their flights go on in
    /// the tier. The readahead keeps working afterwards, with no streams.
    pub async fn finish(&self) {
        self.ask(Event::Finish).await;
    }

    /// Ends every stream and waits for the requests in flight, so that what
    /// they fetched and nobody read is counted wasted and `issued == used +
    /// wasted`. For tests and status reads; a detach calls
    /// [`finish`](Self::finish).
    pub async fn drain(&self) {
        self.ask(Event::Drain).await;
    }

    async fn ask(&self, make: fn(oneshot::Sender<()>) -> Event) {
        let Some(tx) = &self.tx else {
            return;
        };
        let (ack, done) = oneshot::channel();
        if tx.send(make(ack)).await.is_ok() {
            // An error is a pump that stopped: nothing is left to wait for.
            let _stopped = done.await;
        }
    }

    /// The issuer's figures as of the last event it handled.
    pub fn status(&self) -> ReadaheadStatus {
        let mut s = self
            .shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        s.events_dropped = self.shared.events_dropped.load(Ordering::Relaxed);
        s
    }

    /// Stops the issuer: requests in flight are dropped (their flights go on
    /// in the tier and fill the slab). Does not wait: the pump and its tier
    /// clone are gone some time later; a caller that must know uses
    /// [`shutdown_join`](Self::shutdown_join).
    pub fn shutdown(&self) {
        if let Some(t) = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            t.abort();
        }
    }

    /// Stops the issuer and waits, within `bound` in all, until the pump and
    /// the fetch tasks it spawned have ended, so that no clone of the tier
    /// (and of the resolver) is held by them any more. `true` when they have;
    /// `false` when the bound ran out, the runtime is gone, or the pump
    /// panicked (it cannot be proven stopped). Blocks the calling thread: call
    /// it from a thread that is not one of `runtime`'s workers.
    ///
    /// A lookup already running on a blocking thread holds its clones until it
    /// returns (it reads local files only).
    pub fn shutdown_join(&self, runtime: &Handle, bound: Duration) -> bool {
        let started = std::time::Instant::now();
        if self.tx.is_none() {
            return true;
        }
        // The requests in flight are cancelled and awaited by the pump itself.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        if let Some(ask) = self.tx.clone() {
            runtime.spawn(async move {
                let (ack, done) = oneshot::channel();
                if ask.send(Event::Finish(ack)).await.is_ok() {
                    let _ended = done.await;
                }
                let _gone = tx.send(());
            });
        }
        let finished = rx.recv_timeout(bound).is_ok();
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // `None`: aborted by an earlier call, which may have run out of time.
        let mut joined = true;
        if let Some(task) = task {
            task.abort();
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            runtime.spawn(async move {
                let _ended = task.await;
                let _gone = tx.send(());
            });
            let left = bound.saturating_sub(started.elapsed());
            joined = rx.recv_timeout(left).is_ok();
        }
        // The pump and its requests end at the abort; a lookup on a blocking
        // thread cannot be cancelled: wait them all out.
        while self.shared.holders.load(Ordering::SeqCst) != 0 {
            if started.elapsed() >= bound {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        finished && joined
    }
}

impl Drop for Readahead {
    fn drop(&mut self) {
        self.shutdown();
    }
}
