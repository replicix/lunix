//! The backend side of GC: remote deletes behind the delete fence (M14).
//!
//! A remote DELETE is permanent. The reaper is the one path that sends it, so
//! every rule that does not need the collector's facts lives here (design
//! sections 4, 5.3 and 6; reviews 40 to 42):
//!
//! * [`Reaper`] owns a worker thread and a bounded queue (stage B). It never
//!   takes the coordinator mutex or an engine lock; it calls only the
//!   [`Prep`] it was given and the [`Backend`](lunix_s3::Backend).
//! * [`Reaper`] implements [`RemoteDeleter`] for callers that batch
//!   synchronously, and [`Reaper::submit`] with [`Reaper::drain`] for the
//!   collector's three stages (admit under the mutex, send here, finish under
//!   the mutex).
//!
//! # Obligations met here
//!
//! The numbers are those of the durability reviews (41, 42).
//!
//! | obligation | where |
//! |---|---|
//! | B1 the fence check is here and only here, per key, before and after prep, with the cancel flag | `Deleter::check`, `Deleter::one` |
//! | B2 one attempt per key, an `Err` after the send is ambiguous, the first ambiguous stops the batch, one commit key per batch | `Deleter::one`, `Deleter::run_batch` |
//! | O1 order: checks, prep, checks again, send, result | `Deleter::one` |
//! | O2 `Prep::cancel` only for a key never sent in this process | `Deleter::cancel_unsent`, the `sent` set |
//! | O10 one unsettled entry per key | `Queue::submit` |
//! | O15 `reap.before_send` after the second check, `reap.after_send` before the result is stored | [`POINTS`] |
//! | S2 (design) a cancel flag binds a key to its verdict | [`CancelFlag`], [`Reaper::cancel_and_wait`] |
//! | N3 (design) one clock for the lease side and the backend | [`ReaperBuilder::build`] |
//! | ADR-31 / review 45 S3 a commit DELETE is read against the rollback floor, before and after prep; no floor refuses | `Deleter::commit_floor` |
//! | S1 `Prep::sending` false sends nothing | `Deleter::one` |
//! | S2 one set of unsettled keys for both entry paths, one commit key in flight in all | `Queue::submit`, `Queue::hold` |
//! | S6 the backend is scoped to the reaper's volume | [`ReaperBuilder::build`], `Backend::volume` |
//! | S7 a dead worker settles what it held; [`Reaper::is_closed`] | `worker::Ending` |
//!
//! The rest of run B is in the sibling modules: `window` (B3, R17), `scan`,
//! `absence`, `evidence` and `passfloor` (B5 to B7).
//!
//! # Not here (run C and the wiring)
//!
//! The reaper does not decide that an object is dead. It sends what the
//! collector queued, after the checks a request needs. `Prep` is the port the
//! collector side implements over the tier's `retire_cache`, `delete_sent` and
//! `cancel_delete` (O3 to O5, O9, O12): the reaper calls it, and never clears
//! a delete mark (`clear_delete_mark` is stage C, after `unlink_local`).

macro_rules! point {
    ($points:expr, $name:literal) => {{
        lunix_iface::crashpoint!($name);
        $points.hit($name)
    }};
}

pub mod absence;
mod deleter;
pub mod evidence;
pub mod half;
pub mod keys;
pub mod kinds;
pub mod passfloor;
pub mod scan;
pub mod switch;
pub mod window;
mod worker;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_format::VolumeUuid;
use lunix_gc::condemned::MAX_ENTRIES;
use lunix_iface::gc::{DeleteFence, DeleteReport, RemoteDeleter, RemoteKey};
use lunix_iface::store::VolumeDir;
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, Result};
use lunix_s3::Backend;

use self::deleter::{Deleter, DeleterParts, Item, Stats};
use self::worker::Queue;
use crate::chain::{Claimed, TokenError};
use crate::lease::Authority;

/// Every crash point of the reaper, in order. `tests/reap_deleter.rs` checks
/// the list against the `point!` sites of this directory.
pub const POINTS: &[&str] = &[
    "reap.before_send",
    "reap.after_send",
    "gc.remote.after_forget",
];

