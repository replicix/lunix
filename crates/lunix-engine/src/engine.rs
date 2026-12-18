//! The engine: shared state, `BlockEngine`, the control-plane entry points.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunix_format::{CommitSeq, TimeMs, WriteSeq};
use lunix_iface::block::{BlockEngine, QueueConfig, QueueHandler, ResizeHook};
use lunix_iface::clock::Clock;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{GcControl, GcPassSummary, GcStatusSnapshot};
use lunix_iface::index::ChunkIndex;
use lunix_iface::journal::{Journal, LaneId};
use lunix_iface::map::BlockMap;
use lunix_iface::overlay::Overlay;
use lunix_iface::space::{PressureLevel, SpaceGate, SpacePressure};
use lunix_iface::stats::EngineStats;
use lunix_iface::store::{
    CheckpointStore, CommitStore, GcStateStore, PackStore, PinSource, SegmentStore, VolumeDir,
};
use lunix_iface::sync::{AuthorityState, CommitObserver, FenceState};
use lunix_iface::wake::WakeFd;
use lunix_iface::{Error, Result};

use crate::cache::ChunkCache;
use crate::config::{EngineConfig, SyncMode};
use crate::coord::Coord;
use crate::deps::{EngineDeps, RollbackFloorStore};
use crate::destage::Destager;
use crate::error::OpenError;
use crate::flush::FlushGroups;
use crate::full::{FullState, JournalCharges};
use crate::points::Points;
use crate::queue::{Queue, QueueShared};
use crate::read::{ExtentReader, ReadCtx, ReadPool};
use crate::recover::{recover, RecoveryReport};
use crate::stats::Counters;

/// The published tip (see `Inner::tip_view`): all three figures come from one
/// commit, so a reader never sees a mix of two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TipView {
    /// The tip's `commit_seq`.
    pub commit_seq: CommitSeq,
    /// The tip's cut: every write at or below it is in the commit.
    pub cut_seq: WriteSeq,
    /// The tip's `created_at` (the writer clamp of D17).
    pub created_at: lunix_format::TimeMs,
}

impl TipView {
    pub(crate) fn of(tip: &lunix_format::commit::Full) -> Self {
        Self {
            commit_seq: tip.common.commit_seq,
            cut_seq: tip.cut_seq,
            created_at: tip.common.created_at,
        }
    }
}

impl Inner {
    /// Publishes the tip the coordinator just installed. Called with the
    /// coordinator mutex held, after `co.tip` changed and after
    /// `FullState::note_cut`.
    pub(crate) fn publish_tip(&self, co: &Coord) {
        *self.tip_view.write().unwrap_or_else(|p| p.into_inner()) = TipView::of(&co.tip);
    }

    /// The published tip, without the coordinator mutex.
    pub(crate) fn tip_view(&self) -> TipView {
        *self.tip_view.read().unwrap_or_else(|p| p.into_inner())
    }
}

/// Test hook: holds the coordinator mutex, as a commit does, until dropped.
#[cfg(feature = "testsupport")]
pub struct CoordHold<'a>(#[expect(dead_code, reason = "held for its drop")] MutexGuard<'a, Coord>);

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The background thread's period while a GC pass has work it can do now
/// (`Inner::gc_busy`): each tick runs one budgeted step, so the collector
/// gets most of the coordinator's time while the cuts still come between
/// its steps.
pub(crate) const GC_BUSY_PERIOD: Duration = Duration::from_millis(10);

/// The pause of the hot loop while a thread waits for the coordinator mutex.
pub(crate) const HOT_YIELD: Duration = Duration::from_millis(2);

/// The error of every call after a failure stopped the commits.
pub(crate) fn stopped() -> Error {
    Error::Io(std::io::Error::other(
        "the engine stopped committing after a failure",
    ))
}

/// The collector's last published status, readable without the engine: the
/// daemon keeps one per attached volume for `GcStatus`, so a status call
/// never holds (or becomes the last owner of) an engine.
#[derive(Clone, Debug)]
pub struct GcStatusHandle(Arc<Mutex<GcStatusSnapshot>>);

impl GcStatusHandle {
    /// The status now.
    pub fn get(&self) -> GcStatusSnapshot {
        lock(&self.0).clone()
    }
}

/// What a coordinator run did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitOutcome {
    /// Nothing to cut (an idle volume cuts nothing).
    Idle,
    /// A FULL commit is durable.
    Committed {
        /// Its `commit_seq`.
        commit_seq: CommitSeq,
        /// Its cut.
        cut_seq: WriteSeq,
    },
    /// The lease is `Fenced`: no cut starts (M8 item 5). The journal keeps
    /// what it holds, durable and local; nothing was written.
    Fenced,
    /// The attach is `Claiming`, the EPOCH of this attach is not confirmed:
    /// no cut starts, held or not (M-3), because a FULL of epoch `e` must have
    /// an EPOCH of `e` below it. Nothing was written.
    Claiming,
    /// A control hold lives, or the engine is behind the rollback floor (M-1):
    /// no cut starts and nothing was written. Not `Idle`: a resize, a forced
    /// commit or a detach's final cut must not read it as "nothing to cut"
    /// (Fable S-2).
    Held,
}

/// The status text while the unsynced bytes are at `B_max` (G2).
pub const STALL_REASON: &str = "unsynced bytes at B_max: waiting for the backend";

/// The most `created_at` entries `Inner::created_at` keeps (review M1): a
/// hard cap for a volume that has not published yet.
const CREATED_AT_CAP: usize = 4096;

/// The figures of the async side of a volume with a backend, from atomics and
/// one short mutex (never the coordinator's): what `lunix status` shows.
/// A volume with no backend reads all zeros, `None`s and `Live`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AsyncStatus {
    /// Journal bytes admitted and not yet confirmed on the authority
    /// (`SpacePressure::unsynced_bytes`).
    pub unsynced_bytes: u64,
    /// `B_max`, 0 without a cap (`SpacePressure::unsynced_max`).
    pub unsynced_max: u64,
    /// The level the two give: `Clear`, `Paced` from 3/4 of `B_max`,
    /// `Stalled` at it.
    pub level: PressureLevel,
    /// Bytes per second the last publications drained; `None` until known.
    pub drain_rate: Option<u64>,
    /// The newest commit confirmed on the authority.
    pub authority_tip: Option<CommitSeq>,
    /// The `cut_seq` of that commit: every write at or below it is on the
    /// authority.
    pub published_cut_seq: Option<WriteSeq>,
    /// The lease state.
    pub fence: FenceState,
    /// Milliseconds since the newest commit confirmed on the authority was
    /// created (0 when none is known). It jumps to the idle time at the first
    /// cut after a quiet hour (review N-5, listed for M13).
    pub rpo_age_ms: u64,
    /// Why writes wait for the backend, while the unsynced bytes are at
    /// `B_max` ([`STALL_REASON`]).
    pub stall: Option<&'static str>,
}

/// What the lease lets a write do now (plan 02 M8 item 5, DESIGN 8.5).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Admission {
    /// The write goes on.
    Open,
    /// The write waits, with no deadline: `Claiming`, `Fencing`, or a lease
    /// that ran out on this host's clock before the renewer noticed. A park
    /// is not a full volume, so `full_timeout` does not apply to it.
    Park,
    /// The write fails `EROFS`: the lease is `Fenced`.
    Refuse,
}

