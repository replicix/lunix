//! Control messages of the bucket backend (M16): `backend add`, `backend ls`,
//! `volume import`, `mode`, and the status sub-structures.
//!
//! Additive: a request type is `deny_unknown_fields` with every optional field
//! `#[serde(default)]`. No type here carries a credential except the existing
//! [`Credential`]; a backend's keys come from the daemon's own environment.
//! Where the design names a state but not its values (`lease.state`,
//! `publish.state`, `warm.phase`, `fence`), the field is a short string the
//! daemon sets from a fixed vocabulary.
//!
//! `lease.state` is one of `claiming` (the lease is held and this attach's EPOCH
//! is not confirmed yet: writes park), `held` (live, with time left),
//! `expired` (live, but no time left: the renewal is overdue), `fencing` (no
//! renewal by the deadline: writes park, a renewal returns to `held`) and
//! `fenced` (another epoch took the lease, or the grace ran out: read-only
//! until a detach and a fresh attach).

use serde::{Deserialize, Serialize};

use super::msg::{Credential, NameParam, RequestInvalid, VolumeMode};

/// Longest backend URL in a request, bytes.
pub const MAX_URL: usize = 2048;
/// Longest backend id, bytes.
pub const MAX_BACKEND_ID: usize = 64;

fn default_backend_id() -> String {
    "main".to_owned()
}

/// The role a backend is added with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendRole {
    /// Holds the authority (the only role supported in phase 2).
    Authority,
    /// A mirror; answered `unsupported` until phase 5.
    Mirror,
}

/// A backend's state in the volume's CONFIG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendRowState {
    /// Joining.
    Joining,
    /// Catching up.
    CatchingUp,
    /// In sync.
    InSync,
    /// Draining.
    Draining,
    /// Removed.
    Removed,
}

/// The role of the local store (`volume.json` `tier`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeTier {
    /// The local store keeps every object.
    Store,
    /// The local store is a cache of the bucket.
    Cache,
}

/// `backend_add`: add a bucket to a local volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendAdd {
    /// The volume.
    pub name: String,
    /// The bucket URL; the daemon stores only its normalised form.
    pub url: String,
    /// The backend id, `[a-z0-9._-]`; `main` when absent.
    #[serde(default = "default_backend_id")]
    pub id: String,
    /// The role; `authority` when absent.
    #[serde(default = "default_role")]
    pub role: BackendRole,
    /// Keep the local store whole instead of turning it into a cache.
    #[serde(default)]
    pub keep_store: bool,
    /// The operator accepted a plain (unauthenticated) volume in the bucket.
    #[serde(default)]
    pub ack_plain: bool,
    /// The operator accepted the warnings of the add's preflight.
    #[serde(default)]
    pub accept_warnings: bool,
}

fn default_role() -> BackendRole {
    BackendRole::Authority
}

/// `backend_added`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendAdded {
    /// The backend id.
    pub id: String,
    /// The local store's role now.
    pub tier: VolumeTier,
    /// The authority epoch the add claimed.
    pub epoch: u64,
    /// True when the evictor runs for this volume.
    pub evicting: bool,
}

/// One row of `backend_list`, from the local newest CONFIG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendRow {
    /// The backend id.
    pub id: String,
    /// The normalised URL.
    pub url: String,
    /// The role.
    pub role: BackendRole,
    /// The state.
    pub state: BackendRowState,
    /// True for the authority.
    pub authority: bool,
}

/// `volume_import`: make a local volume from a bucket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeImport {
    /// The new volume's name.
    pub name: String,
    /// The bucket URL.
    pub url: String,
    /// The directory that will hold the volume (absolute).
    pub dir: String,
    /// The backend id; `main` when absent.
    #[serde(default)]
    pub backend: Option<String>,
    /// Unlock material for the volume (the fingerprint included).
    #[serde(default)]
    pub credential: Option<Credential>,
    /// Import although the preflight advises against it.
    #[serde(default)]
    pub force: bool,
}

/// How the index of an imported volume is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportIndex {
    /// Lazily; the warm-up goes on in the background.
    Lazy,
}

/// `volume_imported`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeImported {
    /// The uuid, hyphenated.
    pub uuid: String,
    /// The tip's `commit_seq`.
    pub tip_seq: u64,
    /// The volume's mode.
    pub mode: VolumeMode,
    /// The local store's role.
    pub tier: VolumeTier,
    /// How the index is loaded.
    pub index: ImportIndex,
}

