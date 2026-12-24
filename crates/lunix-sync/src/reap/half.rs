//! The wiring of the collector's remote half over the reaper and the tier
//! (run C2, RC1 to RC7). `lunix-gc` talks to ports; this file implements them.
//!
//! | port | here | obligation |
//! |---|---|---|
//! | `Prep` | [`TierPrep`]: `retire_cache` or `retire_pack` before the send, `delete_sent` at the send, `cancel_delete` for an unsent key | RC1, O1 to O5, O9, O16 |
//! | `Sender` | [`ReaperSender`] | RC10 to RC13, RC15 |
//! | `LocalSide` | [`TierLocal`]: `unlink_local`, the two mark clears, `mark_remote`, the scan set | O5 to O7, RC14, S4 |
//! | `Heads` | [`HeadWorker`]: one HEAD thread; a 404 retires the tier's cache first (O12), a 200 re-records the segment there (S3) | K5, RC10 |
//! | `KindReads` | [`KindWorker`]: the commit-kind GETs on one thread, stopping at the first error (M2) | C8, RC10 |
//! | `SourceReads` | [`SourceWorker`]: the ranged reads of compaction from a source only in the bucket, one source at a time (`read_extents_gc`) | design 10, O14, RC10 |
//! | `BucketCommits` | [`CachedCommits`]: the bucket's commits read off the mutex, served from a memo | RC22, M2 |
//! | `AuthorityRead` | [`LeaseView`]: the token, the lease, the window of the last `PublishRoots` read, the scan's `commits` | RC4, RC8, RC9 |
//!
//! [`build_half`] assembles them and **refuses** unless the index dedups at
//! exactly the token's epoch (E-a, RC21, review 47 M3). It never raises the
//! scope: the engine does, at open and at every arm of the switch, before
//! destage runs (M16). The half itself cannot be built without the
//! [`DedupProof`] this check gives.
//!
//! The adapter does not own the [`Reaper`] (the worker would join itself):
//! the wiring keeps it and gives the [`ReaperSender`] a share (RC2). The
//! adapter never calls `clear_delete_mark` or `clear_pack_mark` from `Prep`
//! (RC1); stage C does, through [`TierLocal`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_cache::tier::{TieredPacks, TieredSegments};
use lunix_format::{CommitSeq, Epoch, Hint, ObjId, PackId, SegId};
use lunix_gc::condemned::{ObjectRef, MAX_ENTRIES};
use lunix_gc::remote::commit_store::{BucketCommits, BucketRead, ScannedCommits};
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::gate::Authority as GateAuthority;
use lunix_gc::remote::half::{DedupProof, HalfParts, RemoteGc};
use lunix_gc::remote::packs::ScannedPacks;
use lunix_gc::remote::ports::{
    Asked, AuthorityRead, CommitKinds, HeadAnswer, Heads, KindAnswer, KindReads, LocalSide,
    OwnEpoch, Sender, Settle, Settled, SourceAnswer, SourceReads, SubmitFail, Unsent as GcUnsent,
    WindowFacts,
};
use lunix_gc::remote::queue::key_of;
use lunix_iface::gc::{RemoteKey, RemoteObjects};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, Result};

use super::keys::{classify, Kind};
use super::scan::Scanner;
use super::window::PublishRoots;
use super::{Outcome, Prep, ReapError, ReapPoints, Reaper, SubmitError, Unsent};
use crate::chain::Claimed;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The tier's delete seams (L3), as the adapters call them. The real tier
/// implements it ([`RealTier`]); tests record the calls.
pub trait TierSeams: Send + Sync {
    /// `TieredSegments::retire_cache`: the first half of a delete.
    ///
    /// # Errors
    /// The host error of the sidecar removal or the inventory rewrite.
    fn retire_cache(&self, seg: SegId) -> Result<()>;
    /// `TieredSegments::delete_sent`: `false` means no mark stands.
    fn delete_sent(&self, seg: SegId) -> bool;
    /// `TieredSegments::cancel_delete`: `false` means the mark stays.
    fn cancel_delete(&self, seg: SegId) -> bool;
    /// `TieredPacks::retire_pack`.
    ///
    /// # Errors
    /// The host error of the sidecar removal.
    fn retire_pack(&self, pack: PackId) -> Result<()>;
    /// `TieredSegments::unlink_local`: the bytes freed.
    ///
    /// # Errors
    /// The local store's.
    fn unlink_local(&self, seg: SegId) -> Result<u64>;
    /// `TieredSegments::clear_delete_mark`.
    fn clear_delete_mark(&self, seg: SegId) -> bool;
    /// `TieredPacks::clear_pack_mark`.
    fn clear_pack_mark(&self, pack: PackId) -> bool;
    /// `Inventory::mark_remote` through the tier.
    ///
    /// # Errors
    /// The inventory's.
    fn mark_remote(&self, seg: SegId, size: u64) -> Result<()>;
    /// Reads a source that is not on this disk for compaction: the extents
    /// of `groups` (one ranged request per group, as planned) through
    /// `TieredSegments::read_extents_gc`, the bytes the tier fetched for them,
    /// and the source's footer. Blocking.
    ///
    /// `step` is called after the footer and after each range, so the caller
    /// can tell a slow read from a stuck one.
    fn read_source(&self, seg: SegId, groups: &[Vec<Hint>], step: &dyn Fn()) -> SourceAnswer;
}

