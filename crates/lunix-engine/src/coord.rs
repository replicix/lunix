//! The cut and commit coordinator: the local FULL commit protocol C1-C10
//! (plan M11 step 5, DESIGN §8.1-§8.2, ADR-9).
//!
//! Durable order: C3 (the destager seals every segment before its map
//! transaction commits) and C5 (map pack sealed) before C6 (the commit
//! object, the durability point of the cut), C6 before the rollback floor
//! (C7) and before any journal reclaim (C9). C4 fixes `new_segments` and
//! trues up the ledger. A failure before C6 leaves the previous commit as
//! the tip; what C3/C5 wrote is an orphan of the open-time sweep.
//!
//! With a backend (plan 02 M8): the commit observer is told of the FULL after
//! the cut's journal charge was released and before C7 (`engine.c6.after_observe`),
//! under the coordinator mutex. C7 raises no rollback floor when the
//! authority epoch is not 0 (FZ6): the publisher's P5 does. No cut starts in
//! `Fenced` or `Claiming` (`CommitOutcome`).
//!
//! **Lock order** (the one place it is written; `control.rs`, `detach.rs` and
//! `lunix-space` point here): the coordinator mutex; then the publisher's
//! short `pins` and `core` mutexes (no I/O under them); then the commit store
//! (`put` in a control call); then the space gate's ledger mutex; then the
//! pressure source's atomics (the publisher's view) and the engine's atomics.
//! Never the reverse: the publisher takes neither the coordinator nor the
//! gate, and a source never calls the gate. Two rules callers can break: no
//! `ControlCommits` call and no drop of a `ControlHold` while a publisher
//! lock is held (the drop takes the coordinator); and `detach_async` keeps the
//! coordinator across the lease release on purpose, so the release link must
//! not call back into the engine.
//!
//! Failure handling: a destage failure leaves the map untouched and is
//! classified ([`Retry`]): `MapFull` classes cut smaller, `Later` and
//! `AfterSpace` fail this attempt (the next trigger retries), `Never` and
//! `Stop` stop the engine's commits (writes fail, reads continue). Compaction
//! re-hints run right after a successful destage, in their own transaction
//! (a failed destage leaves the map at the tip, so GC can still run); a
//! failure there keeps them for the next cut; their output segments are named
//! by this cut's FULL all the same (N10: naming an existing sealed segment is always
//! safe, and `persist` may then cover their relocations). A failure after the
//! destage committed its transaction (C5, C6) stops further commits in this
//! process (the in-memory map is ahead of the durable state) until the
//! volume is reopened.
//!
//! The index (N13): the entries of every segment a durable commit names are
//! persisted before another FULL is written. A failed `persist` at C8 (or of
//! the catch-up at open) leaves the commit durable and marks the index
//! unpersisted; the next cut retries it first and fails, writing nothing,
//! while it still fails, so the FULL that names those segments cannot leave
//! the retained window before their entries are in a run.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::{Commit, CommitKind, CommonHeader, Full};
use lunix_format::local::{CheckpointSlot, RollbackFloor};
use lunix_format::segment::FooterBody;
use lunix_format::{CommitSeq, Epoch, Hint, SegId, TimeMs, WriteSeq};
use lunix_iface::chain::expected_chain_floor;
use lunix_iface::clock::Clock;
use lunix_iface::gc::{Collector, DeadSince, GcProgress, GcState, GcView, Moved};
use lunix_iface::journal::WriteSeqRange;
use lunix_iface::map::{entry_hint, ChunkNo};
use lunix_iface::overlay::OverlayCut;
use lunix_iface::space::SpaceKind;
use lunix_iface::store::{ExtentLocation, SealedSegment, SegmentInfo, SegmentStore, SegmentWriter};
use lunix_iface::sync::{AuthorityState, CommitPublished, FenceState};
use lunix_iface::{Error, ErrorKind, Result};

use crate::config::CondemnOnCut;
use crate::destage::{DestageCtx, Retry};
use crate::engine::{lock, CommitOutcome, Inner};
use crate::recover::Recovered;
use crate::stats::add;

/// The shortest time between two cuts made for pending compaction moves
/// alone (`wanted`).
const MOVES_CUT_GAP: Duration = Duration::from_secs(1);

/// After a cut, a busy collector steps for up to the cut's time divided by
/// this (`gc_share`): a quarter of the coordinator.
const GC_SHARE_DIVISOR: u32 = 3;

/// The longest share after one cut (`gc_share`): a long cut does not hold the
/// coordinator (the ladder, `grow`, the window turn, ring-parked writes) for
/// a third of its time.
const GC_SHARE_MAX: Duration = Duration::from_secs(1);

/// Steps in a row without the clock moving that end a share (`gc_share`).
const GC_SHARE_STALLS: u32 = 8;

/// Steps of a share while writes wait for the journal ring (milestone
/// jstall): the collector gets this much after each cut, never nothing.
pub(crate) const GC_YIELD_STEPS: u32 = 1;

/// Who raises the rollback floor (plan 02 M8, FZ6, G3).
///
/// Derived from the authority's epoch, read where it is used, never
/// configured: a volume with no backend (epoch 0) raises it at C7 and at
/// recovery step 7 as in phase 1; a volume with a backend (epoch above 0)
/// never raises it from the engine, because a floor above the newest commit
/// the bucket holds would make the host's own restart a `Rollback`. There
/// the publisher raises it at P5 (the commit it just confirmed) and the
/// attach raises it at its own steps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FloorMode {
    /// The floor follows the local tip (phase 1).
    AtCommit,
    /// The floor follows the published tip, raised by the publisher.
    AtPublication,
}

impl FloorMode {
    /// The mode `authority` puts the volume in right now.
    pub(crate) fn of(authority: &dyn AuthorityState) -> Self {
        if authority.epoch() == Epoch(0) {
            Self::AtCommit
        } else {
            Self::AtPublication
        }
    }
}

/// The newest commit of the local chain, whatever its kind: what the next
/// commit links to. It is the newest FULL's commit until an EPOCH or CONFIG
/// commit is installed above it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChainTip {
    /// Its `commit_seq`.
    pub(crate) seq: CommitSeq,
    /// BLAKE3 of its stored bytes (the next `parent_hash`).
    pub(crate) hash: [u8; 32],
    /// Its epoch (the next commit's epoch may not be lower).
    pub(crate) epoch: Epoch,
    /// Its `created_at` (the writer clamp of the next commit, D17).
    pub(crate) created_at: TimeMs,
}

/// The coordinator's state, under the engine's coordinator mutex.
pub(crate) struct Coord {
    /// The newest FULL: the map root, the cut and the size the engine runs
    /// on. Not the newest commit once a control commit sits above it
    /// (`chain_tip`).
    pub(crate) tip: Full,
    /// The newest commit of any kind.
    pub(crate) chain_tip: ChainTip,
    /// The retained commits of every kind, `chain_floor ..= chain_tip`,
    /// authenticated.
    pub(crate) retained: Vec<Commit>,
    /// The newest CONFIG at or below the chain tip (S-5): GC keeps that commit
    /// object whatever `chain_floor` says, and finds no CONFIG by opening
    /// commits itself.
    pub(crate) newest_config: Option<CommitSeq>,
    /// The control hold in force (`HoldGuard::id`): no cut starts while it is
    /// set. The mutex is not kept for the hold's life (D1); this is.
    pub(crate) hold: Option<u64>,
    /// The id the next hold takes.
    pub(crate) next_hold: u64,
    /// The hold the open took (`EngineConfig::start_held`) and
    /// `Engine::take_initial_hold` has not yet handed out.
    pub(crate) initial_hold_pending: bool,
    /// M-1: the rollback floor above the local chain tip. While set, only
    /// `adopt` is accepted and no cut starts, hold or not.
    pub(crate) behind: Option<RollbackFloor>,
    /// The slot and `object_hash` of the control commit `seal` last returned
    /// (the instance remembers one: only the tip plus 1 can be sealed).
    pub(crate) sealed: Option<(CommitSeq, [u8; 32])>,
    /// Monotonic time of the last commit (the `T` trigger).
    pub(crate) last_commit_at: Duration,
    /// Compaction moves to apply at the next cut's C3.
    pub(crate) moved: Vec<Moved>,
    /// Output segments of re-hints already applied to the in-memory map and
    /// not yet named by a durable commit (M17 rule 4).
    pub(crate) pending_named: Vec<SegId>,
    /// The last background commit error, logged once per change.
    pub(crate) last_error: Option<String>,
    pub(crate) collector: Option<Box<dyn Collector>>,
    /// When a tick first saw the volume dirty since the last commit (`T`
    /// counts from there, so an idle period does not fire it at once).
    pub(crate) dirty_since: Option<Duration>,
    /// The highest segment a durable commit names (for `persist`).
    pub(crate) upto_seg: Option<SegId>,
    /// A `persist` failed (at C8 or of the catch-up at open): the next cut
    /// retries it before anything else and fails while it fails (N13).
    pub(crate) index_unpersisted: bool,
    /// When the last urgent pass ended (a commit that failed for space, or
    /// the space ladder's compact step): `space_short` waits
    /// `space_backoff` after it.
    pub(crate) last_space_urgent: Option<Duration>,
    /// The pause between two urgent passes run because commits fail for
    /// space: back to the minimum after a successful commit or a pass that
    /// freed bytes, at most the floor grace after one that condemned, else
    /// doubling to a maximum.
    pub(crate) space_backoff: Duration,
    /// The last `apply_moved` left moves (for want of room under the map's
    /// dirty-leaf cap) or failed: moves alone then trigger a cut only once
    /// per commit interval (each such cut walks the tip's leaves).
    pub(crate) moves_deferred: bool,
    /// The collector asked for a cut (`GcProgress::cut_wanted`): a FULL below
    /// the tip must name a compaction output before its source can go.
    pub(crate) gc_cut: bool,
    /// The last GC step error, logged once per change.
    pub(crate) gc_error: Option<String>,
    /// The last error of `apply_moved`, logged once per change.
    pub(crate) rehint_error: Option<String>,
    /// The journal bytes and durations of the last committed cuts: the drain
    /// rate behind the bound of the next one (ADR-33).
    pub(crate) drain: crate::cut::DrainHistory,
    /// When the last committed cut ended (the interval of the next).
    pub(crate) prev_cut_end: Option<Duration>,
    /// The journal bytes the cut in flight released at C9.
    pub(crate) cut_bytes: u64,
    /// `clock.monotonic()` when the cut in flight finished C9 (the GC step of
    /// C10 is not part of the cut's time).
    pub(crate) cut_end: Duration,
    /// The last error of `reclaim_covered`, logged once per change.
    pub(crate) reclaim_error: Option<String>,
    /// The ring pace: writes are admitted at the drain rate while the ring is
    /// nearly full (milestone jstall).
    pub(crate) ring_pacer: crate::cut::RingPacer,
    /// The store bytes the cut in flight settled (segments, map packs and the
    /// commit), noted at C9 with `cut_bytes` (P1'); `None` for a cut that
    /// wrote no segment (holes only), which says nothing about the factor.
    pub(crate) cut_store_bytes: Option<u64>,
    /// The store factor the space gate paces by (P1').
    pub(crate) store_factor: crate::cut::StoreFactor,
    /// `A_hat` when the cut in flight began.
    pub(crate) cut_pred_milli: u64,
    /// What the space gate was last told (`SpaceGate::set_store_pace`): a
    /// repeat is not sent.
    pub(crate) store_pace_sent: Option<(u64, u64)>,
    /// `Journal::last_issued` read right after a detach latched the write
    /// path: every data `write_seq` is at or below it. A number above it is a
    /// mark of the journal's own (no data), so the final cut covers the
    /// journal when it reaches this one (R-1).
    pub(crate) latched_seq: Option<u64>,
}

