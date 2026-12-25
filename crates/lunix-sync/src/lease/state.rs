//! [`Authority`]: what this host knows about its ownership, readable without
//! a lock.
//!
//! Readers (queue threads, the write path, GC) see atomics and the monotonic
//! clock only. The writer side (renewal, release) holds a mutex that no reader
//! ever takes. See the module docs of [`lease`](super) for the state machine.
//!
//! Lock order: `writer` before `renewer`; neither is held across a network call
//! except where a method says so (release holds `writer` while it settles).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use lunix_crypto::MetaSuite;
use lunix_format::{CommitSeq, Epoch, TimeMs, VolumeUuid, WriteSeq};
use lunix_iface::clock::Clock;
use lunix_iface::gc::DeleteFence;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::{Backend, ObjectKey, Version};

use super::acquire::Owner;
use super::own::{OwnEntry, OwnRecord};
use super::renew::Renewer;
use super::{FenceDenied, LeaseConfig, LeaseOwn, LeasePoints};
use crate::chain::{EpochConfirmed, TokenError};

/// Called when the fence state changes in a way a parked writer must hear of
/// (`Fencing -> Live`, `Claiming -> Live`, `Fenced`). Must not block, and must
/// not call back into the [`Authority`] (`renew_once`, `release`,
/// `stop_renewer`) or take a lock its caller may hold: it runs on whichever
/// thread first sees the transition, which can be a queue thread inside
/// [`AuthorityState::fence`] (the `Fenced` of an elapsed grace) or the renewer.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// A lease body this instance sealed and sent in this tenure (rule 11: the
/// only thing a read-back may be called "ours" against).
#[derive(Clone, Debug)]
pub(crate) struct Sent {
    /// The sealed bytes as sent.
    pub bytes: Bytes,
    /// `Clock::monotonic` before the wall clock was read and before the
    /// request left.
    pub sent: Duration,
    /// The deadline in the body.
    pub deadline: TimeMs,
    /// The body's deadline is newer than the last one: a success may extend
    /// the owner's validity (a wall clock that stepped back gives a body that
    /// promises nothing new).
    pub extends: bool,
}

/// The writer side.
#[derive(Debug)]
pub(crate) struct Writer {
    /// The version the next `If-Match` carries.
    pub version: Version,
    /// The highest deadline written; the next body's deadline never goes below.
    pub last_deadline: TimeMs,
    /// Attempts since the last confirmed version.
    pub pending: Vec<Sent>,
    /// The send time of the body that last extended the validity: the next
    /// renewal is due `renew` after it.
    pub last_sent: Duration,
    /// `state/lease-own`, as last stored.
    pub record: OwnRecord,
    /// The entry of the last confirmed body.
    pub confirmed: OwnEntry,
}

/// Why the owner became `Fenced`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Cause {
    /// A renewal lost its CAS and the object is not ours.
    Lost,
    /// The lease object is gone.
    Missing,
    /// A commit publication met an occupant of an equal or higher epoch.
    CommitLost,
    /// No renewal in `valid_until + fence_grace`.
    Grace,
    /// A graceful release started.
    Released,
}

impl Cause {
    fn index(self) -> usize {
        match self {
            Self::Lost => 0,
            Self::Missing => 1,
            Self::CommitLost => 2,
            Self::Grace => 3,
            Self::Released => 4,
        }
    }
}

/// Counters, one per cause (read with [`Authority::stats`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct LeaseStats {
    /// Fenced because a renewal lost to someone else's write.
    pub fenced_lost: u64,
    /// Fenced because the lease object was gone (an alarm).
    pub fenced_missing: u64,
    /// Fenced by a commit that met an equal or higher epoch.
    pub fenced_commit_lost: u64,
    /// Fenced because the grace ran out.
    pub fenced_grace: u64,
    /// Latched by a release.
    pub released: u64,
    /// Renewals confirmed.
    pub renewals: u64,
    /// Renewals that failed without evidence (retried).
    pub renewal_failures: u64,
}