/// Failure injection at the named points, as the lease and the publisher do.
/// An `Err` is a crash: nothing after the point runs.
pub trait ReapPoints: Send + Sync {
    /// Called at the named point; `Err` stops the batch there.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<()>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoPoints;

impl ReapPoints for NoPoints {
    fn hit(&self, _name: &'static str) -> Result<()> {
        Ok(())
    }
}

/// The local half of a delete, supplied by the collector side (design 5.3):
/// for a segment `retire_cache`, for a pack `retire_pack`; runs, commits and
/// evidence have none ([`NoPrep`]).
pub trait Prep: Send + Sync {
    /// Runs before the DELETE. `Err` means nothing was sent and nothing was
    /// left half done that [`cancel`](Self::cancel) cannot undo.
    ///
    /// # Errors
    /// Whatever failed; the key is reported unsent.
    fn prepare(&self, key: &RemoteKey) -> Result<()>;

    /// Called just before the request is sent, and after the second set of
    /// checks. The tier raises its delete mark to "sent" here (`delete_sent`).
    /// `false` means no mark stands (it was cancelled in between): the request
    /// is **not** sent and the key is unsent (review 45 S1).
    #[must_use = "false means the request must not be sent"]
    fn sending(&self, key: &RemoteKey) -> bool;

    /// The key was prepared and will not be sent in this process: undo the
    /// mark. Never called for a key a DELETE may have been sent for (O2).
    fn cancel(&self, key: &RemoteKey);
}

/// A prep that does nothing (runs, commits, evidence).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoPrep;

impl Prep for NoPrep {
    fn prepare(&self, _key: &RemoteKey) -> Result<()> {
        Ok(())
    }

    fn sending(&self, _key: &RemoteKey) -> bool {
        true
    }

    fn cancel(&self, _key: &RemoteKey) {}
}

/// A key's withdrawal flag, owned by the collector. The reaper reads it after
/// prep and immediately before the send (design 5.1, S2). Set it first, then
/// wait for the result slot ([`Reaper::cancel_and_wait`]).
#[derive(Clone, Debug, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    /// Withdraws the key.
    pub fn cancel(&self) {
        // Release pairs with the acquire in `is_cancelled`: a reader that sees
        // the flag sees everything the collector did before setting it.
        self.0.store(true, Ordering::Release);
    }

    /// True once withdrawn.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Why a key was not sent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unsent {
    /// The collector withdrew the key.
    Cancelled,
    /// A key the reaper may not delete (outside the five directories).
    NotDeletable,
    /// The token or the authority refused a fence: no confirmed `Live` owner.
    FenceDenied,
    /// The epoch of the token, the fence and the authority are not one.
    EpochChanged,
    /// The authority is not `Live` any more.
    NotLive,
    /// `valid_until - delete_margin` has passed.
    FenceExpired,
    /// The prep failed.
    PrepFailed,
    /// A second commit key in one batch.
    OneCommitPerBatch,
    /// An earlier key of the batch was ambiguous, or a crash point fired.
    BatchStopped,
    /// The reaper was closed.
    Closed,
    /// The key is in the other entry path, or earlier in this batch, or
    /// another commit key is in flight (review 45 S2).
    InFlight,
    /// A commit key at or above the rollback floor, or the floor is missing or
    /// unreadable (ADR-31; review 45 S3).
    RollbackFloor,
}

/// What became of one key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// The bucket confirmed. On the real client a missing key answers 200
    /// too, so a 200 is complete and is never reported as gone (note 13).
    Deleted,
    /// The backend said 404 (never from the real client's bulk DELETE).
    AlreadyGone,
    /// Nothing was sent.
    Unsent(Unsent),
    /// A request may have gone out; its outcome is unknown. Never resent
    /// without the checks again.
    Ambiguous,
}

/// A key and its outcome, as [`Reaper::drain`] returns them.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Settled {
    /// The key.
    pub key: RemoteKey,
    /// What became of it.
    pub outcome: Outcome,
}

/// Why [`Reaper::submit`] refused a key.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
pub enum SubmitError {
    /// The reaper is closed.
    #[error("the reaper is closed")]
    Closed,
    /// The key has an unsettled entry (O10).
    #[error("the key is already queued or running")]
    AlreadyQueued,
    /// The queue is full: the object stays listed and is queued again later.
    #[error("the reaper queue is full")]
    QueueFull,
    /// The key is not one the reaper may delete.
    #[error("the key is not a deletable object name")]
    NotDeletable,
    /// Another commit key is unsettled: commits go one at a time.
    #[error("another commit key is in flight")]
    CommitInFlight,
}