impl Coord {
    /// Takes what a collector call handed over: its moves for the next cut,
    /// and its request for a cut (`GcProgress::cut_wanted`).
    pub(crate) fn absorb(&mut self, p: GcProgress) {
        self.moved.extend(p.moved);
        self.gc_cut |= p.cut_wanted;
    }

    pub(crate) fn new(
        rec: &Recovered,
        collector: Option<Box<dyn Collector>>,
        now: Duration,
        held: bool,
    ) -> Self {
        Self {
            tip: rec.tip.clone(),
            chain_tip: rec.chain_tip,
            retained: rec.retained.clone(),
            newest_config: rec.newest_config,
            hold: held.then_some(1),
            next_hold: u64::from(held),
            initial_hold_pending: held,
            behind: rec.behind,
            sealed: None,
            last_commit_at: now,
            moved: Vec::new(),
            pending_named: Vec::new(),
            last_error: None,
            dirty_since: None,
            collector,
            upto_seg: rec.upto_seg,
            index_unpersisted: rec.index_unpersisted,
            last_space_urgent: None,
            space_backoff: crate::gc::SPACE_URGENT_MIN,
            moves_deferred: false,
            gc_cut: false,
            gc_error: None,
            rehint_error: None,
            drain: crate::cut::DrainHistory::default(),
            prev_cut_end: None,
            cut_bytes: 0,
            cut_end: Duration::ZERO,
            reclaim_error: None,
            ring_pacer: crate::cut::RingPacer::default(),
            cut_store_bytes: None,
            store_factor: crate::cut::StoreFactor::default(),
            cut_pred_milli: 0,
            store_pace_sent: None,
            latched_seq: None,
        }
    }
}

/// The running cut as the ring deadline sees it: its life signs count from
/// `begin` until the guard drops, whatever way the cut ends.
struct CutRunning<'a>(&'a Inner);

impl<'a> CutRunning<'a> {
    fn begin(inner: &'a Inner) -> Self {
        inner.full.cut_begin(inner.clock.monotonic());
        Self(inner)
    }
}

impl Drop for CutRunning<'_> {
    fn drop(&mut self) {
        self.0.full.cut_end();
    }
}

/// The segment store as a cut sees it: every append and seal stamps the
/// cut's sign of life.
struct SealStamp<'a> {
    inner: &'a dyn SegmentStore,
    alive: Arc<AtomicU64>,
    clock: Arc<dyn Clock>,
}

fn stamp(alive: &AtomicU64, clock: &dyn Clock) {
    let ms = u64::try_from(clock.monotonic().as_millis()).unwrap_or(u64::MAX);
    alive.fetch_max(ms.saturating_add(1), Ordering::Relaxed);
}

struct StampedWriter {
    inner: Box<dyn SegmentWriter>,
    alive: Arc<AtomicU64>,
    clock: Arc<dyn Clock>,
}

impl SegmentWriter for StampedWriter {
    fn id(&self) -> SegId {
        self.inner.id()
    }
    fn append_extent(
        &mut self,
        chunk_id: &lunix_format::ChunkId,
        dict_id: Option<u32>,
        extent: &[u8],
    ) -> Result<Hint> {
        let h = self.inner.append_extent(chunk_id, dict_id, extent);
        stamp(&self.alive, &*self.clock);
        h
    }
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn is_full(&self) -> bool {
        self.inner.is_full()
    }
    fn seal(self: Box<Self>, writes: Option<WriteSeqRange>) -> Result<SealedSegment> {
        let Self {
            inner,
            alive,
            clock,
        } = *self;
        let r = inner.seal(writes);
        stamp(&alive, &*clock);
        r
    }
}

impl SegmentStore for SealStamp<'_> {
    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.inner.read_extent_cached(hint, out)
    }
    fn reject_extent(&self, hint: &Hint) {
        self.inner.reject_extent(hint);
    }
    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        self.inner.list_local()
    }
    fn has_remote_tier(&self) -> bool {
        self.inner.has_remote_tier()
    }
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        let inner = self.inner.open_segment()?;
        Ok(Box::new(StampedWriter {
            inner,
            alive: Arc::clone(&self.alive),
            clock: Arc::clone(&self.clock),
        }))
    }
    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.inner.read_extent(hint, out)
    }
    fn locate(&self, hint: &Hint) -> Result<ExtentLocation> {
        self.inner.locate(hint)
    }
    fn footer(&self, seg: SegId) -> Result<FooterBody> {
        self.inner.footer(seg)
    }
    fn list(&self) -> Result<Vec<SegmentInfo>> {
        self.inner.list()
    }
    fn size(&self, seg: SegId) -> Result<Option<u64>> {
        self.inner.size(seg)
    }
    fn delete(&self, seg: SegId) -> Result<u64> {
        self.inner.delete(seg)
    }
}

/// The ledger bounds held for one cut (the accounting walk-through of
/// `lunix_iface::space`, steps 2-5).
#[derive(Default)]
struct Acct {
    /// Charged to `Segments` ahead of C4 (0 if the headroom was short).
    seg_bound: u64,
    /// Still held in `Headroom` for C5, C6 and C8.
    head_left: u64,
}

const NODE_BOUND: u64 = 66 << 10;

/// Why one cut attempt failed.
enum CutFail {
    /// The cut does not fit the map's dirty-leaf cap: try a smaller one.
    Smaller(Error),
    /// The authority's epoch is below the parent commit's: the format says an
    /// epoch never decreases (a swapped authority would break it). Nothing
    /// was written.
    EpochRegressed {
        /// The authority's epoch.
        authority: Epoch,
        /// The parent commit's epoch.
        parent: Epoch,
    },
    /// The authority's epoch is above the chain tip's: no EPOCH commit of it
    /// is below this cut (S-3). Only an EPOCH raises the epoch of the chain;
    /// a FULL of epoch `e` on a chain whose tip is below `e` breaks it for
    /// good, and the publisher would send it. Nothing was written.
    EpochAhead {
        /// The authority's epoch.
        authority: Epoch,
        /// The chain tip's epoch.
        chain_tip: Epoch,
    },
    /// Anything else.
    Other(Error),
}

impl From<Error> for CutFail {
    fn from(e: Error) -> Self {
        Self::Other(e)
    }
}

impl Inner {
    fn reserve_bounds(&self, cut: &OverlayCut) -> Acct {
        let n = cut.chunks.len() as u64;
        let ovh = u64::from(self.extents.mode().extent_ovh());
        let cs = u64::from(self.cfg.chunk_size);
        let seg_bound = n.saturating_mul(cs + ovh + 64).saturating_add(64 << 10);
        // Leaves touched, each with its path to the root (one path per leaf
        // at worst), each node at most a full node extent.
        let fanout = u64::from(self.cfg.map_fanout.max(2));
        let leaves: HashSet<u64> = cut.chunks.iter().map(|c| c.chunk / fanout).collect();
        let mut depth = 1u64;
        let mut span = fanout;
        while span < self.map.chunk_count() {
            span = span.saturating_mul(fanout);
            depth += 1;
        }
        let map_bound = (leaves.len() as u64)
            .saturating_mul(depth)
            .saturating_add(2)
            .saturating_mul(NODE_BOUND + ovh);
        let head = map_bound + (64 << 10) + n.saturating_mul(64) + (4 << 10);
        let mut acct = Acct::default();
        if self
            .space
            .reserve_headroom(SpaceKind::Segments, seg_bound)
            .is_ok()
        {
            acct.seg_bound = seg_bound;
        }
        if self
            .space
            .reserve_headroom(SpaceKind::Headroom, head)
            .is_ok()
        {
            acct.head_left = head;
        }
        if acct.seg_bound == 0 || acct.head_left == 0 {
            tracing::warn!("commit headroom is short; charging actual sizes after the fact");
        }
        acct
    }

