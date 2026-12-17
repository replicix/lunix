//! TieredSegments and TieredPacks: local, then slab, then bucket (M10).
//!
//! The pure parts live here: [`plan`] turns a set of wanted extents into
//! requests, [`verify`] checks the bytes of one extent before anything is
//! cached, and [`footer`] opens and checks a container's trailer and footer.
//! They take bytes and return a verdict; none of them does I/O.
//!
//! The rest is the tier itself:
//!
//! * [`TieredSegments`] wraps the local store of the volume and serves a read
//!   from, in order, the local sealed segments, the slab, and the bucket. A
//!   bucket read goes through the single flight of [`flight`], the collector
//!   and the planner, and only extents that pass [`verify`] are served or
//!   cached. `read_extent_cached` never reaches the bucket (a dedup
//!   confirmation must not wait on it).
//! * The three views ([`TieredSegments::demand`], [`gc`](TieredSegments::gc),
//!   [`prefetch`](TieredSegments::prefetch)) choose the class of the bucket
//!   reads: only `Demand` is hedged, and the `gc()` view looks the slab up but
//!   never inserts (S1).
//! * With no backend the tier is a **pure pass-through** (Q9): it creates no
//!   `cache/`, charges no `Cache`, and every call is the local store's.
//!
//! # Threads
//!
//! The trait methods are blocking and run on the engine's helper threads (a
//! queue thread never calls them). They must be called from a plain thread: a
//! runtime worker **and a `spawn_blocking` thread** both count as a runtime
//! thread (`Handle::try_current` succeeds on both) and get `Refused`, so a
//! driver run through `spawn_blocking` (GC, `lunixd check`) needs its own
//! thread (review 31 N6). The bucket side runs as tasks of the
//! collector, owned by one `JoinSet`, on the runtime the dependencies name;
//! `shutdown` wakes every waiter and aborts them. The `*_async` methods are
//! the same reads for callers that are already on that runtime (tests under
//! paused time).
//!
//! # Lean volumes (S15)
//!
//! With `id_len = 0` every map entry carries no id prefix, so the engine
//! cannot tell an authentic extent swapped to the wrong hint from the right
//! one (R1). A volume keyed by a secret (`integrity`, `encrypted`) is refused
//! a backend: [`TierError::LeanKeyed`]. `plain` is exempt.

pub mod fetch;
pub mod flight;
pub mod footer;
pub mod plan;
pub mod stats;
pub mod verify;

mod core;
pub mod evict;
mod footers;
mod run;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

/// The production file access of the cache files ([`TierDeps::io`]); re-exported
/// so the daemon names it without naming the hidden `slab::io` module.
pub use crate::slab::io::OsIo;

use bytes::Bytes;
use lunix_format::node::{NodeLoc, MAX_NODE_EXTENT_LEN};
use lunix_format::segment::{ContainerKind, FooterBody};
use lunix_format::{ChunkId, CryptoMode, Hint, IdLen, ObjId, PackId, SegId, VolumeUuid};
use lunix_iface::clock::Clock;
use lunix_iface::crypto::{ExtentCodec, MetaCodec};
use lunix_iface::space::SpaceGate;
use lunix_iface::store::{
    ExtentLocation, PackInfo, PackRead, SegmentInfo, SegmentStore, SegmentWriter,
};
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, Result};
use lunix_s3::{AsyncBackend, ReadClass};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

use crate::inventory::sidecar::{SidecarStats, Sidecars};
use crate::inventory::{Inventory, InventoryStats};
use crate::slab::entry::{Key, Kind};
use crate::slab::io::SlabIo;
use crate::slab::{Origin, Slab, SlabConfig, SlabStats};

use self::core::{lock, Core, Grace, Remote};
use self::fetch::Fetcher;
use self::flight::{run_collector, FlightMap, Item, SegGens};
use self::run::Dispatcher;
use self::stats::Counters;
pub use self::stats::MissStats;

/// What a tier is built from. The library builds none of it: the daemon
/// (M16) and the tests do.
pub struct TierDeps {
    /// The volume's local sealed segments.
    pub local: Arc<dyn SegmentStore>,
    /// The volume's local map packs.
    pub local_packs: Arc<dyn PackRead>,
    /// The bucket, if the volume has one (`Backend::asynch().clone()` of the
    /// blocking facade; the tier runs on the async core, F6). `None` makes the
    /// tier a pure pass-through: no `cache/` is created and nothing is
    /// charged.
    pub backend: Option<AsyncBackend>,
    /// The volume's uuid: the bucket keys are its.
    pub volume: VolumeUuid,
    /// The runtime of the bucket side (the collector and the request tasks).
    pub runtime: Handle,
    /// The volume's extent codec (tag and id checks).
    pub codec: Arc<dyn ExtentCodec>,
    /// The volume's metadata codec (footers).
    pub meta: Arc<dyn MetaCodec>,
    /// The space gate. Build the tier after it: the slab and the sidecars
    /// charge what exists to `Cache` at open.
    pub space: Arc<dyn SpaceGate>,
    /// The lease state, for the fence grace.
    pub authority: Arc<dyn AuthorityState>,
    /// The clock of the grace.
    pub clock: Arc<dyn Clock>,
    /// File access of the cache files ([`crate::slab::io::OsIo`] outside
    /// tests).
    pub io: Arc<dyn SlabIo>,
    /// The volume directory; the tier owns `cache/` in it.
    pub dir: PathBuf,
}

impl std::fmt::Debug for TierDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TierDeps")
            .field("dir", &self.dir)
            .field("backend", &self.backend.is_some())
            .finish_non_exhaustive()
    }
}

/// How a tier is tuned. None of it has a default: the caller names each.
#[derive(Clone, Copy, Debug)]
pub struct TierConfig {
    /// The volume's chunk size.
    pub chunk_size: u32,
    /// The volume's map id-prefix length (S15).
    pub id_len: IdLen,
    /// How long a read waits for the bucket before it gives up with an error
    /// (`VolumeJson.read_timeout_ms`, at least a second). The request goes on.
    pub read_timeout: Duration,
    /// How long after the last `valid_until` a fenced tier trusts the bucket
    /// (`gc_remote_grace`, 240 s).
    pub remote_grace: Duration,
    /// Messages the collector's queue holds: the read helpers plus the
    /// prefetch cap. A read that finds it full waits inside its deadline.
    pub pending_max: usize,
    /// Bytes of a slab file (64 MiB; tests use 1 MiB).
    pub slab_file_len: u64,
}