/// The durability modes `mode` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeKind {
    /// Publish behind the local commit.
    Async,
    /// No backend.
    Local,
    /// Phase 3; answered `unsupported`.
    Sync,
    /// Phase 3; answered `unsupported`.
    WriteThrough,
}

/// `mode`: change a volume's durability mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeRequest {
    /// The volume.
    pub name: String,
    /// The mode wanted.
    pub mode: ModeKind,
    /// The publish interval for `async`, milliseconds.
    #[serde(default)]
    pub interval_ms: Option<u64>,
    /// The unsynced-bytes bound for `async`.
    #[serde(default)]
    pub max_unsynced: Option<u64>,
}

/// When a mode change takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeApplied {
    /// At once.
    Now,
    /// At the next attach.
    NextAttach,
}

fn default_true() -> bool {
    true
}

/// `detach`. A bare `{"name":..}` is a releasing, waiting detach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detach {
    /// The volume.
    pub name: String,
    /// Release the lease after the last publish.
    #[serde(default = "default_true")]
    pub release: bool,
    /// Do not wait for the publish: cut, then leave the lease to expire.
    #[serde(default)]
    pub no_wait: bool,
}

impl From<NameParam> for Detach {
    fn from(p: NameParam) -> Self {
        Self {
            name: p.name,
            release: true,
            no_wait: false,
        }
    }
}

/// How an `attach` reconciled local state with the bucket (reconcile cases).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachCase {
    /// Local and bucket agree.
    Same,
    /// Local commits wait to be published.
    Backlog,
    /// The bucket is ahead and was adopted.
    Adopt,
    /// Both moved; the local tail was set aside.
    Diverged,
    /// The local state is stale.
    Stale,
}

/// How a `detach` ended on the bucket side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetachBody {
    /// The lease was released after the last cut was published.
    Released {
        /// The last published commit.
        final_seq: u64,
    },
    /// The lease was left to expire.
    LeftToExpire {
        /// Why it was not released.
        reason: String,
        /// Bytes not yet published.
        unpublished_bytes: u64,
    },
    /// The detach finished but the volume is not durable: a referenced
    /// object's bucket copy may be gone and its repair is still pending, or
    /// the condemned list of an earlier life was lost (M17). The lease is not
    /// released and the local copy is the last one of those objects: nothing
    /// may be destroyed on the strength of this detach.
    NotDurable {
        /// Objects whose repair is pending.
        repairs_pending: u64,
        /// The condemned list was lost: the marker `state/gc/lost` stands.
        list_lost: bool,
    },
    /// The lease was fenced by another host.
    Fenced,
    /// The lease is held by another host.
    Held,
}

/// The index of a volume with a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    /// Every run is local.
    #[default]
    Complete,
    /// Runs still being fetched.
    Lazy {
        /// Runs left to fetch; absent while no warm-up has counted them yet.
        #[serde(default)]
        runs_left: Option<u64>,
    },
}

/// The lease as `volume_status` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LeaseStatus {
    /// A short state word set by the daemon.
    pub state: String,
    /// Milliseconds the lease stays valid, when held.
    #[serde(default)]
    pub valid_for_ms: Option<u64>,
    /// The holder's cluster-visible name, when known.
    #[serde(default)]
    pub holder: Option<String>,
}

/// Bucket calls since the attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RequestCounts {
    /// GETs.
    pub get: u64,
    /// PUTs.
    pub put: u64,
    /// LISTs.
    pub list: u64,
    /// HEADs.
    pub head: u64,
    /// DELETEs.
    pub delete: u64,
    /// Calls that failed; absent: the client keeps no such count.
    #[serde(default)]
    pub errors: Option<u64>,
}

/// The publisher.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PublishStatus {
    /// A short state word set by the daemon.
    pub state: String,
    /// The fatal error that stopped it, when there is one.
    #[serde(default)]
    pub fatal: Option<String>,
}