/// State shared by the queues, the coordinator and the helpers.
pub(crate) struct Inner {
    pub(crate) cfg: EngineConfig,
    pub(crate) dir: Arc<dyn VolumeDir>,
    pub(crate) segments: Arc<dyn SegmentStore>,
    pub(crate) packs: Arc<dyn PackStore>,
    pub(crate) commits: Arc<dyn CommitStore>,
    pub(crate) checkpoint: Arc<dyn CheckpointStore>,
    pub(crate) pins: Arc<dyn PinSource>,
    pub(crate) gc_state: Arc<dyn GcStateStore>,
    pub(crate) floor: Arc<dyn RollbackFloorStore>,
    pub(crate) journal: Arc<dyn Journal>,
    pub(crate) overlay: Arc<dyn Overlay>,
    pub(crate) index: Arc<dyn ChunkIndex>,
    pub(crate) extents: Arc<dyn ExtentCodec>,
    pub(crate) commit_codec: Arc<dyn CommitCodec>,
    pub(crate) space: Arc<dyn SpaceGate>,
    pub(crate) clock: Arc<dyn Clock>,
    /// The lease state: read once per cut for the epoch of the FULL.
    pub(crate) authority: Arc<dyn AuthorityState>,
    /// Told of each commit between C6 and C7 (under the coordinator mutex).
    pub(crate) observer: Arc<dyn CommitObserver>,
    /// The unsynced-bytes source (`EngineDeps::pressure`), also registered
    /// with the gate; `None` for a local volume.
    pub(crate) unsynced: Option<Arc<dyn SpacePressure>>,
    /// `created_at` of the commits told to the observer, from the newest one
    /// at or below the authority tip up, seeded at open with the retained
    /// commits (S4). Empty for a local volume (no pressure source or epoch 0:
    /// it has no published age); capped at `CREATED_AT_CAP`. The status's
    /// `rpo_age_ms` reads it.
    pub(crate) created_at: Mutex<BTreeMap<CommitSeq, TimeMs>>,
    pub(crate) destager: Arc<dyn Destager>,
    pub(crate) map: Arc<dyn BlockMap>,
    /// The map as the cut's transactions see it: `map` itself, or a wrapper
    /// that feeds the reference table (`gc_condemn_on_cut`).
    pub(crate) cut_map: Arc<dyn BlockMap>,
    /// The reference table; `None` when the mode is off or there is no
    /// collector.
    pub(crate) refs: Option<Arc<Mutex<crate::refs::SegRefs>>>,
    pub(crate) size: AtomicU64,
    pub(crate) stats: Arc<Counters>,
    pub(crate) points: Points,
    pub(crate) queues: Mutex<Vec<Option<Arc<QueueShared>>>>,
    pub(crate) flush: Arc<FlushGroups>,
    pub(crate) pool: ReadPool,
    pub(crate) cache: Arc<ChunkCache>,
    pub(crate) reader: Arc<ExtentReader>,
    /// Signalled when a queue retires an in-flight write (C1 waits on it).
    pub(crate) progress: (Mutex<()>, Condvar),
    /// The lowest `write_seq` whose append failed (`u64::MAX`: none). No
    /// cut ever reaches it: that would skip a missing write.
    pub(crate) poisoned_at: AtomicU64,
    /// A failure inside C3..C6 left the in-memory map ahead of the durable
    /// state: no more commits and no more writes in this process.
    pub(crate) failed: AtomicBool,
    /// The `cut_seq` of the durable tip: every write at or below it is in
    /// the map, so a journal read of such a record may fall back to the map.
    pub(crate) durable_cut: AtomicU64,
    /// A write found the journal ring full (a cut is wanted).
    pub(crate) journal_full: AtomicBool,
    /// `JournalReserved` bytes the engine holds: the records admitted and not
    /// yet at or below a durable cut (C6 releases per cut, `jcharges`).
    pub(crate) journal_charged: Arc<AtomicU64>,
    /// The journal bytes of every cut released since this open (replayed
    /// records included): `journal_charged` moved here at each C6.
    /// `journal_charged + covered_bytes` only grows (`Engine::admitted_bytes`).
    pub(crate) covered_bytes: Arc<AtomicU64>,
    pub(crate) coord: Mutex<Coord>,
    /// The tip's figures as the coordinator last published them (ADR-33 T5):
    /// `tip`, `tip_created_at` and `window_turn_left` read this and never the
    /// coordinator mutex, which a commit holds for its whole length. The
    /// write lock is held for one `Copy` store, never across I/O.
    pub(crate) tip_view: RwLock<TipView>,
    /// The collector's status after its last call (`GcControl::status` and
    /// [`GcStatusHandle`] read it without the coordinator mutex).
    pub(crate) gc_status: Arc<Mutex<GcStatusSnapshot>>,
    /// A detach latched the write path (M8 review, Fable M-1): no write takes
    /// a `write_seq` any more, new and stalled writes park. One-way, like
    /// `closing`; set under the coordinator mutex by `detach_async`.
    pub(crate) write_latch: AtomicBool,
    /// The authority epoch the last epoch refusal of a cut was logged for,
    /// plus 1 (0: none): the refusal repeats at every coordinator tick while
    /// the authority stays wrong, and is logged once per change (review N2).
    pub(crate) epoch_alarm: AtomicU64,
    /// `quiesce` was called: the engine is about to be dropped (detach, a
    /// quiesce handover). One-way: after it no collector call starts (a
    /// requested pass ends `Closed`, the ladder's urgent pass frees nothing,
    /// a commit that fails for space runs no urgent pass), also when the
    /// final commit failed and the engine lives on (the device refuses I/O
    /// then). Read under the coordinator mutex by every GC entry; `quiesce`
    /// sets it before it takes that mutex.
    pub(crate) closing: AtomicBool,
    /// What a requested GC pass waits on between steps; `quiesce` notifies it
    /// (under its mutex, after setting `closing`).
    pub(crate) gc_wake: (Mutex<()>, Condvar),
    /// Requested passes being waited for (`GcStatusSnapshot::requests`).
    pub(crate) gc_requests: AtomicU64,
    /// The collector's last step left its pass with work it can do now
    /// (not idle, not in its grace): the background thread ticks again after
    /// [`GC_BUSY_PERIOD`] instead of its period.
    pub(crate) gc_busy: AtomicBool,
    /// The collector's pressure (ADR-32): from the gate's state at each
    /// tick, with the hold. The level is mirrored in `pressure_level` for
    /// the collector calls.
    pub(crate) pressure: Mutex<crate::pressure::PressureTracker>,
    pub(crate) pressure_level: AtomicU8,
    /// The throttle's log lines (ADR-32).
    pub(crate) throttle_watch: Mutex<crate::pressure::ThrottleWatch>,
    pub(crate) resize_hook: Mutex<Option<Arc<dyn ResizeHook>>>,
    pub(crate) report: RecoveryReport,
    /// The bounded full volume (ADR-32): ring-full deadlines, the discard cut.
    pub(crate) full: FullState,
    /// The `JournalReserved` charge of every record above the last cut,
    /// released per cut at C6, once the commit is durable (ADR-32 review M4).
    pub(crate) jcharges: JournalCharges,
    /// Ring waits and the last cut (ADR-33), read without the coordinator.
    pub(crate) cuts: crate::cut::CutCounters,
    /// Arrival-to-acknowledgement time of the writes (milestone jstall).
    pub(crate) latency: crate::cut::LatencyHist,
    /// The last background tick committed: the next one follows at once while
    /// the ring is above the fill trigger (`coordinator_wait`).
    pub(crate) back_to_back: AtomicBool,
    /// Threads waiting for the coordinator mutex on an explicit call (a
    /// commit, a grow, a detach, a GC pass): the hot loop of the background
    /// thread leaves the mutex to them (`coordinator_wait`).
    pub(crate) coord_waiters: AtomicU64,
}