/// Why a tier cannot be built.
#[derive(Debug, thiserror::Error)]
pub enum TierError {
    /// A lean volume (`id_len = 0`) in a keyed mode cannot use a backend: its
    /// reads cannot check an extent against the map's id prefix, so a hostile
    /// bucket could serve any authentic extent of equal length at a hint.
    #[error("a backend cannot be used on a lean (id_len 0) volume in {mode} mode")]
    LeanKeyed {
        /// `integrity` or `encrypted`.
        mode: &'static str,
    },
    /// The configuration is not usable.
    #[error("tier configuration: {0}")]
    Config(&'static str),
    /// The cache files, or the gate, failed.
    #[error(transparent)]
    Store(#[from] Error),
}

impl From<TierError> for Error {
    fn from(e: TierError) -> Self {
        match e {
            TierError::LeanKeyed { mode: "integrity" } => Error::Invalid {
                why: "a backend cannot be used on a lean volume in integrity mode",
            },
            TierError::LeanKeyed { .. } => Error::Invalid {
                why: "a backend cannot be used on a lean volume in encrypted mode",
            },
            TierError::Config(why) => Error::Invalid { why },
            TierError::Store(e) => e,
        }
    }
}

/// The tier's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MissStatus {
    /// False once the bucket was found past the fence grace; stays false until
    /// `reset` (for the daemon's status and for a detach).
    pub remote_trusted: bool,
    /// The tier's counters.
    pub miss: MissStats,
    /// The slab, when there is a backend.
    pub slab: Option<SlabStats>,
    /// The inventory, when there is a backend.
    pub inventory: Option<InventoryStats>,
    /// The footer sidecars, when there is a backend.
    pub sidecars: Option<SidecarStats>,
}

/// What the tier tells its cache policy (M12). Every method is a plain
/// notification: it returns nothing, never fails, and must not call back into
/// the tier or the slab. They run on the read helper threads and on the
/// request tasks' blocking threads, some with the persist gate held (`inserted`
/// for reading, `reset` for writing), so an implementation takes only its own
/// short lock and does no I/O.
///
/// An entry the slab drops by itself (one that failed its checks on a read,
/// or a file rewrite that dropped a bad copy) is not announced: the policy may
/// still name it, and a removal of it finds nothing.
pub trait CacheEvents: Send + Sync + std::fmt::Debug {
    /// An extent was stored in the slab. `bytes` is what it takes in its slab
    /// file (header included), the unit of [`Slab::entries_by_age`].
    fn inserted(&self, key: &Key, bytes: u64, origin: Origin);
    /// A lookup was served from the slab.
    fn slab_hit(&self, key: &Key);
    /// A read was served from the local sealed segment `seg`.
    fn local_hit(&self, seg: SegId);
    /// The slab entry `key` was removed (a reader refused its bytes).
    fn removed(&self, key: &Key);
    /// The cache of segment or pack `seg` was retired (`delete`,
    /// `retire_cache`, `retire_pack`): every slab entry of it was removed.
    /// Its local file is gone after `delete`, but a remote delete sends this
    /// before the file goes, and a cancelled one leaves the file: the policy
    /// tracks the segment again at its next sync.
    fn removed_segment(&self, seg: SegId);
    /// The cache was reset: the slab holds nothing and no segment is known.
    fn reset(&self);
}

struct Shared {
    core: Arc<Core>,
    tx: Option<mpsc::Sender<Vec<Item>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// Ends the collector (and the request tasks it owns).
    stop: Arc<Notify>,
}

impl Shared {
    /// Runs `fut` on the tier's runtime from a blocking thread.
    fn block<T>(&self, fut: impl Future<Output = T>) -> Result<T> {
        if Handle::try_current().is_ok() {
            return Err(Error::Refused {
                why: "blocking call on a runtime thread",
            });
        }
        Ok(self.core.rt.block_on(fut))
    }

    /// The bucket reads of `keys`, on the calling thread.
    fn fetch_blocking(&self, keys: &[Key], class: ReadClass) -> Result<Vec<Result<Bytes>>> {
        let Some(tx) = &self.tx else {
            return Ok(keys
                .iter()
                .map(|_| Err(Error::NotFound { what: "extent" }))
                .collect());
        };
        self.block(self.core.fetch_extents(tx, keys, class))
    }