pub(crate) struct Shared {
    pub backend: Backend,
    pub codec: Arc<MetaSuite>,
    pub clock: Arc<dyn Clock>,
    pub cfg: LeaseConfig,
    pub volume: VolumeUuid,
    pub me: Owner,
    pub epoch: Epoch,
    pub key: ObjectKey,
    pub points: Arc<dyn LeasePoints>,
    pub own: Arc<dyn LeaseOwn>,
    valid_until_ns: AtomicU64,
    latched: AtomicBool,
    claiming: AtomicBool,
    /// `commit_seq + 1`; 0 is none.
    tip: AtomicU64,
    /// `cut_seq + 1`; 0 is none.
    published: AtomicU64,
    causes: [AtomicU64; 5],
    pub(crate) renewals: AtomicU64,
    pub(crate) renewal_failures: AtomicU64,
    pub writer: Mutex<Writer>,
    /// Held for a whole renewal (and a release): one attempt at a time, so
    /// each call judges its own record. Taken before `writer`.
    pub renew_lock: Mutex<()>,
    waker: OnceLock<Waker>,
    pub(crate) renewer: Mutex<Option<Renewer>>,
}

pub(crate) fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

pub(crate) fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the acquire hands to [`Authority`].
pub(crate) struct Init {
    pub backend: Backend,
    pub codec: Arc<MetaSuite>,
    pub clock: Arc<dyn Clock>,
    pub cfg: LeaseConfig,
    pub volume: VolumeUuid,
    pub me: Owner,
    pub epoch: Epoch,
    pub key: ObjectKey,
    pub points: Arc<dyn LeasePoints>,
    pub own: Arc<dyn LeaseOwn>,
    pub record: OwnRecord,
    pub confirmed: OwnEntry,
    pub version: Version,
    pub deadline: TimeMs,
    pub sent: Duration,
}

impl Shared {
    pub(crate) fn is_latched(&self) -> bool {
        self.latched.load(Ordering::SeqCst)
    }

    pub(crate) fn wake(&self) {
        if let Some(w) = self.waker.get() {
            w();
        }
    }

    /// Latches `Fenced`; the first call logs and wakes.
    pub(crate) fn latch(&self, cause: Cause) {
        if self.latched.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(c) = self.causes.get(cause.index()) {
            c.fetch_add(1, Ordering::SeqCst);
        }
        match cause {
            Cause::Missing => {
                tracing::error!(epoch = self.epoch.0, "lease object is gone: fenced (alarm)");
            }
            Cause::Lost | Cause::CommitLost => {
                tracing::error!(epoch = self.epoch.0, ?cause, "superseded: fenced");
            }
            Cause::Grace => tracing::warn!(epoch = self.epoch.0, "fence grace elapsed: fenced"),
            Cause::Released => tracing::info!(epoch = self.epoch.0, "lease released"),
        }
        self.wake();
    }

    /// Raises `valid_until`; only called with the writer mutex held and the
    /// latch checked, and it never lowers.
    pub(crate) fn raise_valid(&self, to: Duration) {
        self.valid_until_ns.fetch_max(ns(to), Ordering::SeqCst);
    }

    /// Lowers `valid_until` (a wall-clock jump no renewal has vouched for).
    pub(crate) fn curtail(&self, to: Duration) {
        self.valid_until_ns.fetch_min(ns(to), Ordering::SeqCst);
    }

    pub(crate) fn raw_valid_until(&self) -> Duration {
        Duration::from_nanos(self.valid_until_ns.load(Ordering::SeqCst))
    }

    /// The state now, derived. The atomics are loaded first and the clock last:
    /// a thread stalled in between returns a state of the later time, never of
    /// an earlier one. `Fenced` latches.
    pub(crate) fn fence_state(&self) -> FenceState {
        if self.is_latched() {
            return FenceState::Fenced;
        }
        let claiming = self.claiming.load(Ordering::SeqCst);
        let vu = self.raw_valid_until();
        let now = self.clock.monotonic();
        if now >= vu.saturating_add(self.cfg.fence_grace) {
            self.latch(Cause::Grace);
            return FenceState::Fenced;
        }
        if now >= vu {
            return FenceState::Fencing { since: vu };
        }
        if claiming {
            FenceState::Claiming
        } else {
            FenceState::Live
        }
    }
}

