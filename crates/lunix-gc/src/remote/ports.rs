//! The ports of the remote half (design sections 5 to 8).
//!
//! `lunix-gc` stays free of `lunix-s3` and `lunix-sync`, so the remote half
//! talks to the bucket, the lease token and the reaper through the traits
//! below. The wiring (M16) and the reaper implement them.
//!
//! **Join points with the iface work (L2).** [`Bucket`] is the local form of
//! the `RemoteObjects` port (`list_page`, `head`); when `lunix-iface` gains
//! it, [`Bucket`] becomes a re-export or a thin adapter. [`OwnEpoch`] is what
//! `lunix_sync::chain::EpochConfirmed` offers (`epoch()`); the wiring adapts
//! it. `PinKind::AuthorityWindow` is not used here: the window pin reaches
//! the collector as an ordinary `PinSource`.

use std::sync::Arc;
use std::time::Duration;

use lunix_format::segment::FooterBody;
use lunix_format::{CommitSeq, Epoch, Hint, PackId, SegId};
use lunix_iface::gc::RemoteKey;
use lunix_iface::Result;

use super::commits::Probe;
use super::config::RemoteConfig;
use super::epoch::{HighWaterMark, OrphanRule};
use super::gate::{Authority, Condition, Inputs};
use super::vouch::MarkStart;
use crate::condemned::ObjectRef;

/// The proof that this owner's own EPOCH commit is confirmed (R6).
///
/// Implemented by the wiring over `lunix_sync::chain::EpochConfirmed`, which
/// is not constructible outside `lunix-sync`.
pub trait OwnEpoch: Send + Sync {
    /// The epoch the confirmed EPOCH commit carries.
    fn epoch(&self) -> Epoch;
}

/// A directory of the bucket the scan lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BucketDir {
    /// `map/`: map packs.
    Map,
    /// `index/`: index runs.
    Index,
    /// `commits/`: commit objects.
    Commits,
    /// `gc/`: evidence objects.
    Gc,
}

/// One page of a bucket LIST. Keys and sizes choose candidates; they are never
/// evidence for a delete (R11).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ListPage {
    /// `(key relative to the directory, size in bytes)`.
    pub entries: Vec<(String, u64)>,
    /// Where the next page starts; `None` after the last page.
    pub next: Option<String>,
}

/// Read access to the bucket for scans, absence confirmation and
/// `ConfirmGone`.
pub trait Bucket: Send + Sync {
    /// One page of `dir` after `after`.
    ///
    /// A listing that did not finish (an error on any page) is usable for
    /// candidates (R11) but **not** for `commits/`: the ascending rule needs
    /// every lower deletable commit in the map, so an incomplete `commits/`
    /// listing allows no commit delete in that pass (C10, B6).
    ///
    /// # Errors
    /// The backend's error; the scan stops and keeps what it has.
    fn list_page(&self, dir: BucketDir, after: Option<&str>) -> Result<ListPage>;

    /// One HEAD of `key`: its size, or `None` for an authenticated 404.
    ///
    /// # Errors
    /// The backend's error; never mapped to "absent".
    fn head(&self, key: &str) -> Result<Option<u64>>;
}

/// Opens a commit object of the **bucket** and reports what it is.
pub trait CommitKinds: Send + Sync {
    /// The kind of commit `seq` as the bucket holds it: `Ok(None)` for an
    /// authenticated 404 (the caller drops the id from the scan set and
    /// forgets the memo entry), `Ok(Some(Probe::Undecodable))` for bytes that
    /// were read but do not authenticate or decode.
    ///
    /// # Errors
    /// A transport or status failure. The commit waits
    /// ([`Wait::KindUnread`](super::commits::Wait::KindUnread)) and the
    /// failure is not memoized (B4).
    fn probe(&self, seq: CommitSeq) -> Result<Option<Probe>>;
}

/// Why the reaper did not send a key (counters only: every cause leaves the
/// object listed).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unsent {
    /// The fence or the lease refused (`FenceDenied`, `EpochChanged`,
    /// `NotLive`, `FenceExpired`).
    Fence,
    /// The tier's prep failed or refused (`PrepFailed`, a `false` from
    /// `delete_sent`).
    Prep,
    /// The collector cancelled the key.
    Cancelled,
    /// The rollback floor holds a commit.
    Floor,
    /// Another key is in flight, or the batch stopped: decided again later.
    Busy,
    /// The reaper's worker is gone ([`Sender::is_closed`]).
    Closed,
}

