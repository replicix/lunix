//! The upload pipeline and the order of publication (plan 02, M7).
//!
//! After C6 a FULL commit is durable locally; the [`Publisher`] copies it and
//! everything it names to the authority, in an order that keeps the bucket's
//! chain valid at every instant (ADR-9, DESIGN 8.2 "Upload order").
//!
//! # P1-P6
//!
//! | step | where | what |
//! |---|---|---|
//! | P1 observe | [`Handle`] as `CommitObserver` | pin the commit (`Unpublished`), note its accounting, ring the bell |
//! | P2 objects | `pool.rs` workers | `put_create` of each named object not known present; recovered objects and every `put_large` are HEAD-checked first; an equal-id object of another size stops publication |
//! | P3 commit | `core.rs` | `put_create(commits/<n>)` of the exact local bytes, only for the queue head, only when all its objects are present and `n-1` is published; the 412 occupant decision is `commit::decide_occupant` |
//! | P4 head | `aux.rs` | best effort, at most one per second, on its own thread |
//! | P5 account | `account.rs` | rollback floor and `max_epoch`, the `state/sync` hint, the pin drop, `note_tip`, `note_published`, the unsynced figures |
//! | P6 evidence | `aux.rs` | `gc/<pass>` objects verbatim, create-only, at most 16 per second |
//!
//! # Threads and locks
//!
//! `main` (one: owns the queue, the only sender of commit PUTs), `workers`
//! (blocking object uploads), `head`, `evidence`. All are owned by the
//! [`Publisher`], stop on `Drop` and are joined; a thread that panics stops
//! publication with a reason. Lock order: `state_lock` -> `reason`;
//! `core` -> `raced`/`reason` (only in `drain`); `pins` and `core` are never
//! held together, and none is held across I/O.
//! `Handle::committed` takes `pins` then `core`, each briefly, with no I/O.
//!
//! # The fence gate
//!
//! Every request goes through `net::Net` and needs a `Permit` from
//! `Shared::permit`, which is minted only while `Authority::fence()` allows:
//!
//! | fence | objects, commits | head, evidence |
//! |---|---|---|
//! | `Claiming` (backlog) | send | wait (I12) |
//! | `Live` | send | send, once [`Publisher::confirm`] ran |
//! | `Fencing` | wait | wait |
//! | `Fenced` | stop everything | stop |
//!
//! No new call starts after the latch. A small call already inside the client
//! may finish and re-send for up to the client's `call_cap`. A `put_large` may
//! run for `call_span(len)` (hours for GiB), so it polls the same gate and
//! stops when a permit would no longer be minted, when the publisher stops or
//! its generation changes. Either way a late landing is safe: the names are
//! create-only and their content never changes.
//!
//! # `AuthorityMoved`
//!
//! A TRANSFER occupant is unreachable in phase 2; it stops admission like a
//! fence (writes after a TRANSFER are lost by definition) by latching the
//! authority `Fenced`.

macro_rules! point {
    ($sh:expr, $name:literal) => {{
        lunix_iface::crashpoint!($name);
        $sh.hit($name)
    }};
}

mod account;
mod aux;
mod commit;
mod core;
mod deps;
mod hint;
mod local;
mod net;
mod points;
mod pool;

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, Epoch, ObjId, TimeMs};
use lunix_iface::clock::Clock;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::space::SpacePressure;
use lunix_iface::store::{CommitStore, GcStateStore, PinKind, PinRoot, PinSource, VolumeDir};
use lunix_iface::sync::{AuthorityState, CommitObserver, CommitPublished, FenceState};
use lunix_iface::{Error, Result};
use lunix_s3::Backend;

use crate::chain::{EpochConfirmed, ReconciledTip, RemoteCommitStore, TokenError};
use crate::lease::Authority;

pub use aux::bucket_gc_high;
pub use commit::{decide_occupant, Occupant};
pub use deps::{
    AdmittedBytes, Distrusted, Local, LocalObjects, LocalVerify, NoPoints, NoRepairEvents,
    NoVerify, ObjRef, PublishPoints, RepairEvents, SyncHint, TrustAll,
};
pub use hint::{FsSyncHint, MemSyncHint, SyncHintStore};
pub use local::FsLocalObjects;
pub use points::POINTS;

use net::{Net, Permit};

/// The longest one wait on the clock lasts (a sleeping thread must notice a
/// stop within this long). The one new constant of M7 besides the worker cap.
pub(crate) const WAIT_SLICE: Duration = Duration::from_secs(1);

/// Evidence uploads per second (plan: at most 16).
pub(crate) const EVIDENCE_PER_SEC: u32 = 16;

/// Smallest gap between two `head` PUTs (plan: at most one per second).
pub(crate) const HEAD_MIN_GAP: Duration = Duration::from_secs(1);

/// The most upload worker threads. Threads are blocked on I/O; the client's
/// AIMD window and byte cap govern the real concurrency.
pub const MAX_UPLOAD_WORKERS: usize = 32;

/// How long the idle threads wait for the bell before they look again
/// (level-triggered: the bell is only a wake-up).
pub(crate) const BELL_TIMEOUT: Duration = Duration::from_millis(100);

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Why publication stopped. Every reason except [`Self::LocalObjectMissing`],
/// [`Self::ReferencedObjectLost`], [`Self::FloorFork`] and
/// [`Self::FloorAbovePublished`] is
/// operator-repairable and leaves the local chain publishable; the volume then
/// stalls at `B_max` (no ENOSPC) and the status names the reason.
#[derive(Clone, PartialEq, Eq, Debug, thiserror::Error)]
pub enum StopReason {
    /// An object with this id exists in the bucket with another size.
    #[error("{key} exists in the bucket with {remote} bytes, the local file has {local}")]
    SizeMismatch {
        /// The bucket key.
        key: String,
        /// Local size.
        local: u64,
        /// Bucket size.
        remote: u64,
    },
    /// A local sealed file that a commit names is gone.
    #[error("the local file for {key} is gone")]
    LocalObjectMissing {
        /// The bucket key.
        key: String,
    },
    /// The occupant of a slot cannot belong to this chain.
    #[error("commit {slot}: {why}")]
    ChainDiverged {
        /// The slot.
        slot: u64,
        /// Which rule.
        why: &'static str,
    },
    /// The occupant of a slot does not authenticate.
    #[error("the occupant of commit {slot} does not authenticate")]
    OccupantUnauthenticated {
        /// The slot.
        slot: u64,
    },
    /// A TRANSFER commit: authority moved (unreachable in phase 2).
    #[error("authority moved at commit {slot}")]
    AuthorityMoved {
        /// The slot.
        slot: u64,
    },
    /// A commit kind or field this version does not publish.
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    /// The floor of `state/pins` records another hash at a published height.
    #[error("the rollback floor holds another hash at commit {slot}")]
    FloorFork {
        /// The height.
        slot: u64,
    },
    /// The floor of `state/pins` is above the commit just confirmed: the
    /// publisher is sending below the floor (Fable N-7). The floor is raised
    /// only for a commit the bucket holds, so something raised it past this
    /// publisher's own chain; nothing more is sent until an operator looks.
    #[error("the rollback floor {floor} is above the published commit {slot}")]
    FloorAbovePublished {
        /// The commit just confirmed.
        slot: u64,
        /// The floor's `max_commit_seq`.
        floor: u64,
    },
    /// The collector found an object referenced whose bucket copy is gone, and
    /// there is no local copy that verifies to put back. Nothing more is sent:
    /// a loud halt, never a silent skip (M17 A1).
    #[error("{key} is referenced, gone from the bucket and has no local copy that verifies")]
    ReferencedObjectLost {
        /// The bucket key.
        key: String,
    },
    /// A local read failed in a way that is not "gone".
    #[error("local store: {0}")]
    Local(String),
}