    /// Stops the collector and waits until it, every request task it started
    /// and every blocking closure those tasks handed to the pool ended: they
    /// own the core and with it the local volume, so `LOCK` is free when this
    /// returns `true`. The wait is bounded by `bound`, taken from the caller
    /// (an aborted task's closure cannot be cancelled, so it must be waited
    /// for); `false` means something was still running (it ends on its own,
    /// `LOCK` follows).
    ///
    /// The wait polls instead of blocking: this runs from blocking pool
    /// threads, where `block_on` is refused. A caller on a runtime worker
    /// passes a zero bound: sleeping there would starve the very collector
    /// being waited for. On a current-thread runtime nothing else can run
    /// while we wait, so there the call does not wait either.
    fn stop(&self, bound: Duration) -> bool {
        self.core.flights.close();
        let task = lock(&self.task).take();
        if task.is_some() {
            self.stop.notify_one();
        }
        let may_wait = Handle::try_current()
            .map_or(true, |h| h.runtime_flavor() != RuntimeFlavor::CurrentThread);
        let bound = if may_wait { bound } else { Duration::ZERO };
        let deadline = std::time::Instant::now() + bound;
        let mut clean = true;
        if let Some(task) = task {
            while !task.is_finished() {
                if std::time::Instant::now() >= deadline {
                    task.abort();
                    clean = false;
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // Tasks the collector aborted may have left closures in the pool.
        while self.core.in_blocking.load(Ordering::SeqCst) != 0 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        clean
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // A drop on a runtime thread (a worker or a blocking thread of the
        // bucket runtime) does not wait; the explicit stop does.
        let bound = if Handle::try_current().is_ok() {
            Duration::ZERO
        } else {
            self.core.cfg.read_timeout
        };
        if !self.stop(bound) {
            tracing::warn!("the tier's collector was still running at drop");
        }
    }
}

/// The volume's segments with a bucket behind them. Clones share everything;
/// the class of a clone is that of its view.
#[derive(Clone)]
pub struct TieredSegments {
    shared: Arc<Shared>,
    class: ReadClass,
}

impl std::fmt::Debug for TieredSegments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TieredSegments")
            .field("class", &self.class)
            .finish_non_exhaustive()
    }
}

fn mode_name(m: CryptoMode) -> Option<&'static str> {
    match m {
        CryptoMode::Plain => None,
        CryptoMode::Integrity => Some("integrity"),
        CryptoMode::Encrypted => Some("encrypted"),
    }
}

impl TieredSegments {
    /// Builds the tier (opens the slab, the inventory and, with a backend,
    /// starts the collector).
    ///
    /// # Errors
    /// [`TierError::LeanKeyed`] for a backend on a lean volume in a keyed mode
    /// (S15); `Config` for an unusable configuration; the host's or the
    /// gate's error from opening the cache files.
    pub fn new(deps: TierDeps, cfg: TierConfig) -> std::result::Result<Self, TierError> {
        if cfg.pending_max == 0 {
            return Err(TierError::Config("pending_max is zero"));
        }
        if cfg.read_timeout.is_zero() {
            return Err(TierError::Config("read_timeout is zero"));
        }
        if cfg.chunk_size == 0 {
            return Err(TierError::Config("chunk_size is zero"));
        }
        let mode = deps.codec.mode();
        if deps.backend.is_some() && cfg.id_len == IdLen::Zero {
            if let Some(mode) = mode_name(mode) {
                return Err(TierError::LeanKeyed { mode });
            }
        }
        let ovh = mode.extent_ovh();
        let counters = Arc::new(Counters::default());
        let remote = match &deps.backend {
            None => None,
            Some(be) => {
                let slab = Slab::open(
                    Arc::clone(&deps.io),
                    &deps.dir,
                    SlabConfig::new(ovh).with_file_len(cfg.slab_file_len),
                    Arc::clone(&deps.space),
                )?;
                let inventory = Inventory::open(Arc::clone(&deps.io), &deps.dir)?;
                let sidecars = Sidecars::open_with_gate(
                    Arc::clone(&deps.io),
                    &deps.dir,
                    Arc::clone(&deps.space),
                )?;
                Some(Remote {
                    fetch: Fetcher::new(be, &deps.volume, Arc::clone(&counters)),
                    slab,
                    inventory,
                    sidecars,
                })
            }
        };
        let has_remote = remote.is_some();
        let core = Arc::new(Core {
            local: deps.local,
            local_packs: deps.local_packs,
            remote,
            codec: deps.codec,
            meta: deps.meta,
            cfg,
            ovh,
            counters,
            flights: Arc::new(FlightMap::default()),
            gens: Arc::new(SegGens::default()),
            footer_flights: Mutex::new(HashMap::new()),
            rebuild: Mutex::new(()),
            gate: RwLock::new(()),
            reset_gen: AtomicU64::new(0),
            events: OnceLock::new(),
            in_blocking: Arc::new(AtomicUsize::new(0)),
            space: Arc::clone(&deps.space),
            grace: Grace::new(deps.authority, deps.clock, cfg.remote_grace),
            rt: deps.runtime.clone(),
        });
        let stop = Arc::new(Notify::new());
        let (tx, task) = if has_remote {
            let (tx, rx) = mpsc::channel(cfg.pending_max);
            let d = Arc::new(Dispatcher {
                core: Arc::clone(&core),
            });
            (
                Some(tx),
                Some(deps.runtime.spawn(run_collector(
                    Arc::clone(&core.flights),
                    rx,
                    d,
                    Arc::clone(&stop),
                ))),
            )
        } else {
            (None, None)
        };
        Ok(Self {
            shared: Arc::new(Shared {
                core,
                tx,
                task: Mutex::new(task),
                stop,
            }),
            class: ReadClass::Demand,
        })
    }

