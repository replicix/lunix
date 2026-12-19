//! Step 5 up to 5a: the barrier. Under the control hold the last delta of
//! objects goes up, the mark of the tip is made durable, and the local commits
//! of the chain go to the bucket. Nothing here is past the point of no return:
//! every exit before the `EpochPut` intent releases the hold.
//!
//! # Order (design 15.3)
//!
//! * **B1** `ControlCommits::hold()` and a clock sample for the budget. Writes
//!   still journal (the fence reads `Live`); no cut can start. `barrier.paused`.
//! * **B2** the last delta: the live set marked with the pins, whatever is
//!   missing uploaded. The mark **fails closed**: an object of the mark or of
//!   a window FULL that the local store no longer has is damage under the
//!   hold (a re-mark is for the rounds, S-7), and any error releases the
//!   barrier. Its time is `AddStatus::barrier_mark_ms`. `barrier.after_delta`.
//! * **B3** the intent `Barrier{tip_n, tip_hash, epoch_slot}` and the pins'
//!   upper bound `tip_n` (S-8). The hold is **not** carried into a restart
//!   (S-3): a restart in `Barrier` runs as `Copying`, because no EPOCH exists.
//!   `backendadd.after_intent_barrier`.
//! * **5a** the commits `[floor(n) ..= n]` (the window's two-level floor, R9)
//!   on `Lane::Flush`, in flight together (D5: the volume is not a volume until the CONFIG, so the order
//!   of landing is immaterial), **every one confirmed** (created, or `Exists`
//!   and a byte-equal GET) before the barrier may go on (S-12). The budget is
//!   checked last. `backendadd.after_commits`.
//!
//! # Leaving before the flip
//!
//! The hold budget (`AddConfig::hold_budget`), a latched lease, or any typed
//! error before the `EpochPut` intent ends the barrier the same way: the
//! intent is written `Copying` **before** the hold drops (S-3), the pins lose
//! their bound, and the copy rounds go on. **Every** such exit counts in
//! `AddStatus::barrier_aborts` (the budget, the validity, a latched lease and
//! a typed error alike, review 28 M2); past `AddConfig::barrier_aborts_max` of
//! them the add stops with [`AddError::BarrierNeverConverges`]. A crash point's
//! `Err` is the process death: nothing is written on the way out, so the
//! durable record is what the point's row of the resume table says.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use bytes::Bytes;
use lunix_format::{paths, CommitSeq};
use lunix_iface::clock::Clock;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_s3::{Backend, Created, Lane};

use super::closure;
use super::copy::{self, RoundEnd, RoundEnv};
use super::error::{AddError, ClosureGap};
use super::flip::FlipAt;
use super::intent::{Mark, Phase};
use super::session::{BackendAdd, Lease, Progress, Stage};
use super::status::{BarrierAbort, StatusPhase};
use crate::chain::COMMIT_GET_CAP;
use crate::publish::MAX_UPLOAD_WORKERS;

/// How far a running barrier got, each step complete with its crash point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BarrierAt {
    /// The hold is taken.
    Start,
    /// `barrier.paused` returned.
    Paused,
    /// `barrier.after_delta` returned and the budget held.
    Delta,
    /// `backendadd.after_intent_barrier` returned.
    Marked,
}

/// The state of a barrier in progress.
#[derive(Debug)]
pub(super) struct BarrierRun {
    since: Duration,
    at: BarrierAt,
    mark: Option<Mark>,
    /// Commits 5a confirmed on the bucket.
    commits: u32,
    /// The tip the final mark and delta of B2 were made at.
    marked_tip: Option<CommitSeq>,
}

impl BarrierRun {
    fn new(since: Duration) -> Self {
        Self {
            since,
            at: BarrierAt::Start,
            mark: None,
            commits: 0,
            marked_tip: None,
        }
    }

    /// The clock sample of B1.
    pub(super) fn since_sample(&self) -> Duration {
        self.since
    }