/// The remote half of the collector (M14).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteGcStatus {
    /// The half is armed.
    pub armed: bool,
    /// The half closed itself.
    pub closed: bool,
    /// Compaction stays off until the next attach (the half closed).
    pub compaction_off_until_reattach: bool,
    /// Kind-level evidence closed.
    pub kinds_closed: bool,
    /// Head-level evidence closed.
    pub heads_closed: bool,
    /// Commit reads closed.
    pub commit_reads_closed: bool,
    /// Milliseconds since the last scan.
    #[serde(default)]
    pub scan_age_ms: Option<u64>,
    /// Deletes whose outcome is ambiguous.
    pub ambiguous: u64,
    /// Deletes sent.
    pub sent: u64,
    /// Objects un-condemned after a delete was sent.
    pub uncondemned_after_send: u64,
    /// Objects un-condemned while the tier's delete mark of them stands (they
    /// stay out of the cache and the evictor until the next restart).
    #[serde(default)]
    pub uncondemned_marked: u64,
    /// Index runs the last scan listed that have no local file (space in the
    /// bucket that no pass of this host will free; never a safety question);
    /// absent until a scan counted them, and while the index is lazy (every
    /// run not yet fetched would count).
    #[serde(default)]
    pub runs_without_local_file: Option<u64>,
    /// The remote half is not running in this process and starts at the next
    /// attach (a backend gained by a live add).
    #[serde(default)]
    pub starts_at_next_attach: bool,
    /// Extra passes the collector put off because a commit-kind read failed
    /// again (the pause doubles up to five minutes).
    #[serde(default)]
    pub kind_read_backoffs: u64,
    /// The repair of referenced objects whose DELETE may have landed.
    #[serde(default)]
    pub repair: RepairStatus,
    /// Segments the evictor found absent from the bucket at the local size
    /// (it keeps their local copy); this tenure.
    #[serde(default)]
    pub unproven: u64,
    /// The condemned list of an earlier life was lost and the marker stands
    /// (`state/gc/lost`, M17 A2).
    #[serde(default)]
    pub list_lost: bool,
}

/// The answer of `gc --bucket-compare` (M17 A2): every local sealed object
/// (segment, map pack, index run) compared with one complete LIST of the
/// bucket, a LIST absence confirmed by a HEAD. It has no delete power: it asks
/// the publisher to put back what the bucket lacks, and it removes the
/// lost-list marker only when every object is accounted for.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BucketCompare {
    /// The LIST read every directory to its end. A compare that is not
    /// complete accounts for nothing and clears nothing.
    pub complete: bool,
    /// Local sealed objects looked at.
    pub local: u64,
    /// Objects on the bucket at the local size.
    pub on_bucket: u64,
    /// Objects of this tenure's own epoch, or named only by a commit above
    /// the published tip (the publisher uploads them).
    pub this_tenure: u64,
    /// Objects a standing condemned-list entry covers that neither the LIST
    /// nor a HEAD shows on the bucket at the local size: the collector owns
    /// them and the clear waits (also counted in `unaccounted`). A covered
    /// object the bucket does show is counted in `on_bucket`.
    pub listed: u64,
    /// Objects the publisher put back and confirmed (HEAD 200, local size).
    /// A `Done` the pass's own HEAD contradicts is never counted here.
    pub repaired: u64,
    /// Objects missing from the bucket whose repair is still asked (a `Done`
    /// that this pass's HEAD contradicts included: it is asked again).
    pub repairing: u64,
    /// Objects that cannot be repaired (no local copy that verifies, or
    /// another size under the same id): publication has stopped loudly.
    pub lost: u64,
    /// Objects not accounted for that no repair can fix now (an index run the
    /// bucket lacks waits for the next FULL that names it).
    pub unaccounted: u64,
    /// Milliseconds left before the not-before time (process start plus the
    /// remote grace floor); `None` once it passed. Nothing is repaired or
    /// cleared before it.
    #[serde(default)]
    pub not_before_ms: Option<u64>,
    /// This compare wrote the lost-list marker (it found objects missing with
    /// no marker standing).
    pub marked: bool,
    /// This compare removed the marker.
    pub cleared: bool,
    /// The marker stands after the compare.
    pub list_lost: bool,
}

/// The collector-to-publisher repair queue (M17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RepairStatus {
    /// Repairs pending now (a gauge).
    pub queued: u64,
    /// Repairs confirmed and unlisted, this tenure.
    pub done: u64,
    /// Objects the repair gave up on, this tenure.
    pub lost: u64,
}

/// Whether the evictor of a volume with a backend runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvictionStatus {
    /// The evictor runs.
    Running,
    /// Not yet (the attach has not started it).
    #[default]
    NotStarted,
    /// A backend gained by a live add: eviction starts at the next attach.
    StartsAtNextAttach,
    /// The persisted condemned list cannot be trusted: no evictor, the local
    /// copies stay.
    NoEvictorCondemnedList,
}

impl EvictionStatus {
    /// The words `status` prints.
    pub const fn text(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::NotStarted => "not started",
            Self::StartsAtNextAttach => "eviction starts at next attach",
            Self::NoEvictorCondemnedList => "no evictor: condemned list",
        }
    }
}