impl StopReason {
    /// True for the reasons M8 turns into a read-only volume.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::LocalObjectMissing { .. }
                | Self::ReferencedObjectLost { .. }
                | Self::FloorFork { .. }
                | Self::FloorAbovePublished { .. }
        )
    }
}

/// What the publisher is doing.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PublishState {
    /// Built or raced; nothing is sent until [`Publisher::begin`].
    Idle,
    /// Publishing the backlog before the EPOCH (no head, no evidence).
    Backlog,
    /// The EPOCH is confirmed; publishing as the commits come.
    Live,
    /// Stopped for a reason; the pins stay.
    Stopped(StopReason),
    /// The lease or a commit slot says another owner has the volume.
    Fenced,
    /// A test hook killed it: no request leaves.
    Dead,
}

impl PublishState {
    /// True when M8 should make the volume read-only.
    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::Stopped(r) if r.is_fatal())
    }
}

const S_IDLE: u8 = 0;
const S_BACKLOG: u8 = 1;
const S_LIVE: u8 = 2;
const S_STOPPED: u8 = 3;
const S_FENCED: u8 = 4;
const S_DEAD: u8 = 5;

/// Why a call of the publisher failed.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    /// `begin` while the publisher is not `Idle`.
    #[error("the publisher is not idle")]
    NotIdle,
    /// `confirm` while the publisher is not in `Backlog`.
    #[error("the publisher is not in the backlog state")]
    NotBacklog,
    /// The base of `begin` is not what the bucket holds at that slot.
    #[error("the bucket does not hold the reconciled tip {slot} byte for byte: {why}")]
    BaseMismatch {
        /// The slot.
        slot: u64,
        /// What differs.
        why: &'static str,
    },
    /// A bucket read failed (retry the attach step).
    #[error("{op}: {source}")]
    Store {
        /// The step.
        op: &'static str,
        /// The client's error.
        #[source]
        source: Error,
    },
    /// A local read or write failed.
    #[error("{op}: {source}")]
    Local {
        /// The step.
        op: &'static str,
        /// The error.
        #[source]
        source: Error,
    },
    /// Publication stopped.
    #[error("publication stopped: {0}")]
    Stopped(StopReason),
    /// Another owner has the volume.
    #[error("fenced")]
    Fenced,
    /// A lower-epoch commit of an earlier tenure holds `slot`: the bucket moved
    /// after the tip was read. Reconcile again and call `begin` again.
    #[error("the bucket moved: commit {slot} (epoch {epoch}) is not ours; reconcile again")]
    Raced {
        /// The slot.
        slot: u64,
        /// The occupant's epoch.
        epoch: u64,
    },
    /// The token was refused.
    #[error("confirmation refused: {0}")]
    Token(#[from] TokenError),
    /// The claimed EPOCH slot is not the one right after the published tip:
    /// the backlog was not drained first.
    #[error("the EPOCH took slot {slot} but the published tip is {tip}")]
    SlotMismatch {
        /// The EPOCH's slot.
        slot: u64,
        /// The publisher's tip.
        tip: u64,
    },
    /// The hook or a shutdown ended the call.
    #[error("the publisher is shut down")]
    Closed,
}

/// The result of [`Publisher::drain`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Drained {
    /// The authority tip reached the target.
    Done,
    /// The bound ran out first; the tip is where publication stands.
    TimedOut {
        /// The authority tip now.
        tip: CommitSeq,
    },
}

/// Counters, one per distinct cause, incremented after the effect.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) objects_put: AtomicU64,
    pub(crate) objects_exists_ok: AtomicU64,
    pub(crate) head_checks: AtomicU64,
    pub(crate) commits_put: AtomicU64,
    pub(crate) commit_412_equal: AtomicU64,
    pub(crate) retries_transient: AtomicU64,
    pub(crate) retries_refused: AtomicU64,
    pub(crate) head_put: AtomicU64,
    pub(crate) head_failed: AtomicU64,
    pub(crate) evidence_put: AtomicU64,
    pub(crate) evidence_collided: AtomicU64,
    pub(crate) floor_io: AtomicU64,
    pub(crate) hint_io: AtomicU64,
    pub(crate) permits: AtomicU64,
    pub(crate) reading_max: AtomicU64,
    pub(crate) repair_puts: AtomicU64,
    pub(crate) repairs_done: AtomicU64,
    pub(crate) repairs_lost: AtomicU64,
}

/// A copy of the counters.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CounterSnapshot {
    /// Objects uploaded (created).
    pub objects_put: u64,
    /// Objects found already present with the right size.
    pub objects_exists_ok: u64,
    /// HEAD checks of objects.
    pub head_checks: u64,
    /// Commits created.
    pub commits_put: u64,
    /// Commit PUTs answered 412 with our own bytes.
    pub commit_412_equal: u64,
    /// Transient failures retried.
    pub retries_transient: u64,
    /// Refused (403 and the like) calls retried.
    pub retries_refused: u64,
    /// `head` PUTs that succeeded.
    pub head_put: u64,
    /// `head` PUTs that failed.
    pub head_failed: u64,
    /// Evidence objects uploaded.
    pub evidence_put: u64,
    /// Evidence 412s with another size (a missing G12 seed).
    pub evidence_collided: u64,
    /// Floor raises that failed with `Io`.
    pub floor_io: u64,
    /// Hint writes that failed.
    pub hint_io: u64,
    /// Permits the gate minted: calls the publisher started. Constant after a
    /// latch (the fence tests assert that).
    pub permits: u64,
    /// Repair PUTs that created an object the collector found referenced.
    pub repair_puts: u64,
    /// Repairs confirmed (HEAD 200 with the local size).
    pub repairs_done: u64,
    /// Repairs given up: no local copy that verifies, or another size.
    pub repairs_lost: u64,
}

/// A snapshot for the status.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PublishStatus {
    /// The state.
    pub state: PublishState,
    /// The newest commit confirmed on the authority.
    pub authority_tip: Option<CommitSeq>,
    /// Journal bytes admitted after the authority tip's cut.
    pub unsynced: u64,
    /// `B_max` (0 = none).
    pub unsynced_max: u64,
    /// Bytes per second of the last publications.
    pub drain_rate: Option<u64>,
    /// Commits still pinned as unpublished.
    pub pinned: usize,
    /// `bytes_admitted` edges waiting for their commit (pruned at P5).
    pub edges: usize,
    /// The most object bytes the upload workers held in memory at once.
    pub reading_max: u64,
    /// Repairs asked for and not finished (queued, not due, or running).
    pub repairs_queued: usize,
    /// The counters.
    pub counters: CounterSnapshot,
}

/// What a [`Publisher`] is built from.
pub struct PublishDeps {
    /// Scoped to the volume (`Backend::for_volume`).
    pub backend: Backend,
    /// The lease (M6).
    pub auth: Authority,
    /// The clock the lease runs on.
    pub clock: Arc<dyn Clock>,
    /// The local commit store.
    pub commits: Arc<dyn CommitStore>,
    /// The volume's commit codec.
    pub codec: Arc<dyn CommitCodec>,
    /// Floor and pins.
    pub dir: Arc<dyn VolumeDir>,
    /// The local evidence objects.
    pub gc: Arc<dyn GcStateStore>,
    /// Sealed local files.
    pub local: Arc<dyn LocalObjects>,
    /// The admission counter.
    pub admitted: Arc<dyn AdmittedBytes>,
    /// `state/sync`.
    pub hint: Arc<dyn SyncHintStore>,
    /// The test hook.
    pub points: Arc<dyn PublishPoints>,
}

