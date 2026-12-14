//! The evictor and the two ladder steps (M12, design sections 6 and 7).
//!
//! [`Evictor`] owns the slab-entry pass ([`CacheEvictor`]), the segment pass
//! ([`SegmentEvictor`]), the role, the pass mutex and the trickle thread. The
//! daemon builds it after the tier and the space gate, installs the steps with
//! [`Evictor::register`] and arms it with [`Evictor::set_role`].
//!
//! # Who may evict
//!
//! Nothing is evicted unless all hold: the tier has a backend; the role is
//! [`Role::Cache`] (a fresh evictor is `Store`, and so is every role that is
//! not named `cache`: an unknown role fails safe); and the [`EvictGuard`]
//! passes (M16 implements it with the epoch confirmation and the fence). A
//! refusal is `Freed(0)` and one counter per cause, never an error.
//!
//! # Locks
//!
//! `pass mutex` -> persist gate -> flight map -> { slab, inventory, sidecar,
//! `SegGens` } -> a policy mutex (leaf) -> the space gate (leaf). The pass
//! mutex serialises a ladder step with a trickle slice and is held across file
//! I/O by design; nothing else takes it. Both users **only try it**: a ladder
//! step that finds a trickle slice running returns `Freed(0)` and the ladder
//! goes on to `Compact` (Fable M4), and the trickle works in slices of one
//! batch, giving the mutex up between them.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::time::Duration;

use lunix_format::SegId;
use lunix_iface::clock::Clock;
use lunix_iface::space::{
    Freed, Ladder, LadderStep, LadderStepKind, SpaceGate, SpaceSnapshot, Urgency,
};
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, Result};

use crate::slab::entry::Key;
use crate::slab::Origin;
use crate::tier::{CacheEvents, TieredSegments};

use super::cache::{CacheConfig, CacheEvictor, CacheStats};
use super::marks::Marks;
use super::segment::{SegmentConfig, SegmentEvictor, SegmentStats};
use super::trickle::Trickle;
use super::{Evidence, Role};

/// The attach guard: the checks that only the daemon can make (the epoch is
/// confirmed, the lease is held). M16 implements it; the evictor cannot be
/// built without one, so it cannot be forgotten.
pub trait EvictGuard: Send + Sync {
    /// Ok while evicting is allowed. Any error means "not now": the step
    /// frees nothing and the next one asks again.
    ///
    /// # Errors
    /// Whatever stops the volume from evicting.
    fn check(&self) -> Result<()>;
}

/// What the caller names; there are no defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvictConfig {
    /// The role at start ([`Role::Store`] for an unknown one).
    pub role: Role,
    /// How long the trickle sleeps after a tick (M16 passes the gate's refresh
    /// interval). Above zero: a zero interval would be a busy loop.
    pub trickle_interval: Duration,
    /// The slab-entry pass.
    pub cache: CacheConfig,
    /// The segment pass.
    pub segments: SegmentConfig,
}

/// The evictor's counters at one moment: one per distinct cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvictStats {
    /// A step or tick refused: no backend.
    pub refused_no_backend: u64,
    /// A step or tick refused: the role is `Store`.
    pub refused_role: u64,
    /// A step or tick refused: the guard said no, at its start or just before
    /// an unlink or a slab step. The counter operators read; the pass and the
    /// tier counters (`SegmentStats::refused_guard`, `evict_skipped_guard`)
    /// say where it stopped.
    pub refused_guard: u64,
    /// A step that found the pass mutex taken and freed nothing.
    pub pass_busy: u64,
    /// `EvictCache` steps run.
    pub cache_steps: u64,
    /// `EvictSynced` steps run.
    pub synced_steps: u64,
    /// Trickle ticks started.
    pub trickle_ticks: u64,
    /// Trickle slices run.
    pub trickle_slices: u64,
    /// Ticks that stopped because a request waits for space (the ladder works).
    pub trickle_waiter_skips: u64,
    /// Ticks that stopped because a step held the pass mutex.
    pub trickle_busy_skips: u64,
    /// Bytes the trickle freed.
    pub trickle_freed: u64,
    /// The slab-entry pass.
    pub cache: CacheStats,
    /// The segment pass.
    pub segments: SegmentStats,
}