/// The real tier.
#[derive(Debug, Clone)]
pub struct RealTier {
    /// The segment tier.
    pub segs: Arc<TieredSegments>,
    /// The pack tier.
    pub packs: Arc<TieredPacks>,
}

impl TierSeams for RealTier {
    fn retire_cache(&self, seg: SegId) -> Result<()> {
        self.segs.retire_cache(seg)
    }
    fn delete_sent(&self, seg: SegId) -> bool {
        self.segs.delete_sent(seg)
    }
    fn cancel_delete(&self, seg: SegId) -> bool {
        self.segs.cancel_delete(seg)
    }
    fn retire_pack(&self, pack: PackId) -> Result<()> {
        self.packs.retire_pack(pack)
    }
    fn unlink_local(&self, seg: SegId) -> Result<u64> {
        self.segs.unlink_local(seg)
    }
    fn clear_delete_mark(&self, seg: SegId) -> bool {
        self.segs.clear_delete_mark(seg)
    }
    fn clear_pack_mark(&self, pack: PackId) -> bool {
        self.packs.clear_pack_mark(pack)
    }
    fn mark_remote(&self, seg: SegId, size: u64) -> Result<()> {
        self.segs
            .inventory()
            .ok_or(Error::Unsupported {
                what: "mark_remote on a tier without a bucket",
            })?
            .mark_remote(seg, size)
    }
    fn read_source(&self, seg: SegId, groups: &[Vec<Hint>], step: &dyn Fn()) -> SourceAnswer {
        use lunix_iface::store::SegmentStore;
        // What the tier counted as fetched over this call: gaps, the
        // whole-object reads it may still choose and the footer included.
        let before = self.segs.stats().remote_bytes;
        // The footer through a `Gc`-class view, so the read is `Gc` end to
        // end (O14).
        let footer = SegmentStore::footer(&self.segs.gc(), seg);
        step();
        let mut results = Vec::new();
        for g in groups {
            results.extend(
                self.segs
                    .read_extents_gc(std::slice::from_ref(g))
                    .into_iter()
                    .map(|r| r.map(|b| b.to_vec())),
            );
            step();
        }
        let fetched = self.segs.stats().remote_bytes.saturating_sub(before);
        SourceAnswer {
            results,
            fetched,
            footer,
        }
    }
}

fn id_of(raw: u64) -> Result<ObjId> {
    ObjId::from_raw(raw).map_err(|_| Error::Invalid {
        why: "a key names an invalid object id",
    })
}

/// The `Prep` of a volume with a remote tier (RC1).
pub struct TierPrep {
    tier: Arc<dyn TierSeams>,
    points: Arc<dyn ReapPoints>,
}

impl std::fmt::Debug for TierPrep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TierPrep").finish_non_exhaustive()
    }
}

impl TierPrep {
    /// A prep over `tier`; `points` is the crash hook (`gc.remote.after_forget`).
    pub fn new(tier: Arc<dyn TierSeams>, points: Arc<dyn ReapPoints>) -> Self {
        Self { tier, points }
    }
}

impl Prep for TierPrep {
    /// A segment: `retire_cache`, then `gc.remote.after_forget` (O15). A pack:
    /// `retire_pack`. Runs, commits and evidence have no cache step.
    fn prepare(&self, key: &RemoteKey) -> Result<()> {
        let Some(p) = classify(key.as_str()) else {
            return Err(Error::Invalid {
                why: "prep of a key that is not a deletable name",
            });
        };
        match p.kind {
            Kind::Segment => {
                self.tier.retire_cache(id_of(p.raw)?)?;
                point!(self.points, "gc.remote.after_forget")
            }
            Kind::Pack => self.tier.retire_pack(id_of(p.raw)?),
            Kind::Run | Kind::Commit | Kind::Evidence => Ok(()),
        }
    }