/// What the reaper answered for one key (stage B to stage C).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Settle {
    /// The backend confirmed the delete.
    Deleted,
    /// The object was already gone (a 404): a success.
    AlreadyGone,
    /// A request may have been sent and its outcome is unknown: the object
    /// stays condemned and the tier's mark stays set (O2).
    Ambiguous,
    /// No request was sent.
    Unsent(Unsent),
}

/// One settled key.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Settled {
    /// The key.
    pub key: RemoteKey,
    /// The answer.
    pub settle: Settle,
    /// When the key settled, on the volume's monotonic clock: the anchor of
    /// the not-before time of a repair (a retried attempt included). The
    /// reaper worker stamps it when the settle is recorded, on the clock the
    /// lease and the backend run on (the one the collector's view reads), so
    /// it is never earlier than the settle itself and a repair only ever
    /// waits longer.
    pub settled_at: Duration,
}

/// Why [`Sender::submit`] queued nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SubmitFail {
    /// The reaper is closed.
    Closed,
    /// The key (or another commit key) is queued or running: later.
    Busy,
    /// The bounded queue is full: drain first.
    QueueFull,
    /// The key is not a deletable object name.
    NotDeletable,
}

/// The reaper as the collector sees it (stage B). Implemented over
/// `lunix_sync::reap::Reaper`.
///
/// **Thread:** the coordinator thread, mutex held: none of these may block on
/// a request. `cancel` waits at most the implementation's stated bound.
pub trait Sender: Send + Sync {
    /// Queues the DELETE of `key`; the reaper sends it on its own thread.
    ///
    /// # Errors
    /// [`SubmitFail`]: nothing was queued.
    fn submit(&self, key: &RemoteKey) -> std::result::Result<(), SubmitFail>;

    /// Sets the key's cancel flag. It does **not** wait and it does not say
    /// whether the key was sent: the key's result is the only answer, taken by
    /// [`drain`](Self::drain) like any other (`Unsent(Cancelled)` when the
    /// flag won, `Deleted` or `Ambiguous` when the request was already on the
    /// wire, review 47 M1).
    fn cancel(&self, key: &RemoteKey);

    /// An authenticated 404 of `key` closed it elsewhere (`ConfirmGone`): the
    /// reaper forgets that it may have sent it (RC14).
    fn settled_elsewhere(&self, key: &RemoteKey);

    /// The results of the keys that settled since the last call.
    fn drain(&self) -> Vec<Settled>;

    /// True once the worker is gone (RC15): build a new reaper.
    fn is_closed(&self) -> bool;
}

/// The local half of a delete as stage C needs it, over the tier (O6): only
/// the calls that take no persist gate and no inventory lock.
pub trait LocalSide: Send + Sync {
    /// `unlink_local`: the local file of `seg`, answering the bytes freed.
    ///
    /// # Errors
    /// The local store's.
    fn unlink_segment(&self, seg: SegId) -> Result<u64>;

    /// `clear_delete_mark` after the unlink. `false`: a token is still alive,
    /// ask again at a later pass (never a reason to cancel).
    #[must_use]
    fn clear_segment_mark(&self, seg: SegId) -> bool;

    /// `clear_pack_mark`, as above.
    #[must_use]
    fn clear_pack_mark(&self, pack: PackId) -> bool;

    /// Drops `obj` from the scan set and the wrappers' view (S4): a deleted
    /// pack or commit is not listed again for the rest of the tenure.
    fn forget_scanned(&self, obj: ObjectRef);
}

/// What a worker did with a request (the HEAD thread, the commit-kind
/// thread).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use]
pub enum Asked {
    /// Queued, or asked and not answered yet.
    Taken,
    /// The worker's queue is full: asked again at a later pass.
    Full,
    /// The worker is gone: no answer will ever come (S14, RC15).
    Closed,
}

/// What a HEAD of a segment key answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HeadAnswer {
    /// An authenticated 404; the tier's cache of the segment is retired.
    Absent,
    /// A 200: the HEAD thread re-recorded the segment as remote (a failed
    /// re-record is `Failed`).
    Present,
    /// Any other answer or an error: nothing is concluded.
    Failed,
}