/// Knobs of the publisher.
#[derive(Clone, Copy, Debug)]
pub struct PublishConfig {
    /// `B_max` in bytes (`volume.json` `commit.unsynced_max`); 0 = no cap.
    pub unsynced_max: u64,
    /// Bytes of objects read and in flight at once (the client's
    /// `upload_inflight_max`).
    pub inflight_budget: u64,
    /// Upload worker threads.
    pub workers: usize,
}

impl PublishConfig {
    /// The configuration for `backend`: its own byte cap, and at most
    /// [`MAX_UPLOAD_WORKERS`] threads within its PUT window.
    pub fn for_backend(unsynced_max: u64, backend: &Backend) -> Self {
        let c = backend.asynch().config();
        Self {
            unsynced_max,
            inflight_budget: c.upload_inflight_max,
            workers: c.window_max.clamp(1, MAX_UPLOAD_WORKERS),
        }
    }
}

/// A command from `begin` to the main thread.
pub(crate) struct BeginCmd {
    pub(crate) gen: u64,
    pub(crate) tip: CommitSeq,
    pub(crate) tip_hash: [u8; 32],
    pub(crate) tip_epoch: Epoch,
    pub(crate) prev_runs: HashSet<ObjId>,
    /// The admission figure the entries above the tip are measured from: what
    /// an entry with no edge (an EPOCH, a CONFIG) stores at its P5.
    pub(crate) admitted: u64,
}

/// One object upload for a worker.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Task {
    pub(crate) gen: u64,
    pub(crate) obj: ObjRef,
    pub(crate) len: u64,
    /// HEAD first (recovered, retried, large, or not provably fresh).
    pub(crate) head_first: bool,
}

/// State shared by `begin`, `committed`, the workers and `main`. Short
/// critical sections only; never held across I/O.
#[derive(Default)]
pub(crate) struct Core {
    pub(crate) gen: u64,
    pub(crate) cmd: Option<BeginCmd>,
    /// `seq -> bytes_admitted` of commits the coordinator reported.
    pub(crate) edges: BTreeMap<u64, u64>,
    pub(crate) present: HashSet<ObjRef>,
    pub(crate) tasks: VecDeque<Task>,
    pub(crate) inflight: HashSet<ObjRef>,
    pub(crate) inflight_bytes: u64,
    /// Bytes of the objects the workers hold in memory now, file-backed ones
    /// apart: taken at pop time, at most the budget or one object.
    pub(crate) reading: u64,
    /// What the one file-backed upload that runs can hold in memory (0: none
    /// runs). Its own room, so a long upload does not block the others.
    pub(crate) reading_file: u64,
    /// The repairs the collector asked for, by object (M17 A1). Scoped by the
    /// collector's generation and `gen`: a reset discards them all.
    pub(crate) repairs: BTreeMap<ObjRef, RepairEntry>,
    /// Repairs a worker runs now (at most [`REPAIR_CONCURRENCY`]).
    pub(crate) repair_running: usize,
    /// The collector's HEAD asks, by object.
    pub(crate) head_asks: BTreeMap<ObjRef, HeadEntry>,
}

/// The most repair-class requests (repairs and the collector's HEADs) the
/// upload workers run at once: a queue of thousands cannot take the workers
/// from publication (S1).
pub(crate) const REPAIR_CONCURRENCY: usize = 2;

/// Where a repair stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RepairState {
    /// Waiting for its due time or a worker.
    Queued,
    /// A worker runs it.
    Running,
    /// Confirmed on the bucket with the local size.
    Done,
    /// Cannot be repaired (publication stopped loudly).
    Lost,
}

/// One repair task: what the collector asked, and when it may start.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RepairEntry {
    /// The collector's generation of the ask.
    pub(crate) gen: lunix_gc::remote::ports::Gen,
    /// The publisher's own generation when it was asked (`Core::gen`).
    pub(crate) core_gen: u64,
    /// Not before this time on the clock; later after a retried request.
    pub(crate) due: Duration,
    /// Attempts that failed (for the backoff, never slept).
    pub(crate) attempt: u32,
    pub(crate) state: RepairState,
}

/// One HEAD ask of the collector.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HeadEntry {
    pub(crate) core_gen: u64,
    pub(crate) due: Duration,
    pub(crate) state: HeadState,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HeadState {
    Queued,
    Running,
    /// Answered; taken by the next ask.
    Answered(lunix_gc::remote::ports::ObjHead),
}

pub(crate) struct Shared {
    pub(crate) d: PublishDeps,
    /// The probe of [`Publisher::set_distrusted`]; swapped only while `Idle`.
    distrusted: Mutex<Arc<dyn Distrusted>>,
    /// The whole-file check before a repair PUT ([`Publisher::set_repair_verify`]).
    pub(crate) verify: Mutex<Arc<dyn LocalVerify>>,
    /// Where a repair's put and loss are told ([`Publisher::set_repair_events`]).
    pub(crate) repair_events: Mutex<Arc<dyn RepairEvents>>,
    pub(crate) cfg: PublishConfig,
    pub(crate) net: Net,
    pub(crate) pins: Mutex<BTreeSet<u64>>,
    pub(crate) core: Mutex<Core>,
    /// Wakes `main`, the workers and the aux threads.
    pub(crate) bell: Condvar,
    /// Wakes `drain` (waits on `core`).
    pub(crate) done: Condvar,
    state: AtomicU8,
    state_lock: Mutex<()>,
    reason: Mutex<Option<StopReason>>,
    raced: Mutex<Option<(u64, u64)>>,
    pub(crate) stop: AtomicBool,
    pub(crate) dead: AtomicBool,
    /// Authority tip + 1 (0 = none).
    pub(crate) tip_plus1: AtomicU64,
    pub(crate) pub_admitted: AtomicU64,
    pub(crate) drain_rate: AtomicU64,
    pub(crate) pub_created_at: AtomicU64,
    pub(crate) head_target: AtomicU64,
    pub(crate) evidence_high: AtomicU64,
    pub(crate) tip_info: Mutex<(CommitSeq, [u8; 32])>,
    /// One writer of `state/sync` at a time, snapshot and store together.
    pub(crate) hint_lock: Mutex<()>,
    /// The claimed EPOCH slot + 1 (0 = none yet).
    pub(crate) claimed_slot: AtomicU64,
    pub(crate) c: Counters,
}

/// Why a thread must stop what it is doing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Halt {
    Shutdown,
    Dead,
    Fenced,
    Stopped,
    /// `Raced`: back to `Idle`, keep running.
    Idle,
}

/// Why no permit is minted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Denied {
    Halt(Halt),
    /// The lease says not now.
    Wait,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Class {
    Object,
    Commit,
    Aux,
}

