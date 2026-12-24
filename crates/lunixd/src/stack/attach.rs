//! The attach of a volume with a bucket (M16 run C, design 3.4): the
//! [`AttachHost`] the library driver `lunix_sync::reconcile::attach` runs
//! over, and the daemon's own bounded wait loops around it.
//!
//! # Order
//!
//! | step | who | what |
//! |---|---|---|
//! | P0 | [`probe_volume`] | the attach check, the newest **local** CONFIG (backend id and URL) |
//! | before I/O | [`attach_backend`] | the backend is configured, `unsynced_max > 0`, the lease constants |
//! | P1 | [`attach_backend`], then the driver | **the clock-skew probe** (the bucket's `Date` against this host's clock, on every attach), then tip, chain, R4 |
//! | P2 | [`BackendHost::acquire`] | the lease, in slices of `attach_poll`; the renewer starts at once |
//! | P3, P3.6 | the driver | refresh, authority check, decision, offline steps |
//! | P4 | [`BackendHost::open`] | `open_volume` with a [`RemoteOpen`]: the tier is built after the space gate, the publisher opened, the wrappers armed, **the dedup scope raised to the lease epoch**, the engine opened held |
//! | P5, P6 | the driver | online reconcile, the EPOCH claim, confirm, the hold dropped |
//! | after | [`attach_backend`] | the fence must be `Live`, else the attach fails `BucketUnreachable` and no device starts |
//!
//! # Teardown
//!
//! **T0** (before the lease CAS): everything is dropped. **T1** (any `Err`
//! after P2): the renewer is stopped, the `Authority` dropped, the engine
//! abandoned (`Engine::abandon`, no cut) and everything that holds `LOCK`
//! dropped. **No attach path releases the lease** (Fable M2): a failed attach
//! can hold acknowledged journal data, a half-drained backlog or a journal
//! the engine recovered, and nothing proves it is on the authority. The lease
//! expires in one TTL and this host takes it back with `--reclaim`, which the
//! `state/lease-own` proof allows. A release is the detach flow's, with a
//! proof (run D).
//!
//! # Waiting
//!
//! The library has no cancel hook, so this module owns every wait loop it
//! can: the lease wait (`Wait{max <= attach_poll}` per call) and the retry of
//! an unreachable bucket at P1 are cut into slices that look at the cancel
//! flag. The backlog drains of case (b) and P6 are cut into slices of
//! `attach_poll` by the library's sliced drain
//! ([`lunix_sync::reconcile::drain_sliced`]), which asks the host's cancel
//! flag between slices.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_cache::tier::{OsIo, TierConfig, TierDeps, TierError, TieredSegments};
use lunix_engine::Engine;
use lunix_format::commit::{Commit, ConfigCommit};
use lunix_format::local::VolumeJson;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::{CommitSeq, VolumeUuid};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::crypto::{CommitCodec, MetaCodec};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlHold, FenceState};
use lunix_iface::Error;
use lunix_s3::{is_transient, Backend};
use lunix_store::{read_volume_file, LocalVolume, StoreOptions};
use lunix_sync::chain::{ChainError, ClaimPoints, NoPoints as NoClaimPoints};
use lunix_sync::import::ImportError;
use lunix_sync::lease::{
    AcquireError, AcquireMode, Acquirer, AttachFloor, AuditSink, Authority, LeaseConfig, LeaseOwn,
    Owner,
};
use lunix_sync::publish::{
    FsLocalObjects, FsSyncHint, NoPoints as NoPublishPoints, PublishConfig, PublishDeps,
    PublishPoints, Publisher,
};
use lunix_sync::reconcile::{
    attach, AttachDeps, AttachHost, Attached, Case, NoReconcilePoints, Opened, ReconcileEngine,
    ReconcileError, ReconcilePoints,
};

use super::detach::{DetachSettings, RemoteShared};
use super::evict::{start_evictor, start_readahead, EvictSettings};
use super::graveyard::{drop_when_alone, Alone, Graveyard};
use super::remotegc::{start_remote_gc, HalfHooks, RemoteGcSettings, Start};
use super::rpo::{RpoObserver, RpoTrack};
use super::status::{EventSink, NoEvents};
use super::{
    invalid, open_volume, unlock, AttachCredential, Borrows, EngineAdd, OpenParams, RemoteOpen,
    StackError, Switches, TierSwitches, Unlocked, VolumeStack,
};
use crate::bucket::{BackendFactory, BackendKind, FactoryError};
use crate::daemon::ENGINE_RELEASE_WAIT;
use crate::lock;

/// Bytes of one slab file of the tier (the miss design's production size).
const SLAB_FILE_LEN: u64 = 64 << 20;
/// Messages the tier's collector queue holds (read helpers plus the prefetch
/// cap; the miss design's size).
const TIER_PENDING_MAX: usize = 64;

// ---------------------------------------------------------------- progress

/// Where an attach is, for `status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachStep {
    /// Queued behind another call of the volume, or reading the volume.
    Start,
    /// P0: the attach check and the local CONFIG.
    Probe,
    /// P1: the bucket's clock, then tip, chain and R4.
    Chain,
    /// P2: the lease.
    Lease,
    /// P3.6: the offline steps of the reconcile.
    Offline,
    /// P4: the engine, held.
    Open,
    /// P5, P6: online reconcile and the EPOCH claim.
    Online,
    /// The device.
    Device,
    /// A backend add: the preflight and the doctor.
    Preflight,
    /// A backend add: the bucket's own checks.
    Bucket,
    /// A backend add: the copy rounds.
    Copy,
    /// A backend add: the barrier, the commits and the CONFIG.
    Barrier,
    /// A backend add: the EPOCH claim.
    Epoch,
    /// A backend add: the last steps of the flip.
    Finish,
    /// A volume import: reading the bucket and building the local half.
    Import,
}

impl From<super::AddStep> for AttachStep {
    fn from(s: super::AddStep) -> Self {
        use super::AddStep;
        match s {
            AddStep::Preflight => Self::Preflight,
            AddStep::Bucket => Self::Bucket,
            AddStep::Lease => Self::Lease,
            AddStep::Copy => Self::Copy,
            AddStep::Barrier => Self::Barrier,
            AddStep::Epoch => Self::Epoch,
            AddStep::Finish => Self::Finish,
        }
    }
}

/// What a progress cell reports on: the same cell, cancel flag and `status`
/// path serve the long calls (design 2.1, S8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressKind {
    /// An attach (`Attaching`).
    Attach,
    /// A backend add (`Adding`).
    Add,
    /// A volume import (`Importing`).
    Import,
}

impl AttachStep {
    /// The name `status` shows.
    pub fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Probe => "probe",
            Self::Chain => "chain",
            Self::Lease => "lease",
            Self::Offline => "offline",
            Self::Open => "open",
            Self::Online => "online",
            Self::Device => "device",
            Self::Preflight => "preflight",
            Self::Bucket => "bucket",
            Self::Copy => "copy",
            Self::Barrier => "barrier",
            Self::Epoch => "epoch",
            Self::Finish => "finish",
            Self::Import => "import",
        }
    }
}

#[derive(Debug)]
struct Cell {
    step: AttachStep,
    waited: Duration,
}

/// The progress of one attach: a leaf mutex outside the volume's slot, so that
/// `status` can answer while the attach holds the slot (design 3.4).
#[derive(Debug)]
pub struct AttachProgress {
    cell: Mutex<Cell>,
    cancel: AtomicBool,
    kind: ProgressKind,
}

impl Default for AttachProgress {
    fn default() -> Self {
        Self::new()
    }
}

fn lock_cell(m: &Mutex<Cell>) -> MutexGuard<'_, Cell> {
    lock(m)
}

impl AttachProgress {
    /// A cell at [`AttachStep::Start`].
    pub fn new() -> Self {
        Self::of(ProgressKind::Attach)
    }

    /// A cell of a `kind` of call, at [`AttachStep::Start`].
    pub fn of(kind: ProgressKind) -> Self {
        Self {
            kind,
            cell: Mutex::new(Cell {
                step: AttachStep::Start,
                waited: Duration::ZERO,
            }),
            cancel: AtomicBool::new(false),
        }
    }

    /// What the cell reports on.
    pub fn kind(&self) -> ProgressKind {
        self.kind
    }

    /// Records the step.
    pub fn set_step(&self, step: AttachStep) {
        lock_cell(&self.cell).step = step;
    }

    /// Records how long the attach has waited for the lease or the bucket.
    pub fn set_waited(&self, waited: Duration) {
        lock_cell(&self.cell).waited = waited;
    }

    /// `(step, waited)`.
    pub fn snapshot(&self) -> (AttachStep, Duration) {
        let c = lock_cell(&self.cell);
        (c.step, c.waited)
    }