    fn with_class(&self, class: ReadClass) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            class,
        }
    }

    /// The view of guest reads: `Demand`, hedged, and the slab is filled.
    #[must_use]
    pub fn demand(&self) -> Self {
        self.with_class(ReadClass::Demand)
    }

    /// The view of GC and compaction (and `lunixd check`): class `Gc`, never
    /// hedged; the slab is looked up but never filled (S1).
    #[must_use]
    pub fn gc(&self) -> Self {
        self.with_class(ReadClass::Gc)
    }

    /// The view of readahead: class `Prefetch`, never hedged.
    #[must_use]
    pub fn prefetch(&self) -> Self {
        self.with_class(ReadClass::Prefetch)
    }

    /// The class this view reads with.
    pub fn class(&self) -> ReadClass {
        self.class
    }

    /// The tier's slab (for the eviction ladder, M12, and the tests); `None`
    /// without a backend.
    pub fn slab(&self) -> Option<&Slab> {
        self.shared.core.remote.as_ref().map(|r| &r.slab)
    }

    /// The tier's inventory (M12 marks a segment evicted through it before it
    /// unlinks the file); `None` without a backend. M14 does not forget a
    /// record through it: it calls [`retire_cache`](Self::retire_cache), which
    /// sets the delete mark first. A direct `forget` sets no mark.
    pub fn inventory(&self) -> Option<&Inventory> {
        self.shared.core.remote.as_ref().map(|r| &r.inventory)
    }

    /// Flights not yet released: requests whose waiters may already have their
    /// bytes but whose slab insert is not done. Zero means everything that was
    /// asked for is settled (the tests wait for it before they look at the
    /// slab).
    pub fn in_flight(&self) -> usize {
        self.shared.core.flights.len()
    }

    /// The tier's footer sidecars (`None` without a backend).
    pub fn sidecars(&self) -> Option<&Sidecars> {
        self.shared.core.remote.as_ref().map(|r| &r.sidecars)
    }

    /// Installs the receiver of the cache events (M12's policies). It is set
    /// once, after the tier is built and before the first read: a tier
    /// without one announces nothing. A tier without a backend has no cache
    /// and announces nothing either.
    ///
    /// # Errors
    /// `Invalid` when events were set already (nothing changed).
    pub fn set_events(&self, events: Arc<dyn CacheEvents>) -> Result<()> {
        self.shared
            .core
            .events
            .set(events)
            .map_err(|_| Error::Invalid {
                why: "cache events are already set",
            })
    }

    /// The live counters, for readahead (M11) to count into.
    pub(crate) fn counters(&self) -> &Counters {
        &self.shared.core.counters
    }

    /// The tier's counters.
    pub fn stats(&self) -> MissStats {
        self.shared.core.counters.snapshot()
    }

    /// The fence grace this tier runs with (`gc_remote_grace`): the daemon's
    /// one value for the tier and the remote half of GC.
    pub fn remote_grace(&self) -> Duration {
        self.shared.core.grace.configured()
    }

    /// The counters and the state of the cache files.
    pub fn status(&self) -> MissStatus {
        let c = &self.shared.core;
        // A fenced tier that nobody has read from still reports the truth.
        let _past = c.grace.past_grace();
        MissStatus {
            remote_trusted: c.grace.remote_trusted(),
            miss: c.counters.snapshot(),
            slab: c.remote.as_ref().map(|r| r.slab.stats()),
            inventory: c.remote.as_ref().map(|r| r.inventory.stats()),
            sidecars: c.remote.as_ref().map(|r| r.sidecars.stats()),
        }
    }

    /// Wakes every waiter with `Closed`, stops the bucket side, and
    /// checkpoints the slab. Later reads that need the bucket fail with
    /// `Closed`; local reads go on.
    ///
    /// # Errors
    /// The host error of the checkpoint.
    pub fn shutdown(&self) -> Result<()> {
        self.shutdown_within(self.shared.core.cfg.read_timeout)
    }

    /// As [`shutdown`](Self::shutdown), waiting at most `bound` for the
    /// collector, its request tasks and their blocking closures to end.
    ///
    /// # Errors
    /// The host error of the checkpoint.
    pub fn shutdown_within(&self, bound: Duration) -> Result<()> {
        if !self.shared.stop(bound) {
            tracing::warn!(
                "the tier's collector was still running at stop; LOCK is released when it ends"
            );
        }
        match &self.shared.core.remote {
            Some(r) => r.slab.shutdown(),
            None => Ok(()),
        }
    }

    fn hint_ok(&self, hint: &Hint) -> Result<()> {
        if hint.clen == 0 || hint.clen > self.shared.core.cfg.chunk_size {
            return Err(Error::Corrupt {
                what: "extent",
                detail: "hint length is out of range",
            });
        }
        Ok(())
    }

    /// Reads several extents at once: what is local or cached is read in
    /// place and everything else is presented to the planner as one set, so
    /// neighbours merge into one request (readahead and the tests use it).
    /// One result per hint, in order.
    pub fn read_batch(&self, hints: &[Hint]) -> Vec<Result<Vec<u8>>> {
        let core = &self.shared.core;
        let mut out: Vec<Option<Result<Vec<u8>>>> = hints.iter().map(|_| None).collect();
        let mut misses: Vec<usize> = Vec::new();
        for (i, h) in hints.iter().enumerate() {
            let mut v = Vec::new();
            let r = if core.remote.is_none() {
                core.local.read_extent(h, &mut v).map(|()| true)
            } else {
                core.lookup(h, &mut v)
            };
            match r {
                Ok(true) => out[i] = Some(Ok(v)),
                Ok(false) => match self.hint_ok(h) {
                    Ok(()) => misses.push(i),
                    Err(e) => out[i] = Some(Err(e)),
                },
                Err(e) => out[i] = Some(Err(e)),
            }
        }
        if !misses.is_empty() {
            let keys: Vec<Key> = misses.iter().map(|&i| Key::data(&hints[i])).collect();
            match self.shared.fetch_blocking(&keys, self.class) {
                Ok(results) => {
                    for (i, r) in misses.iter().zip(results) {
                        out[*i] = Some(r.map(|b| b.to_vec()));
                    }
                }
                Err(e) => {
                    let fe = flight::FlightError::from(&e);
                    for &i in &misses {
                        out[i] = Some(Err(fe.into()));
                    }
                }
            }
        }
        out.into_iter()
            .map(|o| o.unwrap_or_else(|| Err(fetch::remote_failed())))
            .collect()
    }

    /// [`read_batch`](Self::read_batch) for a caller on the tier's runtime.
    pub async fn read_batch_async(&self, hints: &[Hint]) -> Vec<Result<Bytes>> {
        self.read_batch_flags_async(hints)
            .await
            .into_iter()
            .map(|(r, _)| r)
            .collect()
    }

    /// [`read_batch_async`](Self::read_batch_async), and per hint whether this
    /// call started the bucket request for it (false for what was local, in
    /// the slab, or already being fetched for another read). Readahead counts
    /// only the chunks its own requests fetched.
    pub async fn read_batch_flags_async(&self, hints: &[Hint]) -> Vec<(Result<Bytes>, bool)> {
        let core = &self.shared.core;
        let mut out: Vec<Option<Result<Bytes>>> = hints.iter().map(|_| None).collect();
        let mut created = vec![false; hints.len()];
        let mut misses: Vec<usize> = Vec::new();
        for (i, h) in hints.iter().enumerate() {
            let hint = *h;
            let looked = core
                .blocking(move |c| {
                    let mut v = Vec::new();
                    let r = if c.remote.is_none() {
                        c.local.read_extent(&hint, &mut v).map(|()| true)
                    } else {
                        c.lookup(&hint, &mut v)
                    };
                    r.map(|hit| hit.then_some(v))
                })
                .await;
            match looked {
                Ok(Ok(Some(v))) => out[i] = Some(Ok(Bytes::from(v))),
                Ok(Ok(None)) => match self.hint_ok(h) {
                    Ok(()) => misses.push(i),
                    Err(e) => out[i] = Some(Err(e)),
                },
                Ok(Err(e)) | Err(e) => out[i] = Some(Err(e)),
            }
        }
        if !misses.is_empty() {
            let keys: Vec<Key> = misses.iter().map(|&i| Key::data(&hints[i])).collect();
            let (results, started) = match &self.shared.tx {
                Some(tx) => core.fetch_extents_flags(tx, &keys, self.class).await,
                None => (
                    keys.iter()
                        .map(|_| Err(Error::NotFound { what: "extent" }))
                        .collect(),
                    vec![false; keys.len()],
                ),
            };
            for ((i, r), c) in misses.iter().zip(results).zip(started) {
                out[*i] = Some(r);
                created[*i] = c;
            }
        }
        out.into_iter()
            .zip(created)
            .map(|(o, c)| (o.unwrap_or_else(|| Err(fetch::remote_failed())), c))
            .collect()
    }

    /// [`SegmentStore::read_extent`] for a caller on the tier's runtime.
    ///
    /// # Errors
    /// As `read_extent`.
    pub async fn read_extent_async(&self, hint: &Hint) -> Result<Bytes> {
        self.read_batch_async(std::slice::from_ref(hint))
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| Err(fetch::remote_failed()))
    }
}