impl Shared {
    pub(crate) fn state_u8(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    /// Terminal precedence: Dead > fatal Stopped > Fenced > Stopped. A fatal
    /// stop (`LocalObjectMissing`, `FloorFork`) is never hidden by a fence, and
    /// a fence is never overwritten by an ordinary stop.
    fn rank(state: u8, fatal: bool) -> u8 {
        match state {
            S_STOPPED if fatal => 5,
            S_STOPPED => 3,
            S_FENCED => 4,
            S_DEAD => 6,
            _ => 0,
        }
    }

    /// A transition between the non-terminal states (`Idle`, `Backlog`,
    /// `Live`): only from `from`, never out of a terminal state. All writers
    /// of the state byte hold `state_lock`, so the check and the store are one
    /// step (readers stay lock-free).
    pub(crate) fn transition(&self, from: &[u8], to: u8) -> bool {
        let _g = lock(&self.state_lock);
        let cur = self.state_u8();
        if !from.contains(&cur) {
            return false;
        }
        self.state.store(to, Ordering::SeqCst);
        self.bell.notify_all();
        self.done.notify_all();
        true
    }

    /// Enters a terminal state if it outranks the current one. The first
    /// reason of a rank wins.
    pub(crate) fn raise(&self, to: u8, reason: Option<StopReason>) -> bool {
        let _g = lock(&self.state_lock);
        let cur = self.state_u8();
        let cur_fatal = cur == S_STOPPED
            && lock(&self.reason)
                .as_ref()
                .is_some_and(StopReason::is_fatal);
        let new_fatal = reason.as_ref().is_some_and(StopReason::is_fatal);
        let (cr, nr) = (Self::rank(cur, cur_fatal), Self::rank(to, new_fatal));
        if nr <= cr {
            return false;
        }
        if let Some(r) = reason {
            *lock(&self.reason) = Some(r);
        }
        self.state.store(to, Ordering::SeqCst);
        self.bell.notify_all();
        self.done.notify_all();
        true
    }

    pub(crate) fn public_state(&self) -> PublishState {
        match self.state_u8() {
            S_IDLE => PublishState::Idle,
            S_BACKLOG => PublishState::Backlog,
            S_LIVE => PublishState::Live,
            S_STOPPED => PublishState::Stopped(
                lock(&self.reason)
                    .clone()
                    .unwrap_or(StopReason::Local("unknown".into())),
            ),
            S_FENCED => PublishState::Fenced,
            _ => PublishState::Dead,
        }
    }

    /// Stops publication for good (until the process restarts). A fatal reason
    /// outranks a fence, a fence outranks an ordinary stop (`raise`).
    pub(crate) fn stop_with(&self, reason: StopReason) -> Halt {
        if reason.is_fatal() {
            tracing::error!(%reason, "publication stopped; the volume needs an operator");
        } else {
            tracing::error!(%reason, "publication stopped");
        }
        self.raise(S_STOPPED, Some(reason));
        Halt::Stopped
    }

    pub(crate) fn latch_fenced(&self) -> Halt {
        if self.raise(S_FENCED, None) {
            tracing::error!(epoch = self.d.auth.epoch().0, "fenced: publication stops");
        }
        Halt::Fenced
    }

    /// The test hook and the process-level crash point share this.
    pub(crate) fn hit(&self, name: &'static str) -> std::result::Result<(), Halt> {
        match self.d.points.hit(name) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(point = name, error = %e, "publisher killed by the hook");
                self.dead.store(true, Ordering::SeqCst);
                self.raise(S_DEAD, None);
                Err(Halt::Dead)
            }
        }
    }

    pub(crate) fn halted(&self) -> Option<Halt> {
        if self.dead.load(Ordering::SeqCst) {
            return Some(Halt::Dead);
        }
        if self.stop.load(Ordering::SeqCst) {
            return Some(Halt::Shutdown);
        }
        match self.state_u8() {
            S_STOPPED => Some(Halt::Stopped),
            S_FENCED => Some(Halt::Fenced),
            S_DEAD => Some(Halt::Dead),
            _ => None,
        }
    }

    /// Why no permit of `class` would be minted now; `None` when one would.
    /// Atomics and short locks only, none held across a request.
    pub(crate) fn denied(&self, class: Class) -> Option<Denied> {
        if let Some(h) = self.halted() {
            return Some(Denied::Halt(h));
        }
        let st = self.state_u8();
        let wait = match self.d.auth.fence() {
            FenceState::Fenced => return Some(Denied::Halt(self.latch_fenced())),
            FenceState::Fencing { .. } => true,
            FenceState::Claiming => class == Class::Aux,
            FenceState::Live => class == Class::Aux && st != S_LIVE,
        };
        if st == S_IDLE {
            return Some(Denied::Halt(Halt::Idle));
        }
        wait.then_some(Denied::Wait)
    }

    /// The gate: a permit for one call, or the reason to stop. Waits (on the
    /// clock) while the lease says not now.
    pub(crate) fn permit(&self, class: Class) -> std::result::Result<Permit, Halt> {
        loop {
            match self.denied(class) {
                None => {
                    self.c.permits.fetch_add(1, Ordering::SeqCst);
                    return Ok(Permit::mint());
                }
                Some(Denied::Halt(h)) => return Err(h),
                Some(Denied::Wait) => self.nap(),
            }
        }
    }

    /// True when a large upload of an object, started under the publisher
    /// generation `gen`, must stop.
    pub(crate) fn upload_must_stop(&self, gen: u64) -> bool {
        lock(&self.core).gen != gen || self.denied(Class::Object).is_some()
    }

    /// Sleeps on the clock for at most [`WAIT_SLICE`] and at most `ttl / 10`.
    pub(crate) fn nap(&self) {
        let ttl_tenth = self.d.auth.config().ttl / 10;
        self.d.clock.sleep(ttl_tenth.min(WAIT_SLICE));
    }

    /// The length of backoff `attempt` (0-based).
    pub(crate) fn backoff_len(&self, attempt: u32) -> Duration {
        let c = self.d.backend.asynch().config();
        let shift = attempt.min(16);
        c.backoff_base
            .saturating_mul(1u32 << shift)
            .min(c.backoff_max)
    }

    /// Backoff `attempt` (0-based) on the clock, in slices.
    pub(crate) fn backoff(&self, attempt: u32) {
        let mut left = self.backoff_len(attempt);
        while !left.is_zero() && self.halted().is_none() {
            let s = left.min(WAIT_SLICE);
            self.d.clock.sleep(s);
            left = left.saturating_sub(s);
        }
    }

    pub(crate) fn go_idle_raced(&self, slot: u64, epoch: u64) {
        *lock(&self.raced) = Some((slot, epoch));
        {
            let mut core = lock(&self.core);
            core.gen = core.gen.wrapping_add(1);
            core.tasks.clear();
            core.inflight.clear();
            core.inflight_bytes = 0;
            core.present.clear();
            core.cmd = None;
            // Results scoped by the generation are discarded; the collector
            // asks again (level-triggered).
            core.repairs.clear();
            core.head_asks.clear();
        }
        self.transition(&[S_BACKLOG, S_LIVE], S_IDLE);
    }
}

/// The observer, the pin source and the pressure source of one publisher: one
/// `Arc<Shared>`, three trait objects.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handle")
    }
}

impl CommitObserver for Handle {
    fn committed(&self, info: &CommitPublished) {
        let sh = &self.0;
        // P1: the pin first, so GC and the merge retire never see the commit
        // unpinned (the coordinator mutex orders this before C7 and C10).
        {
            let mut pins = lock(&sh.pins);
            // A commit at or below the published tip was published before this
            // late call: it takes no pin (P5 drops the pin and raises
            // `tip_plus1` under this same lock). The commit at the tip still
            // brings its edge: P5 may have taken the previous commit's figure
            // for it, which the late edge raises (R-4).
            let tip1 = sh.tip_plus1.load(Ordering::SeqCst);
            if info.commit_seq.0 < tip1 {
                if info.commit_seq.0.saturating_add(1) == tip1 {
                    sh.pub_admitted
                        .fetch_max(info.bytes_admitted, Ordering::SeqCst);
                }
                return;
            }
            pins.insert(info.commit_seq.0);
        }
        if point!(sh, "sync.enqueue.after_pin").is_err() {
            return;
        }
        {
            let mut core = lock(&sh.core);
            // The tip is read under the core lock, where P5 takes the edge it
            // consumes after it raised the tip: an edge is either inserted
            // before that read (and consumed) or sees the raised tip here.
            let tip1 = sh.tip_plus1.load(Ordering::SeqCst);
            if info.commit_seq.0 >= tip1 {
                core.edges.insert(info.commit_seq.0, info.bytes_admitted);
            } else if info.commit_seq.0.saturating_add(1) == tip1 {
                sh.pub_admitted
                    .fetch_max(info.bytes_admitted, Ordering::SeqCst);
            }
        }
        sh.bell.notify_all();
    }
}