/// The `ConfirmGone` HEADs (D10, K5), asynchronous: the collector never waits
/// for a request under the coordinator mutex (R2, RC10).
pub trait Heads: Send + Sync {
    /// Queues one HEAD of `segments/<seg>` unless one is queued or an answer
    /// is waiting.
    fn request(&self, seg: SegId) -> Asked;

    /// Takes the answer of the last request for `seg`, if it came.
    fn take(&self, seg: SegId) -> Option<HeadAnswer>;
}

/// What the thread of [`SourceReads`] read for one source.
#[derive(Debug)]
pub struct SourceAnswer {
    /// One result per hint asked for, the groups in order.
    pub results: Vec<Result<Vec<u8>>>,
    /// The bytes the bucket was asked for by this read (what the tier counted
    /// as fetched, gaps and the footer included): the rate and the report
    /// charge these, not the plan.
    pub fetched: u64,
    /// The authenticated footer of the source, read on the same thread so the
    /// compactor never reads it from the bucket under the mutex (RC10).
    pub footer: Result<FooterBody>,
}

/// The ranged reads of compaction from a source that is only in the bucket
/// (design 10, O14), on a thread of their own: the collector never waits for
/// a request under the coordinator mutex (RC10), so it asks and takes the
/// answer at a later step, like the HEADs and the commit kinds.
///
/// The real adapter calls `TieredSegments::read_extents_gc` once per group:
/// class `Gc`, never hedged, never persisted, every extent verified by the
/// tier, and the tier makes one ranged request per group as planned.
pub trait SourceReads: Send + Sync {
    /// Asks for the extents of `groups` (merged ranges, in order) of the
    /// source `seg`. One request per source: asked again while its answer
    /// has not been taken, it is not queued twice.
    fn request(&self, seg: SegId, groups: Vec<Vec<Hint>>) -> Asked;

    /// Takes the answer of the last request for `seg`. A source the bucket
    /// does not have gives `NotFound` results, which mean "skip this
    /// source", never "nothing to move".
    fn take(&self, seg: SegId) -> Option<SourceAnswer>;

    /// Drops the request for `seg` and its answer, whether still running or
    /// waiting to be taken: the caller gave the fetch up (an aborted pass, a
    /// deadline). An answer that arrives later for a request that was
    /// dropped is discarded, so a later `request` never gets a stale one.
    fn forget(&self, seg: SegId);

    /// A counter that grows whenever the thread finishes a step of a read
    /// (the footer, one range): the caller gives a fetch up when it stops
    /// growing for a read timeout, not when a fixed time passed since the ask
    /// (a bucket that is slow but alive keeps the fetch going).
    fn progress(&self) -> u64;

    /// The bytes fetched by reads whose answer was dropped (forgotten or
    /// replaced before it was taken), once: they were fetched all the same
    /// and are charged to the rate by the next poll, so a source that is
    /// given up is not re-fetched for free.
    fn take_dropped(&self) -> u64;
}

/// The facts of the authority window of the mark that just ended (C6).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WindowFacts {
    /// The confirmed authority tip the window was read for.
    pub authority_tip: CommitSeq,
    /// The commit floor of the window: the bucket keeps every commit at or
    /// above it.
    pub floor: CommitSeq,
}

/// The owner's authority and window, read now.
pub trait AuthorityRead: OwnEpoch {
    /// The authority as read just now (R6, P1).
    fn authority(&self) -> Authority;

    /// The window of the **last** `PublishRoots::roots()` read, which is the
    /// mark's own (RC8, RC9). `None` without a confirmed tip or when the
    /// window did not read: no commit delete in that pass.
    fn window(&self) -> Option<WindowFacts>;

    /// True when the `commits/` listing the scan holds finished (all pages,
    /// no error): the ascending rule needs every lower commit (C10, B6).
    fn commits_listed(&self) -> bool;
}

