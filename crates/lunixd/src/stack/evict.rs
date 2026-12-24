//! The evictor, its guard and the readahead of a backend volume (M16 run F,
//! design 3.3 and 4.9).
//!
//! Everything here starts **after the attach returned** (the EPOCH is
//! confirmed, the lease is `Live`), in this order, and each part registers its
//! stop with [`RemoteShared::add_pre_release_step`] in the same call that
//! starts it (review 55 F):
//!
//! 1. the dedup scope is asserted to be the lease's epoch;
//! 2. the persisted condemned list is seeded into the tier's delete marks, so a
//!    segment the collector condemned before a restart is never evicted
//!    (Q12 (a); an unreadable list means no evictor: on any doubt the local
//!    copy stays);
//! 3. the readahead, then the evictor, whose role is the volume's durable
//!    `tier` (an unknown role is `Store`, which never evicts).
//!
//! [`LeaseGuard`] is the one predicate for the evictor and the ladder's
//! `Compact` step: the fence is `Live` (so the EPOCH is confirmed), the epoch
//! is a lease's, and the lease has time left on the engine's clock. A stop
//! step proves "no eviction can run" by closing the gate of the ladder steps,
//! waiting for those in flight, and joining the trickle.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use lunix_cache::evict::{
    CacheConfig, EvictCacheStep, EvictConfig, EvictGuard, EvictSyncedStep, Evictor, Evidence, Role,
    SegmentConfig,
};
use lunix_cache::readahead::{MapResolver, Readahead, ReadaheadConfig, Resolver};
use lunix_cache::tier::TieredSegments;
use lunix_format::local::Tier;
use lunix_format::{Epoch, SegId};
use lunix_gc::ObjectRef;
use lunix_iface::clock::Clock;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::EvictionStatus;
use lunix_iface::index::ChunkIndex;
use lunix_iface::space::{Freed, Ladder, LadderStep, LadderStepKind, SpaceGate, Urgency};
use lunix_iface::store::{GcStateStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, Result};

use crate::config::DaemonConfig;

use super::detach::{StepEnd, StopStage};
use super::ladder::Borrows;
use super::{invalid, StackError, VolumeStack};

/// HEADs one eviction pass may send.
const HEAD_CAP: usize = 64;
/// Pinned victims one pass looks at before it ends.
const PIN_CAP: usize = 4096;
/// How long at most a 404 or a wrong size is not asked again; a publish ends
/// the wait early.
const UNPROVEN_FOR: Duration = Duration::from_secs(60);

/// The evictor's settings, from `lunixd.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvictSettings {
    /// `evict_batch_bytes`.
    pub batch_bytes: u64,
    /// `evict_segment_batch`.
    pub segment_batch: usize,
    /// `evict_trickle_ms`.
    pub trickle: Duration,
    /// `evict_guard_margin_ms`.
    pub guard_margin: Duration,
}

impl Default for EvictSettings {
    fn default() -> Self {
        Self::from_config(&DaemonConfig::default())
    }
}

impl EvictSettings {
    /// The settings of a daemon configuration.
    #[must_use]
    pub fn from_config(cfg: &DaemonConfig) -> Self {
        Self {
            batch_bytes: cfg.remote.evict_batch_bytes,
            segment_batch: cfg.remote.evict_segment_batch,
            trickle: cfg.remote.evict_trickle,
            guard_margin: cfg.remote.evict_guard_margin,
        }
    }

    fn config(&self, role: Role) -> EvictConfig {
        EvictConfig {
            role,
            trickle_interval: self.trickle,
            cache: CacheConfig {
                batch_bytes: self.batch_bytes,
            },
            segments: SegmentConfig {
                batch: self.segment_batch,
                head_cap: HEAD_CAP,
                pin_cap: PIN_CAP,
                unproven_for: UNPROVEN_FOR,
            },
        }
    }
}

/// What the lease must allow before the evictor frees a local copy or the
/// ladder compacts (design 4.9): `fence == Live` (the EPOCH is confirmed),
/// and lease time left on the engine's clock. The predicate of
/// `Engine::evict_or_compact_ok` narrowed to `Live`.
pub struct LeaseGuard {
    authority: Arc<dyn AuthorityState>,
    clock: Arc<dyn Clock>,
    /// The evictor needs a lease; a compaction of a volume with no backend
    /// does not.
    lease_required: bool,
    /// The lease time that must be left: the evictor's proof and its unlink
    /// are a HEAD batch apart (review runF S7).
    margin: Duration,
    closed: AtomicBool,
}