impl PinSource for Handle {
    fn roots(&self) -> Result<Vec<PinRoot>> {
        let set = self.0.pins.lock().map_err(|_| Error::Corrupt {
            what: "pins",
            detail: "the unpublished pin set is poisoned",
        })?;
        Ok(set
            .iter()
            .map(|&s| PinRoot {
                kind: PinKind::Unpublished,
                name: CommitSeq(s).to_string(),
                commit_seq: CommitSeq(s),
                deadline: None,
            })
            .collect())
    }
}

/// The repair objects the collector can ask for: segments and map packs.
/// Index runs are re-PUT by the FULL that names them; commits are not
/// referenced by marks.
fn repair_obj(obj: lunix_gc::ObjectRef) -> Option<ObjRef> {
    match obj {
        lunix_gc::ObjectRef::Segment(s) => Some(ObjRef::Segment(s)),
        lunix_gc::ObjectRef::Pack(p) => Some(ObjRef::MapPack(p)),
        lunix_gc::ObjectRef::Run(_) | lunix_gc::ObjectRef::Commit(_) => None,
    }
}

impl Handle {
    /// True while the publisher can run a request: `Backlog` or `Live`, not
    /// stopped, fenced, dead or shut down.
    fn can_run(&self) -> bool {
        let sh = &self.0;
        sh.halted().is_none() && matches!(sh.state_u8(), S_BACKLOG | S_LIVE)
    }
}

/// The repair port the half holds: the publisher's state by `Weak`.
struct WeakSink(std::sync::Weak<Shared>);

impl lunix_gc::remote::ports::RepairSink for WeakSink {
    fn repair(
        &self,
        obj: lunix_gc::ObjectRef,
        gen: lunix_gc::remote::ports::Gen,
        not_before: Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        match self.0.upgrade() {
            Some(sh) => Handle(sh).repair(obj, gen, not_before),
            None => lunix_gc::remote::ports::RepairAnswer::Pending,
        }
    }

    fn head_object(
        &self,
        obj: lunix_gc::ObjectRef,
        not_before: Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        match self.0.upgrade() {
            Some(sh) => Handle(sh).head_object(obj, not_before),
            None => lunix_gc::remote::ports::ObjHead::Pending,
        }
    }

    fn withdraw(&self, obj: lunix_gc::ObjectRef, gen: lunix_gc::remote::ports::Gen) {
        if let Some(sh) = self.0.upgrade() {
            Handle(sh).withdraw(obj, gen);
        }
    }
}

impl lunix_gc::remote::ports::RepairSink for Handle {
    /// Level-triggered and non-blocking (the collector holds its mutex): the
    /// first ask of a generation queues the repair, later asks read its
    /// state. A result of another generation, or of a reset publisher, is
    /// discarded and the repair starts again. Never trusts `core.present`
    /// (M2): a worker HEADs.
    fn repair(
        &self,
        obj: lunix_gc::ObjectRef,
        gen: lunix_gc::remote::ports::Gen,
        not_before: Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        use lunix_gc::remote::ports::RepairAnswer;
        let Some(obj) = repair_obj(obj) else {
            return RepairAnswer::Pending;
        };
        let sh = &self.0;
        let mut core = lock(&sh.core);
        let core_gen = core.gen;
        if let Some(e) = core.repairs.get(&obj) {
            if e.gen == gen && e.core_gen == core_gen {
                return match e.state {
                    RepairState::Done => RepairAnswer::Done,
                    RepairState::Lost => RepairAnswer::Lost,
                    RepairState::Queued | RepairState::Running => RepairAnswer::Pending,
                };
            }
            if e.state == RepairState::Running && e.core_gen == core_gen {
                // A worker still runs the old ask: its result is discarded
                // when it lands (it finds another generation); the new ask
                // waits for the slot.
                return RepairAnswer::Pending;
            }
        }
        if !self.can_run() {
            return RepairAnswer::Pending;
        }
        // The bucket copy of an object asked for again is not trusted.
        core.present.remove(&obj);
        core.repairs.insert(
            obj,
            RepairEntry {
                gen,
                core_gen,
                due: not_before,
                attempt: 0,
                state: RepairState::Queued,
            },
        );
        drop(core);
        sh.bell.notify_all();
        RepairAnswer::Pending
    }

    /// Removes the ask of `gen`: a worker that runs it finds no entry when it
    /// lands and its result is discarded (`run_repair`).
    fn withdraw(&self, obj: lunix_gc::ObjectRef, gen: lunix_gc::remote::ports::Gen) {
        let Some(obj) = repair_obj(obj) else {
            return;
        };
        let mut core = lock(&self.0.core);
        if core.repairs.get(&obj).is_some_and(|e| e.gen == gen) {
            core.repairs.remove(&obj);
        }
    }

    fn head_object(
        &self,
        obj: lunix_gc::ObjectRef,
        not_before: Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        use lunix_gc::remote::ports::ObjHead;
        let Some(obj) = repair_obj(obj) else {
            return ObjHead::Pending;
        };
        let sh = &self.0;
        let mut core = lock(&sh.core);
        let core_gen = core.gen;
        // An ask is bound to the not-before time it was made under: a HEAD that
        // ran before `not_before` (a DELETE may have landed since) answers
        // nothing for this ask and is asked again.
        match core.head_asks.get(&obj).copied() {
            Some(HeadEntry {
                core_gen: g,
                due,
                state: HeadState::Answered(a),
            }) if g == core_gen && due >= not_before => {
                core.head_asks.remove(&obj);
                return a;
            }
            Some(e) if e.core_gen == core_gen && e.due >= not_before => return ObjHead::Pending,
            _ => {}
        }
        if !self.can_run() {
            return ObjHead::Pending;
        }
        core.head_asks.insert(
            obj,
            HeadEntry {
                core_gen,
                due: not_before,
                state: HeadState::Queued,
            },
        );
        drop(core);
        sh.bell.notify_all();
        ObjHead::Pending
    }
}

impl SpacePressure for Handle {
    fn unsynced_bytes(&self) -> u64 {
        self.0
            .d
            .admitted
            .admitted()
            .saturating_sub(self.0.pub_admitted.load(Ordering::SeqCst))
    }

    fn unsynced_max(&self) -> u64 {
        self.0.cfg.unsynced_max
    }

    fn drain_rate(&self) -> Option<u64> {
        match self.0.drain_rate.load(Ordering::SeqCst) {
            0 => None,
            r => Some(r),
        }
    }
}

/// Stops publication with a reason when a thread dies by panic (a worker's
/// object would otherwise stay in flight for ever, the state `Live`).
struct ThreadGuard(Arc<Shared>, &'static str);

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0
                .stop_with(StopReason::Local(format!("the {} thread panicked", self.1)));
        }
    }
}