    /// The barrier's mark, once B3 wrote it.
    pub(super) fn mark(&self) -> Option<Mark> {
        self.mark
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// How 5a ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PutEnd {
    /// Every commit is on the bucket, confirmed.
    Done,
    /// `stop` fired: some may be, the rest are not sent.
    Stopped,
}

/// Puts local commits `from ..= to` on the bucket (`Lane::Flush`), all in
/// flight together up to the client's window, and confirms each: created, or
/// `Exists` with a byte-equal GET. `Exists` with other bytes is
/// [`AddError::CommitSlotDiffers`]. A hole in the local range is damage.
///
/// # Errors
/// `Local` (a commit missing or unreadable), `Store`, `CommitSlotDiffers`; the
/// first error stops the rest.
pub(crate) fn put_window(
    data: &Backend,
    commits: &dyn CommitStore,
    from: CommitSeq,
    to: CommitSeq,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<PutEnd, AddError> {
    let queue: Mutex<VecDeque<u64>> = Mutex::new((from.0..=to.0).collect());
    let workers = data
        .asynch()
        .config()
        .window_max
        .clamp(1, MAX_UPLOAD_WORKERS)
        .min(lock(&queue).len().max(1));
    let first_error: Mutex<Option<AddError>> = Mutex::new(None);
    let failed = AtomicBool::new(false);
    let stopped = AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                if failed.load(Ordering::SeqCst) {
                    return;
                }
                if stop() {
                    stopped.store(true, Ordering::SeqCst);
                    return;
                }
                let Some(seq) = lock(&queue).pop_front() else {
                    return;
                };
                if let Err(e) = put_one(data, commits, CommitSeq(seq)) {
                    let mut slot = lock(&first_error);
                    if slot.is_none() {
                        *slot = Some(e);
                    }
                    failed.store(true, Ordering::SeqCst);
                    return;
                }
            });
        }
    });
    if let Some(e) = lock(&first_error).take() {
        return Err(e);
    }
    if stopped.load(Ordering::SeqCst) {
        return Ok(PutEnd::Stopped);
    }
    Ok(PutEnd::Done)
}

fn put_one(data: &Backend, commits: &dyn CommitStore, seq: CommitSeq) -> Result<(), AddError> {
    let bytes = commits.get(seq).map_err(|e| copy::window_missing(e, seq))?;
    let key = data
        .volume_key(&paths::commit(seq))
        .map_err(AddError::Store)?;
    match data
        .put_create(&key, Bytes::from(bytes.clone()), Lane::Flush)
        .map_err(AddError::Store)?
    {
        Created::Created => Ok(()),
        Created::Exists { .. } => {
            let got = data.get(&key, COMMIT_GET_CAP).map_err(AddError::Store)?;
            if got.body.as_ref() == bytes.as_slice() {
                Ok(())
            } else {
                Err(AddError::CommitSlotDiffers { seq: seq.0 })
            }
        }
    }
}

impl BackendAdd {
    /// Step 5 up to 5a (module docs). Idempotent per sub-step: a retry after
    /// an error continues where the session stands, and a typed error before
    /// the flip releases the barrier first (never a crash point's `Err`).
    ///
    /// # Errors
    /// `NotLeased`, `Hold`, `SpaceNotOpen`,
    /// `BarrierNeverConverges`, `LocalObjectMissing`, `CommitSlotDiffers`,
    /// `Store`, `Local`, `Point`.
    pub(crate) fn barrier(&mut self, ctl: &dyn ControlCommits) -> Result<Progress, AddError> {
        let out = self.barrier_inner(ctl);
        self.pre_flip_exit(&out);
        out
    }