    /// Moves up to `bound` of the held headroom to `kind` as `actual` bytes.
    fn settle(&self, acct: &mut Acct, kind: SpaceKind, bound: u64, actual: u64) {
        let from = bound.min(acct.head_left);
        acct.head_left -= from;
        if let Err(e) = self.space.transfer(SpaceKind::Headroom, kind, from, actual) {
            tracing::warn!(error = %e, "ledger transfer failed");
        }
    }

    fn abandon(&self, acct: Acct) {
        if acct.seg_bound > 0 {
            self.space.release(SpaceKind::Segments, acct.seg_bound);
        }
        if acct.head_left > 0 {
            self.space.release(SpaceKind::Headroom, acct.head_left);
        }
    }

    /// Acts on a classified destage failure (the map is untouched).
    fn destage_failed(&self, cut: &OverlayCut, f: crate::destage::DestageFailure) -> CutFail {
        match f.retry {
            Retry::AfterMapSeal | Retry::CutTooLarge => CutFail::Smaller(f.error),
            Retry::Later | Retry::AfterSpace => CutFail::Other(f.error),
            Retry::Never | Retry::Stop => {
                let cb = self.cfg.chunk_blocks();
                let lbas = f.chunk.map(|c| (c * cb, (c + 1) * cb));
                tracing::error!(
                    error = %f.error,
                    retry = ?f.retry,
                    chunk = ?f.chunk,
                    lba_range = ?lbas,
                    cut = %cut.cut_seq,
                    "destage cannot complete this cut: no more commits in this process; writes fail, reads continue"
                );
                self.failed.store(true, Ordering::Release);
                self.signal_queues();
                CutFail::Other(f.error)
            }
        }
    }

    fn fatal(&self, step: &str, e: &Error) {
        if !self.points.is_dead() {
            tracing::error!(step, error = %e, "commit failed after the map changed: no more commits in this process");
        }
        self.failed.store(true, Ordering::Release);
        self.signal_queues();
    }

    /// The trigger check (plan M11 step 5): `T`, `B`, journal fill, a full
    /// ring, pending `moved` records. An idle volume cuts nothing.
    pub(crate) fn tick(&self) -> Result<CommitOutcome> {
        // ADR-32 T4: the collector's pressure follows the gate's state.
        self.update_pressure();
        let mut co = crate::engine::lock(&self.coord);
        self.update_ring_pace(&mut co);
        let wanted = self.wanted(&mut co);
        self.reclaim_covered(&mut co);
        // ADR-32 T2: a full volume cuts its discards and turns the window.
        let space_cut = self.space_cut(&co);
        if wanted || space_cut.is_some() {
            let cut_started = self.clock.monotonic();
            let res = self.commit(&mut co, space_cut == Some(true), None, true);
            self.after_space_cut(&co, space_cut, &res);
            // A commit that failed before it changed the map (no space for
            // the cut above all, an index run still unpersisted, writes in
            // flight) still lets the collector work: a volume that cannot
            // commit must still free what its condemned objects hold (M17.B
            // stack review S-2, M12c review S-3). So does a commit that had
            // nothing to cut after all (`Idle`, e.g. a cut held below a
            // poisoned write; M12c merge review M-3). One rule: `gc_step`
            // runs when the map is the tip's and does nothing otherwise; a
            // committed cut stepped it at C10 already. After a failure in
            // `retry_persist` the collector runs while index entries of named
            // segments are in memory only (N13): safe, since the tip's names
            // never count for `named_high` and a FULL is written only after
            // the persist before it succeeded (M17.B stack re-review M-6).
            let committed = matches!(res, Ok(CommitOutcome::Committed { .. }));
            if !committed && !self.is_failed() {
                self.gc_step(&mut co);
            } else if committed {
                self.gc_share(&mut co, cut_started);
            }
            res
        } else {
            // An idle volume still steps the collector (M17.A review minor
            // 4): a pass waiting in its grace finishes without a cut. Its
            // moves (or a cut it asks for) make the next tick cut.
            if !self.is_failed() {
                self.gc_step(&mut co);
            }
            Ok(CommitOutcome::Idle)
        }
    }

    /// Frees the ring files that hold only records at or below the tip's cut
    /// while a write is parked for the ring. They are there when a process
    /// died between C6 and C9 (the FULL was durable, the reclaim not done),
    /// and recovery replays nothing of them: no write is dirty, `wanted` sees
    /// no trigger and no commit would reclaim them, so a lane left full of
    /// such records would park its writes until they fail. The tip is durable
    /// (C6), so everything at or below its `cut_seq` may go (DESIGN §8.2).
    fn reclaim_covered(&self, co: &mut Coord) {
        if self.is_failed()
            || !(self.journal_full.load(Ordering::Acquire)
                || self.cuts.ring_waiters.load(Ordering::Relaxed) > 0)
        {
            return;
        }
        match self
            .journal
            .tail_after(co.tip.cut_seq)
            .and_then(|t| self.journal.reclaim(&t))
        {
            Ok(r) if r.files > 0 => {
                co.reclaim_error = None;
                self.note_freed_files();
                tracing::debug!(
                    files = r.files,
                    cut = co.tip.cut_seq.0,
                    "ring files below the tip's cut reclaimed for a parked write"
                );
                self.signal_queues();
            }
            Ok(_) => co.reclaim_error = None,
            Err(e) => {
                let msg = e.to_string();
                if co.reclaim_error.as_deref() != Some(msg.as_str()) {
                    tracing::warn!(error = %msg, "journal reclaim below the tip failed; retried at the next tick");
                    co.reclaim_error = Some(msg);
                }
            }
        }
    }

    /// The background thread's tick: logs a failure once per distinct error
    /// instead of every period.
    pub(crate) fn background_tick(&self) {
        let res = self.tick();
        // A commit is followed at once while the ring stays above the fill
        // trigger (`coordinator_wait`); anything else, an error above all,
        // waits the period.
        self.back_to_back.store(
            matches!(res, Ok(CommitOutcome::Committed { .. })),
            Ordering::Release,
        );
        let mut co = crate::engine::lock(&self.coord);
        match res {
            Ok(_) => co.last_error = None,
            Err(e) => {
                let msg = e.to_string();
                if co.last_error.as_deref() != Some(msg.as_str()) {
                    tracing::warn!(error = %msg, "background commit failed; retrying at the next trigger");
                    co.last_error = Some(msg);
                }
            }
        }
    }

    fn wanted(&self, co: &mut Coord) -> bool {
        // A detach latched the write path: it owns every cut from here (a
        // mark the journal writes later is no data, and a tick that cut it
        // would move the chain tip under the detach's last look, R-1).
        if self.write_latched() {
            return false;
        }
        if !co.pending_named.is_empty() || co.index_unpersisted || co.gc_cut {
            return true;
        }
        let now = self.clock.monotonic();
        // Under writes (new writes since the tip) while a pass is still
        // compacting (`gc_busy`), pending moves cut at most once per
        // `MOVES_CUT_GAP`: with outputs sealed back to back a cut per tick
        // would leave the coordinator to the cuts, and each FULL leaves a
        // commit object and packs to collect (milestone gcrate). Otherwise,
        // an idle volume above all, they cut at once, as before.
        let since = now.saturating_sub(co.last_commit_at);
        let writing = self.journal.last_issued() > co.tip.cut_seq;
        let paced = !writing
            || !self.gc_busy.load(Ordering::Acquire)
            || since >= MOVES_CUT_GAP.min(self.cfg.commit_interval);
        if !co.moved.is_empty()
            && paced
            && (!co.moves_deferred || since >= self.cfg.commit_interval)
        {
            return true;
        }
        let dirty = self.journal.last_issued() > co.tip.cut_seq;
        if !dirty {
            co.dirty_since = None;
            return false;
        }
        let since = *co.dirty_since.get_or_insert(now.max(co.last_commit_at));
        let elapsed = now.saturating_sub(since);
        elapsed >= self.cfg.commit_interval
            || self.overlay.dirty_bytes() >= self.cfg.dirty_bytes
            || self.journal.fill().ratio() > self.cfg.journal_fill_trigger
            || self.journal_full.load(Ordering::Acquire)
            || self.cuts.ring_waiters.load(Ordering::Relaxed) > 0
    }

    /// Cuts at the current `write_seq` and commits (C1-C10). `force`
    /// commits even when nothing changed; `new_size` grows the volume.
    /// `bounded` cuts a prefix bounded by journal bytes (`bound_cut_bytes`)
    /// instead of everything written so far. A commit that fails for space, at
    /// any step (the destage, the index run's retry), runs GC's urgent pass
    /// (`space_short`).
    pub(crate) fn commit(
        &self,
        co: &mut Coord,
        force: bool,
        new_size: Option<u64>,
        bounded: bool,
    ) -> Result<CommitOutcome> {
        let res = self.commit_once(co, force, new_size, bounded);
        // The cut is over, committed or not (a failed one never reached C9):
        // nothing is in flight.
        self.update_store_pace(co, 0);
        self.full.note_commit(&res, self.clock.monotonic());
        match &res {
            Err(e) if e.kind() == ErrorKind::NoSpace => self.space_short(co),
            Err(_) => {}
            Ok(_) => co.space_backoff = crate::gc::SPACE_URGENT_MIN,
        }
        res
    }