/// What the commit-kind reads answered for one commit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KindAnswer {
    /// The kind of the commit as the bucket holds it.
    Known(Probe),
    /// Not read yet: the read was asked for, the commit waits
    /// ([`Wait::KindUnread`](super::commits::Wait::KindUnread)).
    Pending,
    /// An authenticated 404: the bucket has no such commit.
    Gone,
    /// The read failed (not memoized): the commit waits.
    Failed,
}

/// The bucket reads of commit kinds, on a thread of their own (review 47 M2):
/// the collector never reads the bucket under the coordinator mutex.
pub trait KindReads: Send + Sync {
    /// Asks for the kind of `seq` unless it is asked or answered already. May
    /// refuse when its queue is full (the commit waits); [`Asked::Closed`]
    /// when the thread is gone.
    fn request(&self, seq: CommitSeq) -> Asked;

    /// Takes the answer of the last request for `seq`, if it came.
    fn take(&self, seq: CommitSeq) -> Option<KindAnswer>;

    /// Whether the thread is gone now (the state, not its history: a thread
    /// the wiring rebuilt is not closed).
    fn is_closed(&self) -> bool;
}

/// What [`RemoteHalf::admit`] did with a verdict `Delete`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admit {
    /// Queued for the reaper; the object stays on the condemned list.
    Queued,
    /// A condition does not hold: decided again by a later pass.
    Deferred(Condition),
    /// The reaper queue is full: fail closed, the object stays listed.
    QueueFull,
    /// The key is queued or running, another commit key is in flight or the
    /// key is not deletable: decided again later.
    Later,
    /// The reaper's worker is gone (RC15): nothing is sent until the wiring
    /// builds a new one.
    Closed,
}

/// The half of the collector that deals with the bucket.
///
/// The collector holds an `Option<Arc<dyn RemoteHalf>>`; `None` is phase 1
/// byte for byte. Everything here is level-triggered: nothing the half
/// returns has to be remembered across a crash.
///
/// ```
/// use lunix_format::{Epoch, ObjId};
/// use lunix_gc::remote::epoch::{AboveMark, HighWaterMark, OpenFloor, OrphanRule};
///
/// // An engine opened at (epoch 1, counter 1): an epoch 0 id above the mark
/// // is an orphan of an earlier owner.
/// let floor = OpenFloor::new(ObjId::new(1, 1)?);
/// let rule = OrphanRule::new(Epoch(1), floor, HighWaterMark::from(0));
/// assert_eq!(rule.classify(ObjId::new(0, 3)?), AboveMark::Orphan);
/// # Ok::<(), lunix_format::FormatError>(())
/// ```
pub trait RemoteHalf: Send + Sync {
    /// The settings in force.
    fn config(&self) -> RemoteConfig;

    /// The reads of compaction from sources only in the bucket (design 10).
    fn source_reads(&self) -> Arc<dyn SourceReads>;

    /// Whether an extent read from the bucket is opened with `verify_id`, as
    /// a scan does (R1). Always true in a shipped build; only the mutation
    /// gate switches it off.
    fn verify_source_ids(&self) -> bool;

    /// The owner's authority, read now (R6, P1).
    fn authority(&self) -> Authority;

    /// The above-the-mark rule of a pass with tip mark `mark` (R10). `None`
    /// without a confirmed token: the phase 1 rule applies and everything
    /// above the mark is kept (C4).
    fn orphan_rule(&self, mark: HighWaterMark) -> Option<OrphanRule>;

    /// Applies the extra conditions of rule 3 to a verdict `Delete` and
    /// queues the object when every one holds.
    fn admit(&self, obj: ObjectRef, inputs: &Inputs) -> Admit;

    /// The epoch of the confirmed token this half was built for (the dedup
    /// scope of its vouches, E-b).
    fn token_epoch(&self) -> Epoch;

    /// Whether a mark that began at `started` (the view's monotonic clock)
    /// began after the token was confirmed (C11, C13).
    fn mark_start(&self, started: Duration) -> MarkStart;

    /// The window of the mark that just ended; see [`AuthorityRead::window`].
    fn window(&self) -> Option<WindowFacts>;

    /// True when the `commits/` listing is complete; see
    /// [`AuthorityRead::commits_listed`].
    fn commits_listed(&self) -> bool;

    /// Whether the commit-kind thread is gone now (S14, N8).
    fn kinds_closed(&self) -> bool;