    fn barrier_inner(&mut self, ctl: &dyn ControlCommits) -> Result<Progress, AddError> {
        self.live()?;
        match self.stage {
            Stage::CopyDone | Stage::Barrier => {}
            Stage::Committed => return Ok(self.commits_put()),
            Stage::Preflight
            | Stage::Bucket
            | Stage::Lease
            | Stage::Leased
            | Stage::Copy
            | Stage::Flip
            | Stage::Claiming
            | Stage::Config
            | Stage::ConfigInstalled
            | Stage::Ending
            | Stage::Done => {
                return Err(AddError::OutOfOrder {
                    wanted: "the copy to be over and the flip not begun",
                })
            }
        }
        match self.lease {
            Lease::None => return Err(AddError::NotLeased),
            Lease::Armed(_) => {
                return Err(AddError::OutOfOrder {
                    wanted: "a lease the flip has not taken",
                })
            }
            Lease::Held(_) => {}
        }
        if self.barrier.is_none() {
            self.deps.pins.set_holds(self.deps.holds.clone());
            self.check_space()?;
            if self.is_fenced() {
                // Nothing is held and nothing was sent: the next round
                // re-acquires (N-7).
                self.stage = Stage::Copy;
                self.count_abort()?;
                return Ok(Progress::BarrierAborted {
                    cause: BarrierAbort::Fenced,
                });
            }
            let hold = ctl.hold().map_err(AddError::Hold)?;
            self.hold = Some(hold);
            self.barrier = Some(BarrierRun::new(self.deps.lease.clock.monotonic()));
            self.stage = Stage::Barrier;
            self.status.phase = StatusPhase::Barrier;
        }
        match self.barrier_steps() {
            Ok(p) => Ok(p),
            // The process death: nothing more is written.
            Err(e @ AddError::Point(_)) => Err(e),
            // An abandon that hit the cap: released and counted already.
            Err(e @ AddError::BarrierNeverConverges { .. }) => Err(e),
            Err(e) => Err(self.fail_barrier(e)),
        }
    }

    /// A typed error ended the barrier before the flip: it is released and
    /// counted, and **the error stays the answer** (review 28 S10). A failed
    /// release (the `Copying` record cannot be written) keeps the barrier and
    /// is logged; the cap's own stop replaces the error only past the cap.
    pub(super) fn fail_barrier(&mut self, cause: AddError) -> AddError {
        if let Err(release) = self.release_barrier() {
            tracing::warn!(error = %release, "the barrier could not be released after an error; it goes on at the next call");
            return cause;
        }
        match self.count_abort() {
            Ok(()) => cause,
            Err(cap) => {
                tracing::warn!(error = %cause, "the error of the barrier that reached the abort cap");
                cap
            }
        }
    }

    pub(super) fn commits_put(&self) -> Progress {
        let (tip_n, commits) = self
            .barrier
            .as_ref()
            .map_or((0, 0), |b| (b.mark().map_or(0, |m| m.tip_n), b.commits));
        Progress::CommitsPut { tip_n, commits }
    }

    pub(super) fn is_fenced(&self) -> bool {
        self.authority()
            .is_some_and(|a| a.fence() == FenceState::Fenced)
    }

    pub(super) fn since(&self) -> Result<Duration, AddError> {
        self.barrier
            .as_ref()
            .map(BarrierRun::since_sample)
            .ok_or(AddError::OutOfOrder {
                wanted: "a running barrier",
            })
    }

    pub(super) fn over_budget(&self, since: Duration) -> bool {
        over_budget(&*self.deps.lease.clock, since, self.cfg.hold_budget)
    }

    fn barrier_at(&self) -> BarrierAt {
        self.barrier.as_ref().map_or(BarrierAt::Start, |b| b.at)
    }

    fn set_barrier_at(&mut self, at: BarrierAt) {
        if let Some(b) = &mut self.barrier {
            b.at = at;
        }
    }