/// This host's ownership of one volume, from a successful acquire until it is
/// fenced or released. Cheap to clone (one shared state); implements
/// [`AuthorityState`].
///
/// An `Authority` is born `Claiming`: the caller reconciles, claims the EPOCH
/// ([`EpochClaim`](crate::chain::EpochClaim)) and calls [`confirm`](Self::confirm)
/// with the token. It must run [`start_renewer`](Self::start_renewer) at once:
/// reconcile can outlast the validity.
#[derive(Clone)]
pub struct Authority(pub(crate) Arc<Shared>);

impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authority")
            .field("epoch", &self.0.epoch)
            .field("fence", &self.fence())
            .finish_non_exhaustive()
    }
}

impl Authority {
    pub(crate) fn new(i: Init) -> Self {
        let valid = i.sent.saturating_add(i.cfg.validity());
        Self(Arc::new(Shared {
            backend: i.backend,
            codec: i.codec,
            clock: i.clock,
            cfg: i.cfg,
            volume: i.volume,
            me: i.me,
            epoch: i.epoch,
            key: i.key,
            points: i.points,
            own: i.own,
            valid_until_ns: AtomicU64::new(ns(valid)),
            latched: AtomicBool::new(false),
            claiming: AtomicBool::new(true),
            tip: AtomicU64::new(0),
            published: AtomicU64::new(0),
            causes: Default::default(),
            renewals: AtomicU64::new(0),
            renewal_failures: AtomicU64::new(0),
            writer: Mutex::new(Writer {
                version: i.version,
                last_deadline: i.deadline,
                pending: Vec::new(),
                last_sent: i.sent,
                record: i.record,
                confirmed: i.confirmed,
            }),
            renew_lock: Mutex::new(()),
            waker: OnceLock::new(),
            renewer: Mutex::new(None),
        }))
    }

    /// The EPOCH of this attach is confirmed (the claim returned the token):
    /// `Claiming` becomes `Live`.
    ///
    /// # Errors
    /// [`FenceDenied`] for a token of another volume or epoch, or when the
    /// owner is already `Fenced` (a fenced owner cannot be confirmed).
    pub fn confirm(&self, token: &EpochConfirmed) -> Result<(), FenceDenied> {
        let s = &self.0;
        if token.volume() != s.volume {
            return Err(TokenError::WrongVolume.into());
        }
        if token.epoch() != s.epoch {
            return Err(TokenError::EpochMismatch {
                token: token.epoch().0,
                live: s.epoch.0,
            }
            .into());
        }
        if s.fence_state().is_fenced() {
            return Err(FenceDenied::NotLive);
        }
        s.claiming.store(false, Ordering::SeqCst);
        // The latch is read last: a fence that raced the store wins.
        if s.is_latched() {
            return Err(FenceDenied::NotLive);
        }
        tracing::info!(epoch = s.epoch.0, "EPOCH confirmed: live");
        s.wake();
        Ok(())
    }

    /// The fence for remote deletes (M14), only for a confirmed, `Live` owner.
    ///
    /// # Errors
    /// [`FenceDenied`]: the token does not check, or the owner is `Claiming`,
    /// `Fencing` or `Fenced`.
    pub fn delete_fence(&self, token: &EpochConfirmed) -> Result<DeleteFence, FenceDenied> {
        let s = &self.0;
        token.check(&s.volume, self)?;
        if self.fence() != FenceState::Live {
            return Err(FenceDenied::NotLive);
        }
        let fence = DeleteFence {
            epoch: s.epoch,
            valid_until: s.raw_valid_until(),
        };
        if s.is_latched() {
            return Err(FenceDenied::NotLive);
        }
        Ok(fence)
    }

    /// A commit publication (M7) or the EPOCH claim (M13) met an occupant of
    /// `observed_epoch` at its slot. An equal epoch is a rival of this lease
    /// epoch, a higher one a successor: both fence at once. A lower epoch is
    /// not fencing (the publisher reconciles it).
    pub fn note_commit_lost(&self, observed_epoch: Epoch) {
        if observed_epoch >= self.0.epoch {
            self.0.latch(Cause::CommitLost);
        } else {
            tracing::debug!(
                observed = observed_epoch.0,
                epoch = self.0.epoch.0,
                "lower-epoch occupant: not fencing"
            );
        }
    }