    /// Asks the attach to stop at its next slice boundary.
    pub fn cancel(&self) {
        // SeqCst: one flag, read by the attach thread; nothing argues for less.
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// True once [`cancel`](Self::cancel) was called.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

// ------------------------------------------------------------------- remote

/// What an attach keeps alive for a backend volume: the lease, the tier and
/// the publisher, in a [`RemoteShared`] that the engine's decorator
/// ([`super::RemoteEngine`]) shares. Dropping it stops them and **never
/// releases the lease**.
pub struct Remote {
    shared: Arc<RemoteShared>,
    data: Backend,
    runtime: tokio::runtime::Handle,
    tier_switches: Arc<TierSwitches>,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("authority", self.shared.authority())
            .finish_non_exhaustive()
    }
}

impl Remote {
    /// The lease.
    pub fn authority(&self) -> &Authority {
        self.shared.authority()
    }

    /// The tier (the engine's segment store, behind the wrapper).
    pub fn tier(&self) -> Option<TieredSegments> {
        self.shared.tier()
    }

    /// The volume-scoped data backend.
    pub fn data(&self) -> &Backend {
        &self.data
    }

    /// The runtime of the bucket side.
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    /// The evictor, once started (after the attach returned).
    pub fn evictor(&self) -> Option<Arc<lunix_cache::evict::Evictor>> {
        self.shared.evictor()
    }

    /// The part the engine's decorator and the detach flow share.
    pub fn shared(&self) -> Arc<RemoteShared> {
        Arc::clone(&self.shared)
    }

    /// True when the engine's segment and pack readers forward to the tier.
    pub fn tier_is_armed(&self) -> bool {
        self.tier_switches.is_armed()
    }

    /// The publisher's status, `None` while the driver holds it.
    pub fn publish_status(&self) -> Option<lunix_sync::publish::PublishStatus> {
        self.shared.publish_status()
    }

    fn take_publisher(&self) -> Option<Publisher> {
        self.shared.take_publisher()
    }

    fn finish(&mut self, publisher: Publisher) {
        self.shared.put_publisher(publisher);
        self.shared.set_owns_lease();
    }

    /// Stops the publisher, the renewer (once owned) and the tier. It never
    /// releases the lease: only the detach flow does (Fable M2).
    pub fn stop(&mut self) {
        self.shared.post();
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What `open_volume` hands the remote block.
pub(super) struct RemoteCtx<'a> {
    pub(super) open: &'a RemoteOpen,
    pub(super) store: &'a LocalVolume,
    pub(super) desc: &'a VolumeDescriptor,
    pub(super) json: &'a VolumeJson,
    pub(super) meta: &'a Arc<lunix_crypto::MetaSuite>,
    pub(super) extents: &'a Arc<dyn lunix_iface::crypto::ExtentCodec>,
    pub(super) space: &'a Arc<lunix_space::LunixSpace>,
    pub(super) clock: &'a Arc<dyn Clock>,
    pub(super) voldir: &'a Path,
    pub(super) switches: &'a Switches,
    pub(super) index: &'a Arc<lunix_index::LsmIndex>,
    pub(super) tier: &'a Arc<TierSwitches>,
}

/// The publisher's distrust probe: an object whose DELETE may have been sent
/// is one the condemned list names. The list is the durable record the tier's
/// delete marks are seeded from, and it names runs, which have no mark. The
/// probe holds no tier handle: a clone of it would keep the volume's `LOCK`
/// past the detach. A list that cannot be trusted (unreadable, corrupt, or
/// any list while the lost-list marker stands) distrusts every object that has a local file: the publisher can PUT those
/// again, and nothing else is asked of it (one with no local file stays as the
/// bucket chain has it).
struct TierDistrust<S> {
    store: S,
    local: FsLocalObjects,
}

impl<S: lunix_iface::store::GcStateStore> TierDistrust<S> {
    fn listed(&self) -> Option<std::collections::HashSet<lunix_gc::ObjectRef>> {
        use lunix_iface::store::CondemnedState;
        // While the lost-list marker stands the list proves nothing about the
        // DELETEs of an earlier life, whatever it decodes to (M17 A2): every
        // object with a local file is distrusted. A marker that cannot be read
        // stands.
        match self.store.list_lost() {
            Ok(false) => {}
            Ok(true) => return None,
            Err(e) => {
                tracing::warn!(error = %e, "the lost-list marker cannot be read: every local object is distrusted");
                return None;
            }
        }
        match self.store.condemned_state() {
            Ok(CondemnedState::Absent) => Some(Default::default()),
            Ok(CondemnedState::List(file)) => {
                let list = lunix_gc::CondemnedList::from_file(&file)?;
                Some(list.entries.keys().copied().collect())
            }
            Ok(CondemnedState::Invalid) => None,
            Err(e) => {
                tracing::warn!(error = %e, "the condemned list cannot be read: every local object is distrusted");
                None
            }
        }
    }
}

impl<S: lunix_iface::store::GcStateStore + Send + Sync> lunix_sync::publish::Distrusted
    for TierDistrust<S>
{
    fn distrusted(
        &self,
        objs: &[lunix_sync::publish::ObjRef],
    ) -> std::collections::HashSet<lunix_sync::publish::ObjRef> {
        use lunix_gc::ObjectRef;
        use lunix_sync::publish::{LocalObjects, ObjRef};
        // No object, nothing to judge: the list is not read.
        if objs.is_empty() {
            return Default::default();
        }
        let listed = self.listed();
        objs.iter()
            .copied()
            .filter(|&o| {
                let named = match o {
                    ObjRef::Segment(s) => ObjectRef::Segment(s),
                    ObjRef::MapPack(p) => ObjectRef::Pack(p),
                    ObjRef::IndexRun(r) => ObjectRef::Run(r),
                    ObjRef::Evidence(_) => return false,
                };
                match &listed {
                    Some(set) => set.contains(&named),
                    None => self.local.len(o).is_ok(),
                }
            })
            .collect()
    }
}

/// The whole-file check of a local object before a repair PUT: the footer
/// authenticates and the extent region hashes to its `seg_hash`, exactly what
/// `lunixd check` does (the PUT is create-only: a bad body would stay).
struct StoreVerify(LocalVolume);

impl lunix_sync::publish::LocalVerify for StoreVerify {
    fn verify(&self, obj: lunix_sync::publish::ObjRef) -> lunix_iface::Result<()> {
        use lunix_sync::publish::ObjRef;
        match obj {
            ObjRef::Segment(id) => self.0.verify_segment(id),
            ObjRef::MapPack(id) => self.0.verify_pack(id),
            ObjRef::IndexRun(_) | ObjRef::Evidence(_) => Err(Error::Unsupported {
                what: "only segments and map packs are repaired",
            }),
        }
    }
}

/// A tier that cannot be built fails the attach typed, naming the volume's
/// cache directory: a bad cache file is never rebuilt silently.
fn tier_error(e: TierError, voldir: &Path) -> StackError {
    match e {
        TierError::Store(inner) => StackError::Store(Error::Io(std::io::Error::other(format!(
            "the tier's cache under {} cannot be opened: {inner}",
            voldir.join("cache").display()
        )))),
        other => StackError::Store(Error::from(other)),
    }
}

/// The remote half of `open_volume`, in the design's order (3.4 P4): the dedup
/// scope first, then the tier (after the space gate), the publisher, the
/// wrappers, and last the lease.
pub(super) fn open_remote(c: &RemoteCtx<'_>) -> Result<Remote, StackError> {
    let r = c.open;
    // E-a: the scope belongs to the tenure and is raised before anything can
    // cut, dedup or start a reaper or an evictor.
    c.index
        .set_dedup_scope(AuthorityState::epoch(&r.authority).0);

    let tier = TieredSegments::new(
        TierDeps {
            local: Arc::new(c.store.clone()),
            local_packs: Arc::new(c.store.clone()),
            backend: Some(r.data.asynch().clone()),
            volume: c.desc.volume_uuid,
            runtime: r.runtime.clone(),
            codec: Arc::clone(c.extents),
            meta: c.meta.clone() as Arc<dyn MetaCodec>,
            space: c.space.clone(),
            authority: Arc::new(r.authority.clone()),
            clock: Arc::clone(c.clock),
            io: Arc::new(OsIo),
            dir: c.voldir.to_path_buf(),
        },
        TierConfig {
            chunk_size: c.desc.chunk_size,
            id_len: c.desc.id_len,
            read_timeout: Duration::from_millis(c.json.read_timeout_ms),
            remote_grace: r.gc.grace,
            pending_max: TIER_PENDING_MAX,
            slab_file_len: SLAB_FILE_LEN,
        },
    )
    .map_err(|e| tier_error(e, c.voldir))?;
    c.tier.arm(&tier).map_err(|e| invalid(e.to_string()))?;

    let codec: Arc<dyn CommitCodec> = c.meta.clone();
    let publisher = Publisher::open(
        PublishDeps {
            backend: r.data.clone(),
            auth: r.authority.clone(),
            clock: Arc::clone(c.clock),
            commits: Arc::new(c.store.clone()),
            codec,
            dir: Arc::new(c.store.clone()),
            gc: Arc::new(c.store.clone()),
            local: Arc::new(FsLocalObjects::new(c.voldir)),
            admitted: c.switches.admitted.clone(),
            hint: Arc::new(FsSyncHint::new(c.voldir)),
            points: Arc::clone(&r.publish_points),
        },
        PublishConfig::for_backend(r.unsynced_max, &r.data),
    )
    .map_err(|e| invalid(format!("the publisher did not open: {e}")))?;
    publisher
        .set_distrusted(Arc::new(TierDistrust {
            store: c.store.clone(),
            local: FsLocalObjects::new(c.voldir),
        }))
        .map_err(|e| invalid(format!("the publisher's distrust probe was refused: {e}")))?;
    publisher
        .set_repair_verify(Arc::new(StoreVerify(c.store.clone())))
        .map_err(|e| invalid(format!("the publisher's repair check was refused: {e}")))?;

    // The flip's order (backend add): pins, pressure, observer, then the
    // authority, which reads `Claiming` from that moment on.
    let sw = c.switches;
    sw.pins
        .arm(publisher.pins())
        .map_err(|e| invalid(e.to_string()))?;
    sw.pressure
        .arm(publisher.pressure())
        .map_err(|e| invalid(e.to_string()))?;
    // The publisher's observer, behind the one that tells `rpo_age_ms`.
    let rpo = Arc::new(RpoTrack::new(Arc::clone(c.clock)));
    sw.observer
        .arm(Arc::new(RpoObserver::new(
            publisher.observer(),
            Arc::clone(&rpo),
        )))
        .map_err(|e| invalid(e.to_string()))?;
    sw.authority
        .arm_last(&r.authority, &sw.pins, &sw.pressure, &sw.observer)
        .map_err(|e| invalid(e.to_string()))?;
    // The one grace of the tier and the half; unarmed, the half already runs
    // the remote grace regime.
    let config =
        r.gc.config()
            .map_err(|e| invalid(format!("the remote GC settings: {e}")))?;
    let half = lunix_sync::reap::switch::SwitchHalf::new(config, Arc::clone(c.clock));
    let shared = Arc::new(RemoteShared::new(
        r.authority.clone(),
        tier,
        publisher,
        r.detach.clone(),
        Arc::clone(&r.cancel),
        Arc::clone(c.clock),
        half,
        c.voldir,
    ));
    shared.status().set_rpo(rpo);
    // The marker is read from its path at a detach and from this figure by
    // `status` (refreshed by the driver and the compare).
    shared.status().set_list_lost(shared.list_lost());
    Ok(Remote {
        shared,
        data: r.data.clone(),
        runtime: r.runtime.clone(),
        tier_switches: Arc::clone(c.tier),
    })
}

// ------------------------------------------------------------------- probe

/// The backend a volume's newest local CONFIG names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalBackend {
    /// The backend id (the key of `backend.<id>.*` in `lunixd.toml`).
    pub id: String,
    /// The URL as the CONFIG carries it.
    pub url: String,
    /// The URL normalised: what the bucket's CONFIG must name.
    pub normal_url: String,
}

/// What reading a volume before an attach found.
pub struct VolumeProbe {
    /// The attach check's result, reused by every open of this attach.
    pub unlocked: Unlocked,
    /// The backend the newest local CONFIG names; `None` for a local volume.
    pub backend: Option<LocalBackend>,
    /// `volume.json`.
    pub json: VolumeJson,
    /// The descriptor.
    pub desc: VolumeDescriptor,
    /// The hash of the `volume` object (genesis's parent).
    pub volume_hash: [u8; 32],
    /// The newest local CONFIG, `None` for a volume that never had one.
    pub config: Option<ConfigCommit>,
}

impl std::fmt::Debug for VolumeProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeProbe")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

/// What a scan for the newest CONFIG does with a commit that cannot be read or
/// does not open. The attach refuses (a CONFIG that cannot be read must not
/// read as "no CONFIG"); `lunixd check` skips it and reports it in its own
/// walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigScanDamage {
    /// The scan fails with the commit's error.
    Refuse,
    /// The scan goes on; it can then prove nothing about the commits below.
    Skip,
}