    /// A segment's tier raises its mark to `Sent`; `false` (no mark) stops the
    /// send. Everything else sends.
    fn sending(&self, key: &RemoteKey) -> bool {
        match classify(key.as_str()) {
            Some(p) if p.kind == Kind::Segment => match id_of(p.raw) {
                Ok(seg) => self.tier.delete_sent(seg),
                Err(_) => false,
            },
            Some(_) => true,
            None => false,
        }
    }

    /// `cancel_delete` for a segment. A `false` answer (a sent mark) keeps
    /// the mark: the adapter never clears it itself (RC1).
    fn cancel(&self, key: &RemoteKey) {
        if let Some(p) = classify(key.as_str()) {
            if p.kind == Kind::Segment {
                if let Ok(seg) = id_of(p.raw) {
                    if !self.tier.cancel_delete(seg) {
                        tracing::debug!(
                            seg = seg.raw(),
                            "gc: a sent delete mark stays (cancel refused)"
                        );
                    }
                }
            }
        }
    }
}

/// The reaper as the collector's [`Sender`].
pub struct ReaperSender {
    reaper: Arc<Reaper>,
}

impl std::fmt::Debug for ReaperSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaperSender").finish_non_exhaustive()
    }
}

impl ReaperSender {
    /// A sender over `reaper`. Nothing under the coordinator mutex waits for
    /// the reaper: `cancel` sets the flag and the key's result is drained
    /// like any other (review 47 M1, S4).
    pub fn new(reaper: Arc<Reaper>) -> Self {
        Self { reaper }
    }
}

fn map_unsent(u: Unsent) -> GcUnsent {
    match u {
        Unsent::Cancelled => GcUnsent::Cancelled,
        Unsent::NotDeletable
        | Unsent::FenceDenied
        | Unsent::EpochChanged
        | Unsent::NotLive
        | Unsent::FenceExpired => GcUnsent::Fence,
        Unsent::PrepFailed => GcUnsent::Prep,
        Unsent::OneCommitPerBatch | Unsent::BatchStopped | Unsent::InFlight => GcUnsent::Busy,
        Unsent::Closed => GcUnsent::Closed,
        Unsent::RollbackFloor => GcUnsent::Floor,
    }
}

impl Sender for ReaperSender {
    fn submit(&self, key: &RemoteKey) -> std::result::Result<(), SubmitFail> {
        self.reaper
            .submit(key.clone())
            .map(|_| ())
            .map_err(|e| match e {
                SubmitError::Closed => SubmitFail::Closed,
                SubmitError::AlreadyQueued | SubmitError::CommitInFlight => SubmitFail::Busy,
                SubmitError::QueueFull => SubmitFail::QueueFull,
                SubmitError::NotDeletable => SubmitFail::NotDeletable,
            })
    }

    fn cancel(&self, key: &RemoteKey) {
        let _ = self.reaper.cancel(key);
    }

    fn settled_elsewhere(&self, key: &RemoteKey) {
        self.reaper.settled_elsewhere(key);
    }

    fn drain(&self) -> Vec<Settled> {
        self.reaper
            .drain_stamped()
            .into_iter()
            .map(|(s, settled_at)| Settled {
                settled_at,
                key: s.key,
                settle: match s.outcome {
                    Outcome::Deleted => Settle::Deleted,
                    Outcome::AlreadyGone => Settle::AlreadyGone,
                    Outcome::Ambiguous => Settle::Ambiguous,
                    Outcome::Unsent(u) => Settle::Unsent(map_unsent(u)),
                },
            })
            .collect()
    }

    fn is_closed(&self) -> bool {
        self.reaper.is_closed()
    }
}

/// Stage C over the tier and the scan.
pub struct TierLocal {
    tier: Arc<dyn TierSeams>,
    scanner: Arc<Scanner>,
}

impl std::fmt::Debug for TierLocal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TierLocal").finish_non_exhaustive()
    }
}

impl TierLocal {
    /// Stage C calls over `tier`; `scanner` loses what is deleted (S4).
    pub fn new(tier: Arc<dyn TierSeams>, scanner: Arc<Scanner>) -> Self {
        Self { tier, scanner }
    }
}