/// The publisher: one per engine open (the engine holds its three `Arc`s from
/// then on). Threads are owned and joined on drop.
pub struct Publisher {
    sh: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for Publisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Publisher")
            .field("state", &self.sh.public_state())
            .finish_non_exhaustive()
    }
}

impl Publisher {
    /// Scans the local chain and pins every FULL above the rollback floor
    /// (never from `state/sync`), starts the threads, and sends nothing until
    /// [`begin`](Self::begin).
    ///
    /// # Errors
    /// [`PublishError::Local`] for a local read that failed.
    pub fn open(d: PublishDeps, cfg: PublishConfig) -> std::result::Result<Self, PublishError> {
        let local_err = |op| move |source| PublishError::Local { op, source };
        let floor = d
            .dir
            .rollback_floor()
            .map_err(local_err("read the rollback floor"))?;
        let infos = d.commits.list().map_err(local_err("list local commits"))?;
        let mut pins = BTreeSet::new();
        for info in infos {
            if floor.is_some_and(|f| info.seq <= f.max_commit_seq) {
                continue;
            }
            let bytes = d
                .commits
                .get(info.seq)
                .map_err(local_err("read a local commit"))?;
            let c = d
                .codec
                .open_commit(info.seq, &bytes)
                .map_err(local_err("open a local commit"))?;
            if matches!(c, Commit::Full(_)) {
                pins.insert(info.seq.0);
            }
        }
        let evidence_high = d
            .hint
            .load()
            .map_err(local_err("read state/sync"))?
            .map_or(0, |h| h.evidence_high);
        let net = Net::new(d.backend.clone());
        let workers = cfg.workers.clamp(1, MAX_UPLOAD_WORKERS);
        let sh = Arc::new(Shared {
            d,
            distrusted: Mutex::new(Arc::new(TrustAll)),
            verify: Mutex::new(Arc::new(NoVerify)),
            repair_events: Mutex::new(Arc::new(NoRepairEvents)),
            cfg,
            net,
            pins: Mutex::new(pins),
            core: Mutex::new(Core::default()),
            bell: Condvar::new(),
            done: Condvar::new(),
            state: AtomicU8::new(S_IDLE),
            state_lock: Mutex::new(()),
            reason: Mutex::new(None),
            raced: Mutex::new(None),
            stop: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            tip_plus1: AtomicU64::new(0),
            pub_admitted: AtomicU64::new(0),
            drain_rate: AtomicU64::new(0),
            pub_created_at: AtomicU64::new(0),
            head_target: AtomicU64::new(0),
            evidence_high: AtomicU64::new(evidence_high),
            tip_info: Mutex::new((CommitSeq(0), [0; 32])),
            hint_lock: Mutex::new(()),
            claimed_slot: AtomicU64::new(0),
            c: Counters::default(),
        });
        let mut threads: Vec<JoinHandle<()>> = Vec::new();
        let mut plan: Vec<(String, Box<dyn FnOnce() + Send>)> = Vec::new();
        {
            let s = sh.clone();
            plan.push((
                "pub-main".into(),
                Box::new(move || {
                    let _g = ThreadGuard(s.clone(), "main");
                    core::run(s);
                }),
            ));
        }
        for i in 0..workers {
            let s = sh.clone();
            plan.push((
                format!("pub-up-{i}"),
                Box::new(move || {
                    let _g = ThreadGuard(s.clone(), "upload");
                    pool::run(s);
                }),
            ));
        }
        {
            let s = sh.clone();
            plan.push((
                "pub-head".into(),
                Box::new(move || {
                    let _g = ThreadGuard(s.clone(), "head");
                    aux::head_loop(s);
                }),
            ));
        }
        {
            let s = sh.clone();
            plan.push((
                "pub-evidence".into(),
                Box::new(move || {
                    let _g = ThreadGuard(s.clone(), "evidence");
                    aux::evidence_loop(s);
                }),
            ));
        }
        for (name, f) in plan {
            match std::thread::Builder::new().name(name).spawn(f) {
                Ok(t) => threads.push(t),
                Err(e) => {
                    // Stop what already runs: no thread outlives a failed open.
                    sh.stop.store(true, Ordering::SeqCst);
                    sh.bell.notify_all();
                    for t in threads {
                        let _ = t.join();
                    }
                    return Err(PublishError::Local {
                        op: "spawn a publisher thread",
                        source: Error::Io(e),
                    });
                }
            }
        }
        Ok(Self { sh, threads })
    }

    /// Installs the probe of objects whose bucket copy cannot be trusted (see
    /// [`Distrusted`]); the default trusts every object. Only while the
    /// publisher is `Idle`, so no dispatch runs under a half-installed probe.
    ///
    /// # Errors
    /// [`PublishError::NotIdle`].
    pub fn set_distrusted(
        &self,
        probe: Arc<dyn Distrusted>,
    ) -> std::result::Result<(), PublishError> {
        let _g = lock(&self.sh.state_lock);
        if self.sh.state_u8() != S_IDLE {
            return Err(PublishError::NotIdle);
        }
        *lock(&self.sh.distrusted) = probe;
        Ok(())
    }

    /// Installs the whole-file check of local objects that runs before a
    /// repair PUT (see [`LocalVerify`]); the default refuses every object, so
    /// nothing unverified is ever put. Only while the publisher is `Idle`.
    ///
    /// # Errors
    /// [`PublishError::NotIdle`].
    pub fn set_repair_verify(
        &self,
        check: Arc<dyn LocalVerify>,
    ) -> std::result::Result<(), PublishError> {
        let _g = lock(&self.sh.state_lock);
        if self.sh.state_u8() != S_IDLE {
            return Err(PublishError::NotIdle);
        }
        *lock(&self.sh.verify) = check;
        Ok(())
    }

    /// Installs the listener for a repair's put and loss (the audit log of
    /// the daemon). A plain swap of a handle: allowed in any state.
    pub fn set_repair_events(&self, events: Arc<dyn RepairEvents>) {
        *lock(&self.sh.repair_events) = events;
    }

    /// The repair port to hand to the collector's half
    /// (`HalfWiring::repair`).
    ///
    /// The port holds the publisher's state weakly: the collector's half keeps
    /// it for the life of the engine, and the state holds clones of the local
    /// volume, whose `LOCK` must be free as soon as the publisher is gone. A
    /// port whose publisher is gone answers `Pending` (fail closed).
    pub fn repair_sink(&self) -> Arc<dyn lunix_gc::remote::ports::RepairSink> {
        Arc::new(WeakSink(Arc::downgrade(&self.sh)))
    }

    /// Whether `obj` is in the set of objects this tenure knows to be on the
    /// bucket (the set a later FULL's dispatch trusts). Tests only: a repair
    /// that was confirmed must have put the object there (once per tenure).
    #[cfg(feature = "testsupport")]
    pub fn knows_present(&self, obj: ObjRef) -> bool {
        lock(&self.sh.core).present.contains(&obj)
    }

    /// The observer to hand to the coordinator.
    pub fn observer(&self) -> Arc<dyn CommitObserver> {
        Arc::new(Handle(self.sh.clone()))
    }

    /// The pin source to hand to GC and the index merge.
    pub fn pins(&self) -> Arc<dyn PinSource> {
        Arc::new(Handle(self.sh.clone()))
    }

    /// The pressure source to hand to the space gate.
    pub fn pressure(&self) -> Arc<dyn SpacePressure> {
        Arc::new(Handle(self.sh.clone()))
    }

    /// The state.
    pub fn state(&self) -> PublishState {
        self.sh.public_state()
    }