impl SegmentStore for TieredSegments {
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        self.shared.core.local.open_segment()
    }

    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        let core = &self.shared.core;
        if core.remote.is_none() {
            return core.local.read_extent(hint, out);
        }
        if core.lookup(hint, out)? {
            return Ok(());
        }
        self.hint_ok(hint)?;
        let mut got = self.shared.fetch_blocking(&[Key::data(hint)], self.class)?;
        let bytes = got.pop().unwrap_or_else(|| Err(fetch::remote_failed()))?;
        out.extend_from_slice(&bytes);
        Ok(())
    }

    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        let core = &self.shared.core;
        if core.remote.is_none() {
            return core.local.read_extent_cached(hint, out);
        }
        if core.lookup(hint, out)? {
            Ok(())
        } else {
            Err(Error::NotFound { what: "extent" })
        }
    }

    fn reject_extent(&self, hint: &Hint) {
        self.shared.core.reject_key(&Key::data(hint));
    }

    fn locate(&self, hint: &Hint) -> Result<ExtentLocation> {
        self.shared.core.local.locate(hint)
    }

    fn footer(&self, seg: SegId) -> Result<FooterBody> {
        self.shared
            .core
            .footer(ContainerKind::Segment, seg, self.class)
    }

    fn list(&self) -> Result<Vec<SegmentInfo>> {
        let core = &self.shared.core;
        let mut all: BTreeMap<u64, SegmentInfo> = core
            .local
            .list()?
            .into_iter()
            .map(|s| (s.seg.raw(), s))
            .collect();
        let Some(r) = &core.remote else {
            return Ok(all.into_values().collect());
        };
        self.rebuild_inventory_once(r)?;
        for (seg, e) in r.inventory.entries() {
            all.entry(seg.raw()).or_insert(SegmentInfo {
                seg,
                size_bytes: e.size,
            });
        }
        Ok(all.into_values().collect())
    }

    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        self.shared.core.local.list_local()
    }

    /// True when the tier has a bucket behind its local store: segments it can
    /// read are then not all on this disk, so "not listed here" is not "gone".
    /// A tier built with no backend reads the local store only.
    fn has_remote_tier(&self) -> bool {
        self.shared.core.remote.is_some()
    }

    /// The size of the **local** sealed segment: `None` for one that is only in
    /// the bucket, evicted segments included. The callers (GC's expedite
    /// proposal, a failed compaction seal) read it as bytes a delete frees on
    /// this disk (F10, review 30). The inventory's size is
    /// [`remote_size`](TieredSegments::remote_size).
    fn size(&self, seg: SegId) -> Result<Option<u64>> {
        self.shared.core.local.size(seg)
    }

    fn delete(&self, seg: SegId) -> Result<u64> {
        // Retire the cache, then unlink: the order every delete had. The mark
        // stays set (nothing here removes the object from the bucket), so
        // `clear_delete_mark` is a separate call that only a caller that
        // knows the object is gone makes.
        self.retire_cache(seg)?;
        self.unlink_local(seg)
    }
}

impl TieredSegments {
    /// The first half of [`delete`](SegmentStore::delete): everything the
    /// tier cached for `seg`, and nothing of the local file. The mark comes
    /// first (late inserts of fetches that started before this are dropped,
    /// N11), then the slab, the cache policy's notice, the footer sidecar and
    /// the inventory record (durable). Every step is tried; the first failure
    /// is returned, and then nothing was removed from the bucket and the local
    /// file is untouched, so the caller retries (the call is idempotent) or
    /// undoes the mark with [`cancel_delete`](Self::cancel_delete). A tier
    /// without a bucket has no cache to retire: `Ok`.
    ///
    /// The durable inventory rewrite waits for the inventory's write lock,
    /// which a [`rebuild_inventory_now`](Self::rebuild_inventory_now) holds
    /// for its whole LIST. So `retire_cache` (and `delete`, which calls it)
    /// is for the reaper's prep, never for code that holds the coordinator
    /// mutex.
    ///
    /// # Errors
    /// The host error of the sidecar removal or the inventory rewrite.
    pub fn retire_cache(&self, seg: SegId) -> Result<()> {
        let core = &self.shared.core;
        let Some(r) = &core.remote else {
            return Ok(());
        };
        {
            let _w = core::write(&core.gate);
            core.gens.bump((Kind::Data, seg.raw()));
        }
        let slab = r.slab.remove_segment(seg.raw());
        if let Some(ev) = core.events.get() {
            ev.removed_segment(seg);
        }
        let side = r.sidecars.remove(seg);
        let inv = r.inventory.forget(seg);
        tracing::debug!(
            seg = seg.raw(),
            slab,
            "tier: the cache of a deleted segment was dropped"
        );
        // A failure is reported before the local file goes, so the retry still
        // frees the bytes the caller must release (review 30 S3). A crash
        // between the steps leaves a local segment with no record, which is
        // harmless.
        side?;
        inv?;
        Ok(())
    }

    /// The second half of [`delete`](SegmentStore::delete): the local file.
    /// Returns the bytes freed (0 when there was none). It takes no cache,
    /// inventory or gate lock, so stage C may call it under the coordinator
    /// mutex while a rebuild runs (with [`clear_delete_mark`](Self::clear_delete_mark),
    /// the only two seams stage C uses).
    ///
    /// # Errors
    /// The local store's.
    pub fn unlink_local(&self, seg: SegId) -> Result<u64> {
        self.shared.core.local.delete(seg)
    }

    /// Records that a DELETE of the object of `seg` is about to be sent. The
    /// reaper calls it just before the send, so the fact outlives its own
    /// bookkeeping (a tenure change, a lost batch): from now on
    /// [`cancel_delete`](Self::cancel_delete) refuses, and only
    /// [`clear_delete_mark`](Self::clear_delete_mark) removes the mark.
    ///
    /// Returns `true` when a mark stands (it is `Sent` now, also when it was
    /// already). With no mark it changes nothing and returns `false`: the
    /// reaper must not send, because the cache of the segment was not
    /// retired (or the mark was cancelled since); run `retire_cache` again
    /// first. It takes no persist gate, so it never waits behind a rebuild.
    #[must_use]
    pub fn delete_sent(&self, seg: SegId) -> bool {
        let core = &self.shared.core;
        core.remote.is_none() || core.gens.mark_sent((Kind::Data, seg.raw()))
    }