impl LocalSide for TierLocal {
    fn unlink_segment(&self, seg: SegId) -> Result<u64> {
        self.tier.unlink_local(seg)
    }
    fn clear_segment_mark(&self, seg: SegId) -> bool {
        self.tier.clear_delete_mark(seg)
    }
    fn clear_pack_mark(&self, pack: PackId) -> bool {
        self.tier.clear_pack_mark(pack)
    }
    fn forget_scanned(&self, obj: ObjectRef) {
        match key_of(obj) {
            Ok(key) => self.scanner.forget(&key),
            Err(e) => tracing::warn!(error = %e, "gc: a deleted object has no scan key"),
        }
    }
}

/// The worker thread has ended (it panicked): it will never answer.
fn finished(join: &Mutex<Option<JoinHandle<()>>>) -> bool {
    lock(join).as_ref().is_some_and(JoinHandle::is_finished)
}

/// What a failed `try_send` means for the caller (S14).
fn asked_after<T>(e: &TrySendError<T>) -> Asked {
    match e {
        TrySendError::Full(_) => Asked::Full,
        TrySendError::Disconnected(_) => Asked::Closed,
    }
}

#[derive(Default)]
struct HeadState {
    asked: BTreeSet<u64>,
    answers: BTreeMap<u64, HeadAnswer>,
}

/// The `ConfirmGone` HEADs on one thread of their own (RC10).
pub struct HeadWorker {
    tx: Mutex<Option<SyncSender<SegId>>>,
    state: Arc<Mutex<HeadState>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for HeadWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadWorker").finish_non_exhaustive()
    }
}

impl HeadWorker {
    /// Starts the thread. A 404 first retires the tier's cache of the segment
    /// (O12: slab entries and a sidecar can come back after a crash); a
    /// failed retire is `Failed`, never `Absent`.
    ///
    /// # Errors
    /// The thread could not start.
    pub fn start(objs: Arc<dyn RemoteObjects>, tier: Arc<dyn TierSeams>) -> Result<Self> {
        // The condemned list's own bound: the queue is full only when the
        // list is.
        let (tx, rx) = sync_channel::<SegId>(MAX_ENTRIES as usize);
        let state = Arc::new(Mutex::new(HeadState::default()));
        let st = Arc::clone(&state);
        let join = std::thread::Builder::new()
            .name("gc-confirm-gone".into())
            .spawn(move || {
                for seg in rx {
                    let answer = match RemoteKey::new(format!("segments/{:016x}", seg.raw())) {
                        Err(_) => HeadAnswer::Failed,
                        Ok(key) => match objs.head(&key) {
                            Ok(None) => match tier.retire_cache(seg) {
                                Ok(()) => HeadAnswer::Absent,
                                Err(e) => {
                                    tracing::warn!(seg = seg.raw(), error = %e, "gc: the cache of a gone segment was not retired");
                                    HeadAnswer::Failed
                                }
                            },
                            Ok(Some(size)) => match tier.mark_remote(seg, size) {
                                Ok(()) => HeadAnswer::Present,
                                Err(e) => {
                                    tracing::warn!(seg = seg.raw(), error = %e, "gc: a segment still in the bucket was not re-recorded");
                                    HeadAnswer::Failed
                                }
                            },
                            Err(e) => {
                                tracing::warn!(seg = seg.raw(), error = %e, "gc: the HEAD of an unlisted segment failed");
                                HeadAnswer::Failed
                            }
                        },
                    };
                    let mut g = lock(&st);
                    g.asked.remove(&seg.raw());
                    g.answers.insert(seg.raw(), answer);
                }
            })
            .map_err(Error::Io)?;
        Ok(Self {
            tx: Mutex::new(Some(tx)),
            state,
            join: Mutex::new(Some(join)),
        })
    }
}

impl Heads for HeadWorker {
    fn request(&self, seg: SegId) -> Asked {
        // A thread that ended (a panic) never answers what it was asked.
        if finished(&self.join) {
            return Asked::Closed;
        }
        {
            let mut g = lock(&self.state);
            if g.asked.contains(&seg.raw()) || g.answers.contains_key(&seg.raw()) {
                return Asked::Taken;
            }
            g.asked.insert(seg.raw());
        }
        let sent = match lock(&self.tx).as_ref() {
            Some(tx) => tx.try_send(seg),
            None => Err(TrySendError::Disconnected(seg)),
        };
        match sent {
            Ok(()) => Asked::Taken,
            Err(e) => {
                lock(&self.state).asked.remove(&seg.raw());
                asked_after(&e)
            }
        }
    }

    fn take(&self, seg: SegId) -> Option<HeadAnswer> {
        lock(&self.state).answers.remove(&seg.raw())
    }
}