#[derive(Debug, Default)]
pub(super) struct Counters {
    pub(super) refused_no_backend: AtomicU64,
    pub(super) refused_role: AtomicU64,
    pub(super) refused_guard: AtomicU64,
    pub(super) pass_busy: AtomicU64,
    pub(super) cache_steps: AtomicU64,
    pub(super) synced_steps: AtomicU64,
    pub(super) trickle_ticks: AtomicU64,
    pub(super) trickle_slices: AtomicU64,
    pub(super) trickle_waiter_skips: AtomicU64,
    pub(super) trickle_busy_skips: AtomicU64,
    pub(super) trickle_freed: AtomicU64,
}

pub(super) fn bump(c: &AtomicU64) {
    // Relaxed: a statistic, ordering nothing.
    c.fetch_add(1, Ordering::Relaxed);
}

fn get(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

/// Both passes, the role, the pass mutex and the trickle thread.
pub struct Evictor {
    tier: Arc<TieredSegments>,
    pub(super) gate: Arc<dyn SpaceGate>,
    guard: Arc<dyn EvictGuard>,
    pub(super) cache: CacheEvictor,
    pub(super) segments: SegmentEvictor,
    enabled: bool,
    pub(super) pass: Mutex<()>,
    trickle: Trickle,
    pub(super) counters: Counters,
}

impl Drop for Evictor {
    fn drop(&mut self) {
        // The last owner may be a thread inside a feed callback that holds the
        // tier's persist gate, which the trickle can be waiting for in the
        // door: joining here could stop both for good (Opus R-S1). So the
        // drop only signals; the thread ends by itself, and only an explicit
        // `shutdown` waits for it.
        self.trickle.signal_stop();
    }
}

impl std::fmt::Debug for Evictor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Evictor")
            .field("enabled", &self.enabled)
            .field("role", &self.role())
            .finish_non_exhaustive()
    }
}

/// The two policies' event feed. It holds the evictor weakly, so the tier
/// (which owns the feed) and the evictor (which owns the tier) form no cycle.
struct Feed(Weak<Evictor>);

impl std::fmt::Debug for Feed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Feed").finish_non_exhaustive()
    }
}

impl CacheEvents for Feed {
    fn inserted(&self, key: &Key, bytes: u64, origin: Origin) {
        if let Some(ev) = self.0.upgrade() {
            ev.cache.inserted(*key, bytes, origin);
        }
    }
    fn slab_hit(&self, key: &Key) {
        if let Some(ev) = self.0.upgrade() {
            ev.cache.slab_hit(key);
        }
    }
    fn local_hit(&self, seg: SegId) {
        if let Some(ev) = self.0.upgrade() {
            ev.segments.local_hit(seg);
        }
    }
    fn removed(&self, key: &Key) {
        if let Some(ev) = self.0.upgrade() {
            ev.cache.removed(key);
        }
    }
    fn removed_segment(&self, seg: SegId) {
        if let Some(ev) = self.0.upgrade() {
            ev.cache.removed_segment(seg);
            ev.segments.removed_segment(seg);
        }
    }
    fn reset(&self) {
        if let Some(ev) = self.0.upgrade() {
            ev.cache.reset();
            ev.segments.reset();
        }
    }
}