    /// Puts the delete mark on every segment of `segs`: the persisted
    /// condemned list of a restarted process, so the evictor skips them
    /// (`Skip::Condemned`) and a late fetch persists nothing, as if
    /// [`retire_cache`](Self::retire_cache) had run in this life. It touches
    /// only the in-memory marks (no cache, inventory or file), so it may be
    /// called before the evictor starts and while the reaper runs; a mark that
    /// already stands is kept. Every seeded mark is `Sent`: the last process
    /// may have sent the DELETE, so [`cancel_delete`](Self::cancel_delete)
    /// refuses it. Returns how many marks were new.
    /// A tier without a bucket has no marks and no evictor: 0.
    pub fn seed_delete_marks(&self, segs: impl IntoIterator<Item = SegId>) -> usize {
        let core = &self.shared.core;
        if core.remote.is_none() {
            return 0;
        }
        let mut fresh = 0usize;
        for seg in segs {
            // One lock for the test and the mark, and the mark is `Sent`: the
            // previous process may have sent the DELETE of a listed segment
            // and never learnt the answer; this process's reaper does not know
            // it did, so its cancel of an unsent key would remove a plain mark
            // while that DELETE may still land. Only `clear_delete_mark` (a
            // 404) removes a `Sent` mark; no other call sees a plain one.
            if core.gens.bump_sent((Kind::Data, seg.raw())) {
                fresh = fresh.saturating_add(1);
            }
        }
        fresh
    }

    /// Undoes the mark of [`retire_cache`](Self::retire_cache) for a segment
    /// that stays: tokens taken from now on are current again; a token taken
    /// before the mark (an evict ticket, a fetch) stays stale. Returns `false`
    /// and keeps the mark once [`delete_sent`](Self::delete_sent) was called
    /// for `seg` (the DELETE may have landed). The inventory record
    /// `retire_cache` dropped is not restored. A tier without a bucket has no
    /// marks: `true`.
    #[must_use]
    pub fn cancel_delete(&self, seg: SegId) -> bool {
        let core = &self.shared.core;
        core.remote.is_none() || core.gens.cancel((Kind::Data, seg.raw()))
    }

    /// True while a delete mark of `seg` stands. Read only (it never makes a
    /// mark `Sent` or removes one). A tier without a bucket has no marks:
    /// `false`.
    #[must_use]
    pub fn delete_marked(&self, seg: SegId) -> bool {
        let core = &self.shared.core;
        core.remote.is_some() && core.gens.is_deleted((Kind::Data, seg.raw()))
    }

    /// Removes the mark of a segment whose object is gone from the bucket, so
    /// the set of marks stays bounded by the condemned list. It removes it
    /// only when no token of the segment is alive (a fetch, a footer fetch, an
    /// evict ticket): a token taken before the mark would turn current again
    /// and its late insert would persist what nobody drops. Returns whether no
    /// mark of `seg` remains (`false`: ask again at a later pass; it is never
    /// a reason to cancel). Takes only the `SegGens` mutex. A tier without a
    /// bucket has no marks: `true`.
    #[must_use]
    pub fn clear_delete_mark(&self, seg: SegId) -> bool {
        let core = &self.shared.core;
        core.remote.is_none() || core.gens.clear((Kind::Data, seg.raw()))
    }

    /// [`rebuild_inventory_once`](Self::rebuild_inventory_once) without the
    /// "needed" test: one paged LIST of `segments/` replaces the inventory
    /// (`Evicted` records are kept as `rebuild` does). A segment that is
    /// marked deleted, or whose mark was cleared since the LIST began, is not
    /// recorded: a page read before its DELETE landed would bring it back.
    /// A tier without a bucket has no inventory: `Ok`.
    ///
    /// The rebuild holds the inventory's write lock for the whole paged LIST,
    /// so every inventory write waits for it: `forget` (in `retire_cache` and
    /// `delete`), `mark_evicted_many` (the evict door's step 5, which holds
    /// the persist gate for reading) and `mark_remote`. Run it only from the
    /// scan thread (never on a runtime thread, which answers `Refused`, never
    /// under the coordinator mutex, never with a tier lock held), and at least
    /// once per tenure. Stage C does not wait for it: it uses `unlink_local`
    /// and `clear_delete_mark` only.
    ///
    /// # Errors
    /// As the inventory's rebuild: a failed or cut-short LIST, `Closed` after
    /// shutdown, the host error of the rewrite.
    pub fn rebuild_inventory_now(&self) -> Result<()> {
        match &self.shared.core.remote {
            Some(r) => self.rebuild_inventory(r, true),
            None => Ok(()),
        }
    }

    /// [`read_batch`](Self::read_batch) for GC's compaction of a source that
    /// is only in the bucket: always class `Gc` (never hedged, not inserted in
    /// the slab), no local lookup, one result per hint in order, the groups
    /// flattened. A flight can still be answered from a slab entry another
    /// read made. Every part is verified like any read (`verify_id`); a source
    /// that gives `NotFound` is skipped by the caller, not read as "nothing to
    /// move".
    ///
    /// Each group is **one ranged request**: the caller cut it so that it
    /// fetches at most its live bytes plus 1 MiB, and the tier neither merges
    /// two groups nor turns one into a whole-object read. A group is handed to
    /// the planner alone (so groups are never merged), and one whose wanted
    /// bytes reach half of the object's known size is split into parts that
    /// stay under it (so the planner's whole-object rule cannot fire). The
    /// bytes actually fetched are in [`stats`](Self::stats) (`remote_bytes`).
    ///
    /// Limits of the bound. A single extent that is half the object or more
    /// cannot be split, so the planner may read the whole object for it: that
    /// fetches at most twice the extent, so the excess over the live bytes is
    /// at most one extent, and an extent is at most `MAX_CHUNK_SIZE` (1 MiB)
    /// plus its overhead. And `tier/run.rs` batches the wants of every caller:
    /// a GC part can share a batch with a concurrent demand read of the same
    /// segment, and a request that holds both takes the higher class. The
    /// bound and the class `Gc` hold for GC's own requests, not for a request
    /// that a demand read joined.
    pub fn read_extents_gc(&self, groups: &[Vec<Hint>]) -> Vec<Result<Bytes>> {
        let mut out = Vec::new();
        for g in groups {
            for part in self.split_for_ranges(g) {
                out.extend(self.read_part_gc(part));
            }
        }
        out
    }