impl Drop for HeadWorker {
    fn drop(&mut self) {
        // Closing the channel ends the loop; the thread is joined.
        lock(&self.tx).take();
        if let Some(j) = lock(&self.join).take() {
            if j.join().is_err() {
                tracing::error!("gc: the confirm-gone thread panicked");
            }
        }
    }
}

/// The owner's authority, the window of the last roots read and the scan.
pub struct LeaseView {
    claimed: Arc<Claimed>,
    auth: Arc<dyn AuthorityState>,
    roots: Arc<PublishRoots>,
    scanner: Arc<Scanner>,
}

impl std::fmt::Debug for LeaseView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseView").finish_non_exhaustive()
    }
}

impl LeaseView {
    /// A view for one tenure. `roots` is the one `PublishRoots` of the tenure
    /// (RC7): its `latest()` is the mark's own read (RC8, RC9).
    pub fn new(
        claimed: Arc<Claimed>,
        auth: Arc<dyn AuthorityState>,
        roots: Arc<PublishRoots>,
        scanner: Arc<Scanner>,
    ) -> Self {
        Self {
            claimed,
            auth,
            roots,
            scanner,
        }
    }
}

impl OwnEpoch for LeaseView {
    fn epoch(&self) -> Epoch {
        self.claimed.token().epoch()
    }
}

impl AuthorityRead for LeaseView {
    fn authority(&self) -> GateAuthority {
        GateAuthority::read(
            Some(self.claimed.token().epoch()),
            self.auth.epoch(),
            self.auth.fence(),
        )
    }

    fn window(&self) -> Option<WindowFacts> {
        let w = self.roots.latest()?.window?;
        Some(WindowFacts {
            authority_tip: w.tip,
            floor: w.floor,
        })
    }

    fn commits_listed(&self) -> bool {
        self.scanner.view().commits.is_some()
    }
}

/// Everything [`build_half`] needs.
pub struct HalfWiring {
    /// The settings in force.
    pub config: RemoteConfig,
    /// The token, the lease, the roots and the scan.
    pub lease: Arc<LeaseView>,
    /// The first id this engine instance could allocate (C4).
    pub open_floor: OpenFloor,
    /// The view's monotonic clock when the token was confirmed.
    pub confirmed_at: Duration,
    /// The reaper, as a sender.
    pub sender: Arc<ReaperSender>,
    /// Stage C over the tier and the scan.
    pub local: Arc<TierLocal>,
    /// The confirm-gone HEADs.
    pub heads: Arc<HeadWorker>,
    /// The commit-kind reads ([`KindWorker`]).
    pub kinds: Arc<KindWorker>,
    /// The ranged reads of compaction ([`SourceWorker`]).
    pub source: Arc<SourceWorker>,
    /// The publisher's repair port (`Publisher::repair_sink`); `None` makes
    /// every repair `Pending`: the entries stay listed.
    pub repair: Option<Arc<dyn lunix_gc::remote::ports::RepairSink>>,
    /// The remote grace floor, from the one shared function of the daemon
    /// (`gc_remote_grace_floor`): the least wait before a repair sends.
    pub repair_floor: Duration,
    /// The grace an upload of a given size asks for, from the daemon
    /// (`gc_remote_upload_floor`) over the client it built.
    pub upload_floor: Arc<dyn Fn(u64) -> Duration + Send + Sync>,
}

/// Builds the remote half. It **checks** that the index dedups at exactly
/// the token's epoch and never raises the scope (E-a, review 44 S1, review 47
/// M3): a volume with a backend that reached `get_for_dedup` below its lease
/// epoch cannot be repaired by a later raise. The engine sets the scope from
/// the lease of this open and at every arm of the switch, before destage
/// runs (M16).
///
/// # Errors
/// [`ReapError::DedupScope`] when the scope is not the token's epoch.
pub fn build_half(
    index: &dyn ChunkIndex,
    w: HalfWiring,
) -> std::result::Result<RemoteGc, ReapError> {
    let epoch = w.lease.epoch();
    let scope = DedupProof::check(index, epoch).map_err(|e| ReapError::DedupScope {
        scope: e.scope,
        epoch: e.epoch,
    })?;
    Ok(RemoteGc::new(HalfParts {
        scope,
        config: w.config,
        auth: w.lease,
        open_floor: w.open_floor,
        confirmed_at: w.confirmed_at,
        sender: w.sender,
        local: w.local,
        heads: w.heads,
        kinds: w.kinds,
        source: w.source,
        repair: w.repair,
        repair_floor: w.repair_floor,
        upload_floor: w.upload_floor,
    }))
}