/// What [`scan_config`] found.
#[derive(Clone, Debug)]
pub struct ConfigScan {
    /// The newest CONFIG, `None` when the scan found none.
    pub config: Option<ConfigCommit>,
    /// Set only when every commit up to the newest was read and none is a
    /// CONFIG: the newest `commit_seq` and the hash of that commit, what
    /// `state/config-scan` records.
    pub proven_none: Option<(u64, [u8; 32])>,
}

/// The one rule for finding the newest CONFIG of the local commit store (the
/// attach, a live add and `lunixd check` all use it): newest first, stopping
/// at the commit `state/config-scan` vouches for. The marker is trusted only
/// while its commit is still on disk with the hash it recorded; anything else
/// (absent, damaged, a commit replaced or truncated away) scans everything.
///
/// # Errors
/// [`StackError`]: the store cannot be listed or the marker not read, or, with
/// [`ConfigScanDamage::Refuse`], a commit does not read or open.
pub fn scan_config(
    store: &LocalVolume,
    codec: &dyn CommitCodec,
    damage: ConfigScanDamage,
) -> Result<ConfigScan, StackError> {
    let mut infos = CommitStore::list(store)?;
    infos.sort_by_key(|i| std::cmp::Reverse(i.seq));
    let vouched = match store.config_scan_mark()? {
        // A commit that cannot be read back is no proof: scan everything.
        Some((seq, hash)) => infos
            .iter()
            .find(|i| i.seq.0 == seq)
            .and_then(|i| CommitStore::get(store, i.seq).ok())
            .filter(|bytes| codec.object_hash(bytes) == hash)
            .map(|_| (seq, hash)),
        None => None,
    };
    let mut skipped = false;
    let mut newest_hash = None;
    for (n, info) in infos.iter().enumerate() {
        if vouched.is_some_and(|(seq, _)| info.seq.0 <= seq) {
            break;
        }
        let seq = info.seq;
        let at = |source| StackError::LocalCommit { seq, source };
        let bytes = match CommitStore::get(store, seq) {
            Ok(b) => b,
            Err(e) => match damage {
                ConfigScanDamage::Refuse => return Err(at(e)),
                ConfigScanDamage::Skip => {
                    skipped = true;
                    continue;
                }
            },
        };
        if n == 0 {
            newest_hash = Some(codec.object_hash(&bytes));
        }
        match codec.open_commit(seq, &bytes) {
            Ok(Commit::Config(c)) => {
                return Ok(ConfigScan {
                    config: Some(c),
                    proven_none: None,
                })
            }
            Ok(_) => {}
            Err(e) => match damage {
                ConfigScanDamage::Refuse => return Err(at(e)),
                ConfigScanDamage::Skip => skipped = true,
            },
        }
    }
    let proven_none = match (skipped, infos.first()) {
        (false, Some(first)) => newest_hash.map(|h| (first.seq.0, h)).or(vouched),
        _ => None,
    };
    Ok(ConfigScan {
        config: None,
        proven_none,
    })
}

/// The newest CONFIG of the local commit store, `None` when it holds none. A
/// scan that proved the whole history free of one records it in
/// `state/config-scan`, so the next attach reads only the commits above. The
/// store handle is the holder of `LOCK`, so the marker is only ever written
/// under it; a caller that has not opened the volume uses [`scan_config`],
/// which writes nothing.
pub fn newest_local_config(
    store: &LocalVolume,
    codec: &dyn CommitCodec,
) -> Result<Option<ConfigCommit>, StackError> {
    let scan = scan_config(store, codec, ConfigScanDamage::Refuse)?;
    if let Some((seq, hash)) = scan.proven_none {
        if store.config_scan_mark()? != Some((seq, hash)) {
            // The marker only shortens a scan: a failed write costs the next
            // attach a longer scan, never a wrong answer.
            if let Err(error) = store.store_config_scan_mark(seq, hash) {
                tracing::warn!(%error, seq, "the CONFIG-scan marker was not written");
            }
        }
    }
    Ok(scan.config)
}