    fn commit_once(
        &self,
        co: &mut Coord,
        force: bool,
        new_size: Option<u64>,
        bounded: bool,
    ) -> Result<CommitOutcome> {
        if self.is_failed() {
            return Err(crate::engine::stopped());
        }
        // A control hold keeps cuts out (the slot after the tip belongs to the
        // control commit being sealed), and so does an open behind the
        // rollback floor, which only `adopt` can move (M-1). Judged before the
        // lease: `Held` says why nothing was cut, whatever the fence is.
        if co.hold.is_some() || co.behind.is_some() {
            return Ok(CommitOutcome::Held);
        }
        // No cut in `Fenced` (the journal keeps what it has) and none in
        // `Claiming`, hold or not: a FULL of this epoch needs an EPOCH of it
        // below, and the reconcile that writes it has not finished (M-3).
        // `Fencing` keeps cutting: local FULLs only, the publisher's gate waits.
        match self.authority.fence() {
            FenceState::Fenced => return Ok(CommitOutcome::Fenced),
            FenceState::Claiming => return Ok(CommitOutcome::Claiming),
            FenceState::Live | FenceState::Fencing { .. } => {}
        }
        // N13: no new FULL while index entries of named segments are only
        // in memory.
        self.retry_persist(co)?;
        let prev = co.tip.cut_seq.0;
        let size = new_size.unwrap_or(co.tip.size).max(co.tip.size);
        // C1: pick c and wait for the in-flight writes at or below it.
        let mut c = self.journal.last_issued().0;
        let poisoned = self.poisoned_at.load(Ordering::Acquire);
        if poisoned != u64::MAX {
            c = c.min(poisoned.saturating_sub(1));
        }
        c = c.max(prev);
        let idle = co.moved.is_empty() && co.pending_named.is_empty() && !co.gc_cut;
        if c == prev && !force && idle && size == co.tip.size {
            return Ok(CommitOutcome::Idle);
        }
        self.wait_inflight(c)?;
        // A write that failed during the wait left a hole at its number: the
        // cut stays below it (it would claim a prefix it does not hold).
        let poisoned = self.poisoned_at.load(Ordering::Acquire);
        if poisoned != u64::MAX {
            c = c.min(poisoned.saturating_sub(1)).max(prev);
        }
        if bounded {
            c = self.bound_cut_bytes(co, prev, c);
        }
        c = self.bound_cut(prev, c);
        point!(self.points, "engine.c1.waited");
        let cut_started = self.clock.monotonic();
        // P1': `A_hat` is kept to be compared with what the cut settles.
        co.cut_pred_milli = co.store_factor.a_hat();
        // A cut too big for the map's dirty-leaf cap is retried smaller:
        // any c' in (prev, c] is a cut too.
        let _running = CutRunning::begin(self);
        loop {
            match self.cut_and_commit(co, c, size) {
                Err(CutFail::Smaller(e)) => {
                    if c <= prev + 1 || self.is_failed() {
                        return Err(e);
                    }
                    // The cut that failed holds nothing now.
                    self.update_store_pace(co, 0);
                    c = prev + (c - prev) / 2;
                    tracing::info!(cut = c, "map dirty-leaf cap reached: cutting smaller");
                }
                Err(CutFail::EpochRegressed { authority, parent }) => {
                    if self
                        .epoch_alarm
                        .swap(authority.0.saturating_add(1), Ordering::AcqRel)
                        != authority.0.saturating_add(1)
                    {
                        tracing::error!(
                            authority = authority.0,
                            parent = parent.0,
                            "the authority's epoch is below the chain's: no commit is cut"
                        );
                    }
                    return Err(Error::Refused {
                        why: "authority epoch is below the parent commit's",
                    });
                }
                Err(CutFail::EpochAhead {
                    authority,
                    chain_tip,
                }) => {
                    if self
                        .epoch_alarm
                        .swap(authority.0.saturating_add(1), Ordering::AcqRel)
                        != authority.0.saturating_add(1)
                    {
                        tracing::error!(
                            authority = authority.0,
                            chain_tip = chain_tip.0,
                            "the authority's epoch is above the chain's: no EPOCH commit below the cut, none is cut"
                        );
                    }
                    return Err(Error::Refused {
                        why: "authority epoch is above the chain tip's: no EPOCH commit of it",
                    });
                }
                Err(CutFail::Other(e)) => return Err(e),
                Ok(o) => {
                    if matches!(o, CommitOutcome::Committed { .. }) {
                        self.note_cut(co, cut_started);
                    }
                    return Ok(o);
                }
            }
        }
    }

    /// ADR-33: lowers `c` to a cut of at most `cut_target` times the drain
    /// rate of the last cuts in journal bytes (the charge lists), at most half
    /// the ring (in record bytes, see below), at least one ring file of bytes
    /// and at least what lets reclaim free a ring file of the fullest lane
    /// (`Journal::cut_freeing_file`; the floor wins over the half ring, so
    /// every commit under pressure frees something). With no history the rate
    /// bounds nothing. Every `c'` in `(prev, c]` with all writes `<= c` in the
    /// overlay is a prefix cut, as `bound_cut` relies on. Under a light load
    /// the writes since the last cut are fewer than the bound and `c` stays.
    fn bound_cut_bytes(&self, co: &Coord, prev: u64, c: u64) -> u64 {
        if c <= prev + 1 {
            return c;
        }
        let fill = self.journal.fill();
        // The ceiling is half the ring, in the units of the charges: a ring
        // file holds fewer record bytes than its length (batch padding, file
        // headers), so half the ring's bytes is scaled by what the charged
        // records occupy of the files in use.
        let held = self.journal_charged.load(Ordering::Acquire);
        let scale = |bytes: u64| {
            if fill.used_bytes == 0 {
                bytes
            } else {
                let n = u128::from(held.min(fill.used_bytes));
                u64::try_from(u128::from(bytes) * n / u128::from(fill.used_bytes))
                    .unwrap_or(u64::MAX)
            }
        };
        let half = scale(fill.capacity_bytes / 2);
        // The rate bounds the cut, the half ring caps it, and one ring file
        // (in the same record-byte units) is the least: a fixed commit cost at or above `cut_target`
        // cannot shrink the cuts below it. With no history (the first cut
        // after an attach) the budget is that one file, not the half ring: a
        // restart over a full ring must not start with a 30 s cut that parks
        // every write behind it (milestone jstall; T6 section 1.1).
        let one_file = self
            .cfg
            .cut_min_bytes
            .unwrap_or_else(|| scale(fill.file_bytes));
        let budget = co
            .drain
            .budget(self.cfg.cut_target)
            .map_or(one_file, |b| b.min(half))
            .max(one_file);
        let floor = self
            .journal
            .cut_freeing_file()
            .map_or(0, |w| w.0)
            .clamp(prev + 1, c);
        let bounded = self.jcharges.cut_for(budget, floor, c).clamp(prev + 1, c);
        if bounded < c {
            tracing::debug!(
                cut = c,
                bounded,
                budget,
                floor,
                "cut bounded by journal bytes"
            );
        }
        bounded
    }