/// One source, the ticket of its request and the groups to read from it.
type SourceJob = (SegId, u64, Vec<Vec<Hint>>);

/// What the source thread holds: the ticket of each request not answered yet
/// and the answers not taken yet. A request that was forgotten has no ticket,
/// so its answer is dropped when it arrives; at most one source (the
/// compactor asks for one at a time) is ever held.
#[derive(Default)]
struct SourceState {
    next: u64,
    asked: BTreeMap<u64, u64>,
    answers: BTreeMap<u64, SourceAnswer>,
    /// Bytes fetched by reads whose answer was dropped, not yet charged.
    dropped: u64,
}

/// The ranged reads of compaction on one thread of their own (design 10,
/// RC10). One source is read at a time (the compactor asks for the next one
/// only after it took the answer), so the queue holds one request.
pub struct SourceWorker {
    tx: Mutex<Option<SyncSender<SourceJob>>>,
    state: Arc<Mutex<SourceState>>,
    /// Steps the thread finished, ever (see `SourceReads::progress`).
    progress: Arc<AtomicU64>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for SourceWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceWorker").finish_non_exhaustive()
    }
}

impl SourceWorker {
    /// Starts the thread over `tier`.
    ///
    /// # Errors
    /// The thread could not start.
    pub fn start(tier: Arc<dyn TierSeams>) -> Result<Self> {
        let (tx, rx) = sync_channel::<SourceJob>(1);
        let state = Arc::new(Mutex::new(SourceState::default()));
        let st = Arc::clone(&state);
        let progress = Arc::new(AtomicU64::new(0));
        let pr = Arc::clone(&progress);
        let join = std::thread::Builder::new()
            .name("gc-source-reads".into())
            .spawn(move || {
                for (seg, ticket, groups) in rx {
                    // A request forgotten while it waited in the queue is not
                    // read at all.
                    if lock(&st).asked.get(&seg.raw()) != Some(&ticket) {
                        continue;
                    }
                    // The start is progress too: a thread busy with a read that
                    // was forgotten is not stuck.
                    pr.fetch_add(1, Ordering::Relaxed);
                    let answer = tier.read_source(seg, &groups, &|| {
                        pr.fetch_add(1, Ordering::Relaxed);
                    });
                    let mut g = lock(&st);
                    // Forgotten (or replaced) while it ran: dropped, but the
                    // bytes were fetched all the same.
                    if g.asked.get(&seg.raw()) == Some(&ticket) {
                        g.asked.remove(&seg.raw());
                        g.answers.insert(seg.raw(), answer);
                    } else {
                        g.dropped = g.dropped.saturating_add(answer.fetched);
                    }
                }
            })
            .map_err(Error::Io)?;
        Ok(Self {
            tx: Mutex::new(Some(tx)),
            state,
            progress,
            join: Mutex::new(Some(join)),
        })
    }
}

impl SourceReads for SourceWorker {
    fn request(&self, seg: SegId, groups: Vec<Vec<Hint>>) -> Asked {
        if finished(&self.join) {
            return Asked::Closed;
        }
        let ticket = {
            let mut g = lock(&self.state);
            if g.asked.contains_key(&seg.raw()) || g.answers.contains_key(&seg.raw()) {
                return Asked::Taken;
            }
            g.next = g.next.wrapping_add(1);
            let t = g.next;
            g.asked.insert(seg.raw(), t);
            t
        };
        let sent = match lock(&self.tx).as_ref() {
            Some(tx) => tx.try_send((seg, ticket, groups)),
            None => return Asked::Closed,
        };
        match sent {
            Ok(()) => Asked::Taken,
            Err(e) => {
                lock(&self.state).asked.remove(&seg.raw());
                asked_after(&e)
            }
        }
    }

    fn take(&self, seg: SegId) -> Option<SourceAnswer> {
        lock(&self.state).answers.remove(&seg.raw())
    }

    fn forget(&self, seg: SegId) {
        let mut g = lock(&self.state);
        g.asked.remove(&seg.raw());
        if let Some(a) = g.answers.remove(&seg.raw()) {
            g.dropped = g.dropped.saturating_add(a.fetched);
        }
    }

    fn progress(&self) -> u64 {
        self.progress.load(Ordering::Relaxed)
    }

    fn take_dropped(&self) -> u64 {
        std::mem::take(&mut lock(&self.state).dropped)
    }
}