    /// `group` cut where the planner's whole-object rule (wanted bytes at
    /// least half of a known size that fits one request) would fire for the
    /// part. A single extent above the bound stays alone.
    fn split_for_ranges<'a>(&self, group: &'a [Hint]) -> Vec<&'a [Hint]> {
        let core = &self.shared.core;
        let (Some(first), Some(remote)) = (group.first(), &core.remote) else {
            return vec![group];
        };
        let Some(size) = remote
            .inventory
            .size(first.seg)
            .filter(|s| *s <= remote.fetch.range_max())
        else {
            return vec![group];
        };
        let len = |h: &Hint| u64::from(core.ovh).saturating_add(u64::from(h.clen));
        let mut parts = Vec::new();
        let (mut from, mut wanted) = (0usize, 0u64);
        for (i, h) in group.iter().enumerate() {
            let w = wanted.saturating_add(len(h));
            if i > from && w.saturating_mul(2) >= size {
                parts.push(&group[from..i]);
                from = i;
                wanted = len(h);
            } else {
                wanted = w;
            }
        }
        parts.push(&group[from..]);
        parts
    }

    /// One planner call: the part's extents, one result each.
    fn read_part_gc(&self, hints: &[Hint]) -> Vec<Result<Bytes>> {
        let mut out: Vec<Option<Result<Bytes>>> = hints.iter().map(|_| None).collect();
        let mut asked: Vec<usize> = Vec::new();
        let mut keys: Vec<Key> = Vec::new();
        for (i, h) in hints.iter().enumerate() {
            match self.hint_ok(h) {
                Ok(()) => {
                    asked.push(i);
                    keys.push(Key::data(h));
                }
                Err(e) => out[i] = Some(Err(e)),
            }
        }
        if !keys.is_empty() {
            match self.shared.fetch_blocking(&keys, ReadClass::Gc) {
                Ok(results) => {
                    for (i, r) in asked.iter().zip(results) {
                        out[*i] = Some(r);
                    }
                }
                Err(e) => {
                    let fe = flight::FlightError::from(&e);
                    for &i in &asked {
                        out[i] = Some(Err(fe.into()));
                    }
                }
            }
        }
        out.into_iter()
            .map(|o| o.unwrap_or_else(|| Err(fetch::remote_failed())))
            .collect()
    }
}

impl TieredSegments {
    /// The size the inventory records for `seg`: a segment that is in the
    /// bucket and not local (evicted, or seen in a LIST). A hint, never a fact
    /// about the bucket: no request is made for it. `None` when there is no
    /// backend or no record, and for a segment that is local (a local segment
    /// has no record).
    pub fn remote_size(&self, seg: SegId) -> Option<u64> {
        self.shared
            .core
            .remote
            .as_ref()
            .and_then(|r| r.inventory.size(seg))
    }

    /// The first `list()` of a tier whose inventory is not known to be
    /// complete runs one paged LIST of `segments/` and stores it (S6c: a LIST
    /// that fails or is cut short is an error, never a local-only answer). It
    /// skips a segment that is marked deleted or whose mark was cleared
    /// meanwhile, like the forced rebuild: a behaviour change for a tier whose
    /// `delete` callers never remove the object from the bucket (the mark
    /// then stays until a restart, and the object is listed again then).
    fn rebuild_inventory_once(&self, r: &Remote) -> Result<()> {
        self.rebuild_inventory(r, false)
    }

    /// The rebuild LIST; `force` runs it although the inventory is complete.
    fn rebuild_inventory(&self, r: &Remote, force: bool) -> Result<()> {
        if !force && !r.inventory.needs_rebuild() {
            return Ok(());
        }
        let core = &self.shared.core;
        if core.flights.is_closed() {
            return Err(Error::Closed);
        }
        let _one = lock(&core.rebuild);
        if !force && !r.inventory.needs_rebuild() {
            return Ok(());
        }
        let local: BTreeSet<ObjId> = core
            .local
            .list_local()?
            .into_iter()
            .map(|s| s.seg)
            .collect();
        let _span = core.gens.begin_rebuild();
        let report = r.inventory.rebuild_skipping(
            &local,
            &mut |after| self.shared.block(r.fetch.list_segments(after))?,
            &|id| core.gens.skip_in_rebuild((Kind::Data, id.raw())),
            // The stop closes the flights: the next page is not asked.
            &|| core.flights.is_closed(),
        )?;
        tracing::info!(
            listed = report.listed,
            junk = report.junk,
            kept = report.kept,
            skipped = report.skipped,
            "tier: the inventory was rebuilt from the bucket"
        );
        Ok(())
    }

    /// Whether the footer of `seg` names chunk `id`: one lookup in the
    /// authenticated footer (the local file's, a sidecar that re-opened, or one
    /// fetched and opened now).
    ///
    /// `Err` when the footer cannot be had, never `Ok(false)` for that: an
    /// index run that says an id lives in `seg` counts only after this says
    /// so. A sidecar proves a footer's **content**, not that the object is still
    /// in the bucket (S8b); eligibility to delete a remote object must not read
    /// it as presence.
    ///
    /// # Errors
    /// As `footer`.
    pub fn footer_shows(&self, seg: SegId, id: &ChunkId) -> Result<bool> {
        let body = self.footer(seg)?;
        Ok(body.entries.iter().any(|e| e.chunk_id == *id))
    }

    /// Forgets everything the tier cached: the slab, the footer sidecars and
    /// the inventory (M13's reconcile, when a foreign tenure may have changed
    /// the bucket under this volume). Fetches and footer fetches that are in
    /// flight finish and answer their readers but persist nothing (the
    /// generation guard, S8a); `remote_trusted` is trusted again once all three
    /// parts were cleared.
    ///
    /// # Errors
    /// The host error of the first removal that failed; the others were tried.
    pub fn reset(&self) -> Result<()> {
        let core = &self.shared.core;
        let Some(r) = &core.remote else {
            return Ok(());
        };
        let _w = core::write(&core.gate);
        core.reset_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let slab = r.slab.reset();
        if let Some(ev) = core.events.get() {
            ev.reset();
        }
        let side = r.sidecars.reset();
        let inv = r.inventory.reset();
        // Only a reset that cleared everything makes the bucket trusted
        // again: after a partial one, what was cached under the old tenure
        // may be still there (review 30 S8).
        if slab.is_ok() && side.is_ok() && inv.is_ok() {
            core.grace.trust_again();
        }
        slab?;
        side?;
        inv?;
        Ok(())
    }
}

/// The volume's map packs with a bucket behind them: [`TieredSegments`] for
/// map nodes. A node is local, in the slab (`kind = node`, keyed by the
/// location), or fetched from `map/<pack>` and checked (the class of its view,
/// `Demand` unless it came from [`gc`](TieredPacks::gc) or
/// [`prefetch`](TieredPacks::prefetch)). The parent's `child_hash` (R2) is the
/// map's: a node that fails it is reported with
/// [`reject_node`](PackRead::reject_node) and its copy dropped.
///
/// Packs are not in the inventory (D6): a 404 on a pack is `NotFound`, and a
/// pack's size is learned with a HEAD when its footer is wanted.
#[derive(Clone)]
pub struct TieredPacks {
    shared: Arc<Shared>,
    class: ReadClass,
}