    /// Notes a committed cut: its journal bytes and duration feed the next
    /// bound and the status.
    fn note_cut(&self, co: &mut Coord, started: Duration) {
        let took = co.cut_end.saturating_sub(started);
        // A cut without journal bytes (a forced FULL, GC moves) says nothing
        // about the drain rate.
        if co.cut_bytes > 0 {
            let since = co.prev_cut_end.map(|e| co.cut_end.saturating_sub(e));
            co.drain.push(co.cut_bytes, took, since);
        }
        co.prev_cut_end = Some(co.cut_end);
        let c = &self.cuts;
        c.last_cut_bytes.store(co.cut_bytes, Ordering::Relaxed);
        if co.cut_bytes > 0 {
            c.cuts.fetch_add(1, Ordering::Relaxed);
            c.cut_bytes_sum.fetch_add(co.cut_bytes, Ordering::Relaxed);
            c.cut_ns_sum.fetch_add(
                u64::try_from(took.as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        c.last_cut_ms.store(
            u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        // The new drain rate reaches the gate at once, not at the next tick.
        self.update_ring_pace(co);
    }

    /// Feeds the space gate the ring pace (milestone jstall, ADR-32): while
    /// the journal ring is nearly full, or a write waited for it a moment ago,
    /// writes are admitted at the drain rate of the last cuts, so a write sees
    /// a short smooth wait in the band instead of a stop of two cuts. Without
    /// a drain history there is no rate and no pace. The gate keeps its own
    /// rules (the delay cap, the FUA bypass).
    fn update_ring_pace(&self, co: &mut Coord) {
        let fill = self.journal.fill();
        // A write waits for the ring now (`journal_full` is not asked: it
        // stays up until the next C9, whoever waits).
        let waiting = self.cuts.ring_waiters.load(Ordering::Relaxed) > 0;
        // The sustained drain (bytes over the time from cut end to cut end),
        // not the speed of the cuts: the gaps between them are in it.
        let rate = co.drain.sustained_rate().map(|r| r.max(1));
        let want = co
            .ring_pacer
            .observe(fill.ratio(), waiting, rate, self.clock.monotonic());
        let w = want.unwrap_or(0);
        if self.cuts.ring_pace_rate.swap(w, Ordering::Relaxed) != w {
            self.space.set_ring_pace(want);
        }
    }

    /// Tells the space gate the store factor and the journal bytes of the cut
    /// in flight (P1'; `0` between cuts), only when the gate paces by store
    /// bytes, and not again what it was told last. The gate derives the
    /// journal bytes not yet cut from its own ledger less `in_flight`, so
    /// nothing needs pushing between cuts; the factor moves at C9 and the
    /// cut in flight is announced once its segment bound is reserved.
    fn update_store_pace(&self, co: &mut Coord, in_flight: u64) {
        if !self.space.store_pace_enabled() {
            return;
        }
        let want = (co.store_factor.a_hat(), in_flight);
        if co.store_pace_sent != Some(want) {
            co.store_pace_sent = Some(want);
            self.space.set_store_pace(want.0, want.1);
        }
    }

    /// Notes a measured cut for the store factor: its journal bytes against
    /// the store bytes it settled, and the factor it was predicted with
    /// against what it measured (the status, a log line).
    fn note_store_factor(&self, co: &mut Coord) {
        let Some(store) = co.cut_store_bytes else {
            return;
        };
        if let Some(real) = co.store_factor.push(co.cut_bytes, store) {
            self.cuts
                .store_pred_milli
                .store(co.cut_pred_milli, Ordering::Relaxed);
            self.cuts.store_real_milli.store(real, Ordering::Relaxed);
            tracing::info!(
                journal_bytes = co.cut_bytes,
                store_bytes = store,
                a_pred_milli = co.cut_pred_milli,
                a_real_milli = real,
                a_hat_milli = co.store_factor.a_hat(),
                "store factor of the cut"
            );
        }
    }

    /// Lowers `c` so that the cut dirties at most `max_leaves_per_cut` map
    /// leaves (`chunk / map_fanout`): the chunks in `cut(c')` are those with
    /// a version `<= c'`, so taking chunks in the order of their oldest
    /// visible write, `c'` stops just before the first chunk whose leaf
    /// would exceed the cap. Best effort (a superseded older version can add
    /// a chunk); a `MapFull` that still happens cuts smaller again. Any
    /// `c' > prev` with every write `<= c` in the overlay is a cut. The probe
    /// is a second MVCC view, taken only when the overlay holds more blocks
    /// than the cap could possibly need.
    fn bound_cut(&self, prev: u64, c: u64) -> u64 {
        let cap = self.cfg.max_leaves_per_cut.max(1);
        if c <= prev || self.overlay.dirty_bytes() / 4096 <= cap {
            return c;
        }
        let fanout = u64::from(self.cfg.map_fanout.max(2));
        let probe = self.overlay.cut(WriteSeq(c));
        let mut firsts: Vec<(u64, u64)> = probe
            .chunks
            .iter()
            .map(|ch| {
                let first = ch.pieces.iter().map(|p| p.write_seq.0).min().unwrap_or(c);
                (first, ch.chunk / fanout)
            })
            .collect();
        firsts.sort_unstable();
        let mut leaves = HashSet::new();
        for (first, leaf) in firsts {
            leaves.insert(leaf);
            if leaves.len() as u64 > cap {
                let bounded = first.saturating_sub(1).clamp(prev + 1, c);
                tracing::debug!(cut = c, bounded, "cut bounded by max_leaves_per_cut");
                return bounded;
            }
        }
        c
    }

    /// The `chain_floor` of the FULL about to be written at `commit_seq`: the
    /// older of the last `retain_last` FULLs (this one counts), with EPOCH and
    /// CONFIG commits in between not counted, never below the newest FULL's
    /// floor. The rule is `lunix_iface::chain::expected_chain_floor`, which
    /// fsck applies to what is stored.
    fn chain_floor_for(&self, co: &Coord, commit_seq: CommitSeq) -> Result<CommitSeq> {
        let history = co
            .retained
            .iter()
            .rev()
            .map(|c| (c.common().commit_seq, c.kind()));
        let kinds = std::iter::once((commit_seq, CommitKind::Full)).chain(history);
        let expected = expected_chain_floor(kinds, self.cfg.retain_last).ok_or(Error::Invalid {
            why: "the history of a FULL holds no FULL",
        })?;
        Ok(expected.max(co.tip.chain_floor))
    }

    fn cut_and_commit(
        &self,
        co: &mut Coord,
        c: u64,
        size: u64,
    ) -> std::result::Result<CommitOutcome, CutFail> {
        let prev = co.tip.cut_seq.0;
        let cs = u64::from(self.cfg.chunk_size);
        // The epoch of this cut, read once under the coordinator mutex (the
        // authority changes only under a control hold, never mid-cut). Judged
        // before anything is written.
        let epoch = self.authority.epoch();
        if epoch < co.chain_tip.epoch {
            return Err(CutFail::EpochRegressed {
                authority: epoch,
                parent: co.chain_tip.epoch,
            });
        }
        // S-3: a FULL of epoch `e` has an EPOCH of `e` below it. The fence
        // state keeps cuts out of `Claiming` (M-3); this is the belt for an
        // authority that reports `Live` above the chain (a wiring fault).
        if epoch > co.chain_tip.epoch {
            return Err(CutFail::EpochAhead {
                authority: epoch,
                chain_tip: co.chain_tip.epoch,
            });
        }
        // C2: the MVCC cut and the ledger bounds.
        let cut = self.overlay.cut(WriteSeq(c));
        let mut acct = self.reserve_bounds(&cut);
        // P1': this cut's journal bytes now hold their segment bound (a bound
        // that could not be reserved holds nothing, and the bytes stay in
        // `J`). Every attempt says so, 0 when no bound is held, so a retried
        // cut whose bound fails does not leave the figure of the attempt
        // before it. Announced again at each smaller retry, which comes here too.
        if self.space.store_pace_enabled() {
            let held = if acct.seg_bound != 0 {
                self.jcharges.sum_upto(c)
            } else {
                0
            };
            self.update_store_pace(co, held);
        }
        if let Err(e) = self.points.hit("engine.c2.cut") {
            self.abandon(acct);
            return Err(CutFail::Other(e));
        }
        lunix_iface::crashpoint!("engine.c2.cut");
        // C3: destage; every segment sealed before the map transaction
        // commits, index inserts held back.
        let writes = (c > prev).then(|| WriteSeqRange {
            first: WriteSeq(prev + 1),
            last: WriteSeq(c),
        });
        // The segments the cut appends to and seals are its signs of life:
        // a cut that takes longer than the ring deadline and keeps sealing is
        // not a stuck ring (milestone jstall).
        let stamped = SealStamp {
            inner: &*self.segments,
            alive: self.full.cut_alive_handle(),
            clock: Arc::clone(&self.clock),
        };
        let ctx = DestageCtx {
            journal: &*self.journal,
            map: &*self.cut_map,
            index: &*self.index,
            segments: &stamped,
            codec: &*self.extents,
            reader: &*self.reader,
            space: &*self.space,
            chunk_size: self.cfg.chunk_size,
            id_len: self.cfg.id_len,
            writes,
        };
        let outcome = match self.destager.destage(&cut, &ctx) {
            Ok(o) => o,
            Err(f) => {
                // Nothing reached the map; the destager removed its segments.
                self.abandon(acct);
                return Err(self.destage_failed(&cut, f));
            }
        };
        let st = &self.stats;
        add(&st.chunks_total, outcome.chunks_total);
        add(&st.chunks_zero, outcome.chunks_zero);
        add(&st.dedup_hits, outcome.dedup_hits);
        add(&st.stored_ulen, outcome.stored_ulen);
        add(&st.stored_clen, outcome.stored_clen);
        add(&st.cold_rmw, outcome.cold_rmw);
        add(&st.extent_auth_failures, outcome.extent_auth_failures);
        for (a, v) in st.stage_ns.iter().zip(outcome.stage_ns) {
            add(a, v);
        }
        add(&self.cuts.seals, outcome.seals);
        self.cuts
            .seal_in_flight_max
            .fetch_max(outcome.seal_in_flight_max, Ordering::Relaxed);
        add(&self.cuts.seal_busy_ns, outcome.seal_busy_ns);
        add(&self.cuts.seal_wait_ns, outcome.seal_wait_ns);
        add(&self.cuts.seal_stall_ns, outcome.seal_stall_ns);
        add(&self.cuts.map_ns_sum, outcome.map_ns);
        add(&self.cuts.chunks_sum, outcome.chunks_total);
        let index_inserts = outcome.index_inserts;
        let segments = outcome.segments;
        // C4 true-up of the ledger, as soon as the destager has returned: the
        // segments are sealed, so their real sizes replace the uncompressed
        // bound (it over-counts by about the compression ratio) before the
        // re-hints and the other steps below, not after them.
        let seg_actual: u64 = segments.iter().map(|s| s.size_bytes).sum();
        if let Err(e) = self.space.transfer(
            SpaceKind::Segments,
            SpaceKind::Segments,
            acct.seg_bound,
            seg_actual,
        ) {
            tracing::warn!(error = %e, "ledger transfer failed");
        }
        acct.seg_bound = 0;
        // C3, second: compaction re-hints, in their own transaction, only
        // after the destage succeeded (M12c review B-1): a destage that fails
        // (for space, typically) then leaves the map at the tip, so GC (the
        // urgent pass that frees the space) can still run. A re-hint is
        // conditional on the old hint, so a chunk this cut rewrote keeps its
        // new entry. A failure keeps them for the next cut (nothing was
        // applied); a later failure of this cut leaves them applied in
        // memory, pointing at sealed segments, still to be named
        // (`pending_named`).
        match self.apply_moved(co) {
            Ok(()) => co.rehint_error = None,
            Err(e) => {
                // Whatever failed (the leaf walk, the transaction), the moves
                // wait: retried once per commit interval, not at every tick
                // (M12c merge review M-2); logged once per distinct error.
                co.moves_deferred = true;
                let msg = e.to_string();
                if co.rehint_error.as_deref() != Some(msg.as_str()) {
                    tracing::warn!(error = %msg, "compaction re-hints deferred to a later cut; their outputs are named by this cut");
                    co.rehint_error = Some(msg);
                }
            }
        }
        self.full.cut_alive(self.clock.monotonic());
        self.points
            .hit("engine.c3.destaged")
            .map_err(CutFail::Other)?;
        lunix_iface::crashpoint!("engine.c3.destaged");
        // C4: the segments are sealed (footer, trailer, fdatasync, rename, dir
        // fsync) by the destager before its map transaction committed, so no
        // map entry ever names an unsealed segment; here `new_segments` is
        // fixed and the ledger trued up.
        let mut new_segments: Vec<SegId> = segments.iter().map(|s| s.seg).collect();
        // Compaction output is named by the first cut after its seal (M17
        // rule 4, N10): the outputs of re-hints applied now or earlier
        // (`pending_named`) and of those deferred by a failed `apply_moved`
        // (still in `moved`). Naming an existing sealed segment is always
        // safe; a deferred output is named again by the cut that applies it.
        let outputs = co
            .pending_named
            .iter()
            .copied()
            .chain(co.moved.iter().map(|m| m.new.seg));
        new_segments.extend(outputs);
        // The commit format wants the ids strictly ascending; an output is
        // older than this cut's own segments.
        new_segments.sort_unstable();
        new_segments.dedup();
        self.points.hit("engine.c4.named").map_err(CutFail::Other)?;
        lunix_iface::crashpoint!("engine.c4.named");
        // C5: grow the map now (a failed destage above leaves it at the
        // committed size; this cut holds no chunk past the old size, because
        // the new size is published only after C6), then seal it into a pack.
        if size > co.tip.size {
            if let Err(e) = self.map.grow(size / cs) {
                self.fatal("c5 grow", &e);
                return Err(CutFail::Other(e));
            }
        }
        let map_bound = acct.head_left.saturating_sub((64 << 10) + (4 << 10));
        let (root, map_packs) = match self.seal_map() {
            Ok(v) => v,
            Err(e) => {
                self.fatal("c5", &e);
                return Err(e.into());
            }
        };
        let map_actual: u64 = map_packs.iter().map(|(_, b)| *b).sum();
        self.settle(&mut acct, SpaceKind::Map, map_bound, map_actual);
        let map_packs: Vec<_> = map_packs.into_iter().map(|(p, _)| p).collect();
        self.full.cut_alive(self.clock.monotonic());
        point!(self.points, "engine.c5.map_sealed");
        // C6: the FULL commit, the durability point of the cut.
        // The next commit follows the chain tip, which a control commit may
        // have moved above the newest FULL.
        let commit_seq = co.chain_tip.seq.next().map_err(Error::from)?;
        let chain_floor = self.chain_floor_for(co, commit_seq)?;
        let (index_packs, index_bytes): (Vec<_>, u64) = match self.index.runs() {
            Ok(r) => {
                let bytes = r.iter().fold(0u64, |a, r| a.saturating_add(r.size_bytes));
                (r.into_iter().map(|r| r.id).collect(), bytes)
            }
            Err(e) => {
                self.fatal("c6 index runs", &e);
                return Err(e.into());
            }
        };
        let full = Full {
            common: CommonHeader {
                kind: CommitKind::Full,
                commit_seq,
                epoch,
                parent_hash: co.chain_tip.hash,
                // D17 writer clamp: never before the parent.
                created_at: TimeMs(self.clock.now().0.max(co.chain_tip.created_at.0)),
            },
            cut_seq: WriteSeq(c),
            size,
            chain_floor,
            map_root: root,
            heat: None,
            map_packs,
            new_segments: new_segments.clone(),
            index_packs,
        };
        let commit = Commit::Full(full.clone());
        let sealed = match self
            .commit_codec
            .seal_commit(&commit)
            .and_then(|s| self.commits.put(commit_seq, &s.bytes).map(|()| s))
        {
            Ok(s) => s,
            Err(e) => {
                self.fatal("c6", &e);
                return Err(e.into());
            }
        };
        self.settle(
            &mut acct,
            SpaceKind::Commits,
            64 << 10,
            sealed.bytes.len() as u64,
        );
        co.chain_tip = ChainTip {
            seq: commit_seq,
            hash: sealed.hash,
            epoch,
            created_at: full.common.created_at,
        };
        co.tip = full;
        if let Some(refs) = &self.refs {
            lock(refs).seal_cut(commit_seq, self.clock.monotonic());
        }
        self.full.note_cut(prev, c);
        self.publish_tip(co);
        co.retained.push(commit);
        co.retained.retain(|r| r.common().commit_seq >= chain_floor);
        co.last_commit_at = self.clock.monotonic();
        co.dirty_since = None;
        if let Some(&m) = new_segments.iter().max() {
            co.upto_seg = Some(co.upto_seg.map_or(m, |u| u.max(m)));
        }
        co.pending_named.clear();
        co.gc_cut = false;
        self.size.store(size, Ordering::Release);
        self.durable_cut.store(c, Ordering::Release);
        add(&self.stats.commits, 1);
        self.full.cut_alive(self.clock.monotonic());
        point!(self.points, "engine.c6.committed");
        // The cut is durable: its journal records no longer count, whichever
        // ring files the reclaim at C9 recycles (the ledger equals what a
        // restart would charge, ADR-32 review M4). The store bytes of the cut
        // are charged already (C4, C5, C6), so from here on they are counted
        // once, not with the records they came from.
        // Hole-only cuts (no segment) say nothing of the factor. Not counted:
        // the index run of C8 and what superseded map packs free.
        let store_bytes = (!segments.is_empty()).then(|| {
            seg_actual
                .saturating_add(map_actual)
                .saturating_add(u64::try_from(sealed.bytes.len()).unwrap_or(u64::MAX))
        });
        let mut charge = None;
        if !self.legacy_release() {
            charge = Some(self.release_journal_charge(co, c, store_bytes));
        }
        // The observer (plan 02 M8, D4): after the journal charge of the cut
        // went to `covered_bytes` (the figure it carries needs it), before C7.
        // It enqueues and returns; the commit is durable, so it cannot fail it.
        let info = CommitPublished {
            commit_seq,
            cut_seq: WriteSeq(c),
            epoch,
            created_at: co.tip.common.created_at,
            new_segments: co.tip.new_segments.clone(),
            map_packs: co.tip.map_packs.clone(),
            index_runs: co.tip.index_packs.clone(),
            commit_bytes: u64::try_from(sealed.bytes.len()).unwrap_or(u64::MAX),
            // An estimate for the status only: the sealed sizes of this cut's
            // segments and map packs and the index runs the commit names.
            object_bytes: seg_actual
                .saturating_add(map_actual)
                .saturating_add(index_bytes),
            bytes_admitted: self.covered_bytes.load(Ordering::Acquire),
        };
        self.observer.committed(&info);
        self.note_created(commit_seq, info.created_at);
        point!(self.points, "engine.c6.after_observe");
        // C7: the checkpoint hint, then the rollback floor (D19: only after
        // C6 is durable, so the floor never exceeds the durable tip).
        let tail = self.journal.tail_after(WriteSeq(c));
        let slot = CheckpointSlot {
            slot_seq: 0,
            volume_uuid: self.dir.uuid(),
            last_commit_seq: commit_seq.0,
            id_high: self.dir.ids().high_water(),
            lane_tail_ordinals: tail
                .as_ref()
                .map(|t| t.lane_ordinals.clone())
                .unwrap_or_default(),
            stats: {
                let mut s = self.stats.snapshot();
                s.dirty_leaves = self.map.dirty_leaf_count();
                s.to_slots()
            },
        };
        if tail.is_ok() {
            if let Err(e) = self.checkpoint.store(&slot) {
                tracing::warn!(error = %e, "checkpoint hint not written");
            }
        }
        point!(self.points, "engine.c7.checkpoint");
        // FZ6: with a backend the floor is the publisher's (P5), never the
        // local tip's; the point is still passed so the protocol has one shape.
        if FloorMode::of(&*self.authority) == FloorMode::AtCommit {
            if let Err(e) = self.floor.raise(&RollbackFloor {
                max_commit_seq: commit_seq,
                tip_hash: sealed.hash,
            }) {
                tracing::warn!(error = %e, "rollback floor not raised (it stays lower, which is safe)");
            }
        }
        point!(self.points, "engine.c7.floor");
        // C8: index entries for the sealed segments, then their run (named
        // by the next FULL, D3).
        let mut failed_inserts = 0u64;
        let mut first_error = None;
        for (id, hint) in index_inserts {
            if let Err(e) = self.index.insert(id, hint) {
                failed_inserts += 1;
                first_error.get_or_insert(e);
            }
        }
        if let Some(e) = first_error {
            tracing::warn!(error = %e, failed_inserts, "index inserts failed: those chunks miss dedup until a rebuild");
        }
        // Every segment this FULL names gets its entries into a run before
        // the next FULL (N13); the catch-up at open persisted its own. A
        // failure keeps this commit (it is durable) and blocks the next cut
        // until a retry succeeds.
        if !new_segments.is_empty() || co.index_unpersisted {
            if let Some(upto) = co.upto_seg {
                match self.index.persist(upto) {
                    Ok(_) => co.index_unpersisted = false,
                    Err(e) => {
                        tracing::error!(error = %e, commit = commit_seq.0, "index run not persisted: no further commit until a retry succeeds");
                        co.index_unpersisted = true;
                    }
                }
            }
        }
        self.true_up_index(Some(&mut acct));
        self.full.cut_alive(self.clock.monotonic());
        point!(self.points, "engine.c8.index");
        // C9: reclaim the journal below the cut, release the overlay.
        // The ring files are the journal's to recycle; the charge of the
        // records went at C6 (`release_journal_charge`), which woke the
        // writers parked on the ledger before the ring is reclaimed. One of
        // them can find the ring still full, give its charge back and set
        // `journal_full`; the flag is cleared here, before the reclaim, and
        // `signal_queues` below runs every queue again, so such a write is
        // re-judged against the reclaimed ring. A write that parks again
        // while the reclaim goes on (it wakes lane by lane) keeps the flag.
        self.journal_full.store(false, Ordering::Release);
        match &tail {
            Ok(t) => {
                if let Err(e) = self.journal.reclaim(t) {
                    tracing::warn!(error = %e, "journal reclaim failed; retried at the next cut");
                }
            }
            Err(e) => tracing::warn!(error = %e, "journal tail unknown; nothing reclaimed"),
        }
        // The files the reclaim freed, by lane, are the ring's progress (a
        // failed reclaim may have freed some of them); the cut is alive.
        self.note_freed_files();
        // Test-only legacy order: the release at C9, after the reclaim.
        let (released, left) =
            charge.unwrap_or_else(|| self.release_journal_charge(co, c, store_bytes));
        // The lanes' backlog is the ring's progress: it follows the reclaim.
        if released > 0 {
            self.note_lane_backlog(&left);
        }
        self.overlay.release(&cut);
        self.abandon(acct);
        co.cut_end = self.clock.monotonic();
        point!(self.points, "engine.c9.reclaimed");
        self.signal_queues();
        // C10: one budgeted GC step, only between cuts with the map at the tip.
        self.gc_step(co);
        Ok(CommitOutcome::Committed {
            commit_seq,
            cut_seq: WriteSeq(c),
        })
    }

    /// Tests only: the journal charge is released at C9 (the order before
    /// milestone gcfu), the negative control of the ledger invariant.
    fn legacy_release(&self) -> bool {
        #[cfg(feature = "testsupport")]
        {
            self.cfg.legacy_journal_release_at_c9
        }
        #[cfg(not(feature = "testsupport"))]
        {
            false
        }
    }

    /// Releases the journal charge of every record at or below the cut `c`
    /// (ADR-32 review M4: the ledger then equals what a restart charges) and
    /// notes the cut's drain figures. Called once per cut, at C6 once the
    /// commit is durable. Returns the bytes released and the lanes that still
    /// hold records above the cut.
    fn release_journal_charge(
        &self,
        co: &mut Coord,
        c: u64,
        store_bytes: Option<u64>,
    ) -> (u64, Vec<bool>) {
        let held = self.journal_charged.load(Ordering::Acquire);
        let (released, left) = self.jcharges.take_upto(c);
        co.cut_bytes = released;
        co.cut_store_bytes = store_bytes;
        self.note_store_factor(co);
        let give = released.min(held);
        // Covered first, then the charge falls: `admitted_bytes` reads the
        // charge before the cover, so a reader racing this release sees the
        // bytes twice (high), never not at all (M-4: a race errs high).
        self.covered_bytes.fetch_add(give, Ordering::AcqRel);
        self.journal_charged.fetch_sub(give, Ordering::AcqRel);
        // The new factor, and nothing in flight, before the release: the
        // release re-judges the parked requests, and they must read the `J`
        // that holds the new writes and the factor this cut measured.
        self.update_store_pace(co, 0);
        self.space.release(SpaceKind::JournalReserved, give);
        (released, left)
    }

    /// C5. Returns the root and the sealed packs with their sizes.
    fn seal_map(
        &self,
    ) -> Result<(
        lunix_format::commit::MapRoot,
        Vec<(lunix_format::PackId, u64)>,
    )> {
        let mut pack = self.packs.open_pack()?;
        let res = self.map.seal(&mut *pack)?;
        if pack.is_empty() {
            return Ok((res.root, Vec::new()));
        }
        let sealed = pack.seal()?;
        Ok((res.root, vec![(sealed.pack, sealed.size_bytes)]))
    }

    /// Keeps the `Index` charge equal to the bytes of every run file,
    /// against the ledger's own `Index` value: GC releases the bytes of each
    /// run it deletes (iface `space` walk-through step 6), so a private
    /// counter would release them a second time. Growth comes out of the
    /// cut's held headroom when there is one.
    fn true_up_index(&self, acct: Option<&mut Acct>) {
        let runs = match self.index.all_runs() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "index runs not listed; the Index charge is trued up later");
                return;
            }
        };
        // A run being fetched is staged as `<id>.tmp`, which `all_runs` does
        // not list; its reservation is part of the charge (R3).
        let staged = match self.index.staged_bytes() {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(error = %e, "staged index bytes not listed; the Index charge is trued up later");
                return;
            }
        };
        let total: u64 = runs
            .iter()
            .map(|r| r.size_bytes)
            .sum::<u64>()
            .saturating_add(staged);
        let charged = self.space.snapshot().by_kind[SpaceKind::Index.index()];
        match acct {
            Some(acct) if total > charged => {
                let grow = total - charged;
                self.settle(acct, SpaceKind::Index, grow, grow);
            }
            _ if total != charged => {
                if let Err(e) =
                    self.space
                        .transfer(SpaceKind::Index, SpaceKind::Index, charged, total)
                {
                    tracing::warn!(error = %e, "ledger transfer failed");
                }
            }
            _ => {}
        }
    }

