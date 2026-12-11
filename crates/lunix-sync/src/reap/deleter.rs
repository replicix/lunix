//! One DELETE and every check in front of it (B1, B2, O1, O2).
//!
//! The fence check lives here and only here: the decision that queued a key is
//! minutes old when its request goes out, so what counts is the check per key,
//! before the prep and again after it (design P1, S2).

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_format::VolumeUuid;
use lunix_iface::clock::Clock;
use lunix_iface::gc::{DeleteFence, RemoteKey};
use lunix_iface::store::VolumeDir;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::{Backend, DeleteOutcome};

use super::keys::{self, Kind};
use super::{CancelFlag, Outcome, Prep, ReapPoints, ReapStats, Unsent};
use crate::chain::Claimed;
use crate::lease::Authority;

/// One key of a batch.
pub(crate) struct Item<'a> {
    pub key: &'a RemoteKey,
    pub cancel: Option<&'a CancelFlag>,
}

/// Cumulative counters, one per distinct cause. Incremented after the effect.
#[derive(Debug, Default)]
pub(crate) struct Stats {
    deleted: AtomicU64,
    already_gone: AtomicU64,
    ambiguous: AtomicU64,
    unsent_fence: AtomicU64,
    unsent_prep: AtomicU64,
    unsent_cancel: AtomicU64,
    unsent_floor: AtomicU64,
    unsent_other: AtomicU64,
}

impl Stats {
    fn bump(c: &AtomicU64) {
        // A counter read by tests and logs only: no ordering is needed.
        c.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn count(&self, outcome: Outcome) {
        match outcome {
            Outcome::Deleted => Self::bump(&self.deleted),
            Outcome::AlreadyGone => Self::bump(&self.already_gone),
            Outcome::Ambiguous => Self::bump(&self.ambiguous),
            Outcome::Unsent(why) => match why {
                Unsent::FenceDenied
                | Unsent::EpochChanged
                | Unsent::NotLive
                | Unsent::FenceExpired => Self::bump(&self.unsent_fence),
                Unsent::PrepFailed => Self::bump(&self.unsent_prep),
                Unsent::Cancelled => Self::bump(&self.unsent_cancel),
                Unsent::RollbackFloor => Self::bump(&self.unsent_floor),
                Unsent::NotDeletable
                | Unsent::OneCommitPerBatch
                | Unsent::BatchStopped
                | Unsent::Closed
                | Unsent::InFlight => Self::bump(&self.unsent_other),
            },
        }
    }

    pub(crate) fn snapshot(&self) -> ReapStats {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        ReapStats {
            deleted: get(&self.deleted),
            already_gone: get(&self.already_gone),
            ambiguous: get(&self.ambiguous),
            unsent_fence: get(&self.unsent_fence),
            unsent_prep: get(&self.unsent_prep),
            unsent_cancel: get(&self.unsent_cancel),
            unsent_floor: get(&self.unsent_floor),
            unsent_other: get(&self.unsent_other),
        }
    }
}

/// What one key's attempt ended in, and whether the batch goes on.
struct Step {
    outcome: Outcome,
    halt: bool,
}

impl Step {
    fn go(outcome: Outcome) -> Self {
        Self {
            outcome,
            halt: false,
        }
    }