/// One counter per distinct cause, incremented after the effect.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ReapStats {
    /// `remote_deleted`.
    pub deleted: u64,
    /// `remote_gone`: a 404 from the backend.
    pub already_gone: u64,
    /// `remote_ambiguous`.
    pub ambiguous: u64,
    /// `remote_unsent_fence`: token, epoch, `Live` or time.
    pub unsent_fence: u64,
    /// `remote_unsent_prep`.
    pub unsent_prep: u64,
    /// `remote_unsent_cancel`.
    pub unsent_cancel: u64,
    /// `remote_unsent_floor`: a commit at or above the rollback floor, or no
    /// readable floor.
    pub unsent_floor: u64,
    /// Everything else unsent: a refused key, a stopped batch, a close.
    pub unsent_other: u64,
}

/// Why a reaper could not be built.
#[derive(Debug, thiserror::Error)]
pub enum ReapError {
    /// The clock handed to the reaper is not the backend's clock: the fence
    /// compares the lease's timeline with the backend's, which are one only
    /// when both were built on one clock (N3).
    #[error("the backend was not built on the reaper's clock")]
    ClockMismatch,
    /// The token does not belong to this volume and this authority's epoch.
    #[error("the token does not match the authority: {0}")]
    Token(#[source] TokenError),
    /// The backend is not scoped to this volume (or to any volume): a relative
    /// key would be deleted under another prefix (review 45 S6).
    #[error("the backend is not scoped to the reaper's volume")]
    BackendScope,
    /// The worker thread did not start.
    #[error("the reaper worker did not start: {0}")]
    Spawn(#[source] std::io::Error),
    /// The index of the volume dedups below the token's epoch (E-a): a
    /// reaper must not start on an index opened at scope 0.
    #[error("the index dedup scope {scope} is below the token's epoch {epoch}")]
    DedupScope {
        /// The scope in force.
        scope: u64,
        /// The token's epoch.
        epoch: u64,
    },
}

/// Builds a [`Reaper`].
#[must_use]
pub struct ReaperBuilder {
    volume: VolumeUuid,
    backend: Backend,
    auth: Authority,
    claimed: Arc<Claimed>,
    dir: Arc<dyn VolumeDir>,
    prep: Arc<dyn Prep>,
    points: Arc<dyn ReapPoints>,
}

impl ReaperBuilder {
    /// The local half of segment and pack deletes (default: none).
    pub fn prep(mut self, prep: Arc<dyn Prep>) -> Self {
        self.prep = prep;
        self
    }

    /// Crash-point injection (default: none).
    pub fn points(mut self, points: Arc<dyn ReapPoints>) -> Self {
        self.points = points;
        self
    }

    /// Starts the worker.
    ///
    /// # Errors
    /// [`ReapError`].
    pub fn build(self) -> std::result::Result<Reaper, ReapError> {
        // The fence compares the lease's timeline with the backend's: one
        // clock object, or no reaper (N3).
        let clock = Arc::clone(self.auth.clock());
        if !Arc::ptr_eq(&clock, &self.backend.asynch().config().clock) {
            return Err(ReapError::ClockMismatch);
        }
        {
            let token = self.claimed.token();
            if token.volume() != self.volume {
                return Err(ReapError::Token(TokenError::WrongVolume));
            }
            let live = self.auth.epoch();
            if live != token.epoch() {
                return Err(ReapError::Token(TokenError::EpochMismatch {
                    token: token.epoch().0,
                    live: live.0,
                }));
            }
        }
        if self.backend.volume() != Some(self.volume) {
            return Err(ReapError::BackendScope);
        }
        let stats = Arc::new(Stats::default());
        let deleter = Arc::new(Deleter::new(DeleterParts {
            volume: self.volume,
            backend: self.backend,
            auth: self.auth,
            claimed: self.claimed,
            dir: self.dir,
            clock: Arc::clone(&clock),
            prep: self.prep,
            points: self.points,
            stats: Arc::clone(&stats),
        }));
        // The queue has the condemned list's own bound: it is full only when
        // the list is. A failed conversion would make the queue empty-capped,
        // which only refuses (fail closed).
        let cap = usize::try_from(MAX_ENTRIES).unwrap_or(0);
        // The queue stamps each settle on the clock the lease and the backend
        // run on (N3), the clock the collector's view reads too.
        let queue = Arc::new(Queue::new(cap, clock));
        let handle = {
            let (q, d) = (Arc::clone(&queue), Arc::clone(&deleter));
            std::thread::Builder::new()
                .name("lunix-reaper".into())
                .spawn(move || worker::run(&q, &d))
                .map_err(ReapError::Spawn)?
        };
        Ok(Reaper {
            queue,
            deleter,
            stats,
            worker: Mutex::new(Some(handle)),
        })
    }
}

/// Sends remote DELETEs for the owner of a volume.
///
/// Built from a confirmed claim: [`Claimed`] is the proof the own EPOCH is on
/// the bucket (R6), and no remote delete, orphans included, goes without it.
/// `Drop` closes the queue and joins the worker; a key still queued is
/// settled `Unsent(Closed)` and the condemned list stays the record (R3).
#[must_use]
pub struct Reaper {
    queue: Arc<Queue>,
    deleter: Arc<Deleter>,
    stats: Arc<Stats>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Reaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reaper")
            .field("pending", &self.queue.pending())
            .finish_non_exhaustive()
    }
}

impl Reaper {
    /// A reaper for `volume` over `backend` (scoped to the volume), the
    /// authority `auth` and the claim `claimed`. `dir` is the volume
    /// directory whose rollback floor every commit DELETE is checked against
    /// (ADR-31): the deleter reads it itself, before and after the prep.
    ///
    /// [`ReaperBuilder::build`] refuses a `backend` whose config clock is not
    /// the authority's clock (`Authority::clock`), and one that is not scoped
    /// to `volume` (`Backend::volume`).
    pub fn builder(
        volume: VolumeUuid,
        backend: Backend,
        auth: Authority,
        claimed: Arc<Claimed>,
        dir: Arc<dyn VolumeDir>,
    ) -> ReaperBuilder {
        ReaperBuilder {
            volume,
            backend,
            auth,
            claimed,
            dir,
            prep: Arc::new(NoPrep),
            points: Arc::new(NoPoints),
        }
    }