    /// Retries a `persist` that failed (N13). While it fails the cut fails
    /// before it writes anything.
    fn retry_persist(&self, co: &mut Coord) -> Result<()> {
        if !co.index_unpersisted {
            return Ok(());
        }
        if let Some(upto) = co.upto_seg {
            if let Err(e) = self.index.persist(upto) {
                tracing::warn!(error = %e, "index run still not persisted: the cut waits for it");
                return Err(e);
            }
        }
        co.index_unpersisted = false;
        self.true_up_index(None);
        tracing::info!("index run persisted on retry");
        Ok(())
    }

    /// C3, second half: compaction's `moved` records become conditional
    /// re-hints (a newer write wins). `Moved` carries no chunk number, so
    /// the chunks are found by walking the tip's leaves for the old hints.
    ///
    /// The re-hints share the map's dirty-leaf cap with this cut's destage:
    /// they go in leaf order, in one transaction of at most
    /// `max_leaves_per_cut` leaves, halved on `MapFull` down to one leaf; the
    /// moves of the leaves left over stay in `moved` for a later cut
    /// (`moves_deferred`). Moves whose chunk was rewritten since are done.
    fn apply_moved(&self, co: &mut Coord) -> Result<()> {
        if co.moved.is_empty() {
            co.moves_deferred = false;
            return Ok(());
        }
        let olds: HashMap<Hint, Hint> = co.moved.iter().map(|m| (m.old, m.new)).collect();
        let mut hits: Vec<(ChunkNo, Hint, Hint)> = Vec::new();
        let root = co.tip.map_root;
        self.map.walk_leaves(&root, &mut |ci, e| {
            let h = entry_hint(e);
            if let Some(&new) = olds.get(&h) {
                hits.push((ci, h, new));
            }
        })?;
        hits.sort_unstable_by_key(|(ci, _, _)| ci.0);
        let fanout = u64::from(self.cfg.map_fanout.max(1));
        let mut leaves: Vec<u64> = hits.iter().map(|(ci, _, _)| ci.0 / fanout).collect();
        leaves.dedup();
        let mut n = leaves
            .len()
            .min(usize::try_from(self.cfg.max_leaves_per_cut.max(1)).unwrap_or(usize::MAX));
        let applied = loop {
            let Some(&last) = leaves.get(n.saturating_sub(1)) else {
                break 0;
            };
            let take = hits.partition_point(|(ci, _, _)| ci.0 / fanout <= last);
            match self.rehint(&hits[..take]) {
                Ok(()) => break take,
                Err(e) if e.kind() == ErrorKind::MapFull && n > 1 => n /= 2,
                Err(e) => {
                    co.moves_deferred = true;
                    return Err(e);
                }
            }
        };
        // Moves of the leaves not applied stay; every other one is done
        // (applied, or its chunk was rewritten: the move is moot).
        let left: HashSet<Hint> = hits[applied..].iter().map(|(_, old, _)| *old).collect();
        let (keep, done): (Vec<Moved>, Vec<Moved>) =
            co.moved.drain(..).partition(|m| left.contains(&m.old));
        co.moved = keep;
        co.moves_deferred = !co.moved.is_empty();
        let mut segs: Vec<SegId> = done.iter().map(|m| m.new.seg).collect();
        segs.sort_unstable();
        segs.dedup();
        for seg in segs {
            if !co.pending_named.contains(&seg) {
                co.pending_named.push(seg);
            }
        }
        if co.moves_deferred {
            tracing::info!(
                left = co.moved.len(),
                "compaction re-hints: the map's dirty-leaf cap left some for a later cut"
            );
        }
        Ok(())
    }