    /// The first ambiguous call stops the batch (B2).
    fn after_send(outcome: Outcome) -> Self {
        Self {
            outcome,
            halt: matches!(outcome, Outcome::Ambiguous),
        }
    }
}

pub(crate) struct Deleter {
    volume: VolumeUuid,
    backend: Backend,
    auth: Authority,
    claimed: Arc<Claimed>,
    dir: Arc<dyn VolumeDir>,
    clock: Arc<dyn Clock>,
    margin: Duration,
    prep: Arc<dyn Prep>,
    points: Arc<dyn ReapPoints>,
    /// Keys a DELETE may have left for, in this process (O2). Written before
    /// the send; removed on a definite answer. It bounds `Prep::cancel`: a key
    /// in it never has its delete mark cancelled. At most the ambiguous keys
    /// of the condemned list stay in it.
    sent: Mutex<HashSet<RemoteKey>>,
    stats: Arc<Stats>,
}

pub(crate) struct DeleterParts {
    pub volume: VolumeUuid,
    pub backend: Backend,
    pub auth: Authority,
    pub claimed: Arc<Claimed>,
    pub dir: Arc<dyn VolumeDir>,
    pub clock: Arc<dyn Clock>,
    pub prep: Arc<dyn Prep>,
    pub points: Arc<dyn ReapPoints>,
    pub stats: Arc<Stats>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Deleter {
    pub(crate) fn new(p: DeleterParts) -> Self {
        let margin = p.backend.asynch().config().delete_margin;
        Self {
            volume: p.volume,
            backend: p.backend,
            auth: p.auth,
            claimed: p.claimed,
            dir: p.dir,
            clock: p.clock,
            margin,
            prep: p.prep,
            points: p.points,
            sent: Mutex::new(HashSet::new()),
            stats: p.stats,
        }
    }

    /// True while a DELETE of `key` may have been sent in this process and has
    /// no definite answer.
    pub(crate) fn may_have_sent(&self, key: &RemoteKey) -> bool {
        lock(&self.sent).contains(key)
    }

    /// True while a DELETE of a **commit** key other than `key` may have gone
    /// out and has no definite answer: the commit slot stays taken until a
    /// later pass settles it (review 46 N12). The same key may go again.
    pub(crate) fn other_commit_sent(&self, key: &RemoteKey) -> bool {
        lock(&self.sent)
            .iter()
            .any(|k| k != key && keys::classify(k.as_str()).is_some_and(|p| p.kind == Kind::Commit))
    }

    /// The caller learned elsewhere (an authenticated 404) that `key` is gone.
    pub(crate) fn forget_sent(&self, key: &RemoteKey) {
        lock(&self.sent).remove(key);
    }

    /// The fence of a batch: the authority's own (`Live` only), never the
    /// caller's alone. A caller's fence may only narrow it (an epoch other
    /// than ours refuses the batch).
    pub(crate) fn batch_fence(&self, caller: Option<&DeleteFence>) -> Result<DeleteFence, Unsent> {
        let token = self.claimed.token();
        token
            .check(&self.volume, &self.auth)
            .map_err(|_| Unsent::FenceDenied)?;
        let own = self
            .auth
            .delete_fence(token)
            .map_err(|_| Unsent::FenceDenied)?;
        match caller {
            None => Ok(own),
            Some(c) if c.epoch == own.epoch => Ok(DeleteFence {
                epoch: own.epoch,
                valid_until: own.valid_until.min(c.valid_until),
            }),
            Some(_) => Err(Unsent::EpochChanged),
        }
    }

    /// P1, applied to one key: the cancel flag, the token's epoch against the
    /// authority's and the fence's, `Live`, and the time. Returns the fence
    /// the request carries, narrowed to what the lease says now (a validity
    /// that was curtailed after the batch began is honoured).
    fn check(
        &self,
        fence: &DeleteFence,
        cancel: Option<&CancelFlag>,
    ) -> Result<DeleteFence, Unsent> {
        if cancel.is_some_and(CancelFlag::is_cancelled) {
            return Err(Unsent::Cancelled);
        }
        let epoch = self.claimed.token().epoch();
        if fence.epoch != epoch || self.auth.epoch() != epoch {
            return Err(Unsent::EpochChanged);
        }
        self.claimed
            .token()
            .check(&self.volume, &self.auth)
            .map_err(|_| Unsent::NotLive)?;
        match self.auth.fence() {
            FenceState::Live => {}
            FenceState::Claiming | FenceState::Fencing { .. } | FenceState::Fenced => {
                return Err(Unsent::NotLive)
            }
        }
        let now_valid = self.auth.valid_until().unwrap_or(Duration::ZERO);
        let narrowed = DeleteFence {
            epoch: fence.epoch,
            valid_until: fence.valid_until.min(now_valid),
        };
        if !narrowed.permits(self.clock.monotonic(), self.margin) {
            return Err(Unsent::FenceExpired);
        }
        Ok(narrowed)
    }

    /// ADR-31: a commit DELETE is read against the rollback floor again right
    /// before the request, after the collector judged it long ago. The floor is
    /// raise-only, so a normal raise never newly protects a queued commit; it
    /// can appear or move (the first floor, an operator reset, `fsck
    /// --repair --truncate-tip`). A confirmed owner has raised its floor at the
    /// claim, so no floor, an unreadable one and a commit at or above it all
    /// refuse the key (review 45 S3).
    fn commit_floor(&self, seq: u64) -> Result<(), Unsent> {
        match self.dir.rollback_floor() {
            Ok(Some(f)) if seq < f.max_commit_seq.0 => Ok(()),
            Ok(Some(_)) => Err(Unsent::RollbackFloor),
            Ok(None) => {
                tracing::error!(seq, "no rollback floor is recorded for a confirmed owner");
                Err(Unsent::RollbackFloor)
            }
            Err(error) => {
                tracing::warn!(seq, %error, "the rollback floor is unreadable: commit not sent");
                Err(Unsent::RollbackFloor)
            }
        }
    }

    /// Undoes a prep whose key was never sent (O2): the tier's delete mark
    /// goes, so a live segment is not left marked after a failed delete.
    fn cancel_unsent(&self, key: &RemoteKey) {
        if self.may_have_sent(key) {
            return;
        }
        self.prep.cancel(key);
    }

    /// Runs `items` in order, reporting each outcome to `sink` as it is
    /// known. `fence` is the batch fence or the reason the whole batch is
    /// unsent. At most one commit key goes out per batch; the first ambiguous
    /// call (or a fired crash point) leaves every later key unsent.
    pub(crate) fn run_batch(
        &self,
        fence: Result<DeleteFence, Unsent>,
        items: &[Item<'_>],
        stop: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(usize, Outcome),
    ) {
        let mut halted = false;
        let mut commit_taken = false;
        for (i, item) in items.iter().enumerate() {
            let outcome = if halted {
                Outcome::Unsent(Unsent::BatchStopped)
            } else if stop() {
                Outcome::Unsent(Unsent::Closed)
            } else {
                match &fence {
                    Err(why) => Outcome::Unsent(*why),
                    Ok(f) => {
                        let step = self.one(f, item, &mut commit_taken);
                        halted = step.halt;
                        step.outcome
                    }
                }
            };
            self.stats.count(outcome);
            if let Outcome::Unsent(why) = outcome {
                tracing::debug!(key = item.key.as_str(), ?why, "remote delete not sent");
            }
            sink(i, outcome);
        }
    }

    fn one(&self, fence: &DeleteFence, item: &Item<'_>, commit_taken: &mut bool) -> Step {
        let key = item.key;
        let Some(parsed) = keys::classify(key.as_str()) else {
            tracing::error!(
                key = key.as_str(),
                "refused a key the reaper may not delete"
            );
            return Step::go(Outcome::Unsent(Unsent::NotDeletable));
        };
        if parsed.kind == Kind::Commit {
            if *commit_taken {
                return Step::go(Outcome::Unsent(Unsent::OneCommitPerBatch));
            }
            *commit_taken = true;
        }
        let Ok(object) = self.backend.volume_key(key.as_str()) else {
            return Step::go(Outcome::Unsent(Unsent::NotDeletable));
        };
        // O1: the checks, the prep, the checks again and the cancel flag.
        if let Err(why) = self.check(fence, item.cancel) {
            return Step::go(Outcome::Unsent(why));
        }
        let floor_seq = (parsed.kind == Kind::Commit).then_some(parsed.raw);
        if let Some(why) = floor_seq.and_then(|seq| self.commit_floor(seq).err()) {
            return Step::go(Outcome::Unsent(why));
        }
        if let Err(error) = self.prep.prepare(key) {
            tracing::warn!(key = key.as_str(), %error, "remote delete prep failed: nothing sent");
            self.cancel_unsent(key);
            return Step::go(Outcome::Unsent(Unsent::PrepFailed));
        }
        if let Some(why) = floor_seq.and_then(|seq| self.commit_floor(seq).err()) {
            self.cancel_unsent(key);
            return Step::go(Outcome::Unsent(why));
        }
        let send_fence = match self.check(fence, item.cancel) {
            Ok(f) => f,
            Err(why) => {
                self.cancel_unsent(key);
                return Step::go(Outcome::Unsent(why));
            }
        };
        if point!(self.points, "reap.before_send").is_err() {
            // A crash: nothing was sent and nothing after this runs.
            return Step {
                outcome: Outcome::Unsent(Unsent::BatchStopped),
                halt: true,
            };
        }
        let first_send = lock(&self.sent).insert(key.clone());
        if !self.prep.sending(key) {
            // No mark stands: the request is not sent, and the tier is not told
            // to cancel what it no longer holds (review 45 S1).
            if first_send {
                self.forget_sent(key);
            }
            return Step::go(Outcome::Unsent(Unsent::PrepFailed));
        }
        let result = self.backend.delete(&object, &send_fence);
        let crashed = point!(self.points, "reap.after_send").is_err();
        let outcome = match result {
            Ok(DeleteOutcome::Deleted) => Outcome::Deleted,
            Ok(DeleteOutcome::AlreadyGone) => Outcome::AlreadyGone,
            Ok(DeleteOutcome::Fenced) => {
                // The backend dropped it before any request existed. `sending`
                // already raised the tier's mark to "sent", so the tier refuses
                // the cancel and keeps the mark (safe): `may_have_sent` is false
                // here while the tier says `Sent`, and the tier's answer wins.
                if first_send {
                    self.forget_sent(key);
                    self.prep.cancel(key);
                }
                Outcome::Unsent(Unsent::FenceExpired)
            }
            Ok(DeleteOutcome::Ambiguous) => Outcome::Ambiguous,
            Err(error) => {
                // An error after a send is ambiguous, never unsent (S2).
                tracing::warn!(key = key.as_str(), %error, "remote delete failed after the send");
                Outcome::Ambiguous
            }
        };
        // Not after an injected crash: that process would not have forgotten it.
        if !crashed && matches!(outcome, Outcome::Deleted | Outcome::AlreadyGone) {
            self.forget_sent(key);
        }
        if crashed {
            // The request is on the wire and no result is seen: ambiguous,
            // and nothing after it runs.
            return Step {
                outcome: Outcome::Ambiguous,
                halt: true,
            };
        }
        Step::after_send(outcome)
    }
}