/// Runs the attach check and reads the backend the volume names, before any
/// engine opens. Takes `LOCK` for the read and gives it back.
///
/// # Errors
/// [`StackError`]: the attach check's refusal, a store failure, a CONFIG that
/// names an authority it does not list.
pub fn probe_volume(voldir: &Path, cred: &AttachCredential) -> Result<VolumeProbe, StackError> {
    let bytes = read_volume_file(voldir)?;
    let desc = VolumeDescriptor::decode(&bytes).map_err(Error::from)?;
    let unlocked = Unlocked::new(unlock(voldir, &desc, cred)?);
    let meta: Arc<dyn MetaCodec> = unlocked.crypto.meta().clone();
    let store = LocalVolume::open(voldir, meta, StoreOptions::default())?;
    let json = store.volume_json()?;
    let codec: Arc<dyn CommitCodec> = unlocked.crypto.meta().clone();
    let volume_hash = codec.object_hash(&store.volume_bytes()?);
    // Read-only: the probe never writes `state/`; the marker is recorded by
    // the open that follows (`open_volume`), which holds `LOCK` for the life
    // of the volume.
    let config = scan_config(&store, &*codec, ConfigScanDamage::Refuse)?.config;
    let backend = match &config {
        Some(c) if !c.detached && !c.backends.is_empty() => {
            let b = c
                .backends
                .iter()
                .find(|b| b.id == c.authority)
                .ok_or_else(|| {
                    invalid(format!(
                        "the CONFIG names the authority {:?}, which is not one of its backends",
                        c.authority
                    ))
                })?;
            let (_, normal_url) = lunix_sync::backendadd::url::normalise(&b.url)
                .map_err(|e| invalid(format!("the CONFIG's backend URL: {e}")))?;
            Some(LocalBackend {
                id: b.id.clone(),
                url: b.url.clone(),
                normal_url,
            })
        }
        _ => None,
    };
    Ok(VolumeProbe {
        unlocked,
        backend,
        json,
        desc,
        volume_hash,
        config,
    })
}

// ---------------------------------------------------------------- the flow

/// How the lease is taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeaseMode {
    /// A live lease of anyone is held (waiting if the attach may wait).
    #[default]
    Normal,
    /// The audited `--steal`.
    Steal,
    /// Take back this host's own unexpired lease (the startup and `--reclaim`
    /// mode; it falls back to "held" without the proof).
    Reclaim,
}

/// Who holds the lease, with which constants, and where the proof and the
/// audit go.
#[derive(Clone)]
pub struct LeaseSetup {
    /// Who the lease names.
    pub owner: Owner,
    /// The timing constants.
    pub config: LeaseConfig,
    /// `state/lease-own`.
    pub own: Arc<dyn LeaseOwn>,
    /// The audit log (a steal's intent).
    pub audit: Arc<dyn AuditSink>,
}

/// The lease constants of a volume: its `lease.ttl_ms`, the renewal at a
/// third of it, the other constants the daemon default.
pub fn lease_config(json: &VolumeJson) -> LeaseConfig {
    let ttl = Duration::from_millis(json.lease.ttl_ms);
    LeaseConfig {
        ttl,
        renew: ttl / 3,
        ..LeaseConfig::default()
    }
}

/// What `attach --wait` with no value waits: the lease's ttl plus two
/// clock-skew allowances, the time a dead holder's lease takes to be taken
/// over, with the volume's own constants.
pub fn default_attach_wait(config: &LeaseConfig) -> Duration {
    config
        .ttl
        .saturating_add(config.skew_allowance.saturating_mul(2))
}

/// What one attach is given.
pub struct BackendAttach {
    /// The open's settings (credential, queues, tweaks), without the remote
    /// part; one clone per round. `clock` is the one clock of the engine, the
    /// lease and the publisher (the system's when `None`).
    pub open: OpenParams,
    /// What the probe read.
    pub probe: VolumeProbe,
    /// How a backend id becomes a client.
    pub factory: Arc<dyn BackendFactory>,
    /// The lease.
    pub lease: LeaseSetup,
    /// How the lease is taken.
    pub mode: LeaseMode,
    /// How long the attach may wait for a held lease or an unreachable bucket
    /// (`None`: not at all).
    pub wait: Option<Duration>,
    /// The slice of every wait loop (`attach_poll_ms`).
    pub poll: Duration,
    /// How long a backlog may take to reach the bucket (case (b)).
    pub drain_bound: Duration,
    /// For `status`.
    pub progress: Arc<AttachProgress>,
    /// True once the attach must stop (a quiesce, an exit, a cancel).
    pub cancel: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The bounds of the detach, the quiesce and the remote's stop, which the
    /// attached volume keeps.
    pub detach: DetachSettings,
    /// The evictor's settings.
    pub evict: EvictSettings,
    /// The remote half's settings.
    pub gc: RemoteGcSettings,
    /// Test seams of the remote driver (empty outside `testsupport`).
    pub half_hooks: HalfHooks,
    /// Where the audit event lines go (the daemon's log; none in a test of the
    /// library).
    pub events: Arc<dyn EventSink>,
    /// Reconcile crash hook (`NoReconcilePoints` outside tests).
    pub points: Arc<dyn ReconcilePoints>,
    /// EPOCH claim crash hook (`NoPoints` outside tests).
    pub claim_points: Arc<dyn ClaimPoints + Send + Sync>,
    /// Publisher hook (`NoPoints` outside tests).
    pub publish_points: Arc<dyn PublishPoints>,
    /// The volumes an earlier attach left locked by a stuck engine, and why:
    /// the daemon's, shared by every attach. It decides when a stuck engine
    /// is given up (its own exit flag), never this attach's `cancel`.
    pub graveyard: Arc<Graveyard>,
}

impl BackendAttach {
    /// An attach with no test hooks and no wait, over the daemon's graveyard
    /// (required: a private one would forget the stuck engines of every other
    /// attach).
    pub fn with_graveyard(
        open: OpenParams,
        probe: VolumeProbe,
        factory: Arc<dyn BackendFactory>,
        lease: LeaseSetup,
        graveyard: Arc<Graveyard>,
    ) -> Self {
        Self {
            open,
            probe,
            factory,
            lease,
            mode: LeaseMode::Normal,
            wait: None,
            poll: Duration::from_secs(2),
            drain_bound: Duration::from_secs(120),
            progress: Arc::new(AttachProgress::new()),
            cancel: Arc::new(|| false),
            detach: DetachSettings::default(),
            evict: EvictSettings::default(),
            gc: RemoteGcSettings::default(),
            half_hooks: HalfHooks::default(),
            events: Arc::new(NoEvents),
            points: Arc::new(NoReconcilePoints),
            claim_points: Arc::new(NoClaimPoints),
            publish_points: Arc::new(NoPublishPoints),
            graveyard,
        }
    }
}

/// A finished attach: the volume is open and `Live`, no device yet.
pub struct BackendAttached {
    /// The open volume, `remote` set.
    pub stack: VolumeStack,
    /// The lease epoch held.
    pub lease_epoch: u64,
    /// The case of the last reconcile decision.
    pub case: Case,
    /// Journal and commit bytes the reconcile set aside.
    pub set_aside_bytes: u64,
    /// Reconcile rounds spent.
    pub rounds: u32,
    /// The slot of this attach's EPOCH commit.
    pub epoch_slot: CommitSeq,
    /// The confirmed EPOCH claim: what the remote half is built over (the
    /// reaper and the lease view take it; review m16g H2).
    pub claimed: Arc<lunix_sync::chain::Claimed>,
    /// The attach clock's `monotonic()` read when the reconcile had returned,
    /// so never earlier than the EPOCH confirm (a later instant is the safe
    /// direction: a mark that began before it is `Before` and never vouches).
    /// The half's `confirmed_at` is this or later, never earlier.
    pub confirmed_at: Duration,
}

impl std::fmt::Debug for BackendAttached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendAttached")
            .field("lease_epoch", &self.lease_epoch)
            .field("case", &self.case)
            .field("rounds", &self.rounds)
            .finish_non_exhaustive()
    }
}