    fn barrier_steps(&mut self) -> Result<Progress, AddError> {
        let since = self.since()?;
        if self.barrier_at() == BarrierAt::Start {
            point!(self.deps.ports.points, "barrier.paused")?;
            self.set_barrier_at(BarrierAt::Paused);
        }
        if self.barrier_at() == BarrierAt::Paused {
            if let Some(cause) = self.last_delta(since)? {
                return self.abandon_barrier(cause);
            }
            point!(self.deps.ports.points, "barrier.after_delta")?;
            if self.over_budget(since) {
                return self.abandon_barrier(BarrierAbort::Budget);
            }
            self.set_barrier_at(BarrierAt::Delta);
        }
        if self.barrier_at() == BarrierAt::Delta {
            self.write_mark()?;
            point!(self.deps.ports.points, "backendadd.after_intent_barrier")?;
            self.set_barrier_at(BarrierAt::Marked);
        }
        let mark =
            self.barrier
                .as_ref()
                .and_then(BarrierRun::mark)
                .ok_or(AddError::OutOfOrder {
                    wanted: "the barrier's mark",
                })?;
        let (_, floor) = copy::local_window(&*self.deps.ports.commits, &*self.deps.ports.codec)?;
        let authority = self.authority().cloned().ok_or(AddError::NotLeased)?;
        let fenced = move || authority.fence() == FenceState::Fenced;
        let end = put_window(
            &self.deps.lease.data,
            &*self.deps.ports.commits,
            floor,
            CommitSeq(mark.tip_n),
            &fenced,
        )?;
        if end == PutEnd::Stopped {
            return self.abandon_barrier(BarrierAbort::Fenced);
        }
        // The budget is checked last: nothing after this point may abandon
        // the barrier for time (the flip re-checks before its intent).
        if self.over_budget(since) {
            return self.abandon_barrier(BarrierAbort::Budget);
        }
        let commits =
            u32::try_from(mark.tip_n.saturating_sub(floor.0).saturating_add(1)).map_err(|_| {
                AddError::Invariant {
                    what: "a window of more than u32::MAX commits",
                }
            })?;
        if let Some(b) = &mut self.barrier {
            b.commits = commits;
        }
        point!(self.deps.ports.points, "backendadd.after_commits")?;
        self.stage = Stage::Committed;
        Ok(self.commits_put())
    }

    /// B2: the objects the mark and the window name, uploaded under the hold.
    /// `Some(cause)` when the lease or the budget ended it.
    fn last_delta(&mut self, since: Duration) -> Result<Option<BarrierAbort>, AddError> {
        let clock = self.deps.lease.clock.clone();
        let started = clock.monotonic();
        let (tip, floor) = copy::local_window(&*self.deps.ports.commits, &*self.deps.ports.codec)?;
        let with = self.deps.live.live_set(true).map_err(AddError::Local)?;
        // Nothing the mark could not settle is published (module docs of
        // `closure`): refused before anything goes up.
        closure::settled(&with)?;
        if !with.durable_orphans.is_empty() {
            let n = u64::try_from(with.durable_orphans.len()).unwrap_or(u64::MAX);
            self.status.durable_orphans = n;
            tracing::warn!(
                orphan_copies = n,
                "a retained root hints a segment that is gone; its live copy is named by a durable FULL and is uploaded"
            );
        }
        let named = copy::named_by_window(
            &*self.deps.ports.commits,
            &*self.deps.ports.codec,
            floor.min(with.chain_floor),
            tip.max(with.tip),
        )?;
        let authority = self.authority().cloned().ok_or(AddError::NotLeased)?;
        let budget = self.cfg.hold_budget;
        let stop = {
            let (authority, clock) = (authority.clone(), clock.clone());
            move || authority.fence() == FenceState::Fenced || over_budget(&*clock, since, budget)
        };
        let report = {
            let env = RoundEnv {
                data: &self.deps.lease.data,
                local: &*self.deps.local,
                points: &*self.deps.ports.points,
                fenced: &stop,
            };
            self.copier.delta(&env, &with, &named)?
        };
        match report.end {
            RoundEnd::Fenced => {
                return Ok(Some(if authority.fence() == FenceState::Fenced {
                    BarrierAbort::Fenced
                } else {
                    BarrierAbort::Budget
                }))
            }
            RoundEnd::Complete { remark: false } => {}
            // Under the hold nothing may have gone since the mark.
            RoundEnd::Complete { remark: true } => {
                let key = match report.gone {
                    Some(obj) => obj.key().map_err(AddError::Local)?,
                    None => "an object of the mark".to_owned(),
                };
                return Err(AddError::LocalObjectMissing { key });
            }
        }
        // The closure of what is published: every FULL of the window was
        // marked, the mark is at the barrier's tip, and everything the
        // mark and the window name is on the bucket.
        let fulls = copy::window_fulls(
            &*self.deps.ports.commits,
            &*self.deps.ports.codec,
            floor,
            tip,
        )?;
        closure::closed(&with, &fulls, tip, self.copier.first_missing(&with, &named))?;
        if let Some(b) = &mut self.barrier {
            b.marked_tip = Some(tip);
        }
        let took = clock.monotonic().saturating_sub(started);
        self.status.barrier_mark_ms = Some(u64::try_from(took.as_millis()).unwrap_or(u64::MAX));
        Ok(None)
    }