    /// Queues `key`. The returned flag withdraws it.
    ///
    /// # Errors
    /// [`SubmitError`]; the key stays with the collector.
    pub fn submit(&self, key: RemoteKey) -> std::result::Result<CancelFlag, SubmitError> {
        let Some(parsed) = keys::classify(key.as_str()) else {
            return Err(SubmitError::NotDeletable);
        };
        // An ambiguous commit keeps the slot until it is settled (N12).
        if parsed.kind == keys::Kind::Commit && self.deleter.other_commit_sent(&key) {
            return Err(SubmitError::CommitInFlight);
        }
        self.queue.submit(key)
    }

    /// Withdraws a queued or running key; true when it is unsettled. A key
    /// whose request is on the wire still settles `Deleted` or `Ambiguous`.
    pub fn cancel(&self, key: &RemoteKey) -> bool {
        self.queue.cancel(key)
    }

    /// Withdraws `key` and waits at most `limit` for its result slot (design
    /// 5.1: an abort sets the flag first and waits for the slot). True when
    /// the key is settled.
    pub fn cancel_and_wait(&self, key: &RemoteKey, limit: Duration) -> bool {
        self.queue.cancel_and_wait(key, limit)
    }

    /// Waits at most `limit` until every submitted key is settled; true when
    /// idle. A bounded wait, never a poll.
    pub fn wait_idle(&self, limit: Duration) -> bool {
        self.queue.wait_idle(limit)
    }

    /// True once the reaper is closed: by `Drop`, or because the worker died.
    /// A dead worker settles what it held (`Ambiguous` for a key that may have
    /// been sent, `Unsent(Closed)` for the rest) and every later `submit`
    /// answers `Closed`: the owner builds a new reaper (review 45 S7).
    pub fn is_closed(&self) -> bool {
        self.queue.is_closed()
    }

    /// Closes the queue without joining the worker: a later `submit` or
    /// `delete_batch` answers `Closed`, a key still queued settles
    /// `Unsent(Closed)` (the condemned list stays the record) and a running
    /// batch stops at its next key. A request already on the wire still ends
    /// with its own answer. `Drop` joins the worker as before. For a stop that
    /// must let no DELETE start after it answered (review m16i M1, S4).
    pub fn close_queue(&self) {
        self.queue.close();
    }

    /// Takes every result so far (stage C).
    pub fn drain(&self) -> Vec<Settled> {
        self.queue.drain().into_iter().map(|(s, _)| s).collect()
    }