impl std::fmt::Debug for LeaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseGuard")
            .field("lease_required", &self.lease_required)
            .finish_non_exhaustive()
    }
}

impl LeaseGuard {
    /// The guard of the ladder's `Compact` step: a volume with no lease
    /// (epoch 0) may compact, one with a lease only while it is live.
    #[must_use]
    pub fn compaction(authority: Arc<dyn AuthorityState>, clock: Arc<dyn Clock>) -> Self {
        Self {
            authority,
            clock,
            lease_required: false,
            margin: Duration::ZERO,
            closed: AtomicBool::new(false),
        }
    }

    /// The guard of the evictor: a lease is required and at least `margin` of
    /// it must be left.
    #[must_use]
    pub fn eviction(
        authority: Arc<dyn AuthorityState>,
        clock: Arc<dyn Clock>,
        margin: Duration,
    ) -> Self {
        Self {
            authority,
            clock,
            lease_required: true,
            margin,
            closed: AtomicBool::new(false),
        }
    }

    /// Refuses everything from now on (the evictor's stop).
    pub fn close(&self) {
        // SeqCst: one flag, read by the evictor's threads; nothing argues for less.
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl EvictGuard for LeaseGuard {
    fn check(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Refused {
                why: "the guard is closed",
            });
        }
        if self.authority.epoch() == Epoch(0) {
            return if self.lease_required {
                Err(Error::Refused { why: "no lease" })
            } else {
                Ok(())
            };
        }
        match self.authority.fence() {
            FenceState::Live => {}
            FenceState::Claiming => {
                return Err(Error::Refused {
                    why: "the EPOCH is not confirmed",
                })
            }
            FenceState::Fencing { .. } => {
                return Err(Error::Refused {
                    why: "the lease is fencing",
                })
            }
            FenceState::Fenced => {
                return Err(Error::Refused {
                    why: "the lease is fenced",
                })
            }
        }
        let left = self
            .authority
            .valid_until()
            .and_then(|until| until.checked_sub(self.clock.monotonic()));
        match left {
            Some(left) if !left.is_zero() && left >= self.margin => Ok(()),
            _ => Err(Error::Refused {
                why: "the lease has no time left",
            }),
        }
    }
}

/// A ladder step that runs only while `gate` is open, and that the stop waits
/// for.
struct GatedStep {
    inner: Box<dyn LadderStep>,
    gate: Arc<Borrows>,
}

impl LadderStep for GatedStep {
    fn run(&mut self, want_bytes: u64, urgency: Urgency) -> Result<Freed> {
        let Some(_in_flight) = self.gate.enter() else {
            return Ok(Freed(0));
        };
        self.inner.run(want_bytes, urgency)
    }
}

/// The evictor's stop: no ladder step runs or starts, the guard is closed, the
/// trickle is joined; all within `left` on `clock`. Idle only when each part
/// proved it.
fn stop_evictor(
    ev: Arc<Evictor>,
    guard: &LeaseGuard,
    gate: &Borrows,
    left: Duration,
    clock: &dyn Clock,
) -> StepEnd {
    guard.close();
    let started = clock.monotonic();
    // The trickle's join runs beside the wait for the ladder steps, so each
    // part is judged on its own within `left`.
    let (tx, rx) = mpsc::channel::<()>();
    let joiner = std::thread::Builder::new()
        .name("lunixd-evict-stop".into())
        .spawn(move || {
            ev.shutdown();
            // The evictor ends here: its tier clone goes with it.
            drop(ev);
            let _ = tx.send(());
        });
    let gate_idle = gate.close_and_wait(left);
    let remaining = left.saturating_sub(clock.monotonic().saturating_sub(started));
    let joined = match joiner {
        Ok(_) => rx.recv_timeout(remaining).is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "the evictor's stop thread did not start");
            false
        }
    };
    if gate_idle && joined {
        StepEnd::Idle
    } else {
        tracing::warn!(
            gate_idle,
            joined,
            "the evictor did not stop within its bound"
        );
        StepEnd::NotIdle
    }
}

/// Proof that the persisted condemned list is in the tier's delete marks: the
/// evictor opens only with one in hand, so the order (seed, then open) cannot
/// be swapped (Fable runF S5 (a)).
struct SkipSetSeeded {
    seeded: usize,
}