/// Why an attach with a bucket did not finish.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AttachBackendError {
    /// The volume could not be read or opened.
    #[error(transparent)]
    Stack(#[from] StackError),
    /// The backend is not configured, or its client could not be built.
    #[error(transparent)]
    Factory(#[from] FactoryError),
    /// An earlier attach round left its engine stuck: the volume stays locked
    /// until nothing else holds that engine.
    #[error("{why}")]
    Locked {
        /// What holds the volume.
        why: String,
    },
    /// The bucket's clock and this host's differ by more than the allowance.
    #[error("clock skew: the bucket's clock is {skew_ms} ms from this host's, more than the allowed {allowance_ms} ms; fix the clock (NTP) and attach again")]
    ClockSkew {
        /// The difference, absolute.
        skew_ms: u64,
        /// The bound.
        allowance_ms: u64,
    },
    /// The bucket's clock cannot be read, so the skew cannot be checked.
    #[error("clock skew cannot be checked: {why}")]
    ClockUnreadable {
        /// Why.
        why: String,
    },
    /// The bucket did not answer within the wait.
    #[error("the bucket is unreachable: {what}")]
    BucketUnreachable {
        /// What failed.
        what: String,
    },
    /// The lease is not renewable right after the attach: no device starts.
    #[error("the lease is not live right after the attach ({0:?}): the bucket is not answering renewals; no device was started")]
    Unrenewable(FenceState),
    /// A quiesce, an exit or a cancel ended the attach.
    #[error("shutting down")]
    Cancelled,
    /// The reconcile driver refused or failed.
    #[error(transparent)]
    Reconcile(#[from] ReconcileError),
    /// The constants of the lease are unusable.
    #[error("{0}")]
    Config(String),
}

pub(crate) fn lease_stale_text(lease_epoch: u64, floor: u64) -> String {
    format!(
        "the lease (epoch {lease_epoch}) is below the newest verified epoch {floor}: the bucket looks restored from a backup. If that is expected, delete the stale `lease` object by hand (docs: reference/attach-matrix.md, restored bucket), then attach again"
    )
}

impl AttachBackendError {
    /// The control error a call answers with.
    pub fn ctl(&self) -> lunix_iface::ctl::CtlError {
        use lunix_iface::ctl::{unsupported, CtlError, ErrorCode};
        let (code, message) = match self {
            Self::Stack(e) => {
                let c = crate::daemon::stack_error(e);
                (c.code, c.message)
            }
            Self::Factory(e) => {
                let c = e.ctl();
                (c.code, c.message)
            }
            Self::ClockSkew { .. } | Self::ClockUnreadable { .. } => {
                (ErrorCode::ClockSkew, self.to_string())
            }
            Self::BucketUnreachable { .. } | Self::Unrenewable(_) => {
                (ErrorCode::BucketUnreachable, self.to_string())
            }
            Self::Cancelled => (ErrorCode::Busy, "shutting down".to_owned()),
            // The typed reason a client acts on (built below, not as text).
            Self::Locked { why } => return CtlError::stuck_engine(why.clone()),
            Self::Config(why) => (ErrorCode::Invalid, why.clone()),
            Self::Reconcile(e) => match e {
                ReconcileError::Lease(a) => match a {
                    AcquireError::LeaseHeld { host, .. } => {
                        // A stopped daemon never releases and a detach releases
                        // only with a proof: the holder is often this very
                        // host.
                        let own = crate::daemon::lease_host().is_ok_and(|h| &h == host);
                        let text = if own {
                            format!("{e}; this host holds it (a daemon stop, or a detach that did not release, leaves the lease to expire): attach with --reclaim to take it back")
                        } else {
                            e.to_string()
                        };
                        (ErrorCode::LeaseHeld, text)
                    }
                    AcquireError::LeaseStale { lease_epoch, floor } => (
                        ErrorCode::LeaseStale,
                        lease_stale_text(lease_epoch.0, floor.0),
                    ),
                    AcquireError::EpochExhausted { .. } | AcquireError::Config(_) => {
                        (ErrorCode::Invalid, format!("{e}: {a}"))
                    }
                    AcquireError::Ambiguous { .. } | AcquireError::Starved { .. } => (
                        ErrorCode::Busy,
                        format!("{e}: {a}; retry (a retry meets its own write)"),
                    ),
                    AcquireError::Store(s) if is_transient(s) => {
                        (ErrorCode::BucketUnreachable, format!("{e}: {a}"))
                    }
                    AcquireError::Store(_)
                    | AcquireError::Own(_)
                    | AcquireError::Audit(_)
                    | AcquireError::Unauthenticated(_) => (ErrorCode::Io, format!("{e}: {a}")),
                },
                ReconcileError::Chain(c) => chain_code(c),
                ReconcileError::Config(i) => match i {
                    ImportError::Chain(c) => chain_code(c),
                    ImportError::Store { source, .. } if is_transient(source) => {
                        (ErrorCode::BucketUnreachable, i.to_string())
                    }
                    ImportError::Store { .. } => (ErrorCode::Io, i.to_string()),
                    ImportError::Detached
                    | ImportError::AuthorityUrlMismatch { .. }
                    | ImportError::AuthorityUnknown { .. }
                    | ImportError::NoConfig => (ErrorCode::Invalid, i.to_string()),
                    _ => (ErrorCode::Io, i.to_string()),
                },
                ReconcileError::KeepStoreStale => (
                    ErrorCode::Unsupported,
                    unsupported::KEEP_STORE_STALE.to_owned(),
                ),
                ReconcileError::Cancelled => (ErrorCode::Busy, "shutting down".to_owned()),
                ReconcileError::Fenced(_) => (ErrorCode::LeaseHeld, e.to_string()),
                ReconcileError::Claim(c) => match c {
                    lunix_sync::chain::ClaimError::Fenced { .. } => {
                        (ErrorCode::LeaseHeld, e.to_string())
                    }
                    _ => (ErrorCode::Io, format!("{e}: {c}")),
                },
                ReconcileError::DrainTimeout { .. } => {
                    (ErrorCode::BucketUnreachable, e.to_string())
                }
                ReconcileError::Publish(p) => (ErrorCode::Io, format!("{e}: {p}")),
                ReconcileError::Busy(_) | ReconcileError::NotConverging { .. } => {
                    (ErrorCode::Busy, e.to_string())
                }
                ReconcileError::Precondition { .. } => (ErrorCode::Invalid, e.to_string()),
                _ => (ErrorCode::Io, e.to_string()),
            },
        };
        CtlError::new(code, message)
    }
}

/// The control error of a chain failure.
pub fn chain_ctl(c: &ChainError) -> lunix_iface::ctl::CtlError {
    let (code, message) = chain_code(c);
    lunix_iface::ctl::CtlError::new(code, message)
}

fn chain_code(c: &ChainError) -> (lunix_iface::ctl::ErrorCode, String) {
    use lunix_iface::ctl::ErrorCode;
    let code = match c {
        ChainError::Rollback { .. } => ErrorCode::Rollback,
        ChainError::Fork { .. } => ErrorCode::Fork,
        ChainError::ForkUnverifiable { .. } => ErrorCode::ForkUnverifiable,
        ChainError::EpochBelowPin { .. } => ErrorCode::EpochBelowPin,
        ChainError::Store { source, .. } if is_transient(source) => ErrorCode::BucketUnreachable,
        _ => ErrorCode::Io,
    };
    (code, c.to_string())
}

/// True for an error that says the bucket did not answer (retryable before the
/// lease, a typed `BucketUnreachable` after).
fn is_unreachable(e: &ReconcileError) -> bool {
    fn chain(c: &ChainError) -> bool {
        matches!(c, ChainError::Store { source, .. } if is_transient(source))
    }
    match e {
        ReconcileError::Chain(c) => chain(c),
        ReconcileError::Config(ImportError::Chain(c)) => chain(c),
        ReconcileError::Config(ImportError::Store { source, .. }) => is_transient(source),
        _ => false,
    }
}

/// The host the library driver runs over.
struct BackendHost<'a> {
    p: &'a BackendAttach,
    clock: Arc<dyn Clock>,
    uuid: VolumeUuid,
    unsynced_max: u64,
    data: Backend,
    lease: Backend,
    runtime: tokio::runtime::Handle,
    /// `clock.monotonic()` at the start of the attach.
    started: Duration,
    /// Set at the one place that writes `lease_acquired` and cleared only by
    /// `teardown` and `finish`, both after the failure line: `auth.is_some()`
    /// is "the lease line is in the log" when a failure is reported.
    auth: Option<Authority>,
    stack: Option<VolumeStack>,
    /// What `open_volume` answered when it failed: the driver sees only a
    /// placeholder, the daemon the cause.
    open_error: Option<StackError>,
    cancelled: bool,
    /// The engine and hold of an abandoned round that another holder still
    /// kept after the wait (S2): kept, never forgotten, until the attach ends.
    stuck: Option<Stuck>,
    /// How long an abandoned round waits for the other holders of its engine.
    release_wait: Duration,
}

/// An abandoned round's engine that something besides the attach still holds.
struct Stuck {
    engine: Arc<Engine>,
    hold: ControlHold,
    borrows: Arc<Borrows>,
}

/// Gives up the engine of an abandoned round: no more borrows start, the
/// borrows that run are waited for (a `Gc` call, the ladder's compact step, up
/// to `limit`), then `Engine::abandon` stops its threads with the hold in
/// force, so nothing cuts.
///
/// # Errors
/// The engine and the hold, when another holder still has the engine after
/// `limit`: the hold must not be dropped under it (a cut could start on a
/// state the reconcile is about to set aside), and is not forgotten either.
fn give_up_engine(
    engine: Arc<Engine>,
    hold: ControlHold,
    borrows: &Arc<Borrows>,
    limit: Duration,
) -> Result<(), Stuck> {
    let deadline = std::time::Instant::now() + limit;
    // Closes the gate (no new borrow) and waits for the running ones.
    borrows.close_and_wait(limit);
    let mut engine = engine;
    loop {
        match Arc::try_unwrap(engine) {
            Ok(e) => {
                if let Err(err) = Engine::abandon(e, hold) {
                    tracing::warn!(error = %err, "abandoning the engine of an attach round");
                }
                return Ok(());
            }
            Err(shared) => {
                if std::time::Instant::now() >= deadline {
                    return Err(Stuck {
                        engine: shared,
                        hold,
                        borrows: Arc::clone(borrows),
                    });
                }
                engine = shared;
                // The other holder's last handle goes without a signal to wait
                // on (a borrow's upgraded `Arc` outlives its guard by a
                // moment); a short sleep, bounded by `limit`.
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

impl Drop for BackendHost<'_> {
    /// T1 by construction: an early return or a panic between the lease and
    /// the end of the attach still stops the renewer and drops the stack. A
    /// finished attach disarms it (`finish` takes what it hands out).
    fn drop(&mut self) {
        self.teardown();
    }
}

impl BackendHost<'_> {
    fn lease(&self) -> &Backend {
        &self.lease
    }

    fn waited(&self) -> Duration {
        self.clock.monotonic().saturating_sub(self.started)
    }

    /// What is left of the wait, `Duration::ZERO` for none.
    fn remaining(&self) -> Duration {
        self.p
            .wait
            .map_or(Duration::ZERO, |w| w.saturating_sub(self.waited()))
    }

    fn is_cancelled(&self) -> bool {
        (self.p.cancel)() || self.p.progress.is_cancelled()
    }

    fn check_cancel(&mut self) -> Result<(), ReconcileError> {
        if self.is_cancelled() {
            self.cancelled = true;
            return Err(ReconcileError::Cancelled);
        }
        Ok(())
    }

    /// T1: stops the renewer, drops the lease handle and everything that holds
    /// `LOCK`. Never releases.
    fn teardown(&mut self) {
        // The stack's own drop order is the right one (the engine first, which
        // stops its threads; then the publisher, the renewer and the tier):
        // stopping the remote part under a running engine would leave a cut
        // that cannot publish.
        drop(self.stack.take());
        if let Some(a) = self.auth.take() {
            a.stop_renewer();
        }
        if let Some(s) = self.stuck.take() {
            let Stuck {
                engine,
                hold,
                borrows,
            } = s;
            if let Err(s) = give_up_engine(engine, hold, &borrows, self.release_wait) {
                // Dropping the hold would let the still-running engine cut on a
                // state the reconcile set aside, so both are kept: `LOCK` stays
                // taken and the volume says why. The graveyard's thread drops
                // them as a round would have the moment nothing else holds the
                // engine (`drop_when_alone`), or forgets them when the process
                // ends.
                tracing::error!(
                    "the engine of an abandoned attach round is still shared at the end of the attach; its hold is kept and the volume stays locked until nothing else holds the engine"
                );
                let Stuck { engine, hold, .. } = s;
                let (ending, cap) = (self.p.graveyard.ending(), self.p.poll);
                let run: Box<dyn FnOnce() -> Alone + Send> = Box::new(move || {
                    drop_when_alone(
                        engine,
                        hold,
                        |e, h| {
                            if let Err(err) = Engine::abandon(e, h) {
                                tracing::warn!(error = %err, "abandoning the stuck engine");
                            }
                            tracing::info!(
                                "the stuck engine was alone and is dropped: the volume is unlocked"
                            );
                        },
                        &*ending,
                        cap,
                    )
                });
                if let Err(e) = self.p.graveyard.entomb(
                    self.uuid,
                    "an engine of an earlier, abandoned attach round is still in use: the volume stays locked until it is released (ask again shortly)".to_owned(),
                    run,
                ) {
                    tracing::error!(error = %e, "no thread for the stuck engine: the volume stays locked until restart");
                }
            }
        }
    }
}

impl AttachHost for BackendHost<'_> {
    fn unsynced_max(&self) -> u64 {
        self.unsynced_max
    }

    fn shares_one_clock(&self) -> bool {
        // One `Arc` is cloned into the engine's open, the lease and the
        // publisher; a template that names another is replaced in
        // `attach_backend`.
        true
    }

    fn lease_call_cap(&self) -> Duration {
        self.lease.asynch().config().call_cap
    }

    fn cancelled(&self) -> bool {
        self.is_cancelled()
    }

    fn drain_slice(&self) -> Option<Duration> {
        Some(self.p.poll)
    }

    fn acquire(&mut self, floor: AttachFloor) -> Result<Authority, ReconcileError> {
        self.p.progress.set_step(AttachStep::Lease);
        let lease = &self.p.lease;
        let acquirer = Acquirer::new(
            self.lease.clone(),
            self.p.probe.unlocked.crypto.meta().clone(),
            Arc::clone(&self.clock),
            self.uuid,
            lease.owner.clone(),
            lease.config,
        );
        loop {
            self.check_cancel()?;
            let left = self.remaining();
            let mode = match (self.p.mode, left.is_zero()) {
                (LeaseMode::Steal, _) => AcquireMode::Steal,
                (LeaseMode::Reclaim, _) => AcquireMode::Reclaim,
                (LeaseMode::Normal, true) => AcquireMode::Normal,
                (LeaseMode::Normal, false) => AcquireMode::Wait {
                    max: left.min(self.p.poll),
                },
            };
            match acquirer.acquire(floor, mode, Arc::clone(&lease.own), &*lease.audit) {
                Ok(auth) => {
                    // Kept at once: a renewer that fails to start is still a
                    // lease this host holds, and the teardown must see it.
                    self.auth = Some(auth.clone());
                    // At P2, not at the end of the attach: an attach that took
                    // the lease and consumed an epoch and then failed is in the
                    // log too.
                    self.p.events.event(
                        "lease_acquired",
                        serde_json::json!({
                            "mode": match self.p.mode {
                                LeaseMode::Normal => "normal",
                                LeaseMode::Steal => "steal",
                                LeaseMode::Reclaim => "reclaim",
                            },
                            "epoch": AuthorityState::epoch(&auth).0,
                        }),
                    );
                    #[cfg(feature = "testsupport")]
                    if self.p.half_hooks.renewer_taken {
                        auth.start_renewer()
                            .expect("the test's renewer starts first");
                    }
                    auth.start_renewer()
                        .map_err(|e| ReconcileError::Lease(AcquireError::Store(e)))?;
                    return Ok(auth);
                }
                // Held: the sliced `Wait` ended without the lease; try again
                // while the wait lasts.
                Err(AcquireError::LeaseHeld { .. }) if !self.remaining().is_zero() => {
                    self.p.progress.set_waited(self.waited());
                    // Only `Wait` sleeps inside the library: a `Reclaim`
                    // without the proof answers "held" at once, and would
                    // read the lease back to back for the whole wait.
                    if !matches!(mode, AcquireMode::Wait { .. }) {
                        self.clock.sleep(self.remaining().min(self.p.poll));
                    }
                }
                // The bucket does not answer: nothing was written, wait a
                // slice and read again.
                Err(AcquireError::Store(e)) if is_transient(&e) && !left.is_zero() => {
                    self.p.progress.set_waited(self.waited());
                    self.clock.sleep(left.min(self.p.poll));
                }
                Err(e) => return Err(ReconcileError::Lease(e)),
            }
        }
    }

    fn offline_done(&mut self, audit: &lunix_sync::reconcile::Audit) {
        // Written when the round ends, so an attach that fails later (T1) still
        // leaves the line (design 3.4 P3).
        log_set_aside(&*self.p.events, audit);
    }

    fn offline_failed(&mut self, discarded: &lunix_sync::reconcile::Audit) {
        // The run discarded local state and then failed: the next attach
        // decides again from what is left, so this line is the durable record
        // of what went (kfix SHOULD 6).
        log_set_aside_then_failed(&*self.p.events, discarded);
    }

    fn quiesce(&mut self) -> Result<(), ReconcileError> {
        self.p.progress.set_step(AttachStep::Offline);
        // Between rounds nothing holds the tier or the store: `abandon` ended
        // every user (publisher, engine, tier), and the evictor, the
        // readahead pump and the warmer start only after the attach returned.
        debug_assert!(self.stack.is_none(), "a round's stack outlived its abandon");
        if self.stuck.is_some() {
            // The old engine still has the journal open and owns `LOCK`: the
            // offline steps would set aside what it can still cut.
            return Err(ReconcileError::Precondition {
                why: "the engine of an abandoned round is still in use",
            });
        }
        self.check_cancel()
    }

    fn open(&mut self, auth: &Authority) -> Result<Opened, ReconcileError> {
        self.p.progress.set_step(AttachStep::Open);
        self.check_cancel()?;
        if self.stuck.is_some() {
            // The old engine still owns `LOCK`: a new open would be refused
            // as locked; say why.
            return Err(ReconcileError::Precondition {
                why: "the engine of an abandoned round is still in use",
            });
        }
        let mut op = self.p.open.clone();
        op.unlocked = Some(self.p.probe.unlocked.clone());
        op.remote = Some(RemoteOpen {
            authority: auth.clone(),
            data: self.data.clone(),
            runtime: self.runtime.clone(),
            unsynced_max: self.unsynced_max,
            publish_points: Arc::clone(&self.p.publish_points),
            detach: self.p.detach.clone(),
            cancel: Arc::clone(&self.p.cancel),
            gc: self.p.gc,
        });
        let stack = match open_volume(op) {
            Ok(s) => s,
            Err(e) => {
                self.open_error = Some(e);
                return Err(ReconcileError::Precondition {
                    why: "the engine did not open",
                });
            }
        };
        // The engine is held until P6 and nothing can look up, cut or reap
        // before the scope is the lease's epoch (E-a): say so here, with the
        // hold still in force, instead of trusting the order of `open_remote`.
        if stack.index.dedup_scope() != AuthorityState::epoch(auth).0 {
            return Err(ReconcileError::Precondition {
                why: "the dedup scope is not the lease's epoch",
            });
        }
        let hold = stack.add.take_hold().ok_or(ReconcileError::Precondition {
            why: "the held open took no hold",
        })?;
        let publisher = stack
            .remote
            .as_ref()
            .and_then(Remote::take_publisher)
            .ok_or(ReconcileError::Precondition {
                why: "the open built no publisher",
            })?;
        let _ = auth.set_waker(stack.engine.waker());
        let engine: Arc<dyn ReconcileEngine> = Arc::new(EngineAdd(Arc::clone(&stack.engine)));
        let local: Arc<dyn CommitStore> = Arc::new(stack.store.clone());
        let dir: Arc<dyn VolumeDir> = Arc::new(stack.store.clone());
        self.stack = Some(stack);
        self.p.progress.set_step(AttachStep::Online);
        Ok(Opened {
            engine,
            hold,
            publisher,
            local,
            dir,
        })
    }

    fn abandon(&mut self, opened: Opened) {
        let Opened {
            hold,
            publisher,
            engine,
            ..
        } = opened;
        publisher.shutdown();
        // The driver's handle goes first: the engine can then be given up.
        drop(engine);
        let Some(stack) = self.stack.take() else {
            drop(hold);
            return;
        };
        let VolumeStack {
            engine,
            remote,
            borrows,
            ..
        } = stack;
        if let Err(stuck) = give_up_engine(engine, hold, &borrows, self.release_wait) {
            tracing::error!("the engine of an abandoned attach round is still shared; its hold is kept until the attach ends");
            self.stuck = Some(stuck);
        }
        // The tier and the publisher's remains; the lease stays with the host.
        drop(remote);
    }
}

fn normal_wait_slice(p: &BackendAttach, left: Duration) -> Duration {
    left.min(p.poll)
}

/// The resolution of the bucket's `Date` header, which the reading is off by
/// (the probe reports the middle of the second).
const DATE_RESOLUTION: Duration = Duration::from_secs(1);

/// Reads the bucket's clock through the volume's own lease client and refuses
/// beyond the lease's skew allowance, **with the reading's error taken off the
/// allowance**: the `Date` resolution and the round trip of the probe (read on
/// the monotonic clock).
///
/// The probe runs on **every** attach and never skips: a clock that cannot be
/// read refuses the attach (`ClockUnreadable`), it is not assumed fine.
fn clock_probe(
    p: &BackendAttach,
    backend: &LocalBackend,
    lease: &Backend,
    clock: &Arc<dyn Clock>,
) -> Result<(), ClockOutcome> {
    let t0 = clock.monotonic();
    let server = match p
        .factory
        .server_time_ms(&backend.id, lease, Arc::clone(clock))
    {
        Ok(ms) => ms,
        // The request itself failed: the bucket may be down.
        Err(FactoryError::Probe { .. }) => return Err(ClockOutcome::Unreachable),
        Err(e) => return Err(ClockOutcome::Refused(e.to_string())),
    };
    let rtt = clock.monotonic().saturating_sub(t0);
    let local = i64::try_from(clock.now().0)
        .map_err(|_| ClockOutcome::Refused("this host's clock is out of range".to_owned()))?;
    let skew = server.saturating_sub(local).unsigned_abs();
    let uncertainty = u64::try_from(DATE_RESOLUTION.saturating_add(rtt).as_millis())
        .map_err(|_| ClockOutcome::Refused("the probe's round trip is out of range".to_owned()))?;
    let allowance = u64::try_from(p.lease.config.skew_allowance.as_millis()).unwrap_or(u64::MAX);
    if skew.saturating_add(uncertainty) > allowance {
        return Err(ClockOutcome::Skew {
            skew_ms: skew,
            allowance_ms: allowance,
        });
    }
    Ok(())
}

enum ClockOutcome {
    Unreachable,
    Refused(String),
    Skew { skew_ms: u64, allowance_ms: u64 },
}

/// Attaches a volume with a bucket (design 3.4); see the module docs for the
/// order and the teardown rules.
///
/// # Errors
/// [`AttachBackendError`]. After P2 every error stops the renewer and drops
/// the lease handle without releasing it.
pub fn attach_backend(mut p: BackendAttach) -> Result<BackendAttached, AttachBackendError> {
    p.progress.set_step(AttachStep::Probe);
    // A volume an abandoned round left locked says why, before any I/O.
    if let Some(why) = p.graveyard.why(&p.probe.desc.volume_uuid) {
        return Err(AttachBackendError::Locked { why });
    }
    let backend = p
        .probe
        .backend
        .clone()
        .ok_or_else(|| invalid("the volume's CONFIG names no backend"))?;
    // Answered before any I/O.
    if !p.factory.configured(&backend.id) {
        return Err(FactoryError::NotConfigured { id: backend.id }.into());
    }
    if p.probe.json.commit.unsynced_max == 0 {
        return Err(
            invalid("commit.unsynced_max is zero: the engine would refuse its own EPOCH").into(),
        );
    }
    // The config load checks the same sum only when a `backend.<id>` key
    // exists, and a backend volume needs none: a quiesce that cannot fit its
    // watchdog refuses here, before any request.
    p.detach
        .check_quiesce_budget()
        .map_err(AttachBackendError::Config)?;
    // The probe unlocked the volume: the passphrase or key is not kept for the
    // whole wait.
    p.open.credential = AttachCredential::default();
    // One clock for the engine, the lease and the publisher.
    let clock = Arc::clone(
        p.open
            .clock
            .get_or_insert_with(|| Arc::new(SystemClock) as Arc<dyn Clock>),
    );
    let uuid = p.probe.desc.volume_uuid;
    let data = p
        .factory
        .open(
            &backend.id,
            &backend.normal_url,
            BackendKind::Data,
            Arc::clone(&clock),
        )?
        .for_volume(&uuid);
    // The one grace of the tier's marks and the half must outlast a PUT of this
    // host that may still land plus the volume's allowed clock difference. The
    // PUT's longest life is the deadline span the client this attach built
    // gives a PUT of `MAX_PUT_BYTES` (the call cap plus the bytes at the
    // minimum rate, one span for a whole multipart upload); a run or pack,
    // which may be larger, waits its own span on top of this floor (M17 c19,
    // the half's `upload_floor`). The daemon's load check knows only the
    // defaults (review
    // m16ifix S9, kfix 9 and 10, kfix2 S2).
    // The live add reaches no grace: the settings enter only here, and the
    // volume goes through this check at its next attach.
    let floor =
        crate::config::gc_remote_grace_floor(data.asynch().config(), p.lease.config.skew_allowance);
    crate::config::check_remote_grace(p.gc.grace, floor).map_err(AttachBackendError::Config)?;
    let lease = p
        .factory
        .open(
            &backend.id,
            &backend.normal_url,
            BackendKind::Lease,
            Arc::clone(&clock),
        )?
        .for_volume(&uuid);
    let runtime = p.factory.runtime()?;

    let mut host = BackendHost {
        p: &p,
        clock: Arc::clone(&clock),
        uuid,
        unsynced_max: p.probe.json.commit.unsynced_max,
        data,
        lease,
        runtime,
        started: clock.monotonic(),
        auth: None,
        stack: None,
        open_error: None,
        cancelled: false,
        stuck: None,
        release_wait: ENGINE_RELEASE_WAIT,
    };
    let mut sopts = StoreOptions::default();
    if let Some(fs) = &p.open.store_fs {
        sopts.fs = Arc::clone(fs);
    }
    let meta: Arc<dyn MetaCodec> = p.probe.unlocked.crypto.meta().clone();
    let codec: Arc<dyn CommitCodec> = p.probe.unlocked.crypto.meta().clone();

    let result = loop {
        p.progress.set_step(AttachStep::Chain);
        if (p.cancel)() || p.progress.is_cancelled() {
            break Err(AttachBackendError::Cancelled);
        }
        // P1, first: the bucket's clock against this host's.
        match clock_probe(&p, &backend, host.lease(), &clock) {
            Ok(()) => {}
            Err(ClockOutcome::Skew {
                skew_ms,
                allowance_ms,
            }) => {
                break Err(AttachBackendError::ClockSkew {
                    skew_ms,
                    allowance_ms,
                })
            }
            Err(ClockOutcome::Refused(why)) => {
                break Err(AttachBackendError::ClockUnreadable { why })
            }
            Err(ClockOutcome::Unreachable) => {
                let left = host.remaining();
                if left.is_zero() {
                    break Err(AttachBackendError::BucketUnreachable {
                        what: "the bucket's clock could not be read".to_owned(),
                    });
                }
                p.progress.set_waited(host.waited());
                clock.sleep(normal_wait_slice(&p, left));
                continue;
            }
        }
        let bucket = host.data.clone();
        let deps = AttachDeps {
            dir: &p.open.voldir,
            meta: Arc::clone(&meta),
            store: sopts.clone(),
            codec: &*codec,
            backend: &bucket,
            volume: uuid,
            volume_hash: p.probe.volume_hash,
            normal_url: &backend.normal_url,
            force: false,
            points: &*p.points,
            claim_points: &*p.claim_points,
            drain_bound: p.drain_bound,
        };
        match attach(&deps, &mut host) {
            Ok(done) => break Ok(done),
            Err(e) => {
                if host.cancelled || matches!(e, ReconcileError::Cancelled) {
                    break Err(AttachBackendError::Cancelled);
                }
                if let Some(cause) = host.open_error.take() {
                    break Err(AttachBackendError::Stack(cause));
                }
                // Before the lease nothing was written: an unreachable bucket
                // is retried while the wait lasts.
                if host.auth.is_none() && is_unreachable(&e) {
                    let left = host.remaining();
                    if !left.is_zero() {
                        p.progress.set_waited(host.waited());
                        clock.sleep(normal_wait_slice(&p, left));
                        continue;
                    }
                }
                break Err(AttachBackendError::Reconcile(e));
            }
        }
    };
    let done = match result {
        Ok(done) => done,
        Err(e) => {
            // The whole wait, not the last slice's start: a slice that ends in
            // a retried request can be a second long.
            p.progress.set_waited(host.waited());
            // A failure after `lease_acquired` is in the log too (review
            // m16ifix NIT): the line before it would stand without an end.
            if host.auth.is_some() {
                host.p
                    .events
                    .event("attach_failed", serde_json::json!({"why": e.ctl().message}));
            }
            // T0 or T1: the host knows what it holds.
            host.teardown();
            return Err(e);
        }
    };
    let events = Arc::clone(&host.p.events);
    match finish(&mut host, done) {
        Ok(a) => {
            events.event(
                "attach_completed",
                serde_json::json!({"epoch": a.lease_epoch, "rounds": a.rounds}),
            );
            Ok(a)
        }
        Err(e) => {
            events.event("attach_failed", serde_json::json!({"why": e.ctl().message}));
            Err(e)
        }
    }
}

/// After the driver returned: put the publisher back, and refuse a lease that
/// cannot renew right now.
fn finish(
    host: &mut BackendHost<'_>,
    done: Attached,
) -> Result<BackendAttached, AttachBackendError> {
    // First: the reconcile returned, so the EPOCH is confirmed already.
    let confirmed_at = host.clock.monotonic();
    let Attached {
        rounds,
        case,
        audits,
        claimed,
        auth,
        engine,
        publisher,
    } = done;
    drop(engine);
    let Some(mut stack) = host.stack.take() else {
        publisher.shutdown();
        host.teardown();
        return Err(invalid("the attach returned without an open volume").into());
    };
    match stack.remote.as_mut() {
        Some(r) => r.finish(publisher),
        None => {
            publisher.shutdown();
            host.stack = Some(stack);
            host.teardown();
            return Err(invalid("the open volume has no remote part").into());
        }
    }
    // The attach succeeded: the lease handle goes to the caller with the
    // stack, and the host's drop guard has nothing left to tear down.
    host.auth = None;
    let fence = AuthorityState::fence(&auth);
    if fence != FenceState::Live {
        // T1: no device starts on a lease that does not renew. The stack's
        // drop stops the renewer, the publisher and the tier; no release.
        auth.stop_renewer();
        host.stack = Some(stack);
        host.teardown();
        return Err(AttachBackendError::Unrenewable(fence));
    }
    let (set_aside_bytes, _) = set_aside_totals(&audits);
    if let Some(r) = stack.remote.as_ref() {
        let shared = r.shared();
        let status = shared.status();
        status.set_set_aside(set_aside_bytes);
        // The engine's open wrote the marker, if one was due: after the
        // shared half was built.
        status.set_list_lost(shared.list_lost());
        // The index's mode from the attach on, not from the half's arming.
        status.set_warm(
            stack.index.mode() != lunix_iface::index::IndexMode::Complete,
            None,
        );
    }
    // After the attach: the readahead, then the evictor. A start that fails
    // tears the attach down (T1: no release); the stops are registered in the
    // same calls that start them.
    let claimed = Arc::new(claimed);
    let started = start_readahead(&stack)
        .and_then(|()| start_evictor(&stack, &host.p.evict).map(|_| ()))
        .and_then(|()| start_half(host, &stack, &claimed, confirmed_at));
    if let Err(e) = started {
        auth.stop_renewer();
        host.stack = Some(stack);
        host.teardown();
        return Err(e.into());
    }
    host.p.progress.set_step(AttachStep::Device);
    tracing::info!(
        volume = %host.uuid,
        epoch = AuthorityState::epoch(&auth).0,
        rounds,
        case = ?case,
        "attached with the bucket's lease"
    );
    Ok(BackendAttached {
        stack,
        lease_epoch: AuthorityState::epoch(&auth).0,
        case,
        set_aside_bytes,
        rounds,
        epoch_slot: claimed.seq(),
        claimed,
        confirmed_at,
    })
}

/// The `reconcile_set_aside` line of one offline round. A round that discarded
/// journal bytes and set no commit aside is as much a loss as one that did, so
/// either one writes it (review m16i S6).
pub(crate) fn log_set_aside(events: &dyn EventSink, audit: &lunix_sync::reconcile::Audit) {
    let (bytes, commits) = set_aside_totals(std::slice::from_ref(audit));
    if bytes > 0 || commits > 0 {
        events.event(
            "reconcile_set_aside",
            serde_json::json!({"bytes": bytes, "commits": commits}),
        );
    }
}

/// The same line for a run that failed after it discarded (`then: failed`);
/// written only when something went.
pub(crate) fn log_set_aside_then_failed(
    events: &dyn EventSink,
    audit: &lunix_sync::reconcile::Audit,
) {
    let (bytes, commits) = set_aside_totals(std::slice::from_ref(audit));
    if bytes > 0 || commits > 0 {
        events.event(
            "reconcile_set_aside",
            serde_json::json!({"bytes": bytes, "commits": commits, "then": "failed"}),
        );
    }
}

/// What the reconciles of an attach set aside: the bytes (the journal they
/// discarded and the commits' objects) and the number of commits.
pub(crate) fn set_aside_totals(audits: &[lunix_sync::reconcile::Audit]) -> (u64, u64) {
    let bytes = audits
        .iter()
        .map(|a| {
            a.journal.bytes.saturating_add(
                a.aside
                    .iter()
                    .map(|c| c.bytes)
                    .fold(0u64, u64::saturating_add),
            )
        })
        .fold(0u64, u64::saturating_add);
    let commits = audits
        .iter()
        .map(|a| u64::try_from(a.aside.len()).unwrap_or(u64::MAX))
        .fold(0u64, u64::saturating_add);
    (bytes, commits)
}

/// Starts the remote driver over the confirmed claim (design 4).
fn start_half(
    host: &BackendHost<'_>,
    stack: &VolumeStack,
    claimed: &Arc<lunix_sync::chain::Claimed>,
    confirmed_at: Duration,
) -> Result<(), StackError> {
    let backend = host
        .p
        .probe
        .backend
        .as_ref()
        .ok_or_else(|| invalid("the volume's CONFIG names no backend"))?;
    // The warmer reads the bucket through a client that is not scoped to the
    // volume.
    let raw = host
        .p
        .factory
        .open(
            &backend.id,
            &backend.normal_url,
            BackendKind::Data,
            Arc::clone(&host.clock),
        )
        .map_err(|e| invalid(e.to_string()))?;
    start_remote_gc(
        stack,
        Start {
            claimed: Arc::clone(claimed),
            confirmed_at,
            raw,
            settings: host.p.gc,
            poll: host.p.detach.poll,
            hooks: host.p.half_hooks.clone(),
            events: Arc::clone(&host.p.events),
        },
    )
}

impl ReconcileEngine for EngineAdd {
    fn admitted_bytes(&self) -> u64 {
        self.0.admitted_bytes()
    }

    fn journal_charged(&self) -> u64 {
        self.0.journal_charged()
    }

    fn waker(&self) -> lunix_sync::lease::Waker {
        self.0.waker()
    }
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "attach_tests.rs"]
pub(in crate::stack) mod tests;

#[cfg(all(test, feature = "testsupport"))]
#[path = "config_scan_tests.rs"]
mod config_scan_tests;