impl Drop for SourceWorker {
    fn drop(&mut self) {
        lock(&self.tx).take();
        if let Some(j) = lock(&self.join).take() {
            if j.join().is_err() {
                tracing::error!("gc: the source-read thread panicked");
            }
        }
    }
}

#[derive(Default)]
struct KindState {
    asked: BTreeSet<u64>,
    answers: BTreeMap<u64, KindAnswer>,
}

/// The commit-kind GETs on one thread of their own (M2, RC10). After the
/// first failed read the requests still queued are dropped, so they can be
/// asked again later: every higher commit waits behind the failure anyway.
pub struct KindWorker {
    tx: Mutex<Option<SyncSender<CommitSeq>>>,
    state: Arc<Mutex<KindState>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for KindWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KindWorker").finish_non_exhaustive()
    }
}

impl KindWorker {
    /// Starts the thread over `kinds` (`BucketKinds`).
    ///
    /// # Errors
    /// The thread could not start.
    pub fn start(kinds: Arc<dyn CommitKinds>) -> Result<Self> {
        let (tx, rx) = sync_channel::<CommitSeq>(MAX_ENTRIES as usize);
        let state = Arc::new(Mutex::new(KindState::default()));
        let st = Arc::clone(&state);
        let join = std::thread::Builder::new()
            .name("gc-commit-kinds".into())
            .spawn(move || {
                for seq in rx.iter() {
                    let answer = match kinds.probe(seq) {
                        Ok(Some(p)) => KindAnswer::Known(p),
                        Ok(None) => KindAnswer::Gone,
                        Err(e) => {
                            tracing::warn!(seq = seq.0, error = %e, "gc: a commit's kind did not read");
                            // Every request still queued is dropped, not
                            // answered: asked again by a later mark.
                            let mut g = lock(&st);
                            for later in rx.try_iter() {
                                g.asked.remove(&later.0);
                            }
                            KindAnswer::Failed
                        }
                    };
                    let mut g = lock(&st);
                    g.asked.remove(&seq.0);
                    g.answers.insert(seq.0, answer);
                }
            })
            .map_err(Error::Io)?;
        Ok(Self {
            tx: Mutex::new(Some(tx)),
            state,
            join: Mutex::new(Some(join)),
        })
    }
}

impl KindReads for KindWorker {
    fn request(&self, seq: CommitSeq) -> Asked {
        if finished(&self.join) {
            return Asked::Closed;
        }
        {
            let mut g = lock(&self.state);
            if g.asked.contains(&seq.0) || g.answers.contains_key(&seq.0) {
                return Asked::Taken;
            }
            g.asked.insert(seq.0);
        }
        let sent = match lock(&self.tx).as_ref() {
            Some(tx) => tx.try_send(seq),
            None => Err(TrySendError::Disconnected(seq)),
        };
        match sent {
            Ok(()) => Asked::Taken,
            Err(e) => {
                lock(&self.state).asked.remove(&seq.0);
                asked_after(&e)
            }
        }
    }

    fn take(&self, seq: CommitSeq) -> Option<KindAnswer> {
        lock(&self.state).answers.remove(&seq.0)
    }

    fn is_closed(&self) -> bool {
        finished(&self.join)
    }
}

impl Drop for KindWorker {
    fn drop(&mut self) {
        lock(&self.tx).take();
        if let Some(j) = lock(&self.join).take() {
            if j.join().is_err() {
                tracing::error!("gc: the commit-kind thread panicked");
            }
        }
    }
}

/// One commit the memo knows.
enum Slot {
    Read(Vec<u8>),
    Absent,
}

#[derive(Default)]
struct CommitMemo {
    slots: BTreeMap<u64, Slot>,
    asked: BTreeSet<u64>,
}

/// The bucket's commit objects, read off the coordinator mutex and kept for
/// the tenure (commits are immutable): what `RemoteCommits::get` serves for a
/// commit only the bucket holds (RC22, M2). A commit not read yet is asked
/// for on a thread of its own, like the kinds (S12); a 404 is remembered as
/// absent. A thread that is gone is `Closed`, never "not read" (S16).
pub struct CachedCommits {
    store: Arc<dyn CommitStore>,
    memo: Arc<Mutex<CommitMemo>>,
    tx: Mutex<Option<SyncSender<CommitSeq>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    closed: AtomicU64,
}

impl std::fmt::Debug for CachedCommits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedCommits").finish_non_exhaustive()
    }
}