    /// Starts publication from `base`, the commit the caller's reconcile says
    /// local and bucket share. The publisher proves it itself: one GET of
    /// `commits/<base>`, authenticated, byte-hashed, compared with the local
    /// commit. Only then are pins up to `base` dropped and PUTs armed
    /// (Backlog mode). May be called again after [`PublishError::Raced`].
    ///
    /// `admitted_at_base` is the engine's admission figure at `base`: the
    /// bytes in commits at or below it. It seeds both the figure `unsynced` is
    /// measured from now and the one the P5 of an entry with no edge (an EPOCH,
    /// a CONFIG) stores, so a publisher that starts long after the engine
    /// opened (the live flip of a backend add) does not read every byte
    /// admitted since the open as unsynced. An attach right after an open
    /// passes 0: the engine's figure is the replayed tail then. A figure that
    /// is too low only makes `unsynced` read high.
    ///
    /// # Errors
    /// [`PublishError::NotIdle`], [`PublishError::BaseMismatch`],
    /// [`PublishError::Store`] for a failed read (nothing changed),
    /// [`PublishError::Local`].
    pub fn begin(
        &self,
        base: &ReconciledTip,
        admitted_at_base: u64,
    ) -> std::result::Result<(), PublishError> {
        let sh = &self.sh;
        if sh.state_u8() != S_IDLE {
            return Err(PublishError::NotIdle);
        }
        let link = *base.link();
        let seq = link.seq;
        let local_err = |op| move |source| PublishError::Local { op, source };
        let local_bytes =
            sh.d.commits
                .get(seq)
                .map_err(local_err("read the local base commit"))?;
        let local_hash = sh.d.codec.object_hash(&local_bytes);
        if local_hash != link.hash {
            return Err(PublishError::BaseMismatch {
                slot: seq.0,
                why: "the local commit is not the reconciled tip",
            });
        }
        let remote = RemoteCommitStore::new(sh.d.backend.clone());
        let remote_bytes = remote.fetch(seq).map_err(|source| {
            if source.kind() == lunix_iface::ErrorKind::NotFound {
                // Not a read failure: the bucket does not hold the base.
                PublishError::BaseMismatch {
                    slot: seq.0,
                    why: "the bucket has no such commit",
                }
            } else {
                PublishError::Store {
                    op: "read the base commit from the bucket",
                    source,
                }
            }
        })?;
        let base_commit =
            sh.d.codec
                .open_commit(seq, &remote_bytes)
                .map_err(|source| PublishError::Store {
                    op: "authenticate the base commit from the bucket",
                    source,
                })?;
        if sh.d.codec.object_hash(&remote_bytes) != local_hash {
            return Err(PublishError::BaseMismatch {
                slot: seq.0,
                why: "the bucket's commit differs from the local one",
            });
        }
        // The newest FULL at or below the base: its lists are on the bucket.
        let (present, prev_runs) = self.base_lists(seq)?;
        // Pins: drop up to the base, re-derive the rest from the store.
        let (floor_pins, highest) = self.local_fulls_above(seq)?;
        // A hint above the bucket is expected after a failed floor raise or a
        // lost PUT; only the floor check (R4) judges rollback.
        if let Ok(Some(h)) = sh.d.hint.load() {
            if h.tip > seq {
                tracing::warn!(
                    hint = h.tip.0,
                    base = seq.0,
                    "state/sync is above the bucket tip: ignored"
                );
            }
        }
        {
            // Replace under the lock; a pin `committed()` added for a commit
            // above everything the listing saw stays.
            let mut pins = lock(&sh.pins);
            let old = std::mem::take(&mut *pins);
            *pins = floor_pins;
            pins.extend(old.range(highest.saturating_add(1)..).copied());
            sh.tip_plus1
                .store(seq.0.saturating_add(1), Ordering::SeqCst);
        }
        *lock(&sh.raced) = None;
        {
            let mut core = lock(&sh.core);
            core.gen = core.gen.wrapping_add(1);
            core.edges.clear();
            core.tasks.clear();
            core.inflight.clear();
            core.inflight_bytes = 0;
            core.present = present;
            core.repairs.clear();
            core.head_asks.clear();
            let gen = core.gen;
            core.cmd = Some(BeginCmd {
                gen,
                tip: seq,
                tip_hash: local_hash,
                tip_epoch: base_commit.common().epoch,
                prev_runs,
                admitted: admitted_at_base,
            });
        }
        sh.tip_plus1
            .store(seq.0.saturating_add(1), Ordering::SeqCst);
        sh.pub_admitted.store(admitted_at_base, Ordering::SeqCst);
        sh.drain_rate.store(0, Ordering::SeqCst);
        *lock(&sh.tip_info) = (seq, local_hash);
        sh.d.auth.note_tip(seq);
        if !sh.transition(&[S_IDLE], S_BACKLOG) {
            // Stopped, fenced or killed while `begin` was reading.
            return Err(match sh.public_state() {
                PublishState::Stopped(r) => PublishError::Stopped(r),
                PublishState::Fenced => PublishError::Fenced,
                PublishState::Dead => PublishError::Closed,
                _ => PublishError::NotIdle,
            });
        }
        Ok(())
    }

    fn base_lists(
        &self,
        base: CommitSeq,
    ) -> std::result::Result<(HashSet<ObjRef>, HashSet<ObjId>), PublishError> {
        let sh = &self.sh;
        let mut s = base.0;
        loop {
            match sh.d.commits.get(CommitSeq(s)) {
                Ok(bytes) => {
                    let c =
                        sh.d.codec
                            .open_commit(CommitSeq(s), &bytes)
                            .map_err(|source| PublishError::Local {
                                op: "open a local commit",
                                source,
                            })?;
                    if let Commit::Full(f) = c {
                        let lists = core::full_lists(&f);
                        let runs = f.index_packs.iter().copied().collect();
                        return Ok((lists.into_iter().collect(), runs));
                    }
                }
                Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => {
                    return Ok((HashSet::new(), HashSet::new()));
                }
                Err(source) => {
                    return Err(PublishError::Local {
                        op: "read a local commit",
                        source,
                    })
                }
            }
            if s == 0 {
                return Ok((HashSet::new(), HashSet::new()));
            }
            s -= 1;
        }
    }

    fn local_fulls_above(
        &self,
        base: CommitSeq,
    ) -> std::result::Result<(BTreeSet<u64>, u64), PublishError> {
        let sh = &self.sh;
        let infos = sh.d.commits.list().map_err(|source| PublishError::Local {
            op: "list local commits",
            source,
        })?;
        let mut out = BTreeSet::new();
        let highest = infos.iter().map(|i| i.seq.0).max().unwrap_or(0);
        for info in infos.into_iter().filter(|i| i.seq > base) {
            let bytes =
                sh.d.commits
                    .get(info.seq)
                    .map_err(|source| PublishError::Local {
                        op: "read a local commit",
                        source,
                    })?;
            let c =
                sh.d.codec
                    .open_commit(info.seq, &bytes)
                    .map_err(|source| PublishError::Local {
                        op: "open a local commit",
                        source,
                    })?;
            if matches!(c, Commit::Full(_)) {
                out.insert(info.seq.0);
            }
        }
        Ok((out, highest))
    }

