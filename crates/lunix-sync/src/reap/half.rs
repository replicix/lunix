//! The wiring of the collector's remote half over the reaper and the tier
//! (run C2, RC1 to RC7). `lunix-gc` talks to ports; this file implements them.
//!
//! | port | here | obligation |
//! |---|---|---|
//! | `Prep` | [`TierPrep`]: `retire_cache` or `retire_pack` before the send, `delete_sent` at the send, `cancel_delete` for an unsent key | RC1, O1 to O5, O9, O16 |
//! | `Sender` | [`ReaperSender`] | RC10 to RC13, RC15 |
//! | `LocalSide` | [`TierLocal`]: `unlink_local`, the two mark clears, `mark_remote`, the scan set | O5 to O7, RC14, S4 |
//! | `Heads` | [`HeadWorker`]: one HEAD thread; a 404 retires the tier's cache first (O12) | K5, RC10 |
//! | `AuthorityRead` | [`LeaseView`]: the token, the lease, the window of the last `PublishRoots` read, the scan's `commits` | RC4, RC8, RC9 |
//!
//! [`build_half`] assembles them and refuses to build unless the index
//! dedups at the token's epoch (E-a, RC21): no reaper starts on an index
//! opened at scope 0.
//!
//! The adapter does not own the [`Reaper`] (the worker would join itself):
//! the wiring keeps it and gives the [`ReaperSender`] a share (RC2). The
//! adapter never calls `clear_delete_mark` or `clear_pack_mark` from `Prep`
//! (RC1); stage C does, through [`TierLocal`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_cache::tier::{TieredPacks, TieredSegments};
use lunix_format::{Epoch, ObjId, PackId, SegId};
use lunix_gc::condemned::{ObjectRef, MAX_ENTRIES};
use lunix_gc::remote::commit_store::{BucketCommits, ScannedCommits};
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::gate::Authority as GateAuthority;
use lunix_gc::remote::half::{HalfParts, RemoteGc};
use lunix_gc::remote::packs::ScannedPacks;
use lunix_gc::remote::ports::{
    AuthorityRead, CommitKinds, HeadAnswer, Heads, LocalSide, OwnEpoch, Sender, Settle, Settled,
    SubmitFail, Unsent as GcUnsent, WindowFacts,
};
use lunix_gc::remote::queue::key_of;
use lunix_iface::gc::{RemoteKey, RemoteObjects};
use lunix_iface::index::ChunkIndex;
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, Result};

use super::keys::{classify, Kind};
use super::scan::Scanner;
use super::window::PublishRoots;
use super::{Outcome, Prep, ReapError, ReapPoints, Reaper, SubmitError, Unsent};
use crate::chain::{EpochConfirmed, RemoteCommitStore};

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
                    let _ = self.tier.cancel_delete(seg);
                }
            }
        }
    }
}

/// The reaper as the collector's [`Sender`].
pub struct ReaperSender {
    reaper: Arc<Reaper>,
    cancel_bound: Duration,
}

impl std::fmt::Debug for ReaperSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaperSender").finish_non_exhaustive()
    }
}

impl ReaperSender {
    /// A sender over `reaper`; `cancel` waits at most `cancel_bound` for the
    /// key's result slot (RC11: the backend's `delete_timeout`).
    pub fn new(reaper: Arc<Reaper>, cancel_bound: Duration) -> Self {
        Self {
            reaper,
            cancel_bound,
        }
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

    fn cancel(&self, key: &RemoteKey) -> bool {
        self.reaper.cancel_and_wait(key, self.cancel_bound)
    }

    fn drain(&self) -> Vec<Settled> {
        self.reaper
            .drain()
            .into_iter()
            .map(|s| Settled {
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
    fn mark_remote(&self, seg: SegId, size: u64) -> Result<()> {
        self.tier.mark_remote(seg, size)
    }
    fn forget_scanned(&self, obj: ObjectRef) {
        match key_of(obj) {
            Ok(key) => self.scanner.forget(&key),
            Err(e) => tracing::warn!(error = %e, "gc: a deleted object has no scan key"),
        }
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
                            Ok(Some(size)) => HeadAnswer::Present(size),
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
    fn request(&self, seg: SegId) {
        {
            let mut g = lock(&self.state);
            if g.asked.contains(&seg.raw()) || g.answers.contains_key(&seg.raw()) {
                return;
            }
            g.asked.insert(seg.raw());
        }
        let sent = match lock(&self.tx).as_ref() {
            Some(tx) => tx.try_send(seg),
            None => Err(TrySendError::Disconnected(seg)),
        };
        if sent.is_err() {
            lock(&self.state).asked.remove(&seg.raw());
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
    token: Arc<EpochConfirmed>,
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
        token: Arc<EpochConfirmed>,
        auth: Arc<dyn AuthorityState>,
        roots: Arc<PublishRoots>,
        scanner: Arc<Scanner>,
    ) -> Self {
        Self {
            token,
            auth,
            roots,
            scanner,
        }
    }
}

impl OwnEpoch for LeaseView {
    fn epoch(&self) -> Epoch {
        self.token.epoch()
    }
}

impl AuthorityRead for LeaseView {
    fn authority(&self) -> GateAuthority {
        GateAuthority::read(
            Some(self.token.epoch()),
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
    /// The commit kinds of the bucket (`BucketKinds`).
    pub kinds: Arc<dyn CommitKinds>,
}

/// Builds the remote half. Raises the index's dedup scope to the token's
/// epoch and refuses when it is still below it (E-a): a volume with a
/// backend never reaches `get_for_dedup` below its lease epoch once a reaper
/// can start.
///
/// # Errors
/// [`ReapError::DedupScope`] when the index cannot dedup at the token's epoch.
pub fn build_half(
    index: &dyn ChunkIndex,
    w: HalfWiring,
) -> std::result::Result<RemoteGc, ReapError> {
    let epoch = w.lease.epoch();
    index.set_dedup_scope(epoch.0);
    let scope = index.dedup_scope();
    if scope < epoch.0 {
        return Err(ReapError::DedupScope {
            scope,
            epoch: epoch.0,
        });
    }
    Ok(RemoteGc::new(HalfParts {
        config: w.config,
        auth: w.lease,
        open_floor: w.open_floor,
        confirmed_at: w.confirmed_at,
        sender: w.sender,
        local: w.local,
        heads: w.heads,
        kinds: w.kinds,
    }))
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

impl BucketCommits for RemoteCommitStore {
    fn get(&self, seq: lunix_format::CommitSeq) -> Result<Vec<u8>> {
        lunix_iface::store::CommitStore::get(self, seq)
    }
}