/// Seeds the condemned list into the tier's marks. `Ok(None)`: the list cannot
/// be trusted (unreadable, or it does not decode) and no evictor may run.
fn seed_skip_set(stack: &VolumeStack, tier: &TieredSegments) -> Option<SkipSetSeeded> {
    use lunix_iface::store::CondemnedState;
    // While the lost-list marker stands no object leaves the skip set: a list
    // that decodes still proves nothing about the DELETEs of an earlier life
    // (M17 A2). The clearing pass removes the marker; the evictor starts at the
    // next attach. A marker that cannot be read stands.
    match stack.store.list_lost() {
        Ok(false) => {}
        Ok(true) => {
            tracing::warn!(
                "the condemned list of an earlier life was lost: no evictor until the clearing pass accounts for every local object"
            );
            return None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "the lost-list marker cannot be read: no evictor, the local copies stay");
            return None;
        }
    }
    let stored = match stack.store.condemned_state() {
        Ok(CondemnedState::Absent) => None,
        Ok(CondemnedState::List(file)) => Some(file),
        Ok(CondemnedState::Invalid) => {
            tracing::warn!(
                "the condemned list is corrupt: no evictor until the next mark rebuilds it"
            );
            return None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "the condemned list cannot be read: no evictor, the local copies stay");
            return None;
        }
    };
    let listed: Vec<SegId> = match stored.as_ref() {
        None => Vec::new(),
        Some(file) => {
            let Some(list) = lunix_gc::CondemnedList::from_file(file) else {
                tracing::warn!(
                    "the condemned list does not decode: no evictor until the next mark rebuilds it"
                );
                return None;
            };
            list.entries
                .keys()
                .filter_map(|o| match o {
                    ObjectRef::Segment(s) => Some(*s),
                    ObjectRef::Pack(_) | ObjectRef::Run(_) | ObjectRef::Commit(_) => None,
                })
                .collect()
        }
    };
    let seeded = tier.seed_delete_marks(listed);
    tracing::debug!(seeded, "the evictor's skip set was seeded");
    Some(SkipSetSeeded { seeded })
}

/// The only way this module opens the evictor: with the skip set seeded.
#[allow(
    clippy::too_many_arguments,
    reason = "Evictor::open's own list, plus the witness"
)]
fn open_seeded(
    _skip: &SkipSetSeeded,
    tier: Arc<TieredSegments>,
    gate: Arc<dyn SpaceGate>,
    guard: Arc<dyn EvictGuard>,
    evidence: Evidence,
    authority: Arc<dyn AuthorityState>,
    clock: Arc<dyn Clock>,
    cfg: EvictConfig,
) -> Result<Arc<Evictor>> {
    Evictor::open(tier, gate, guard, evidence, authority, clock, cfg)
}