    /// B3: the tip under the hold, durable, and the pins bounded by it.
    fn write_mark(&mut self) -> Result<(), AddError> {
        if self.barrier.as_ref().is_some_and(|b| b.mark.is_some()) {
            return Ok(());
        }
        let ports = &self.deps.ports;
        let tip = ports
            .commits
            .tip()
            .map_err(AddError::Local)?
            .ok_or(AddError::EmptyLocalChain)?;
        let marked = self.barrier.as_ref().and_then(|b| b.marked_tip);
        if marked != Some(tip) {
            return Err(ClosureGap::MarkAtOtherTip {
                mark: marked.map_or(0, |m| m.0),
                tip: tip.0,
            }
            .into());
        }
        let bytes = ports.commits.get(tip).map_err(AddError::Local)?;
        let mark = Mark::new(
            self.deps.holds.window_lo(),
            tip.0,
            ports.codec.object_hash(&bytes),
        )?;
        let intent = self.intent.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "preflight",
        })?;
        let next = intent.with_phase(Phase::Barrier(mark))?;
        ports.intents.store(&next)?;
        self.intent = Some(next);
        self.deps.holds.bound_to(tip.0);
        if let Some(b) = &mut self.barrier {
            b.mark = Some(mark);
        }
        Ok(())
    }

    pub(super) fn abandon_barrier(&mut self, cause: BarrierAbort) -> Result<Progress, AddError> {
        self.release_barrier()?;
        self.count_abort()?;
        Ok(Progress::BarrierAborted { cause })
    }

    /// Ends the barrier before the point of no return: the intent says
    /// `Copying` **before** the hold drops (S-3), the pins lose their bound,
    /// and the copy rounds go on.
    ///
    /// # Errors
    /// `Intent` (nothing released: the barrier goes on at the next call).
    pub(super) fn release_barrier(&mut self) -> Result<(), AddError> {
        if let Some(i) = &self.intent {
            if matches!(i.phase(), Phase::Barrier(_)) {
                let next = i.with_phase(Phase::Copying {
                    window_lo: self.deps.holds.window_lo(),
                })?;
                self.deps.ports.intents.store(&next)?;
                self.intent = Some(next);
                self.intent_unsure = false;
            }
        }
        self.deps.holds.unbound();
        self.hold = None;
        self.barrier = None;
        // What the flip prepared belongs to the barrier that ended (its
        // publisher was built on the lease that may be replaced).
        self.flip_at = FlipAt::Start;
        self.publisher = None;
        self.baseline = None;
        self.stage = Stage::Copy;
        self.status.phase = StatusPhase::Copying;
        Ok(())
    }

    /// Counts one barrier that ended before the flip, whatever the cause
    /// (review 28 M2: a lease that never has the validity the flip needs, or a
    /// typed error that comes back, must not loop to the driver's step bound).
    ///
    /// # Errors
    /// [`AddError::BarrierNeverConverges`] past the cap; the barrier is
    /// released already.
    pub(super) fn count_abort(&mut self) -> Result<(), AddError> {
        self.status.barrier_aborts = self.status.barrier_aborts.saturating_add(1);
        if self.status.barrier_aborts > self.cfg.barrier_aborts_max {
            return Err(AddError::BarrierNeverConverges {
                aborts: self.status.barrier_aborts,
            });
        }
        Ok(())
    }
}

fn over_budget(clock: &dyn Clock, since: Duration, budget: Duration) -> bool {
    clock.monotonic().saturating_sub(since) > budget
}