    /// One re-hint transaction; `MapFull` leaves the map untouched.
    fn rehint(&self, hits: &[(ChunkNo, Hint, Hint)]) -> Result<()> {
        if hits.is_empty() {
            return Ok(());
        }
        let mut txn = self.cut_map.begin_update()?;
        for &(ci, old, new) in hits {
            txn.rehint(ci, old, new)?;
        }
        txn.commit().map(|_| ())
    }

    /// After a cut, while a pass has work it can do now (`gc_busy`): more
    /// steps, for up to a third of the time the cut took and at most
    /// [`GC_SHARE_MAX`], so the collector gets about a quarter of the
    /// coordinator under writes that keep it cutting back to back (one step
    /// per cut gave it a few percent, and a 4 GiB working set outran
    /// compaction; milestone gcrate). The next cut waits that long; each step
    /// still ends one unit past its budget, and a clock that does not move
    /// over [`GC_SHARE_STALLS`] steps (a manual one) ends the share.
    fn gc_share(&self, co: &mut Coord, cut_started: Duration) {
        let now = self.clock.monotonic();
        let share = (now.saturating_sub(cut_started) / GC_SHARE_DIVISOR).min(GC_SHARE_MAX);
        let until = now.saturating_add(share);
        let mut last = now;
        let mut stalled = 0u32;
        // While writes wait for the ring the cuts have the device: the share
        // shrinks to one step, so the collector never stops (milestone
        // jstall; space pressure keeps the whole share).
        let mut steps_left = if self.gc_yields_to_ring() {
            GC_YIELD_STEPS
        } else {
            u32::MAX
        };
        while stalled < GC_SHARE_STALLS
            && steps_left > 0
            && self.gc_busy.load(Ordering::Acquire)
            && !self.is_failed()
            && !self.closing.load(Ordering::Acquire)
            && last < until
        {
            steps_left = steps_left.saturating_sub(1);
            self.gc_step(co);
            let t = self.clock.monotonic();
            stalled = if t == last { stalled + 1 } else { 0 };
            last = t;
        }
    }