/// Starts the evictor of an attached backend volume (see the module docs for
/// the order). `Ok(None)`: no evictor runs (the condemned list could not be
/// trusted); the local copies stay.
///
/// # Errors
/// The dedup scope is not the lease's epoch, the evictor could not open, or the
/// pre-release registry was closed.
pub(super) fn start_evictor(
    stack: &VolumeStack,
    settings: &EvictSettings,
) -> std::result::Result<Option<Arc<Evictor>>, StackError> {
    let Some(remote) = stack.remote.as_ref() else {
        return Ok(None);
    };
    let Some(tier) = remote.tier() else {
        return Ok(None);
    };
    let shared = remote.shared();
    let epoch = AuthorityState::epoch(shared.authority());
    // E-a: the evictor never starts under a scope other than the lease's.
    if stack.index.dedup_scope() != epoch.0 {
        return Err(invalid(format!(
            "the dedup scope {} is not the lease epoch {}: no evictor",
            stack.index.dedup_scope(),
            epoch.0
        )));
    }
    if shared.evictor().is_some() {
        return Err(invalid("the evictor already started"));
    }
    // The skip set (design 4.9, Q12 (a)): seeded before the evictor exists.
    let Some(skip) = seed_skip_set(stack, &tier) else {
        shared
            .status()
            .set_eviction(EvictionStatus::NoEvictorCondemnedList);
        return Ok(None);
    };
    let seeded = skip.seeded;

    let authority: Arc<dyn AuthorityState> = stack.add.switches.authority.clone();
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let evidence = Evidence::new(
        Arc::new(tier.clone()),
        Arc::clone(&authority),
        stack.add.switches.pins.clone(),
        Arc::new(stack.store.clone()),
        codec,
    );
    // A renewal restores a full ttl, so the most lease time the guard ever sees
    // is the ttl less one renewal interval (review m16h NIT).
    let lease = shared.authority().config();
    let most = lease.ttl.saturating_sub(lease.renew);
    if settings.guard_margin >= most {
        tracing::warn!(
            margin_ms = u64::try_from(settings.guard_margin.as_millis()).unwrap_or(u64::MAX),
            most_ms = u64::try_from(most.as_millis()).unwrap_or(u64::MAX),
            "evict_guard_margin_ms is not below the lease ttl less the renew interval: this volume never evicts"
        );
    }
    let guard = Arc::new(LeaseGuard::eviction(
        Arc::clone(&authority),
        Arc::clone(&stack.clock),
        settings.guard_margin,
    ));
    // The role is read from the store now, not from the open-time snapshot: a
    // class C finish wrote it during the open, after `stack.json` was loaded
    // (Fable runF M2). Absent or unknown reads as `Store`, which never evicts.
    let role = match VolumeDir::volume_json(&stack.store) {
        Ok(json) => match json.tier {
            Tier::Cache => Role::Cache,
            Tier::Store => Role::Store,
        },
        Err(e) => {
            tracing::warn!(error = %e, "volume.json cannot be read: no evictor, the local copies stay");
            return Ok(None);
        }
    };
    let space: Arc<dyn SpaceGate> = stack.space.clone();
    let ev = open_seeded(
        &skip,
        Arc::new(tier),
        space,
        guard.clone(),
        evidence,
        authority,
        Arc::clone(&stack.clock),
        settings.config(role),
    )
    .map_err(StackError::Store)?;
    let gate = Arc::new(Borrows::default());
    let ladder: &dyn Ladder = &*stack.space;
    ladder.register(
        LadderStepKind::EvictCache,
        Box::new(GatedStep {
            inner: Box::new(EvictCacheStep::new(&ev)),
            gate: Arc::clone(&gate),
        }),
    );
    ladder.register(
        LadderStepKind::EvictSynced,
        Box::new(GatedStep {
            inner: Box::new(EvictSyncedStep::new(&ev)),
            gate: Arc::clone(&gate),
        }),
    );
    let (ev_stop, guard_stop, gate_stop) = (Arc::clone(&ev), Arc::clone(&guard), Arc::clone(&gate));
    let clock_stop = Arc::clone(&stack.clock);
    let registered = shared.add_pre_release_step(
        StopStage::Evictor,
        Box::new(move |left| stop_evictor(ev_stop, &guard_stop, &gate_stop, left, &*clock_stop)),
    );
    if registered.is_err() {
        // The registry already closed: nothing may run that it cannot stop.
        let _ = stop_evictor(
            Arc::clone(&ev),
            &guard,
            &gate,
            Duration::from_secs(5),
            &*stack.clock,
        );
        return Err(invalid("the pre-release registry is closed: no evictor"));
    }
    shared.set_evictor(Arc::clone(&ev));
    shared.status().set_eviction(EvictionStatus::Running);
    tracing::info!(role = ?role, seeded, "the evictor started");
    Ok(Some(ev))
}

// ------------------------------------------------------------ the add's seam

/// Step 6 of a backend add (M9, G18): the local store's role becomes durable in
/// `volume.json` (`tier`, FZ2) before the add's intent is cleared, so the next
/// attach starts the evictor with it. Idempotent. The evictor itself does not
/// start inside the live process: a volume that gained its backend by a live
/// add has no remote half to stop it (its stop would have no registry), so it
/// evicts from its next attach (`BackendAdded.evicting` says `false`).
pub struct PersistRole {
    store: lunix_store::LocalVolume,
    then: Arc<dyn lunix_sync::backendadd::EvictionSwitch>,
}

impl std::fmt::Debug for PersistRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistRole").finish_non_exhaustive()
    }
}

impl PersistRole {
    /// Persists the role in `store`'s `volume.json`, then calls `then`.
    pub fn new(
        store: lunix_store::LocalVolume,
        then: Arc<dyn lunix_sync::backendadd::EvictionSwitch>,
    ) -> Self {
        Self { store, then }
    }
}

impl lunix_sync::backendadd::EvictionSwitch for PersistRole {
    fn enable(&self, role: lunix_sync::backendadd::StoreRole) -> Result<()> {
        use lunix_sync::backendadd::StoreRole;
        let want = match role {
            StoreRole::Cache => Tier::Cache,
            StoreRole::Store => Tier::Store,
        };
        let mut json = self.store.volume_json()?;
        if json.tier != want {
            json.tier = want;
            self.store.store_volume_json(&json)?;
        }
        self.then.enable(role)
    }
}