impl Inner {
    pub(crate) fn size(&self) -> u64 {
        self.size.load(Ordering::Acquire)
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.points.is_dead()
    }

    /// Writes are refused (EIO) once the volume is read-only or failed.
    pub(crate) fn read_only(&self) -> bool {
        self.is_failed()
            || self.space.is_read_only()
            || self.poisoned_at.load(Ordering::Acquire) != u64::MAX
    }

    /// The lease's verdict on a write now. Reads `fence()` and `valid_until()`
    /// (atomics) and the clock, so the answer does not depend on the renewer
    /// thread having run: a lease that ended at `v` parks the write at
    /// `monotonic >= v`. The engine and the lease must share one clock.
    pub(crate) fn admission(&self) -> Admission {
        match self.authority.fence() {
            FenceState::Fenced => Admission::Refuse,
            FenceState::Claiming | FenceState::Fencing { .. } => Admission::Park,
            FenceState::Live => {
                if self.write_latched() {
                    return Admission::Park;
                }
                match self.authority.valid_until() {
                    Some(end) if self.clock.monotonic() >= end => Admission::Park,
                    Some(_) | None => Admission::Open,
                }
            }
        }
    }

    /// The coordinator's tip covers every write the journal issued before the
    /// latch and none failed: nothing acknowledged lives only in the journal.
    /// Judged against the number read at the latch (`Coord::latched_seq`), not
    /// the journal's `last_issued`: the flush coordinator of the real journal
    /// takes a number for a mark of its own some time after a flush group,
    /// outside the latch, and a mark holds no data (R-1). Not latched: not
    /// covered.
    pub(crate) fn journal_covered(&self, co: &Coord) -> bool {
        self.poisoned_at.load(Ordering::Acquire) == u64::MAX
            && co.latched_seq.is_some_and(|l| co.tip.cut_seq.0 >= l)
    }

    /// A detach latched the write path.
    pub(crate) fn write_latched(&self) -> bool {
        self.write_latch.load(Ordering::SeqCst)
    }

    /// Latches the write path (detach, Fable M-1): from here no write takes a
    /// `write_seq`. The queues check the latch inside their in-flight lock,
    /// right before the number is taken, so after this returns every write
    /// that holds a number is registered in its queue's in-flight set (the
    /// cut's C1 waits for it) and none can take another one: the barrier is a
    /// lock and unlock of every queue's in-flight mutex. SeqCst: the store
    /// must be ordered before the queues' check, which is under that mutex.
    pub(crate) fn latch_writes(&self) {
        self.write_latch.store(true, Ordering::SeqCst);
        for q in self.all_queues() {
            q.barrier();
        }
        self.signal_queues();
    }

    /// What the engine holds plus what the cuts released (see
    /// `Engine::admitted_bytes`).
    pub(crate) fn admitted_bytes(&self) -> u64 {
        // The charge before the cover: a cut moves bytes from the first to the
        // second, so a reader racing it counts them twice (too high), never
        // not at all.
        let held = self.journal_charged.load(Ordering::Acquire);
        let covered = self.covered_bytes.load(Ordering::Acquire);
        held.saturating_add(covered)
    }

    /// True while the unsynced bytes are at `B_max`: journal reservations
    /// wait in the gate (G2). The gate judges the same source under its own
    /// lock; this read is for the queues' wait clock (review M-5) and the
    /// status.
    pub(crate) fn unsynced_stalled(&self) -> bool {
        self.unsynced
            .as_ref()
            .is_some_and(|p| p.level() == PressureLevel::Stalled)
    }

    /// Remembers the `created_at` of a commit the observer was told of and
    /// forgets what the authority tip has left behind (keeping the newest
    /// commit at or below it: that one is the published age). Called under
    /// the coordinator mutex, after the observer.
    pub(crate) fn note_created(&self, seq: CommitSeq, created_at: TimeMs) {
        // A local volume has no authority tip to prune against and no
        // published age to report (review M1).
        if self.unsynced.is_none() || self.authority.epoch() == lunix_format::Epoch(0) {
            return;
        }
        let mut m = lock(&self.created_at);
        m.insert(seq, created_at);
        // Before the first publication nothing prunes the map; a bounded
        // volume cannot hold more unpublished commits than this (a FULL per
        // cut), and the oldest entry only matters once published.
        while m.len() > CREATED_AT_CAP {
            m.pop_first();
        }
        if let Some(tip) = self.authority.authority_tip() {
            if let Some(&keep) = m.range(..=tip).next_back().map(|(k, _)| k) {
                *m = m.split_off(&keep);
            }
        }
    }

    /// S-1: local GC (mark, local delete) runs in every state but `Claiming`:
    /// the unpublished pins protect what the bucket does not hold yet, and
    /// until the EPOCH is confirmed the reconcile may still change the set.
    pub(crate) fn local_gc_ok(&self) -> bool {
        !matches!(self.authority.fence(), FenceState::Claiming)
    }

    /// A fatal journal failure at `seq` (DESIGN §3.1; the journal poisons
    /// itself, the volume goes read-only).
    pub(crate) fn poison(&self, seq: u64, what: &str) {
        self.poisoned_at.fetch_min(seq, Ordering::AcqRel);
        self.space.fatal_io(what);
        // Writes parked for the ring fail now (ADR-32).
        self.signal_queues();
        tracing::error!(
            write_seq = seq,
            what,
            "journal failure: the volume is read-only"
        );
    }

    /// How long the background coordinator waits before its next tick: no
    /// time while the last tick committed and the ring is still above the
    /// fill trigger with writes not yet cut (ADR-33: cuts are bounded, so
    /// commits follow back to back until the ring is below the trigger),
    /// `GC_BUSY_PERIOD` at most while a pass has work, else `period`.
    pub(crate) fn coordinator_wait(&self, period: Duration) -> Duration {
        let hot = self.back_to_back.load(Ordering::Acquire)
            && !self.is_failed()
            && !self.write_latched()
            && self.journal.last_issued().0 > self.durable_cut.load(Ordering::Acquire)
            && (self.journal.fill().ratio() > self.cfg.journal_fill_trigger
                || self.journal_full.load(Ordering::Acquire)
                || self.cuts.ring_waiters.load(Ordering::Relaxed) > 0);
        if hot {
            // `std::sync::Mutex` is not fair: a thread that waits for the
            // coordinator (explicit commit, grow, detach, the GC ladder) is
            // let in by a short sleep, else it could lose every race.
            if self.coord_waiters.load(Ordering::Acquire) > 0 {
                HOT_YIELD.min(period)
            } else {
                Duration::ZERO
            }
        } else if self.gc_busy.load(Ordering::Acquire) {
            period.min(GC_BUSY_PERIOD)
        } else {
            period
        }
    }