pub(super) fn pass_guard(m: &Mutex<()>) -> Option<MutexGuard<'_, ()>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl Evictor {
    /// Builds the evictor: the restart reconcile and both policies from the
    /// disk ([`SegmentEvictor::open`], [`CacheEvictor::new`]), the event feed
    /// into the tier, and the trickle thread. Call it before the steps are
    /// registered. A tier with no backend gives a disabled evictor: no feed,
    /// no thread, and every step refuses.
    ///
    /// # Errors
    /// `Invalid` for a zero trickle interval or batch, or when the tier has
    /// events already; the reconcile's and the listing's errors; the host
    /// error of the thread.
    pub fn open(
        tier: Arc<TieredSegments>,
        gate: Arc<dyn SpaceGate>,
        guard: Arc<dyn EvictGuard>,
        evidence: Evidence,
        authority: Arc<dyn AuthorityState>,
        clock: Arc<dyn Clock>,
        cfg: EvictConfig,
    ) -> Result<Arc<Self>> {
        if cfg.trickle_interval.is_zero() {
            return Err(Error::Invalid {
                why: "the trickle interval must be above zero",
            });
        }
        let segments = SegmentEvictor::open(
            Arc::clone(&tier),
            evidence,
            authority,
            clock,
            cfg.segments,
            cfg.role,
        )?;
        let cache = CacheEvictor::unadopted(Arc::clone(&tier), cfg.cache)?;
        let enabled = tier.inventory().is_some();
        let ev = Arc::new(Self {
            tier,
            gate,
            guard,
            cache,
            segments,
            enabled,
            pass: Mutex::new(()),
            trickle: Trickle::default(),
            counters: Counters::default(),
        });
        if enabled {
            // The thread first: a failed spawn then leaves no feed behind on
            // the tier (Opus N6), and a failed `set_events` drops `ev`, whose
            // `Drop` ends the thread.
            ev.trickle
                .start(Arc::downgrade(&ev), cfg.trickle_interval)?;
            ev.tier.set_events(Arc::new(Feed(Arc::downgrade(&ev))))?;
            // The feed is live: entries stored from now on are announced.
            // The slab's entries up to now are added to the gaps (Opus S5).
            ev.cache.adopt_slab();
        }
        Ok(ev)
    }

    /// Installs `EvictCache` and `EvictSynced` on the ladder, each replacing
    /// an earlier one. The ladder runs them on its own thread.
    pub fn register(self: &Arc<Self>, ladder: &dyn Ladder) {
        ladder.register(
            LadderStepKind::EvictCache,
            Box::new(EvictCacheStep(Arc::downgrade(self))),
        );
        ladder.register(
            LadderStepKind::EvictSynced,
            Box::new(EvictSyncedStep(Arc::downgrade(self))),
        );
    }

    /// Sets the role. Idempotent; arming wakes the trickle.
    pub fn set_role(&self, role: Role) {
        let was = self.segments.role();
        self.segments.set_role(role);
        if was == Role::Store && role == Role::Cache {
            self.trickle.wake();
        }
    }

    /// The role now.
    pub fn role(&self) -> Role {
        self.segments.role()
    }

    /// False for a volume with no backend.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The counters.
    pub fn stats(&self) -> EvictStats {
        let c = &self.counters;
        EvictStats {
            refused_no_backend: get(&c.refused_no_backend),
            refused_role: get(&c.refused_role),
            refused_guard: get(&c.refused_guard),
            pass_busy: get(&c.pass_busy),
            cache_steps: get(&c.cache_steps),
            synced_steps: get(&c.synced_steps),
            trickle_ticks: get(&c.trickle_ticks),
            trickle_slices: get(&c.trickle_slices),
            trickle_waiter_skips: get(&c.trickle_waiter_skips),
            trickle_busy_skips: get(&c.trickle_busy_skips),
            trickle_freed: get(&c.trickle_freed),
            cache: self.cache.stats(),
            segments: self.segments.stats(),
        }
    }

    /// Slab entries the cache policy tracks.
    pub fn cache_tracked(&self) -> usize {
        self.cache.tracked()
    }

    /// Segments the segment policy tracks (resident, not in flight).
    pub fn segments_tracked(&self) -> usize {
        self.segments.tracked()
    }

    /// The evidence's counters. The passes themselves are not reachable from
    /// here: every eviction goes through the steps and the trickle, which
    /// apply the role, the guard and the pass mutex (Opus S4).
    pub fn evidence_stats(&self) -> super::EvidenceStats {
        self.segments.evidence().stats()
    }

    /// Stops the trickle thread and joins it. Idempotent. The steps stay
    /// registered and still work; the gate's own shutdown drops them.
    pub fn shutdown(&self) {
        self.trickle.stop();
    }

    /// True when nothing may be evicted now; the cause is counted.
    pub(super) fn refused(&self) -> bool {
        if !self.enabled {
            bump(&self.counters.refused_no_backend);
            return true;
        }
        if self.segments.role() == Role::Store {
            bump(&self.counters.refused_role);
            return true;
        }
        if let Err(e) = self.guard.check() {
            tracing::debug!(error = %e, "evict: the guard does not allow eviction now");
            bump(&self.counters.refused_guard);
            return true;
        }
        false
    }

    /// The guard's last look, asked by a pass immediately before an unlink
    /// (steps and slices asked it once at their start). False when it refuses;
    /// the cause is counted as a guard refusal, like the start-of-step one.
    pub(super) fn permit(&self) -> bool {
        if let Err(e) = self.guard.check() {
            tracing::debug!(error = %e, "evict: the guard refused just before an unlink");
            bump(&self.counters.refused_guard);
            return false;
        }
        true
    }

    /// The segments a retained local commit names: their sidecars stay.
    pub(super) fn keep(&self) -> Result<BTreeSet<SegId>> {
        self.segments.evidence().local_commit_segments()
    }

    fn to_low(&self) -> u64 {
        let snap: SpaceSnapshot = self.gate.snapshot();
        Marks::of(&snap).to_low(snap.used())
    }

    fn cache_step(&self, want: u64, urgency: Urgency) -> Result<Freed> {
        if self.refused() {
            return Ok(Freed(0));
        }
        // Never wait for a trickle slice: the ladder runs one step at a time.
        let Some(_pass) = pass_guard(&self.pass) else {
            bump(&self.counters.pass_busy);
            return Ok(Freed(0));
        };
        bump(&self.counters.cache_steps);
        // The urgent pass frees what was asked and one batch, not down to
        // LOW (Fable S5): a parked 1 MiB write must not start an 8 GiB pass.
        // `Normal` never arrives today (the gate's ladder always passes
        // `Urgent`, design F4); it is the trickle's rule, kept so a gate that
        // sends it does the same. Do not tune it.
        let need = match urgency {
            Urgency::Urgent => want.saturating_add(self.cache.batch_bytes()),
            Urgency::Normal => want.max(self.to_low()),
        };
        self.cache.evict(need, &|| self.keep(), &|| self.permit())
    }

    fn synced_step(&self, want: u64, urgency: Urgency) -> Result<Freed> {
        if self.refused() {
            return Ok(Freed(0));
        }
        let Some(_pass) = pass_guard(&self.pass) else {
            bump(&self.counters.pass_busy);
            return Ok(Freed(0));
        };
        bump(&self.counters.synced_steps);
        // A segment pass ends with its last batch, so it frees the asked
        // bytes and at most one batch more.
        let need = match urgency {
            Urgency::Urgent => want,
            Urgency::Normal => want.max(self.to_low()),
        };
        self.segments.evict(need, &|| self.permit())
    }
}