    /// The kind of commit `seq` as the **bucket** holds it, memoized for the
    /// tenure (C8). Never reads the bucket itself: an unread kind is
    /// [`KindAnswer::Pending`] and is asked for on the half's own thread
    /// (M2). A failure is never memoized.
    fn commit_kind(&self, seq: CommitSeq) -> KindAnswer;

    /// Drops a commit from the memo (`Deleted` or a 404, never `Ambiguous`).
    fn forget_commit(&self, seq: CommitSeq);

    /// Sets the cancel flag of a queued object; no wait, no answer (M1). The
    /// object's result is taken by [`drain`](Self::drain).
    fn cancel(&self, obj: ObjectRef);

    /// An authenticated 404 closed `obj` elsewhere (RC14).
    fn settled_elsewhere(&self, obj: ObjectRef);

    /// The results of the objects that settled since the last call.
    fn drain(&self) -> Vec<Drained>;

    /// Stage C, a segment: the local file (`unlink_local`).
    ///
    /// # Errors
    /// The local store's.
    fn finish_segment(&self, seg: SegId) -> Result<u64>;

    /// True while the tier's delete mark of `obj` stands. Read only, never a
    /// reason to clear it: the collector counts un-condemned objects whose mark
    /// stays ([`RemoteStats::uncondemned_marked`]). The provided answer is
    /// `false`, a half with no tier.
    fn mark_stands(&self, _obj: ObjectRef) -> bool {
        false
    }

    /// The collector's own counters, as they stand now (absolute values, sent
    /// at every change). They live in the collector, which only the engine
    /// reaches; a half that keeps them reports them in [`RemoteHalf::stats`],
    /// the one place whoever shows the status can read. The provided answer
    /// drops them.
    fn collector_counts(&self, _counts: CollectorCounts) {}

    /// Stage C: clears the delete mark of `obj` once the object is gone from
    /// the bucket and its local file is unlinked. `false`: ask again later.
    /// Runs, commits and evidence have no mark: `true`.
    #[must_use]
    fn clear_mark(&self, obj: ObjectRef) -> bool;

    /// K5: has the unlisted condemned segment left the bucket? The first call
    /// queues a HEAD and answers [`Gone::Pending`]; a later call takes the
    /// answer. A 200 re-records the segment as remote.
    fn confirm_gone(&self, seg: SegId) -> Gone;

    /// Stage C: drops a deleted or gone object from the scan set (S4).
    fn forget_scanned(&self, obj: ObjectRef);

    /// The collector-to-publisher repair (M17 A1). Asked at every pass for an
    /// object whose bucket copy may be gone while a mark references it, until
    /// the answer is [`RepairAnswer::Done`] or [`RepairAnswer::Lost`]:
    /// idempotent and level-triggered, it never blocks (the caller holds the
    /// coordinator mutex). Results are scoped by `gen`: a result recorded for
    /// another generation of the same object is discarded and the repair
    /// starts again. `not_before` is on the volume's monotonic clock: nothing
    /// is sent before it. A half with no publisher answers
    /// [`RepairAnswer::Pending`] (fail closed: the entry stays listed).
    ///
    /// Only segments and map packs are repaired. An index run is named again
    /// by the next FULL and re-PUT with it (the publisher's distrust probe), and
    /// a commit is not referenced by any mark: both keep their rule from before
    /// M17 (an un-condemn of a run or a commit whose DELETE may have been sent
    /// stays listed; any other drops).
    ///
    /// The generation `gen` is the collector's own counter, bumped whenever an
    /// admit hands a key to the reaper after the key was repaired or asked: the
    /// publisher keys its answer on `(gen, its own core generation)`, so the
    /// `Done` of an earlier life of the key never answers for a later one.
    ///
    /// Required: a half that never repairs says so in its own body; there is
    /// no default that could be mistaken for success.
    fn repair(&self, obj: ObjectRef, gen: Gen, not_before: Duration) -> RepairAnswer;

    /// One HEAD of the bucket copy of `obj`, asked on a thread of the
    /// publisher (the collector never waits for a request under its mutex).
    /// The first call queues the HEAD and answers [`ObjHead::Pending`]; a
    /// later call takes the answer, once. Nothing is sent before
    /// `not_before`. A half with no publisher answers [`ObjHead::Pending`].
    fn head_object(&self, obj: ObjectRef, not_before: Duration) -> ObjHead;