    /// The newest commit this host has verified or published (only rises).
    pub fn note_tip(&self, seq: CommitSeq) {
        self.0
            .tip
            .fetch_max(seq.0.saturating_add(1), Ordering::SeqCst);
    }

    /// The `cut_seq` of the newest commit published and confirmed (only rises).
    pub fn note_published(&self, cut: WriteSeq) {
        self.0
            .published
            .fetch_max(cut.0.saturating_add(1), Ordering::SeqCst);
    }

    /// Registers the callback told of `Fencing -> Live`, `Claiming -> Live` and
    /// `Fenced`. Set once; a second call is ignored and returns `false`.
    pub fn set_waker(&self, waker: Waker) -> bool {
        self.0.waker.set(waker).is_ok()
    }

    /// The last `valid_until` as stored, whatever the latch says (the public
    /// [`AuthorityState::valid_until`] is zero once fenced).
    pub fn last_valid_until(&self) -> Duration {
        self.0.raw_valid_until()
    }

    /// Runs `f` with the writer mutex held, for the test that the state read is
    /// lock-free (a reader that took the lock would block until `f` returns).
    #[doc(hidden)]
    pub fn __hold_writer<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = lock(&self.0.writer);
        f()
    }

    /// The wall clock ran ahead of the monotonic clock by `ahead` (a paused
    /// guest or a clock step), seen by the renewer. Beyond the skew allowance
    /// nothing vouches for the validity any more: it is cut to now, and every
    /// attempt in flight is marked non-extending, so only a body sealed after
    /// the jump can extend it again.
    pub fn note_wall_jump(&self, ahead: Duration) {
        let s = &self.0;
        if ahead <= s.cfg.skew_allowance {
            return;
        }
        let mut w = lock(&s.writer);
        for r in &mut w.pending {
            r.extends = false;
        }
        s.curtail(s.clock.monotonic());
        drop(w);
        tracing::warn!(
            ?ahead,
            epoch = s.epoch.0,
            "wall clock jump: validity cut to now"
        );
    }

    /// The send time of the body that last extended the validity.
    pub(crate) fn last_sent(&self) -> Duration {
        lock(&self.0.writer).last_sent
    }

    /// The owner named in the lease.
    pub fn owner(&self) -> &Owner {
        &self.0.me
    }

    /// The clock the lease runs on. A remote delete compares this timeline
    /// with the backend's, so the reaper refuses a backend built on another
    /// clock (M14 N3).
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.0.clock
    }

    /// The timing constants this authority runs with.
    pub fn config(&self) -> LeaseConfig {
        self.0.cfg
    }

    /// One counter per cause.
    pub fn stats(&self) -> LeaseStats {
        let s = &self.0;
        let c = |i: usize| s.causes.get(i).map_or(0, |a| a.load(Ordering::SeqCst));
        LeaseStats {
            fenced_lost: c(Cause::Lost.index()),
            fenced_missing: c(Cause::Missing.index()),
            fenced_commit_lost: c(Cause::CommitLost.index()),
            fenced_grace: c(Cause::Grace.index()),
            released: c(Cause::Released.index()),
            renewals: s.renewals.load(Ordering::SeqCst),
            renewal_failures: s.renewal_failures.load(Ordering::SeqCst),
        }
    }
}

impl AuthorityState for Authority {
    fn epoch(&self) -> Epoch {
        self.0.epoch
    }

    fn fence(&self) -> FenceState {
        self.0.fence_state()
    }

    fn valid_until(&self) -> Option<Duration> {
        if self.fence().is_fenced() {
            return Some(Duration::ZERO);
        }
        let raw = self.0.raw_valid_until();
        // The latch is read last: a fence that raced the load wins.
        if self.0.is_latched() {
            return Some(Duration::ZERO);
        }
        Some(raw)
    }

    fn authority_tip(&self) -> Option<CommitSeq> {
        match self.0.tip.load(Ordering::SeqCst) {
            0 => None,
            n => Some(CommitSeq(n - 1)),
        }
    }

    fn published_cut_seq(&self) -> Option<WriteSeq> {
        match self.0.published.load(Ordering::SeqCst) {
            0 => None,
            n => Some(WriteSeq(n - 1)),
        }
    }
}