// ---------------------------------------------------------------- readahead

/// A map view that never fetches: nodes come from the local packs only, so a
/// chunk whose leaf is cold is skipped (review p2-readahead N5).
struct LocalNodes(lunix_store::LocalVolume);

impl lunix_iface::map::NodeSource for LocalNodes {
    fn reject_node(&self, _loc: lunix_format::node::NodeLoc) {}

    fn load_node(&self, loc: lunix_format::node::NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        lunix_iface::store::PackRead::read_node(&self.0, loc, out)
    }
}

/// The readahead's resolver: the map of the newest FULL commit, reopened when
/// the engine's tip moves (M17 c, the refresh at the FULL cut). Without it the
/// map is the one of the attach, and a chunk written since reads as a hole:
/// once the evictor has dropped its local copy the chunk would never be
/// prefetched. Level-triggered: each lookup compares the engine's published
/// tip with the one the map was opened for, so a missed notification cannot
/// leave it stale. A lookup runs on a blocking thread (the [`Resolver`]
/// contract), so reopening there blocks no queue thread. A reopen that fails
/// keeps the old map (a stale hint costs one failed prefetch) and is tried
/// again at the next tip.
struct TipResolver {
    /// Weak: the readahead outlives nothing it needs to keep alive, and the
    /// engine must still be droppable by its owner.
    engine: std::sync::Weak<lunix_engine::Engine>,
    store: lunix_store::LocalVolume,
    extents: Arc<dyn lunix_iface::crypto::ExtentCodec>,
    codec: Arc<dyn CommitCodec>,
    chunk_size: u32,
    map_cfg: lunix_map::MapConfig,
    /// The engine tip the map was opened for, and the map.
    current: std::sync::RwLock<(lunix_format::CommitSeq, Arc<MapResolver>)>,
}

impl TipResolver {
    fn new(stack: &VolumeStack) -> Result<Self> {
        let store = stack.store.clone();
        let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
        let extents = Arc::clone(stack.crypto.extents());
        let map_cfg = lunix_map::MapConfig::new(stack.desc.map_fanout, stack.desc.id_len);
        let chunk_size = stack.desc.chunk_size;
        let seen = stack.engine.tip().0;
        let map = Self::open_map(&store, &codec, &extents, chunk_size, map_cfg, seen)?;
        Ok(Self {
            engine: Arc::downgrade(&stack.engine),
            store,
            extents,
            codec,
            chunk_size,
            map_cfg,
            current: std::sync::RwLock::new((seen, map)),
        })
    }