    /// The remote grace floor ([`RepairSink`] is built with it): the part of
    /// the not-before time after the anchor (settle time, or the start of the
    /// tenure for a key nobody remembers). One shared function computes it in
    /// the wiring; the collector adds it, it never states a number.
    fn repair_floor(&self) -> Duration;

    /// The longest an upload of `bytes` by this host may still land, plus the
    /// clock allowance: the client's call span for that size plus the lease's
    /// skew allowance. An index run or a map pack waits at least this long
    /// before a DELETE, since their uploads are not bounded by the size the
    /// remote grace floor is built on. A half that knows no figure answers
    /// [`Duration::MAX`].
    fn upload_floor(&self, bytes: u64) -> Duration;

    /// Counters of the half (one per distinct cause).
    fn stats(&self) -> RemoteStats;
}

/// A settled object (the half maps the reaper's key back).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Drained {
    /// The object.
    pub obj: ObjectRef,
    /// The answer.
    pub settle: Settle,
    /// When it settled; see [`Settled::settled_at`].
    pub settled_at: Duration,
}

/// The generation of a repair: a counter of the collector, bumped whenever
/// an admit revokes the repaired trust of a key (the key's DELETE is sent
/// again). The publisher keys its result on `(Gen, its own core generation)`
/// and discards a result of another generation.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct Gen(pub u64);

impl Gen {
    /// The next generation.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// What [`RemoteHalf::repair`] answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RepairAnswer {
    /// Not done yet (not due, queued, running, a request failed, no
    /// publisher): asked again at a later pass.
    Pending,
    /// The publisher confirmed the object on the bucket with the local file's
    /// size (HEAD, and a create-only PUT if it was absent, then HEAD).
    Done,
    /// The object cannot be repaired: no local copy that verifies, or another
    /// size stands under the same id. Publication has stopped loudly.
    Lost,
}

/// What [`RemoteHalf::head_object`] answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObjHead {
    /// Queued or not due: asked again at a later pass.
    Pending,
    /// A 200 with this size.
    Present(u64),
    /// An authenticated 404.
    Absent,
    /// Any other answer or an error: nothing is concluded.
    Failed,
}

/// The repair port the publisher implements for the half.
///
/// `lunix-gc` stays free of `lunix-sync`; the wiring hands the half an
/// implementation. The contract of [`RemoteHalf::repair`] and
/// [`RemoteHalf::head_object`] holds for these calls one to one.
pub trait RepairSink: Send + Sync {
    /// See [`RemoteHalf::repair`].
    fn repair(&self, obj: ObjectRef, gen: Gen, not_before: Duration) -> RepairAnswer;

    /// See [`RemoteHalf::head_object`].
    fn head_object(&self, obj: ObjectRef, not_before: Duration) -> ObjHead;

    /// Drops the repair asked for `obj` under `gen`, whatever its state: a
    /// worker that still runs it has its result discarded. The caller no
    /// longer wants the object put back (it is on the bucket, or the
    /// collector owns it now); an ask of another generation is left alone.
    /// No default body.
    fn withdraw(&self, obj: ObjectRef, gen: Gen);
}

/// The answer of [`RemoteHalf::confirm_gone`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Gone {
    /// A HEAD is queued or running: decided at a later pass.
    Pending,
    /// An authenticated 404: the object is gone.
    Absent,
    /// A 200: the object is still in the bucket; the segment was re-recorded.
    Present,
    /// The HEAD failed or the re-record failed: nothing changes.
    Failed,
}

/// The counters the collector keeps itself (see [`RemoteHalf::collector_counts`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CollectorCounts {
    /// [`RemoteStats::uncondemn_after_send`].
    pub uncondemn_after_send: u64,
    /// [`RemoteStats::uncondemned_marked`].
    pub uncondemned_marked: u64,
    /// [`RemoteStats::kind_read_backoffs`].
    pub kind_read_backoffs: u64,
    /// [`RemoteStats::repairs_pending`].
    pub repairs_pending: u64,
    /// [`RemoteStats::repaired`].
    pub repaired: u64,
    /// [`RemoteStats::unlisted`].
    pub unlisted: u64,
    /// [`RemoteStats::repair_lost`].
    pub repair_lost: u64,
}