    /// Locks the coordinator for an explicit call, visibly waiting while
    /// it is held (`coordinator_wait`).
    pub(crate) fn lock_coord(&self) -> MutexGuard<'_, Coord> {
        self.coord_waiters.fetch_add(1, Ordering::AcqRel);
        let g = lock(&self.coord);
        self.coord_waiters.fetch_sub(1, Ordering::AcqRel);
        g
    }

    /// Wakes the coordinator waiting in C1.
    pub(crate) fn notify_progress(&self) {
        let _g = lock(&self.progress.0);
        self.progress.1.notify_all();
    }

    /// Signals every queue (parked writes may fit now).
    pub(crate) fn signal_queues(&self) {
        for q in lock(&self.queues).iter().flatten() {
            q.signal();
        }
    }

    fn all_queues(&self) -> Vec<Arc<QueueShared>> {
        lock(&self.queues).iter().flatten().cloned().collect()
    }

    /// C1: waits until no write with `write_seq <= c` is in flight on any
    /// queue (reserved but not yet in the overlay). New writes are not
    /// stalled. A queue registers a sequence number under its in-flight
    /// lock together with `try_reserve`, so a number `<= c` handed out
    /// before `c` was read is always visible here.
    pub(crate) fn wait_inflight(&self, c: u64) -> Result<()> {
        let start = Instant::now();
        // The check runs under the progress lock and a queue notifies under
        // it after removing a number, so no wake-up is lost; the timeout is
        // only the give-up bound.
        let mut g = lock(&self.progress.0);
        loop {
            let busy = self.all_queues().iter().any(|q| q.has_inflight_upto(c));
            if !busy {
                return Ok(());
            }
            if start.elapsed() > self.cfg.inflight_timeout {
                return Err(Error::Busy {
                    what: "writes in flight at the cut",
                });
            }
            g = self
                .progress
                .1
                .wait_timeout(g, Duration::from_millis(100))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

/// The stop flag of the background coordinator and its thread.
type Background = (Arc<(Mutex<bool>, Condvar)>, Vec<JoinHandle<()>>);

/// The block engine of one volume.
pub struct Engine {
    pub(crate) inner: Arc<Inner>,
    bg: Mutex<Option<Background>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("size", &self.inner.size())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Opens the volume: verifies the tip and its chain, checks the rollback
    /// floor (R4), sweeps orphans, catches the index up, opens the map,
    /// recovers the journal from the tip's cut and rebuilds the overlay
    /// (DESIGN §4.4). The caller already holds the volume lock (`VolumeDir`),
    /// read the descriptor and ran the attach check (`check_attach`).
    /// Lanes are opened later, by `queue_handler`; the first one wipes the
    /// journal's stale tail, after the damage this returns was logged.
    ///
    /// # Open with a lease
    ///
    /// For a volume with a backend (a non-zero authority epoch) this stays
    /// the single entry, and it does none of the attach itself: it opens
    /// `start_held`, with the lease `Claiming`, and verifies nothing about the
    /// lease beyond the refusals of [`OpenError`] (mode, epoch, pressure
    /// source, floor). The caller has done the attach prefix (verify the bucket
    /// chain, raise the floor, acquire the lease, `seed_pass_floor`, build the
    /// publisher) and continues after this call, in this order:
    ///
    /// 1. [`take_initial_hold`](Self::take_initial_hold), once.
    /// 2. Reconcile (c): [`adopt`](lunix_iface::sync::ControlCommits::adopt) the
    ///    predecessor's control commits. An open *behind* the rollback floor
    ///    accepts nothing else and cuts nothing until the chain reaches the
    ///    floor (M-1).
    /// 3. Publisher `begin`, `drain` of the backlog, the epoch claim,
    ///    `install`, `confirm`: the fence becomes `Live`.
    /// 4. Drop the hold; queues start and cuts begin.
    ///
    /// A reconcile outcome other than (a), (b) or (c) after the open (the
    /// publisher's `Raced`, reconcile (d) or (e)) ends the attempt with
    /// [`abandon`](Self::abandon)`(hold)`, never with a plain drop, and the
    /// attach restarts at its first step on the closed volume (M-2). Reconcile
    /// (d) and (e) change local files and so happen on the closed volume.
    ///
    /// # Errors
    /// The typed mount errors of [`OpenError`].
    pub fn open(cfg: EngineConfig, mut deps: EngineDeps) -> std::result::Result<Self, OpenError> {
        if !cfg.chunk_size.is_power_of_two() || !(16 << 10..=1 << 20).contains(&cfg.chunk_size) {
            return Err(OpenError::Config("chunk size"));
        }
        let epoch = deps.authority.epoch();
        if epoch.0 >= lunix_format::ObjId::EPOCH_LIMIT - 1 {
            return Err(OpenError::EpochExhausted { epoch });
        }
        // The mode asked for must be the one the authority gives (M8 item 8).
        cfg.mode
            .check(crate::config::SyncMode::of_epoch(epoch))
            .map_err(OpenError::Unsupported)?;
        // M-6: a backend without a pressure source would run with no `B_max`
        // bound and nothing would say so. Refused before anything is read.
        if epoch != lunix_format::Epoch(0) && deps.pressure.is_none() {
            return Err(OpenError::BackendWithoutPressure { epoch });
        }
        let points = Points::new(Arc::clone(&deps.hooks));
        let collector = deps.collector.take();
        // A condemned list that is lost (M17 A2) is one that does not decode,
        // one that is absent on a volume that has had a backend tenure
        // (`state/gc/tenure`, an explicit record: a fresh import has none and
        // its absent list is nothing), or any list while the marker
        // `state/gc/lost` stands. On a volume with a backend a lost list is
        // not "re-mark": a DELETE of an earlier life may have landed for a
        // segment that is still local and indexed, and a dedup hit on it would
        // be named by the next FULL with nothing on the bucket behind it.
        //
        // So, in this order, all of it before anything else of the open can
        // react: the lease epoch must be above every id epoch the directory
        // holds (else the open is refused: the dedup floor below would not
        // separate this tenure's ids from the earlier ones); the marker is
        // written durably (the knowledge outlives every later step and every
        // caller); after the recovery, every indexed segment of a whole index
        // is flagged; and the tenure's dedup floor refuses every hit in a
        // segment of an earlier epoch, on the complete path (an un-condemn
        // clears a flag within the tenure) and on the lazy one (no flag
        // exists: nothing is refused for a lazy index any more, the floor
        // stands in).
        //
        // A list or a marker that cannot be read fails the open: reading
        // either as "not lost" would open the window unseen, and reading it
        // as "lost" would write a marker on an I/O error.
        let tenure = deps.gc_state.backend_tenure()?;
        let marker = deps.gc_state.list_lost()?;
        let state = deps.gc_state.condemned_state()?;
        let file_lost = state.list_lost(false, tenure);
        let stored = match state {
            lunix_iface::store::CondemnedState::List(f) => Some(f),
            lunix_iface::store::CondemnedState::Absent
            | lunix_iface::store::CondemnedState::Invalid => None,
        };
        // A file that decodes as a list shape but not as a list (the GC's own
        // decoder) is lost too; only the GC crate can say so.
        let undecodable = stored
            .as_ref()
            .is_some_and(|f| lunix_gc::CondemnedList::from_file(f).is_none());
        let lost = marker || file_lost || undecodable;
        let on_backend = epoch != lunix_format::Epoch(0);
        if lost {
            tracing::warn!(
                marker,
                tenure,
                "the condemned list is lost: it is treated as such and the next mark rebuilds it"
            );
        }
        if lost && !on_backend && (tenure || marker) {
            // P5: a local open (epoch 0) of a volume whose backend life left a
            // lost list sets neither the flags nor the floor, so it could dedup
            // into a segment whose DELETE landed. No such open exists in the
            // daemon (a volume with a backend is always opened under a
            // lease); refused, not guessed.
            return Err(OpenError::Store(lunix_iface::Error::Refused {
                why: "the condemned list of a volume with a backend life is lost: it is opened under a lease only",
            }));
        }
        if lost && on_backend {
            // R2 (i), read before the recovery allocates anything of this epoch.
            let mut seen: u64 = 0;
            for s in deps.segments.list_local()? {
                seen = seen.max(s.seg.epoch());
            }
            for p in deps.packs.list_packs()? {
                seen = seen.max(p.pack.epoch());
            }
            for r in deps.index.all_runs()? {
                seen = seen.max(r.id.epoch());
            }
            if seen >= epoch.0 {
                return Err(OpenError::Store(lunix_iface::Error::Refused {
                    why: "the condemned list is lost and the lease epoch is not above every id epoch of the directory",
                }));
            }
        }
        // `on_backend` only: a local open that is lost and has a tenure record
        // or a marker was refused above.
        if lost && on_backend && !marker {
            deps.gc_state.mark_list_lost()?;
            // The engine hook is a test seam for stores that have no process
            // crash point of their own (the testkit's); the daemon's engine
            // has no hooks, so there the point is the store's, hit once.
            points.hit("gc.lost.after_marker")?;
        }
        let rec = recover(&cfg, &deps, &points)?;
        // Carry 68: the index's condemned flags are re-derived from the GC's
        // list before anything can look a chunk up for dedup (the destager
        // runs only at a cut, after this open returns). A crash between the
        // list write and the flag, or a manifest fallback, loses a flag the
        // list still names; an extra flag only blocks dedup.
        let mut listed = lunix_gc::condemned::listed_segments(stored.as_ref());
        if lost && on_backend && deps.index.mode() == lunix_iface::index::IndexMode::Complete {
            // One id per segment, not per entry: a multi-TiB index holds tens
            // of millions of entries over a few thousand segments.
            let (segs, _peak) = distinct_segments(|f| deps.index.iter_entries(f))?;
            listed.extend(segs);
            tracing::warn!(
                segments = listed.len(),
                "the condemned list is lost on a volume with a backend: dedup refuses every indexed segment"
            );
        }
        if !listed.is_empty() {
            deps.index.mark_condemned_all(&listed)?;
        }
        if lost && on_backend {
            deps.index.set_dedup_floor_epoch(epoch.0)?;
        }
        let stats = Arc::new(Counters::default());
        if let Some(s) = &rec.stats {
            stats.restore(s);
        }
        let reader = Arc::new(ExtentReader {
            segments: Arc::clone(&deps.segments),
            index: Arc::clone(&deps.index),
            codec: Arc::clone(&deps.extents),
            chunk_size: cfg.chunk_size,
            verify_reads: cfg.verify_reads,
            stats: Arc::clone(&stats),
        });
        let cache = Arc::new(ChunkCache::new(cfg.read_cache_max));
        let pool = ReadPool::new(
            Arc::new(ReadCtx {
                map: Arc::clone(&rec.map),
                reader: Arc::clone(&reader),
                cache: Arc::clone(&cache),
                clock: Arc::clone(&deps.clock),
            }),
            cfg.read_helpers,
        );
        let lanes = usize::from(deps.journal.lanes());
        let gc_status = collector.as_ref().map(|c| c.status()).unwrap_or_default();
        let mut coord = Coord::new(&rec, collector, deps.clock.monotonic(), cfg.start_held);
        let refs = (cfg.gc_condemn_on_cut != crate::config::CondemnOnCut::Off
            && coord.collector.is_some())
        .then(|| {
            Arc::new(Mutex::new(crate::refs::SegRefs::new(
                deps.clock.monotonic(),
            )))
        });
        if refs.is_some() {
            // One switch: the table needs the marks' counts and reports.
            if let Some(c) = coord.collector.as_mut() {
                c.set_tip_refs(true);
                c.set_shadow_judge(cfg.gc_condemn_on_cut == crate::config::CondemnOnCut::Shadow);
            }
        }
        let cut_map: Arc<dyn BlockMap> = match &refs {
            Some(r) => Arc::new(crate::refs::RefMap::new(
                Arc::clone(&rec.map),
                Arc::clone(r),
            )),
            None => Arc::clone(&rec.map),
        };
        // Review S4: a restart into a partition still has an age to report:
        // the retained commits, of which the authority's tip is one.
        let created_seed: BTreeMap<CommitSeq, TimeMs> =
            if deps.pressure.is_some() && deps.authority.epoch() != lunix_format::Epoch(0) {
                rec.retained
                    .iter()
                    .map(|c| (c.common().commit_seq, c.common().created_at))
                    .collect()
            } else {
                BTreeMap::new()
            };
        let inner = Arc::new(Inner {
            size: AtomicU64::new(rec.tip.size),
            map: rec.map,
            cut_map,
            refs,
            dir: deps.dir,
            segments: deps.segments,
            packs: deps.packs,
            commits: deps.commits,
            checkpoint: deps.checkpoint,
            pins: deps.pins,
            gc_state: deps.gc_state,
            floor: deps.floor,
            journal: deps.journal,
            overlay: deps.overlay,
            index: deps.index,
            extents: deps.extents,
            commit_codec: deps.commit_codec,
            space: deps.space,
            clock: deps.clock,
            authority: deps.authority,
            observer: deps.observer,
            unsynced: deps.pressure,
            created_at: Mutex::new(created_seed),
            destager: deps.destager,
            stats,
            points,
            queues: Mutex::new(vec![None; lanes]),
            flush: Arc::new(FlushGroups::default()),
            pool,
            cache,
            reader,
            progress: (Mutex::new(()), Condvar::new()),
            poisoned_at: AtomicU64::new(u64::MAX),
            failed: AtomicBool::new(false),
            journal_full: AtomicBool::new(false),
            durable_cut: AtomicU64::new(rec.tip.cut_seq.0),
            journal_charged: Arc::new(AtomicU64::new(rec.journal_charged)),
            covered_bytes: Arc::new(AtomicU64::new(0)),
            tip_view: RwLock::new(TipView::of(&coord.tip)),
            coord: Mutex::new(coord),
            gc_status: Arc::new(Mutex::new(gc_status)),
            closing: AtomicBool::new(false),
            write_latch: AtomicBool::new(false),
            epoch_alarm: AtomicU64::new(0),
            gc_wake: (Mutex::new(()), Condvar::new()),
            gc_requests: AtomicU64::new(0),
            gc_busy: AtomicBool::new(false),
            pressure: Mutex::new(crate::pressure::PressureTracker::default()),
            pressure_level: AtomicU8::new(0),
            throttle_watch: Mutex::new(crate::pressure::ThrottleWatch::default()),
            resize_hook: Mutex::new(None),
            report: rec.report,
            full: FullState::new(cfg.full_timeout, rec.last_hole, lanes),
            jcharges: JournalCharges::new(lanes, rec.journal_charges),
            cuts: crate::cut::CutCounters::default(),
            latency: crate::cut::LatencyHist::new(lanes),
            back_to_back: AtomicBool::new(false),
            coord_waiters: AtomicU64::new(0),
            cfg,
        });
        let engine = Self {
            inner,
            bg: Mutex::new(None),
        };
        // The gate judges the source at every grant from now on.
        if let Some(p) = &engine.inner.unsynced {
            engine.inner.space.set_pressure(Arc::clone(p));
        }
        if engine.inner.cfg.background {
            engine.start_background();
        }
        Ok(engine)
    }

    fn start_background(&self) {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let weak = Arc::downgrade(&self.inner);
        let period = self.inner.cfg.background_period;
        let s = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("lunix-coord".into())
            .spawn(move || loop {
                // A pass with work left steps again soon: at one 50 ms step
                // per period the collector would get a third of its budget
                // and fall behind a sustained overwrite (milestone gcrate).
                let wait = weak
                    .upgrade()
                    .map_or(period, |inner| inner.coordinator_wait(period));
                {
                    let g = lock(&s.0);
                    let (g, _) = s.1.wait_timeout(g, wait).unwrap_or_else(|p| p.into_inner());
                    if *g {
                        return;
                    }
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.is_failed() {
                    // No more steps: back to the plain period.
                    inner.gc_busy.store(false, Ordering::Release);
                    continue;
                }
                inner.background_tick();
            })
            .expect("spawn the coordinator thread");
        // The ring timer (milestone jstall): writes parked for a full ring
        // see their deadline, or a stopped engine, on a clock of their own.
        // The coordinator thread cannot do it: it sits inside a cut, holding
        // the coordinator, for as long as the cut lasts (a stall of 30 s was
        // seen), which is exactly when writes are parked. The timer takes no
        // lock but the queue list's and only wakes the queues that hold a
        // parked write, each of which judges all of its own.
        let weak = Arc::downgrade(&self.inner);
        let s = Arc::clone(&stop);
        let watch = std::thread::Builder::new()
            .name("lunix-ring-timer".into())
            .spawn(move || loop {
                {
                    let g = lock(&s.0);
                    let (g, _) =
                        s.1.wait_timeout(g, period)
                            .unwrap_or_else(|p| p.into_inner());
                    if *g {
                        return;
                    }
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.signal_ring_parked();
            })
            .expect("spawn the ring timer thread");
        *lock(&self.bg) = Some((stop, vec![handle, watch]));
    }

    /// What startup recovery found.
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.inner.report
    }

    /// Cuts and commits now (an explicit request). With `force` a FULL
    /// commit is written even when nothing changed. Blocks; never call it
    /// from a queue thread.
    ///
    /// # Errors
    /// Whatever the cut or commit reports.
    pub fn commit_now(&self, force: bool) -> Result<CommitOutcome> {
        let mut co = self.inner.lock_coord();
        self.inner.commit(&mut co, force, None, false)
    }

    /// Like [`commit_now`](Self::commit_now), but the cut is bounded by
    /// journal bytes as the coordinator's own cuts are (ADR-33). For the
    /// tests of the bound and of the crash points at a small bound.
    ///
    /// # Errors
    /// Whatever the cut or commit reports.
    #[doc(hidden)]
    pub fn commit_bounded(&self, force: bool) -> Result<CommitOutcome> {
        let mut co = self.inner.lock_coord();
        self.inner.commit(&mut co, force, None, true)
    }

    /// How long the background coordinator would wait now before its next
    /// tick (`background_period` when idle, none while it commits back to
    /// back above the fill trigger). For tests.
    #[doc(hidden)]
    pub fn coordinator_wait(&self) -> Duration {
        self.inner
            .coordinator_wait(self.inner.cfg.background_period)
    }

    /// Runs what the background thread runs once (a tick, then the
    /// bookkeeping of the back-to-back rule), for tests without the thread:
    /// loop on it while [`coordinator_wait`](Self::coordinator_wait) is zero.
    #[doc(hidden)]
    pub fn background_tick(&self) {
        self.inner.background_tick();
    }

    /// Threads waiting for the coordinator mutex on an explicit call. For
    /// tests.
    #[doc(hidden)]
    pub fn coordinator_waiters(&self) -> u64 {
        self.inner.coord_waiters.load(Ordering::Acquire)
    }

    /// The `cut_seq` of the last commit this process made durable (set at
    /// C6, before any later step). For tests that crash after C6.
    #[doc(hidden)]
    pub fn durable_cut(&self) -> WriteSeq {
        WriteSeq(self.inner.durable_cut.load(Ordering::Acquire))
    }

    /// The write path's counters (ADR-33): ring waits and the last cut. Reads
    /// atomics only, never the coordinator's mutex.
    pub fn cut_stats(&self) -> crate::cut::CutStats {
        self.inner.cuts.snapshot(self.inner.clock.monotonic())
    }

    /// The ring files freed by lane and the write latency histogram
    /// (milestone jstall). Reads atomics and the journal's counters; takes no
    /// coordinator lock.
    pub fn write_stats(&self) -> crate::cut::WriteStats {
        crate::cut::WriteStats {
            freed_files_by_lane: self.inner.journal.freed_files_by_lane(),
            write_latency_log2_us: self.inner.latency.snapshot(),
        }
    }

    /// One tick of the ring timer thread: wakes the queues that hold a write
    /// parked for the ring, so each judges its parked writes against their
    /// deadlines. For tests without the thread. Returns how many queues it
    /// woke.
    #[doc(hidden)]
    pub fn ring_timer_tick(&self) -> usize {
        self.inner.signal_ring_parked()
    }

    /// Checks the commit triggers (`T`, `B`, journal fill, a full ring,
    /// pending `moved` records) and commits when one fires. What the
    /// background thread runs; tests with a manual clock call it directly.
    ///
    /// # Errors
    /// Whatever the cut or commit reports.
    pub fn tick(&self) -> Result<CommitOutcome> {
        self.inner.tick()
    }

    /// The last durable tip as the coordinator published it: `commit_seq`
    /// and its cut. Never waits for a commit, so it can show a commit that
    /// is between C6 (durable) and C10 (done): its size, rollback floor,
    /// counters and journal reclaim may not have caught up yet. Do not read
    /// "the tip advanced" as "the commit call returned".
    pub fn tip(&self) -> (CommitSeq, WriteSeq) {
        let v = self.inner.tip_view();
        (v.commit_seq, v.cut_seq)
    }

    /// The tip's `created_at` (the writer clamp of D17), for status displays.
    pub fn tip_created_at(&self) -> lunix_format::TimeMs {
        self.inner.tip_view().created_at
    }

    /// The whole published tip, from one commit (what status shows); the
    /// same caveat as [`Engine::tip`].
    pub fn tip_view(&self) -> TipView {
        self.inner.tip_view()
    }

    /// Test hook: holds the coordinator mutex until the guard drops, as a
    /// long commit would. Test builds only (`testsupport`).
    #[cfg(feature = "testsupport")]
    pub fn hold_coordinator(&self) -> CoordHold<'_> {
        CoordHold(lock(&self.inner.coord))
    }

    /// True once a test hook stopped the engine at a crash point, or a
    /// failure inside a cut made it give up.
    pub fn is_stopped(&self) -> bool {
        self.inner.is_failed()
    }

    /// True once a quiesce began (`BlockEngine::quiesce` was called): no
    /// collector call starts any more.
    pub fn is_closing(&self) -> bool {
        self.inner.closing.load(Ordering::Acquire)
    }

    /// What the collector is getting (ADR-32): normal, raised while writes
    /// are slowed, urgent while they wait or fail for space. Updated at each
    /// tick from the gate's state.
    pub fn gc_pressure(&self) -> crate::pressure::Pressure {
        self.inner.pressure_now()
    }

    /// The collector's status, readable after the engine is gone (see
    /// [`GcStatusHandle`]).
    pub fn gc_status_handle(&self) -> GcStatusHandle {
        GcStatusHandle(Arc::clone(&self.inner.gc_status))
    }

    /// Sets the ring-full deadline (the volume's resolved `full_timeout`)
    /// live, after `lunix space` changed it (ADR-32).
    pub fn set_full_timeout(&self, full_timeout: Duration) {
        self.inner.full.set_full_timeout(full_timeout);
    }

    /// FULLs the full volume's window turn owes after a discard (ADR-32,
    /// decision M6) while writes are refused or parked for space; 0 when
    /// they are not.
    pub fn window_turn_left(&self) -> u64 {
        self.inner.window_turn_left()
    }

    /// The volume is about to quiesce (ADR-32 review M3, beside
    /// `LunixSpace::begin_close`): a write parked for a full journal ring
    /// fails as soon as a commit attempt fails for space or I/O, and after
    /// `ring_bound` otherwise (the daemon gives two thirds of its
    /// `quiesce_timeout`), so the queues can drain while a slow but healthy
    /// cut still gets its time. One-way: after the bound every ring-full park
    /// fails at once.
    pub fn begin_close(&self, ring_bound: Duration) {
        self.inner
            .full
            .begin_close(self.inner.clock.monotonic(), ring_bound);
        self.inner.signal_queues();
    }

    /// The mode the volume runs in, derived from the authority's epoch (a
    /// non-zero epoch is a lease and so `Async`). It flips live when the
    /// authority does (M9's backend add), with no call on the engine.
    pub fn mode(&self) -> SyncMode {
        SyncMode::of_epoch(self.inner.authority.epoch())
    }

    /// Asks for a live switch to `to`. The engine switches nothing itself: a
    /// request for the mode it is in succeeds, and every other one says why
    /// not (`Unsupported`): sync and write-through are phase 3, async to local
    /// with a backend is phase 5, and local to async belongs to M9's backend
    /// add, which gives the authority its epoch.
    ///
    /// # Errors
    /// `Unsupported`, naming the reason.
    pub fn switch_mode(&self, to: SyncMode) -> Result<()> {
        to.check(self.mode())
            .map_err(|what| Error::Unsupported { what })
    }

    /// A callback that makes the queues look at their parked writes again.
    /// The authority calls it when the lease state changes (`Fencing` to
    /// `Live`, `Claiming` to `Live`, `Fenced`), so a write parked for the fence
    /// resumes or fails at once; without it the next ring timer tick does.
    /// It holds the engine weakly: no cycle with the authority that stores it.
    pub fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.signal_queues();
            }
        })
    }

    /// S-1: whether eviction of synced data and compaction may run now: in
    /// `Live` and `Fencing` only. An evicted local copy depends on a bucket
    /// another owner may collect once this host is `Fenced`, and a compaction
    /// move needs a cut to commit, which `Fenced` stops. The space ladder's
    /// `EvictSynced` and `Compact` steps must ask this (M13 wires it: nothing
    /// calls it today) and free nothing while it is false.
    pub fn evict_or_compact_ok(&self) -> bool {
        Self::fence_allows_evict_or_compact(self.inner.authority.fence())
    }

    /// The predicate of [`evict_or_compact_ok`](Self::evict_or_compact_ok) for
    /// a fence state, so a caller with its own guard can be tested against it.
    pub fn fence_allows_evict_or_compact(fence: FenceState) -> bool {
        matches!(fence, FenceState::Live | FenceState::Fencing { .. })
    }

    /// The `JournalReserved` bytes the engine believes it holds.
    pub fn journal_charged(&self) -> u64 {
        self.inner.journal_charged.load(Ordering::Acquire)
    }

    /// The async figures of the volume (see [`AsyncStatus`]). Atomics, the
    /// pressure view and one short mutex; never the coordinator's.
    pub fn async_status(&self) -> AsyncStatus {
        let i = &self.inner;
        let (unsynced_bytes, unsynced_max, drain_rate, level) = match &i.unsynced {
            Some(p) => (
                p.unsynced_bytes(),
                p.unsynced_max(),
                p.drain_rate(),
                p.level(),
            ),
            None => (0, 0, None, PressureLevel::Clear),
        };
        let authority_tip = i.authority.authority_tip();
        let rpo_age_ms = authority_tip
            .and_then(|tip| {
                lock(&i.created_at)
                    .range(..=tip)
                    .next_back()
                    .map(|(_, &t)| t)
            })
            .map_or(0, |t| i.clock.now().0.saturating_sub(t.0));
        AsyncStatus {
            unsynced_bytes,
            unsynced_max,
            level,
            drain_rate,
            authority_tip,
            published_cut_seq: i.authority.published_cut_seq(),
            fence: i.authority.fence(),
            rpo_age_ms,
            stall: (level == PressureLevel::Stalled).then_some(STALL_REASON),
        }
    }

    /// How many commits the status keeps a `created_at` for (`rpo_age_ms`):
    /// bounded by the unpublished commits plus the newest published one. For
    /// the test of the pruning.
    #[doc(hidden)]
    pub fn created_at_len(&self) -> usize {
        lock(&self.inner.created_at).len()
    }

    /// The journal bytes admitted since this open, counting the replayed
    /// tail: what is held now plus what the cuts released. Derived, never
    /// counted at the gate, so a reservation handed back (a full ring) cannot
    /// leak into it (M8 review M-4). The publisher subtracts the figure that
    /// `CommitPublished::bytes_admitted` carried for the commit it last
    /// confirmed. Lock-free.
    pub fn admitted_bytes(&self) -> u64 {
        self.inner.admitted_bytes()
    }

    /// [`admitted_bytes`](Self::admitted_bytes) as a handle that holds no
    /// engine: the wiring builds the publisher (which reads the figure) before
    /// it opens the engine (which reads the publisher's pressure view), so it
    /// late-binds this. It holds the two counters, not the engine (review
    /// N-2: the gate calls it under its mutex, and the last engine must not be
    /// dropped there), so it reads the last figure once the engine is gone.
    pub fn admitted_view(&self) -> Arc<dyn Fn() -> u64 + Send + Sync> {
        let charged = Arc::clone(&self.inner.journal_charged);
        let covered = Arc::clone(&self.inner.covered_bytes);
        // The same order as `Inner::admitted_bytes`: the charge before the
        // cover, so a racing cut is counted twice, never not at all.
        Arc::new(move || {
            let held = charged.load(Ordering::Acquire);
            held.saturating_add(covered.load(Ordering::Acquire))
        })
    }

    /// Empties the decoded-chunk read cache (bounded by `read_cache_max`) and
    /// returns the bytes it held. For an idle volume: the daemon calls it
    /// before it trims the heap, so a volume that ran a workload comes back
    /// to its fresh resident size (M12a memory gate); the next reads refill
    /// the cache from the store. Never blocks on I/O.
    pub fn release_read_cache(&self) -> u64 {
        self.inner.cache.clear()
    }

    /// Ends GC on this engine for good (see `Inner::closing`). Before the
    /// coordinator mutex: every GC entry checks the flag under that mutex, so
    /// none starts after the final commit that follows.
    pub(crate) fn begin_gc_close(&self) {
        self.inner.closing.store(true, Ordering::Release);
        let _g = lock(&self.inner.gc_wake.0);
        self.inner.gc_wake.1.notify_all();
    }

    /// One remote-drain step of the collector (`Collector::drain_remote`): the
    /// results of the remote half's reaper reach the collector before
    /// `begin_gc_close` ends GC. It starts no pass and no mark and sends no
    /// DELETE. Bounded by `within` (real time) while it waits for the
    /// coordinator mutex; the collector's own step runs once it has it.
    ///
    /// # Errors
    /// `Closed` once GC is closed, `Busy` when the mutex is not free within
    /// `within` or the map is ahead of the tip, `Unsupported` without a
    /// collector, else the collector's error. Whatever is not drained stays in
    /// the condemned list for the next tenure.
    pub fn gc_drain_remote(&self, within: Duration) -> Result<()> {
        let started = Instant::now();
        let mut co = loop {
            match self.inner.coord.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let left = within.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        return Err(Error::Busy {
                            what: "the coordinator is held: the remote results are not drained",
                        });
                    }
                    std::thread::sleep(HOT_YIELD.min(left));
                }
            }
        };
        if self.inner.is_failed() || self.inner.closing.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        self.inner.with_collector(&mut co, |c, v| c.drain_remote(v))
    }

    pub(crate) fn stop_threads(&self) {
        if let Some((stop, handles)) = lock(&self.bg).take() {
            *lock(&stop.0) = true;
            stop.1.notify_all();
            for h in handles {
                let _ = h.join();
            }
        }
        self.inner.pool.shutdown();
    }
}