    /// Waits until the authority tip reaches `target` (backlog at attach, the
    /// final cut at detach) or `bound` runs out on the clock.
    ///
    /// # Errors
    /// [`PublishError::Stopped`], [`PublishError::Fenced`],
    /// [`PublishError::Raced`] (the publisher is `Idle` again; reconcile and
    /// `begin` again), [`PublishError::Closed`].
    pub fn drain(
        &self,
        target: CommitSeq,
        bound: Duration,
    ) -> std::result::Result<Drained, PublishError> {
        let sh = &self.sh;
        let start = sh.d.clock.monotonic();
        let mut core = lock(&sh.core);
        loop {
            if let Some((slot, epoch)) = lock(&sh.raced).take() {
                return Err(PublishError::Raced { slot, epoch });
            }
            match sh.state_u8() {
                S_STOPPED => {
                    let r = lock(&sh.reason)
                        .clone()
                        .unwrap_or(StopReason::Local("unknown".into()));
                    return Err(PublishError::Stopped(r));
                }
                S_FENCED => return Err(PublishError::Fenced),
                S_DEAD => return Err(PublishError::Closed),
                _ => {}
            }
            let tip = sh.tip_plus1.load(Ordering::SeqCst).saturating_sub(1);
            if sh.state_u8() != S_IDLE && sh.tip_plus1.load(Ordering::SeqCst) > 0 && tip >= target.0
            {
                return Ok(Drained::Done);
            }
            if sh.stop.load(Ordering::SeqCst) {
                return Err(PublishError::Closed);
            }
            if sh.d.clock.monotonic().saturating_sub(start) >= bound {
                return Ok(Drained::TimedOut {
                    tip: CommitSeq(tip),
                });
            }
            let (g, _) = sh
                .done
                .wait_timeout(core, BELL_TIMEOUT)
                .unwrap_or_else(|p| p.into_inner());
            core = g;
        }
    }

    /// The EPOCH of this attach is confirmed: the publisher goes `Live` (head
    /// and evidence start). `token.slot()` must be the slot right after the
    /// published tip: the backlog was drained first. The EPOCH itself is never
    /// PUT here; the main thread confirms it by GET and a byte comparison.
    ///
    /// # Errors
    /// [`PublishError::Token`], [`PublishError::SlotMismatch`],
    /// [`PublishError::NotIdle`] when not in `Backlog`.
    pub fn confirm(&self, token: &EpochConfirmed) -> std::result::Result<(), PublishError> {
        let sh = &self.sh;
        token.check(&sh.d.auth_volume(), &sh.d.auth)?;
        if sh.state_u8() != S_BACKLOG {
            return Err(match sh.public_state() {
                PublishState::Stopped(r) => PublishError::Stopped(r),
                PublishState::Fenced => PublishError::Fenced,
                _ => PublishError::NotBacklog,
            });
        }
        let tip = sh.tip_plus1.load(Ordering::SeqCst).saturating_sub(1);
        if token.slot().0 != tip.saturating_add(1) {
            return Err(PublishError::SlotMismatch {
                slot: token.slot().0,
                tip,
            });
        }
        sh.claimed_slot
            .store(token.slot().0.saturating_add(1), Ordering::SeqCst);
        if !sh.transition(&[S_BACKLOG], S_LIVE) {
            return Err(match sh.public_state() {
                PublishState::Stopped(r) => PublishError::Stopped(r),
                PublishState::Fenced => PublishError::Fenced,
                _ => PublishError::NotBacklog,
            });
        }
        Ok(())
    }

    /// `now - created_at` of the newest published commit (the RPO age).
    pub fn rpo_age(&self, wall: TimeMs) -> Option<Duration> {
        match self.sh.pub_created_at.load(Ordering::SeqCst) {
            0 => None,
            v => Some(Duration::from_millis(wall.0.saturating_sub(v - 1))),
        }
    }

    /// A snapshot for the status; atomics only.
    pub fn status(&self) -> PublishStatus {
        let sh = &self.sh;
        let h = Handle(sh.clone());
        let tip = sh.tip_plus1.load(Ordering::SeqCst);
        // One look at the core, its guard gone before the literal below takes
        // other locks (a guard in a field expression lives to the end of the
        // statement).
        let (edges, repairs_queued) = {
            let core = lock(&sh.core);
            let queued = core
                .repairs
                .values()
                .filter(|e| matches!(e.state, RepairState::Queued | RepairState::Running))
                .count();
            (core.edges.len(), queued)
        };
        PublishStatus {
            state: sh.public_state(),
            authority_tip: tip.checked_sub(1).map(CommitSeq),
            unsynced: h.unsynced_bytes(),
            unsynced_max: h.unsynced_max(),
            drain_rate: h.drain_rate(),
            pinned: lock(&sh.pins).len(),
            edges,
            reading_max: sh.c.reading_max.load(Ordering::SeqCst),
            repairs_queued,
            counters: sh.snapshot(),
        }
    }

    /// Stops the threads and waits for them. A large upload in flight is
    /// stopped within a fraction of a second; a small call in flight may delay
    /// this by up to the client's call cap.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.sh.stop.store(true, Ordering::SeqCst);
        self.sh.bell.notify_all();
        self.sh.done.notify_all();
        for t in self.threads.drain(..) {
            if t.join().is_err() {
                tracing::error!("a publisher thread panicked");
            }
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

impl Shared {
    /// The part of `objs` whose bucket copy cannot be trusted. Called outside
    /// every publisher lock: the probe may read a file or take the tier's own
    /// mutex.
    pub(crate) fn distrusted_of(&self, objs: &[ObjRef]) -> HashSet<ObjRef> {
        // An entry with no objects (a DELTA, an EPOCH) asks nothing: no probe,
        // so no list read.
        if objs.is_empty() {
            return HashSet::new();
        }
        let probe = Arc::clone(&lock(&self.distrusted));
        probe.distrusted(objs)
    }
}

impl PublishDeps {
    fn auth_volume(&self) -> lunix_format::VolumeUuid {
        self.dir.uuid()
    }
}

impl Shared {
    pub(crate) fn snapshot(&self) -> CounterSnapshot {
        let g = |a: &AtomicU64| a.load(Ordering::SeqCst);
        let c = &self.c;
        CounterSnapshot {
            objects_put: g(&c.objects_put),
            objects_exists_ok: g(&c.objects_exists_ok),
            head_checks: g(&c.head_checks),
            commits_put: g(&c.commits_put),
            commit_412_equal: g(&c.commit_412_equal),
            retries_transient: g(&c.retries_transient),
            retries_refused: g(&c.retries_refused),
            head_put: g(&c.head_put),
            head_failed: g(&c.head_failed),
            evidence_put: g(&c.evidence_put),
            evidence_collided: g(&c.evidence_collided),
            floor_io: g(&c.floor_io),
            hint_io: g(&c.hint_io),
            permits: g(&c.permits),
            repair_puts: g(&c.repair_puts),
            repairs_done: g(&c.repairs_done),
            repairs_lost: g(&c.repairs_lost),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The precedence of the terminal states: Dead, fatal Stopped, Fenced,
    /// ordinary Stopped, and none of the live states outranks any of them. A
    /// `FloorFork` after a fence must show (it needs an operator); an ordinary
    /// stop after a fence must not hide the fence.
    #[test]
    fn terminal_states_have_a_fixed_precedence() {
        let r = Shared::rank;
        assert!(r(S_DEAD, false) > r(S_STOPPED, true));
        assert!(r(S_STOPPED, true) > r(S_FENCED, false));
        assert!(r(S_FENCED, false) > r(S_STOPPED, false));
        for live in [S_IDLE, S_BACKLOG, S_LIVE] {
            assert!(r(S_STOPPED, false) > r(live, false));
        }
        assert!(StopReason::FloorFork { slot: 1 }.is_fatal());
        assert!(StopReason::LocalObjectMissing { key: "k".into() }.is_fatal());
        assert!(!StopReason::Unsupported("x").is_fatal());
    }
}