/// Reads commit `seq` and records what the bucket said. An error other than
/// a 404 records nothing: the commit stays "not read".
fn read_into(store: &dyn CommitStore, memo: &Mutex<CommitMemo>, seq: CommitSeq) -> Result<()> {
    let slot = match store.get(seq) {
        Ok(bytes) => Slot::Read(bytes),
        Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => Slot::Absent,
        Err(e) => return Err(e),
    };
    lock(memo).slots.insert(seq.0, slot);
    Ok(())
}

impl CachedCommits {
    /// A memo over `store`, with the thread that reads what is asked for.
    ///
    /// # Errors
    /// The thread could not start.
    pub fn start<S: CommitStore + 'static>(store: S) -> Result<Self> {
        let (tx, rx) = sync_channel::<CommitSeq>(MAX_ENTRIES as usize);
        let memo = Arc::new(Mutex::new(CommitMemo::default()));
        let store: Arc<dyn CommitStore> = Arc::new(store);
        let (m, st) = (Arc::clone(&memo), Arc::clone(&store));
        let join = std::thread::Builder::new()
            .name("gc-commit-reads".into())
            .spawn(move || {
                for seq in rx {
                    if let Err(e) = read_into(&*st, &m, seq) {
                        tracing::warn!(seq = seq.0, error = %e, "gc: a commit did not read from the bucket");
                    }
                    lock(&m).asked.remove(&seq.0);
                }
            })
            .map_err(Error::Io)?;
        Ok(Self {
            store,
            memo,
            tx: Mutex::new(Some(tx)),
            join: Mutex::new(Some(join)),
            closed: AtomicU64::new(0),
        })
    }

    /// Lookups that met a dead read thread (`commit_reads_closed`): the
    /// wiring polls it with `kinds_closed` and `heads_closed` and rebuilds
    /// (RC15, S16).
    pub fn commit_reads_closed(&self) -> u64 {
        self.closed.load(Ordering::Relaxed)
    }

    /// Reads commit `seq` from the bucket and keeps it (a 404 is kept as
    /// absent). **Blocking**: the wiring calls it from a thread of its own,
    /// never under the coordinator mutex, for every window commit before the
    /// first mark (RC9).
    ///
    /// # Errors
    /// The bucket's error other than a 404; nothing is kept.
    pub fn warm(&self, seq: CommitSeq) -> Result<()> {
        if lock(&self.memo).slots.contains_key(&seq.0) {
            return Ok(());
        }
        read_into(&*self.store, &self.memo, seq)
    }
}

impl BucketCommits for CachedCommits {
    fn lookup(&self, seq: CommitSeq) -> BucketRead {
        {
            let g = lock(&self.memo);
            match g.slots.get(&seq.0) {
                Some(Slot::Read(b)) => return BucketRead::Read(b.clone()),
                Some(Slot::Absent) => return BucketRead::Absent,
                None => {}
            }
        }
        if finished(&self.join) {
            return self.note_closed();
        }
        {
            let mut g = lock(&self.memo);
            if !g.asked.insert(seq.0) {
                return BucketRead::NotRead;
            }
        }
        let sent = match lock(&self.tx).as_ref() {
            Some(tx) => tx.try_send(seq),
            None => Err(TrySendError::Disconnected(seq)),
        };
        match sent {
            Ok(()) => BucketRead::NotRead,
            Err(e) => {
                lock(&self.memo).asked.remove(&seq.0);
                match e {
                    // Asked again by a later mark.
                    TrySendError::Full(_) => BucketRead::NotRead,
                    TrySendError::Disconnected(_) => self.note_closed(),
                }
            }
        }
    }
}

impl CachedCommits {
    /// One count and, the first time, one `error!`.
    fn note_closed(&self) -> BucketRead {
        if self.closed.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::error!(
                "gc: the thread that reads commits from the bucket is gone; no mark can read a commit only the bucket holds until the wiring builds a new one"
            );
        }
        BucketRead::Closed
    }
}

impl Drop for CachedCommits {
    fn drop(&mut self) {
        lock(&self.tx).take();
        if let Some(j) = lock(&self.join).take() {
            if j.join().is_err() {
                tracing::error!("gc: the commit-read thread panicked");
            }
        }
    }
}

impl ScannedPacks for Scanner {
    fn packs(&self) -> BTreeMap<PackId, u64> {
        self.view().packs
    }
}

impl ScannedCommits for Scanner {
    /// `None` when the `commits/` listing did not finish (C10, B6).
    fn commits(&self) -> Option<BTreeMap<lunix_format::CommitSeq, u64>> {
        self.view().commits
    }
}