/// The daemon's way to the collector (the control socket's `Gc` and
/// `GcStatus`, the space ladder's compact step); see the `gc` module.
impl GcControl for Engine {
    /// Blocks until the pass ends (it waits out the grace) or, for a dry run,
    /// until the mark is done. Never call it from a queue thread.
    fn run_pass(&self, dry_run: bool) -> Result<GcPassSummary> {
        self.inner.run_pass(dry_run)
    }

    /// Blocks for the urgent pass. Never call it from a queue thread.
    fn run_urgent(&self, want_bytes: u64) -> Result<u64> {
        self.inner.run_urgent(want_bytes)
    }

    fn status(&self) -> GcStatusSnapshot {
        lock(&self.inner.gc_status).clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

impl BlockEngine for Engine {
    fn size_bytes(&self) -> u64 {
        self.inner.size()
    }

    fn queue_handler(&self, cfg: &QueueConfig) -> Result<Box<dyn QueueHandler>> {
        let lanes = self.inner.journal.lanes();
        if cfg.nr_queues != lanes || cfg.queue.0 >= lanes {
            return Err(Error::invalid(
                "queue number does not match the journal lanes",
            ));
        }
        let idx = usize::from(cfg.queue.0);
        if lock(&self.inner.queues)
            .get(idx)
            .is_some_and(Option::is_some)
        {
            return Err(Error::invalid("a handler for this queue exists"));
        }
        let wake = WakeFd::new()?;
        let lane = self
            .inner
            .journal
            .open_lane(LaneId(cfg.queue.0), wake.clone())?;
        let shared = Arc::new(QueueShared::new(cfg.queue, wake));
        if let Some(slot) = lock(&self.inner.queues).get_mut(idx) {
            *slot = Some(Arc::clone(&shared));
        }
        let max_buf = cfg.max_io_buf_bytes.min(self.inner.cfg.max_io_buf_bytes);
        Ok(Box::new(Queue::new(
            Arc::clone(&self.inner),
            shared,
            lane,
            max_buf,
        )))
    }

    fn grow(&self, new_size_bytes: u64) -> Result<()> {
        let cs = u64::from(self.inner.cfg.chunk_size);
        let cur = self.inner.size();
        if new_size_bytes < cur {
            return Err(Error::Unsupported { what: "shrink" });
        }
        if !new_size_bytes.is_multiple_of(cs) {
            return Err(Error::invalid("size is not a multiple of the chunk size"));
        }
        if new_size_bytes == cur {
            return Ok(());
        }
        {
            let mut co = self.inner.lock_coord();
            match self
                .inner
                .commit(&mut co, true, Some(new_size_bytes), false)?
            {
                CommitOutcome::Committed { .. } | CommitOutcome::Idle => {}
                // The new size is part of a FULL, which a fenced or claiming
                // volume does not cut.
                CommitOutcome::Fenced => return Err(Error::ReadOnly),
                CommitOutcome::Claiming => {
                    return Err(Error::Busy {
                        what: "the attach is not confirmed",
                    })
                }
                CommitOutcome::Held => {
                    return Err(Error::Busy {
                        what: "a control hold keeps cuts out",
                    })
                }
            }
        }
        let hook = lock(&self.inner.resize_hook).clone();
        match hook {
            Some(h) => h.resized(new_size_bytes),
            None => Ok(()),
        }
    }

    fn set_on_resize(&self, hook: Arc<dyn ResizeHook>) {
        *lock(&self.inner.resize_hook) = Some(hook);
    }

    /// Also ends GC on this engine for good (see `Inner::closing`): a
    /// requested pass waiting between its steps wakes and ends `Closed`, and
    /// no collector call starts after the final commit.
    fn quiesce(&self) -> Result<()> {
        self.begin_gc_close();
        let mut co = self.inner.lock_coord();
        match self.inner.commit(&mut co, false, None, false)? {
            CommitOutcome::Committed { .. } | CommitOutcome::Idle => {}
            // No final FULL: the journal tail stays local and is replayed at
            // the next open. The caller of a detach with a backend has
            // `detach_async`, which says so in its outcome.
            CommitOutcome::Fenced | CommitOutcome::Claiming => {
                tracing::warn!("quiesce cut no final commit: the lease does not allow a cut");
            }
            CommitOutcome::Held => {
                tracing::warn!("quiesce cut no final commit: a control hold keeps cuts out");
            }
        }
        Ok(())
    }

    fn stats(&self) -> EngineStats {
        let mut s = self.inner.stats.snapshot();
        s.dirty_leaves = self.inner.map.dirty_leaf_count();
        s
    }
}

/// The distinct segments `each` visits, and the most ids held at once. The set
/// grows with the number of segments, never with the number of entries.
fn distinct_segments(
    each: impl FnOnce(&mut dyn FnMut(&lunix_iface::index::IndexedChunk)) -> Result<()>,
) -> Result<(std::collections::BTreeSet<lunix_format::SegId>, usize)> {
    let mut set = std::collections::BTreeSet::new();
    let mut peak = 0usize;
    each(&mut |e| {
        set.insert(e.hint.seg);
        peak = peak.max(set.len());
    })?;
    Ok((set, peak))
}

#[cfg(test)]
mod distinct_tests {
    use super::distinct_segments;
    use lunix_format::{ChunkId, Hint, ObjId};
    use lunix_iface::index::IndexedChunk;

    /// One million entries over three segments: three ids, and never more than
    /// three held at once.
    #[test]
    fn a_million_entries_over_three_segments_hold_three_ids() {
        let segs: Vec<ObjId> = (1..=3)
            .map(|c| ObjId::new(1, c).expect("segment id"))
            .collect();
        let (set, peak) = distinct_segments(|f| {
            for i in 0..1_000_000u32 {
                let mut id = [0u8; 32];
                id[..4].copy_from_slice(&i.to_be_bytes());
                let seg = segs[usize::try_from(i % 3).expect("small")];
                f(&IndexedChunk {
                    id: ChunkId(id),
                    hint: Hint {
                        seg,
                        off: 0,
                        clen: 1,
                    },
                    condemned: false,
                });
            }
            Ok(())
        })
        .expect("collect");
        assert_eq!(set.len(), 3, "the three segments");
        assert_eq!(peak, 3, "never more than one id per segment held");
    }
}