    /// The reference table's offer for this collector call, made inside
    /// `with_collector` (the map is at the tip, the coordinator mutex is
    /// held, the collector's view is the one it steps with).
    ///
    /// Nothing is offered while a pin exists: a pin names a root the table
    /// does not know, so the segments stay waiting (and an offer made before
    /// the pin existed was judged by the recheck, which has the pin as a
    /// root). Mode `shadow` counts the offer and remembers it for the next
    /// mark's judgement; mode `on` hands it to the collector
    /// ([`Collector::propose_dead`]) and forgets it when the collector
    /// consumed it.
    fn offer(&self, c: &mut dyn Collector, v: &GcView<'_>, skip: &HashSet<SegId>) {
        let Some(refs) = &self.refs else {
            return;
        };
        let tip = v.tip.commit_seq;
        let keep_floor = keep_floor(v);
        let now = self.clock.monotonic();
        let ready = {
            let mut t = lock(refs);
            let ready = t.ready(keep_floor, skip, crate::refs::OFFER_MAX);
            t.note_ready(&ready, now);
            ready
        };
        if ready.is_empty() {
            return;
        }
        let on = self.cfg.gc_condemn_on_cut == CondemnOnCut::On;
        // A busy collector refuses a proposal: do not read the pins for it.
        if on && lock(&self.gc_status).state.is_some() {
            return;
        }
        // The pins file is read at most once a second (the collector reads it
        // again for every offer it takes: a stale "none" is safe, a stale
        // "some" only delays the offer).
        let cached = lock(refs).pins_none(now);
        let none = match cached {
            Some(n) => n,
            None => {
                let n = matches!(v.pins.roots(), Ok(p) if p.is_empty());
                lock(refs).set_pins_none(now, n);
                n
            }
        };
        if !none {
            lock(refs).note_pin_blocked();
            return;
        }
        let segs: Vec<SegId> = ready.iter().map(|r| r.seg).collect();
        self.points.hooks().shadow_offered(tip, &segs);
        if on {
            let dead: Vec<DeadSince> = ready
                .iter()
                .map(|r| DeadSince {
                    seg: r.seg,
                    since: r.since,
                })
                .collect();
            if c.propose_dead(v, &dead) {
                lock(refs).consume(&ready, self.clock.monotonic());
            }
        } else {
            // A proposal is only taken between passes.
            let idle = lock(&self.gc_status).state.is_none();
            lock(refs).shadow_offer(&ready, tip, now, idle);
        }
    }

    fn gc_step(&self, co: &mut Coord) {
        let Some(budget) = self.gc_budget_now() else {
            return;
        };
        // No collector call starts once a quiesce began (the engine is
        // about to be dropped; moves made now would be lost with it).
        if self.closing.load(Ordering::Acquire) {
            self.gc_busy.store(false, Ordering::Release);
            return;
        }
        let read_before = co.collector.as_ref().map(|c| c.stats().compaction_read);
        // A pending re-hint will add an entry to the segments it names:
        // those are never offered.
        let skip: HashSet<SegId> = if self.refs.is_some() {
            co.pending_named
                .iter()
                .copied()
                .chain(co.moved.iter().map(|m| m.new.seg))
                .collect()
        } else {
            HashSet::new()
        };
        match self.with_collector(co, |c, v| {
            self.offer(c, v, &skip);
            c.step(v, budget)
        }) {
            Ok(p) => {
                // Work left that a step can do now: the background thread
                // ticks again soon (`GC_BUSY_PERIOD`). Not while the pass
                // waits out a grace, nor while compaction sits at its rate
                // cap (it read nothing, moved nothing, freed nothing): the
                // same rule as `run_pass`'s pause.
                let read_now = co.collector.as_ref().map(|c| c.stats().compaction_read);
                let capped = p.state == GcState::Compacting
                    && read_now == read_before
                    && p.moved.is_empty()
                    && p.freed == 0;
                let busy = !p.done && !capped && !matches!(p.state, GcState::Idle | GcState::Grace);
                self.gc_busy.store(busy, Ordering::Release);
                co.absorb(p);
                co.gc_error = None;
            }
            // No collector, or the map ahead of the tip (the hook's
            // precondition, M17): nothing to step now.
            // A lazy index (an imported volume still loading): the pass
            // waits until it is whole; not an error to remember.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::Unsupported | ErrorKind::Busy | ErrorKind::IndexLazy
                ) =>
            {
                self.gc_busy.store(false, Ordering::Release);
            }
            // Moves sealed before the failure were taken by `with_collector`
            // (M17.B stack review M-2). Once per distinct error, not at every
            // tick (M-3).
            Err(e) => {
                self.gc_busy.store(false, Ordering::Release);
                let msg = e.to_string();
                if co.gc_error.as_deref() != Some(msg.as_str()) {
                    tracing::warn!(error = %msg, "gc step failed; the pass resumes later");
                    co.gc_error = Some(msg);
                }
            }
        }
    }
}

/// The lowest `chain_floor` of any retained FULL in the view (the tip's own
/// when it retains none): the collector's `keep_floor` rule, which it uses to
/// reject an offer for a cut above it (N-1).
fn keep_floor(v: &GcView<'_>) -> CommitSeq {
    v.retained
        .iter()
        .filter_map(|c| match c {
            Commit::Full(f) => Some(f.chain_floor),
            _ => None,
        })
        .chain(std::iter::once(v.tip.chain_floor))
        .min()
        .unwrap_or(v.tip.chain_floor)
}

#[cfg(test)]
mod seal_stamp_tests {
    use std::sync::Mutex;

    use lunix_iface::clock::ManualClock;

    use super::*;

    /// A store whose cached and full reads, local and full listings answer
    /// differently, and that records the hints it was told to reject: what a
    /// store with a remote tier looks like to the seams.
    #[derive(Default)]
    struct Probe {
        rejected: Mutex<Vec<Hint>>,
    }

    fn seg(n: u64) -> SegId {
        SegId::from_raw(n).expect("a valid id")
    }

    impl SegmentStore for Probe {
        fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
            Err(Error::invalid("the probe stores nothing"))
        }
        fn read_extent(&self, _hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
            out.extend_from_slice(b"full");
            Ok(())
        }
        fn read_extent_cached(&self, _hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
            out.extend_from_slice(b"cached");
            Ok(())
        }
        fn reject_extent(&self, hint: &Hint) {
            self.rejected.lock().expect("probe lock").push(*hint);
        }
        fn locate(&self, _hint: &Hint) -> Result<ExtentLocation> {
            Err(Error::invalid("the probe stores nothing"))
        }
        fn footer(&self, _seg: SegId) -> Result<FooterBody> {
            Err(Error::invalid("the probe stores nothing"))
        }
        fn list(&self) -> Result<Vec<SegmentInfo>> {
            Ok(vec![
                SegmentInfo {
                    seg: seg(1),
                    size_bytes: 10,
                },
                SegmentInfo {
                    seg: seg(2),
                    size_bytes: 20,
                },
            ])
        }
        fn list_local(&self) -> Result<Vec<SegmentInfo>> {
            Ok(vec![SegmentInfo {
                seg: seg(1),
                size_bytes: 10,
            }])
        }
        fn has_remote_tier(&self) -> bool {
            true
        }
        fn size(&self, _seg: SegId) -> Result<Option<u64>> {
            Ok(None)
        }
        fn delete(&self, _seg: SegId) -> Result<u64> {
            Ok(0)
        }
    }

    /// The cache seams reach the store under the cut's wrapper: a wrapper
    /// that fell back to `read_extent` or `list` would read the bucket from
    /// the destage confirm (G26) and over-charge the startup accounting.
    #[test]
    fn seal_stamp_forwards_the_cache_seams() {
        let probe = Probe::default();
        let stamped = SealStamp {
            inner: &probe,
            alive: Arc::new(AtomicU64::new(0)),
            clock: Arc::new(ManualClock::new(TimeMs(0))),
        };
        let hint = Hint {
            seg: seg(1),
            off: 0,
            clen: 8,
        };
        let mut out = Vec::new();
        stamped
            .read_extent_cached(&hint, &mut out)
            .expect("cached read");
        assert_eq!(out, b"cached", "the cached read must not be the full read");
        out.clear();
        // Not the method call syntax: tests/api.rs counts the engine's
        // `.read_extent(` call sites in the sources.
        SegmentStore::read_extent(&stamped, &hint, &mut out).expect("full read");
        assert_eq!(out, b"full");
        assert_eq!(stamped.list().expect("list").len(), 2);
        assert_eq!(
            stamped.list_local().expect("list_local").len(),
            1,
            "the local listing must not be the full one"
        );
        assert!(
            stamped.has_remote_tier(),
            "the stamped store must report the tier of the store it wraps"
        );
        stamped.reject_extent(&hint);
        assert_eq!(*probe.rejected.lock().expect("probe lock"), vec![hint]);
    }
}