/// The `EvictCache` rung: frees clean slab entries.
pub struct EvictCacheStep(Weak<Evictor>);

impl std::fmt::Debug for EvictCacheStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvictCacheStep").finish_non_exhaustive()
    }
}

impl EvictCacheStep {
    /// The step over `ev`.
    pub fn new(ev: &Arc<Evictor>) -> Self {
        Self(Arc::downgrade(ev))
    }
}

impl LadderStep for EvictCacheStep {
    fn run(&mut self, want_bytes: u64, urgency: Urgency) -> Result<Freed> {
        // The gate owns the step and the evictor owns the gate: a strong
        // reference here would be a cycle that only `LunixSpace::shutdown`
        // breaks (Opus S1).
        match self.0.upgrade() {
            Some(ev) => ev.cache_step(want_bytes, urgency),
            None => Ok(Freed(0)),
        }
    }
}

/// The `EvictSynced` rung: frees cold local segments the bucket holds.
pub struct EvictSyncedStep(Weak<Evictor>);

impl std::fmt::Debug for EvictSyncedStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvictSyncedStep").finish_non_exhaustive()
    }
}

impl EvictSyncedStep {
    /// The step over `ev`.
    pub fn new(ev: &Arc<Evictor>) -> Self {
        Self(Arc::downgrade(ev))
    }
}

impl LadderStep for EvictSyncedStep {
    fn run(&mut self, want_bytes: u64, urgency: Urgency) -> Result<Freed> {
        match self.0.upgrade() {
            Some(ev) => ev.synced_step(want_bytes, urgency),
            None => Ok(Freed(0)),
        }
    }
}