/// Counters of the remote half, one per distinct cause (design 22).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RemoteStats {
    /// Requests the reaper never sent: the fence or lease refused.
    pub unsent_fence: u64,
    /// Requests never sent: prep failed or the tier refused.
    pub unsent_prep: u64,
    /// Requests never sent: the key was cancelled.
    pub unsent_cancel: u64,
    /// Requests never sent: the rollback floor.
    pub unsent_floor: u64,
    /// Requests never sent: the key waited behind another.
    pub unsent_busy: u64,
    /// Results with an unknown outcome.
    pub ambiguous: u64,
    /// Objects the backend confirmed deleted.
    pub deleted: u64,
    /// `ConfirmGone` answered 404.
    pub gone_confirmed: u64,
    /// `ConfirmGone` answered 200 and re-recorded the segment.
    pub gone_rerecorded: u64,
    /// `ConfirmGone` failed.
    pub gone_failed: u64,
    /// An un-condemn of an object whose DELETE had been sent (integrity).
    pub uncondemn_after_send: u64,
    /// Commit kinds kept for good that did not decode.
    pub commit_kept_undecodable: u64,
    /// Admits refused because the reaper queue was full.
    pub queue_full: u64,
    /// Admits refused because the reaper's worker is gone (RC15).
    pub reaper_closed: u64,
    /// Unlisted packs, runs and commits dropped from the list without a delete
    /// record: the next scan decides (S7).
    pub unlisted_dropped: u64,
    /// Admits deferred because a root of the mark still hints into the
    /// segment (R8, FZ-R3).
    pub deferred_stale_hint: u64,
    /// Cuts asked for because of such a deferral (S6).
    pub r8_cuts: u64,
    /// Commit-kind requests that met a dead worker thread (S14).
    pub kinds_closed: u64,
    /// HEAD requests that met a dead worker thread (S14).
    pub heads_closed: u64,
    /// Bytes fetched from the bucket by compaction (the merged ranges asked
    /// for, gaps included).
    pub source_bytes_fetched: u64,
    /// Remote sources compaction skipped for this pass (not found, a failed
    /// fetch, a deadline or a dead thread); a source whose extent did not open
    /// is counted in `GcStats` as skipped for good.
    pub sources_skipped: u64,
    /// Answers of the source-read thread that did not match the request (a
    /// port fault): the source is skipped for the pass.
    pub source_answer_faults: u64,
    /// Local halves of a confirmed delete that failed and wait for a retry
    /// (N15); one per failed attempt.
    pub local_half_failed: u64,
    /// Objects un-condemned while the tier's delete mark of them still stands
    /// (a seeded or sent mark is never cancelled): they stay out of the cache
    /// and the evictor until the next restart. No durability impact; the count
    /// says the tenure is degraded for those objects (Fable m16h STOP (a)).
    pub uncondemned_marked: u64,
    /// Extra passes the collector put off because a commit-kind read failed
    /// again (RC23, N17): one per failed mark, the pause growing each time.
    pub kind_read_backoffs: u64,
    /// Objects whose repair is pending now (a mark references an object whose
    /// bucket copy may be gone; the entry stays listed until the repair is
    /// confirmed). A gauge, not a count.
    pub repairs_pending: u64,
    /// Repairs confirmed and unlisted, ever (this tenure).
    pub repaired: u64,
    /// Entries a pass unlisted after the repair rule's proof (the object is on
    /// the bucket at the local size), repaired or not, this tenure. The
    /// clearing pass starts its pause over when this rises.
    pub unlisted: u64,
    /// Objects the repair gave up on (`Lost`), and segments that may still be
    /// used and are neither local nor in the bucket: distinct objects, this
    /// tenure (a later forget does not lower it).
    pub repair_lost: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The traits are object safe: the collector stores `dyn RemoteHalf`.
    #[test]
    fn ports_are_object_safe() {
        fn takes(
            _: Option<&dyn RemoteHalf>,
            _: Option<&dyn Bucket>,
            _: Option<&dyn CommitKinds>,
            _: Option<&dyn OwnEpoch>,
        ) {
        }
        takes(None, None, None, None);
    }
}