impl std::fmt::Debug for TieredPacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TieredPacks")
            .field("class", &self.class)
            .finish_non_exhaustive()
    }
}

impl TieredSegments {
    /// The map packs of the same tier (same slab, flights and bucket), in this
    /// view's class: `gc().packs()` reads nodes as GC does (review 31 S2).
    pub fn packs(&self) -> TieredPacks {
        TieredPacks {
            shared: Arc::clone(&self.shared),
            class: self.class,
        }
    }
}

impl TieredPacks {
    fn with_class(&self, class: ReadClass) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            class,
        }
    }

    /// The view of guest reads: `Demand`, hedged, and the slab is filled.
    #[must_use]
    pub fn demand(&self) -> Self {
        self.with_class(ReadClass::Demand)
    }

    /// The view of GC marks and `lunixd check` walking the map: class `Gc`,
    /// never hedged; the slab is looked up but no node is inserted, so a walk
    /// of every node does not push guest data out (review 31 S2).
    #[must_use]
    pub fn gc(&self) -> Self {
        self.with_class(ReadClass::Gc)
    }

    /// The view of readahead: class `Prefetch`, never hedged.
    #[must_use]
    pub fn prefetch(&self) -> Self {
        self.with_class(ReadClass::Prefetch)
    }

    /// The class this view reads with.
    pub fn class(&self) -> ReadClass {
        self.class
    }

    fn loc_ok(loc: &NodeLoc) -> Result<()> {
        if loc.len == 0 || loc.len > MAX_NODE_EXTENT_LEN {
            return Err(Error::Corrupt {
                what: "map node",
                detail: "location length is out of range",
            });
        }
        Ok(())
    }

    /// Drops what the tier cached for the map pack `pack`, before the object
    /// is deleted from the bucket: the mark first (under the persist gate, so
    /// a node or footer fetch that started earlier or starts before the
    /// object is gone persists nothing), then the node entries in the slab,
    /// the policy's notice and the footer sidecar. A pack has no inventory
    /// record, no local file here and no cancel: a failed call leaves the
    /// mark, and the pack's cache is bypassed until a restart. Every step is
    /// tried; the first failure is returned and the call may be repeated. A
    /// tier without a bucket caches nothing: `Ok`.
    ///
    /// It takes the persist gate for writing, which can wait behind a step
    /// that waits for a rebuild's whole LIST, like `retire_cache`: reaper prep
    /// only, never under the coordinator mutex.
    ///
    /// # Errors
    /// The host error of the sidecar removal.
    pub fn retire_pack(&self, pack: PackId) -> Result<()> {
        let core = &self.shared.core;
        let Some(r) = &core.remote else {
            return Ok(());
        };
        {
            let _w = core::write(&core.gate);
            core.gens.bump((Kind::Node, pack.raw()));
        }
        let slab = r.slab.remove_segment(pack.raw());
        if let Some(ev) = core.events.get() {
            ev.removed_segment(pack);
        }
        let side = r.sidecars.remove(pack);
        tracing::debug!(
            pack = pack.raw(),
            slab,
            "tier: the cache of a deleted map pack was dropped"
        );
        side?;
        Ok(())
    }

    /// True while the mark [`retire_pack`](Self::retire_pack) set stands.
    #[must_use]
    pub fn pack_marked(&self, pack: PackId) -> bool {
        let core = &self.shared.core;
        core.remote.is_some() && core.gens.is_deleted((Kind::Node, pack.raw()))
    }

    /// Removes the mark [`retire_pack`](Self::retire_pack) set, once the pack
    /// is gone from the bucket and no fetch of it is alive; the rule of
    /// [`TieredSegments::clear_delete_mark`]. `false`: ask again later.
    #[must_use]
    pub fn clear_pack_mark(&self, pack: PackId) -> bool {
        let core = &self.shared.core;
        core.remote.is_none() || core.gens.clear((Kind::Node, pack.raw()))
    }

    /// [`PackRead::read_node`] for a caller on the tier's runtime.
    ///
    /// # Errors
    /// As `read_node`.
    pub async fn read_node_async(&self, loc: NodeLoc) -> Result<Bytes> {
        let core = &self.shared.core;
        let looked = core
            .blocking(move |c| {
                let mut v = Vec::new();
                match c.local_packs.read_node(loc, &mut v) {
                    Ok(()) => return Ok(Some(v)),
                    Err(Error::NotFound { .. }) => {}
                    Err(e) => return Err(e),
                }
                Ok(
                    c.slab_get(&Key::node(loc.pack.raw(), loc.off, loc.len), &mut v)
                        .then_some(v),
                )
            })
            .await??;
        if let Some(v) = looked {
            return Ok(Bytes::from(v));
        }
        Self::loc_ok(&loc)?;
        let key = Key::node(loc.pack.raw(), loc.off, loc.len);
        let Some(tx) = &self.shared.tx else {
            return Err(Error::NotFound { what: "map pack" });
        };
        let mut got = core.fetch_extents(tx, &[key], self.class).await;
        got.pop().unwrap_or_else(|| Err(fetch::remote_failed()))
    }
}

impl PackRead for TieredPacks {
    fn read_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        let core = &self.shared.core;
        match core.local_packs.read_node(loc, out) {
            Ok(()) => return Ok(()),
            Err(Error::NotFound { .. }) if core.remote.is_some() => {}
            Err(e) => return Err(e),
        }
        let key = Key::node(loc.pack.raw(), loc.off, loc.len);
        if core.slab_get(&key, out) {
            return Ok(());
        }
        Self::loc_ok(&loc)?;
        let mut got = self.shared.fetch_blocking(&[key], self.class)?;
        let bytes = got.pop().unwrap_or_else(|| Err(fetch::remote_failed()))?;
        out.extend_from_slice(&bytes);
        Ok(())
    }

    fn reject_node(&self, loc: NodeLoc) {
        self.shared
            .core
            .reject_key(&Key::node(loc.pack.raw(), loc.off, loc.len));
    }

    fn pack_footer(&self, pack: PackId) -> Result<FooterBody> {
        self.shared
            .core
            .footer(ContainerKind::MapPack, pack, self.class)
    }

    fn list_packs(&self) -> Result<Vec<PackInfo>> {
        self.shared.core.local_packs.list_packs()
    }
}