/// The warm-up of the lazy index.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WarmStatus {
    /// A short phase word set by the daemon.
    pub phase: String,
    /// Work left, in runs.
    pub left: u64,
}

/// The bucket side of `volume_status`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BackendStatus {
    /// The authority epoch held.
    pub authority_epoch: u64,
    /// The lease.
    pub lease: LeaseStatus,
    /// A short fence word set by the daemon.
    pub fence: String,
    /// Bytes committed locally and not published.
    pub unsynced_bytes: u64,
    /// The bound on those bytes.
    pub unsynced_max: u64,
    /// Age of the oldest unpublished commit, milliseconds (saturating); absent:
    /// the daemon has no source for it (it is not zero).
    #[serde(default)]
    pub rpo_age_ms: Option<u64>,
    /// The authority's tip `commit_seq`.
    pub authority_tip: u64,
    /// The last published cut's `commit_seq`.
    pub published_cut_seq: u64,
    /// The index.
    pub index_state: IndexState,
    /// Bucket calls.
    pub requests: RequestCounts,
    /// Hedged reads sent.
    pub hedges: u64,
    /// Share of reads served locally; absent before the first read.
    #[serde(default)]
    pub cache_hit_ratio: Option<f64>,
    /// Bytes in the cache slab.
    pub slab_bytes: u64,
    /// Segments evicted.
    pub evicted_segments: u64,
    /// Remote reads that timed out.
    pub remote_read_timeouts: u64,
    /// Read-modify-writes that needed a remote read.
    pub cold_rmw: u64,
    /// The remote state is trusted for deletes.
    pub remote_trusted: bool,
    /// Bytes at risk of loss in an outage; absent: the daemon has no source for
    /// it (it is not zero).
    #[serde(default)]
    pub outage_exposure: Option<u64>,
    /// Bytes set aside by the last reconcile.
    pub set_aside_bytes: u64,
    /// The publisher.
    pub publish: PublishStatus,
    /// The remote half of the collector.
    pub remote_gc: RemoteGcStatus,
    /// The warm-up.
    pub warm: WarmStatus,
    /// The evictor.
    #[serde(default)]
    pub eviction: EvictionStatus,
    /// Why the volume is not attached (`attach needed: ...`), when it is not.
    /// Kept apart from `lease.state`, which is the lease's own word.
    #[serde(default)]
    pub attach_note: Option<String>,
}

/// What a remote scan found, by kind (`gc --remote-scan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScanSummary {
    /// Map packs listed.
    pub packs: u64,
    /// Index runs listed.
    pub runs: u64,
    /// Commits listed; absent when the listing did not finish.
    #[serde(default)]
    pub commits: Option<u64>,
    /// GC evidence objects listed.
    pub evidence: u64,
    /// Keys the strict parsers did not know.
    pub unknown: u64,
    /// True when every directory listed to its end.
    pub complete: bool,
}

fn valid_url(u: &str) -> bool {
    !u.is_empty() && u.len() <= MAX_URL && !u.chars().any(char::is_control)
}

/// True for a backend id: `[a-z0-9._-]`, 1 to [`MAX_BACKEND_ID`] bytes.
pub fn valid_backend_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_BACKEND_ID
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

impl BackendAdd {
    pub(super) fn validate(&self) -> Result<(), RequestInvalid> {
        if !valid_url(&self.url) {
            return Err(RequestInvalid("url"));
        }
        if !valid_backend_id(&self.id) {
            return Err(RequestInvalid("backend id"));
        }
        Ok(())
    }
}

impl VolumeImport {
    pub(super) fn validate(&self) -> Result<(), RequestInvalid> {
        if !valid_url(&self.url) {
            return Err(RequestInvalid("url"));
        }
        if self
            .backend
            .as_deref()
            .is_some_and(|b| !valid_backend_id(b))
        {
            return Err(RequestInvalid("backend id"));
        }
        if let Some(c) = &self.credential {
            c.validate()?;
        }
        Ok(())
    }
}

impl ModeRequest {
    pub(super) fn validate(&self) -> Result<(), RequestInvalid> {
        if self.interval_ms == Some(0) {
            return Err(RequestInvalid("interval_ms"));
        }
        // `volume.json` refuses 0, so a persisted 0 would stop the next attach.
        if self.max_unsynced == Some(0) {
            return Err(RequestInvalid("max_unsynced"));
        }
        Ok(())
    }
}