    /// Takes every result so far with the time each one settled, on the
    /// monotonic clock the lease and the backend run on: the worker stamped
    /// it when the key settled, not when it is taken (the anchor of a
    /// repair's not-before time).
    pub fn drain_stamped(&self) -> Vec<(Settled, Duration)> {
        self.queue.drain()
    }

    /// Keys queued or running.
    pub fn pending(&self) -> usize {
        self.queue.pending()
    }

    /// The counters.
    pub fn stats(&self) -> ReapStats {
        self.stats.snapshot()
    }

    /// True while a DELETE of `key` may have gone out in this process and has
    /// no definite answer (O2).
    pub fn may_have_sent(&self, key: &RemoteKey) -> bool {
        self.deleter.may_have_sent(key)
    }

    /// An authenticated 404 of `key` closed it elsewhere (the `Gone` branch):
    /// the reaper forgets that it may have sent it.
    pub fn settled_elsewhere(&self, key: &RemoteKey) {
        self.deleter.forget_sent(key);
    }

    /// Stops the worker and settles the queue. Called by `Drop`.
    fn close(&self) {
        self.queue.close();
        let handle = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(handle) = handle {
            if handle.join().is_err() {
                tracing::error!("the reaper worker panicked");
            }
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        self.close();
    }
}

/// The keys a synchronous batch holds, released on drop.
struct HeldKeys<'a> {
    queue: &'a Queue,
    keys: Vec<RemoteKey>,
}

impl Drop for HeldKeys<'_> {
    fn drop(&mut self) {
        self.queue.release(&self.keys);
    }
}

impl RemoteDeleter for Reaper {
    /// Runs on the caller's thread with the same checks as the worker. The
    /// fence is the authority's own, narrowed by `fence`: a caller cannot
    /// widen it, and an epoch other than the token's refuses the batch.
    ///
    /// The keys are registered as unsettled for the length of the call, as the
    /// worker's are: a key the worker holds, a repeated key and a second
    /// commit key (one is in flight in all) are reported unsent. Use it for
    /// `gc/` evidence; object keys go through [`Reaper::submit`].
    fn delete_batch(&self, fence: &DeleteFence, keys: &[RemoteKey]) -> Result<DeleteReport> {
        if self.queue.is_closed() {
            return Err(Error::Closed);
        }
        let held = self.queue.hold(keys);
        // The queue may have closed between the check above and the hold: every
        // key would read as held by another path. Say what happened (N11).
        let closed = self.queue.is_closed();
        // Released on every exit, a panic of a `Prep` included.
        let _release = HeldKeys {
            queue: &self.queue,
            keys: held
                .iter()
                .zip(keys)
                .filter(|(h, _)| h.is_some())
                .map(|(_, k)| k.clone())
                .collect(),
        };
        if closed {
            return Err(Error::Closed);
        }
        let mut report = DeleteReport::default();
        let mut run: Vec<(usize, &CancelFlag)> = Vec::new();
        for (i, (key, flag)) in keys.iter().zip(&held).enumerate() {
            let commit_taken = keys::classify(key.as_str())
                .is_some_and(|p| p.kind == keys::Kind::Commit)
                && self.deleter.other_commit_sent(key);
            match flag {
                Some(flag) if !commit_taken => run.push((i, flag)),
                _ => {
                    report.unsent.push(key.clone());
                    self.stats.count(Outcome::Unsent(Unsent::InFlight));
                }
            }
        }
        let items: Vec<Item<'_>> = run
            .iter()
            .filter_map(|&(i, flag)| {
                keys.get(i).map(|key| Item {
                    key,
                    cancel: Some(flag),
                })
            })
            .collect();
        let batch = self.deleter.batch_fence(Some(fence));
        let stop = || self.queue.is_closed();
        self.deleter
            .run_batch(batch, &items, &stop, &mut |i, outcome| {
                let Some(key) = items.get(i).map(|it| it.key) else {
                    return;
                };
                let list = match outcome {
                    Outcome::Deleted => &mut report.deleted,
                    Outcome::AlreadyGone => &mut report.already_gone,
                    Outcome::Unsent(_) => &mut report.unsent,
                    Outcome::Ambiguous => &mut report.ambiguous,
                };
                list.push(key.clone());
            });
        Ok(report)
    }
}