    /// The newest FULL commit at or below `tip`: the tip itself when it is
    /// one, else (an EPOCH or CONFIG commit sits above it) the newest below,
    /// found newest first, stopping at the first FULL. A commit that does not
    /// read or open is skipped (one warning): an old damaged commit must not
    /// keep the readahead on a stale map for ever.
    ///
    /// # Errors
    /// The tip's own file does not read (`NotFound` while it is being
    /// written: the caller tries again at the next lookup), or no FULL is
    /// readable.
    fn newest_full(
        store: &lunix_store::LocalVolume,
        codec: &Arc<dyn CommitCodec>,
        tip: lunix_format::CommitSeq,
    ) -> Result<lunix_format::commit::Full> {
        use lunix_format::commit::Commit;
        use lunix_iface::store::CommitStore;
        // The tip is published before its file may exist: never answer for it
        // with an older FULL then.
        let bytes = CommitStore::get(store, tip)?;
        if let Ok(Commit::Full(f)) = codec.open_commit(tip, &bytes) {
            return Ok(f);
        }
        let mut below: Vec<_> = CommitStore::list(store)?
            .into_iter()
            .map(|i| i.seq)
            .filter(|seq| *seq < tip)
            .collect();
        below.sort_by_key(|seq| std::cmp::Reverse(*seq));
        for seq in below {
            let opened = CommitStore::get(store, seq).and_then(|b| codec.open_commit(seq, &b));
            match opened {
                Ok(Commit::Full(f)) => return Ok(f),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, seq = seq.0, "readahead skips a commit that does not open");
                }
            }
        }
        Err(Error::Corrupt {
            what: "readahead",
            detail: "no FULL commit",
        })
    }

    fn open_map(
        store: &lunix_store::LocalVolume,
        codec: &Arc<dyn CommitCodec>,
        extents: &Arc<dyn lunix_iface::crypto::ExtentCodec>,
        chunk_size: u32,
        map_cfg: lunix_map::MapConfig,
        tip: lunix_format::CommitSeq,
    ) -> Result<Arc<MapResolver>> {
        let full = Self::newest_full(store, codec, tip)?;
        let chunks = full.size / u64::from(chunk_size);
        let map = lunix_map::RadixMap::open(
            Arc::clone(extents),
            Arc::new(LocalNodes(store.clone())),
            &full.map_root,
            chunks,
            map_cfg,
        )?;
        Ok(Arc::new(MapResolver::new(Arc::new(map))))
    }

    /// The map for the engine's current tip, reopened when the tip moved.
    fn current(&self) -> Arc<MapResolver> {
        let Some(engine) = self.engine.upgrade() else {
            return self.held();
        };
        let tip = engine.tip().0;
        let (seen, map) = self.held_with_tip();
        if seen == tip {
            return map;
        }
        let reopened = Self::open_map(
            &self.store,
            &self.codec,
            &self.extents,
            self.chunk_size,
            self.map_cfg,
            tip,
        );
        let mut cur = self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Another lookup may have reopened for a newer tip meanwhile; the
        // tip only grows, so never move back.
        if cur.0 < tip {
            match reopened {
                Ok(m) => *cur = (tip, m),
                // The tip's file is not there yet: keep the old tip number
                // too, so the next lookup tries again.
                Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(error = %e, tip = tip.0, "readahead keeps its map: the tip's map did not open");
                    cur.0 = tip;
                }
            }
        }
        Arc::clone(&cur.1)
    }

    fn held_with_tip(&self) -> (lunix_format::CommitSeq, Arc<MapResolver>) {
        let cur = self
            .current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (cur.0, Arc::clone(&cur.1))
    }

    fn held(&self) -> Arc<MapResolver> {
        self.held_with_tip().1
    }
}

impl Resolver for TipResolver {
    fn resolve(&self, chunk: u64) -> Result<Option<lunix_format::Hint>> {
        self.current().resolve(chunk)
    }
}

fn tip_resolver(stack: &VolumeStack) -> Result<Arc<TipResolver>> {
    TipResolver::new(stack).map(Arc::new)
}

/// The readahead of a backend volume and the chunk size its observations use.
pub struct ReadaheadHandle {
    pub(super) ra: Arc<Readahead>,
    pub(super) chunk_size: u32,
}

impl std::fmt::Debug for ReadaheadHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadaheadHandle")
            .field("chunk_size", &self.chunk_size)
            .finish_non_exhaustive()
    }
}

/// Starts the readahead (before the evictor, so its stop runs first) and
/// registers its stop. A volume whose tip cannot be read starts none.
///
/// # Errors
/// The pre-release registry was closed.
pub(super) fn start_readahead(stack: &VolumeStack) -> std::result::Result<(), StackError> {
    let Some(remote) = stack.remote.as_ref() else {
        return Ok(());
    };
    let Some(tier) = remote.tier() else {
        return Ok(());
    };
    let shared = remote.shared();
    let resolver = match tip_resolver(stack) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "no readahead: the tip's map cannot be opened");
            return Ok(());
        }
    };
    let cfg = ReadaheadConfig::plan(stack.desc.chunk_size);
    let ra = match Readahead::new(&tier, resolver, remote.runtime(), cfg) {
        Ok(ra) => Arc::new(ra),
        Err(e) => {
            tracing::warn!(error = %e, "no readahead");
            return Ok(());
        }
    };
    let ra_stop = Arc::clone(&ra);
    let runtime = remote.runtime().clone();
    // Idle only when the pump and its fetches ended: they hold a tier clone,
    // and with it the volume's LOCK (Fable runF M1).
    let registered = shared.add_pre_release_step(
        StopStage::Readahead,
        Box::new(move |left| {
            if ra_stop.shutdown_join(&runtime, left) {
                StepEnd::Idle
            } else {
                tracing::warn!("the readahead did not end within its bound");
                StepEnd::NotIdle
            }
        }),
    );
    if registered.is_err() {
        ra.shutdown();
        return Err(invalid("the pre-release registry is closed: no readahead"));
    }
    shared.set_readahead(ReadaheadHandle {
        ra,
        chunk_size: stack.desc.chunk_size,
    });
    Ok(())
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "evict_tests.rs"]
mod tests;
