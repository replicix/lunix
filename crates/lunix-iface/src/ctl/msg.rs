//! Request and response types of the control protocol.

use lunix_format::local::{FreeFloor, OnFull, SpaceSettings};
use serde::{Deserialize, Serialize};

use super::bucket::{
    AttachCase, BackendAdd, BackendAdded, BackendRow, BackendStatus, BucketCompare, Detach,
    DetachBody, ModeApplied, ModeKind, ModeRequest, VolumeImport, VolumeImported,
};
use super::secret::Secret;
use super::PROTOCOL_VERSION;
use crate::gc::{GcPassSummary, GcStatusSnapshot};
use crate::space::SpaceSnapshot;
use crate::stats::EngineStats;

/// Longest volume name (same rule as `volume.json`).
pub const MAX_NAME: usize = 64;
/// Longest path in a request.
pub const MAX_PATH: usize = 4096;
/// Longest CPU list.
pub const MAX_CPUS: usize = 256;
/// Largest `max_io_buf_bytes` an attach may ask for (32 MiB).
pub const MAX_IO_BUF: u32 = 32 << 20;

/// Why a request failed validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid request: {0}")]
pub struct RequestInvalid(pub &'static str);

/// A request on the wire: version, correlation id, and the call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestFrame {
    /// Protocol version.
    pub v: u32,
    /// Echoed in the response.
    pub id: u64,
    /// The call: `"method"` and `"params"` sit beside `v` and `id`.
    #[serde(flatten)]
    pub call: Request,
}

impl RequestFrame {
    /// A frame at the current protocol version.
    pub fn new(id: u64, call: Request) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            call,
        }
    }
}

/// The calls. Unit variants carry no `params`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Request {
    /// Liveness and version.
    Ping,
    /// Create a volume.
    VolumeCreate(VolumeCreate),
    /// List volumes.
    VolumeList,
    /// One volume's status.
    VolumeStatus(NameParam),
    /// Attach (create or recover the device).
    Attach(Attach),
    /// Detach.
    Detach(Detach),
    /// Grow.
    Resize(Resize),
    /// Read or change the space policy.
    Space(SpaceRequest),
    /// Quiesce every device and exit (also `SIGTERM`).
    QuiesceAll,
    /// Run a GC pass (or a dry run).
    Gc(GcRequest),
    /// GC state.
    GcStatus(NameParam),
    /// Compare the volume's local sealed objects with the bucket once, on
    /// demand (M17 A2's compare; it has no delete power).
    GcBucketCompare(NameParam),
    /// Add a bucket to a local volume.
    BackendAdd(BackendAdd),
    /// The backends of a volume's newest CONFIG.
    BackendList(NameParam),
    /// Make a local volume from a bucket.
    VolumeImport(VolumeImport),
    /// Change a volume's durability mode.
    Mode(ModeRequest),
}

/// A request that names a volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NameParam {
    /// The volume.
    pub name: String,
}

/// The three volume modes (D16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeMode {
    /// AEAD extents, sealed metadata.
    Encrypted,
    /// Keyed tags and HMAC; the default.
    Integrity,
    /// Unkeyed checksums: corruption detection only.
    Plain,
}

impl From<lunix_format::CryptoMode> for VolumeMode {
    fn from(m: lunix_format::CryptoMode) -> Self {
        match m {
            lunix_format::CryptoMode::Plain => Self::Plain,
            lunix_format::CryptoMode::Integrity => Self::Integrity,
            lunix_format::CryptoMode::Encrypted => Self::Encrypted,
        }
    }
}

impl From<VolumeMode> for lunix_format::CryptoMode {
    fn from(m: VolumeMode) -> Self {
        match m {
            VolumeMode::Plain => Self::Plain,
            VolumeMode::Integrity => Self::Integrity,
            VolumeMode::Encrypted => Self::Encrypted,
        }
    }
}

/// The compression policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum Compress {
    /// LZ4 probe then zstd 1.
    Auto,
    /// LZ4.
    Lz4,
    /// zstd at a level.
    Zstd {
        /// The level, -7 ..= 22.
        level: i8,
    },
    /// Store raw.
    None,
}

fn default_chunk() -> u32 {
    64 * 1024
}
fn default_mode() -> VolumeMode {
    VolumeMode::Integrity
}
fn default_compress() -> Compress {
    Compress::Auto
}
fn default_id_len() -> u8 {
    16
}

/// `volume create`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeCreate {
    /// The volume name.
    pub name: String,
    /// The directory that will hold the volume (absolute).
    pub dir: String,
    /// Size in bytes (a multiple of 4096).
    pub size_bytes: u64,
    /// Chunk size, a power of two from 16 KiB to 1 MiB.
    #[serde(default = "default_chunk")]
    pub chunk_size: u32,
    /// Volume mode.
    #[serde(default = "default_mode")]
    pub mode: VolumeMode,
    /// Compression policy.
    #[serde(default = "default_compress")]
    pub compress: Compress,
    /// Map id-prefix length: 0, 16 or 32.
    #[serde(default = "default_id_len")]
    pub id_len: u8,
    /// Map fanout, 256 or 512 (the daemon's default when absent).
    #[serde(default)]
    pub map_fanout: Option<u16>,
    /// An existing key file for the first slot instead of a generated one.
    #[serde(default)]
    pub key_file: Option<String>,
    /// A passphrase slot (for volumes that move).
    #[serde(default)]
    pub passphrase: Option<Secret>,
    /// `space.cache_max_percent` of the new volume (ADR-32 M2, FREEZE F2;
    /// the cap follows a grow): 0 writes no cap, else 100 ..= 10000; `None`
    /// takes the daemon's `store_max_percent` (200 by default).
    #[serde(default)]
    pub store_max_percent: Option<u32>,
}

/// What the client supplies to unlock a volume.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    /// A passphrase.
    #[serde(default)]
    pub passphrase: Option<Secret>,
    /// A key file path (read by the daemon).
    #[serde(default)]
    pub key_file: Option<String>,
    /// The KMK fingerprint the client expects, 32 lowercase hex digits.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// The mode the caller expects the volume to have (ADR-11 F7: the request
    /// decides the mode). Absent with key material means `encrypted`;
    /// `integrity` declares an integrity credential. `plain` with key material
    /// is refused by `validate`.
    #[serde(default)]
    pub mode: Option<VolumeMode>,
}

/// What an attach does about journal damage found at recovery (DESIGN §4.4
/// step 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalDamagePolicy {
    /// Log the damage and let the first lane open wipe it.
    Wipe,
    /// Refuse to attach (code `journal_damage`), leaving the journal for `fsck`.
    Refuse,
}

/// `attach`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attach {
    /// The volume.
    pub name: String,
    /// Queues, 1 ..= 16 (the host default when absent).
    #[serde(default)]
    pub queues: Option<u16>,
    /// Queue depth, 1 ..= 4096.
    #[serde(default)]
    pub depth: Option<u16>,
    /// CPU list for the queue threads, such as `2-5,8`.
    #[serde(default)]
    pub cpus: Option<String>,
    /// `max_io_buf_bytes` (D14), at least 256 KiB.
    #[serde(default)]
    pub max_io_buf_bytes: Option<u32>,
    /// Unlock material.
    #[serde(default)]
    pub credential: Option<Credential>,
    /// Journal damage policy of this attach; the daemon's configured default
    /// when absent.
    #[serde(default)]
    pub on_journal_damage: Option<JournalDamagePolicy>,
    /// Operator override of `fork_unverifiable` (ADR-31): attach although the
    /// chain from the tip back to the floor cannot be walked. Audited.
    #[serde(default)]
    pub allow_unverifiable_fork: bool,
    /// Backend volume: wait up to this many milliseconds for a held lease or
    /// an unreachable bucket (none when absent).
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Backend volume: wait for the daemon's configured default (the lease ttl
    /// plus the clock-skew allowances it runs with), as `--wait` with no value
    /// asks. Ignored when `wait_ms` is set.
    #[serde(default)]
    pub wait_default: bool,
    /// Backend volume: take the lease from a live holder. Audited.
    #[serde(default)]
    pub steal: bool,
    /// Backend volume: retake this host's own lease after a crash. Audited.
    #[serde(default)]
    pub reclaim: bool,
    /// Reserved: the daemon answers `unsupported` before any I/O (M1).
    #[serde(default)]
    pub floor_override: bool,
}

/// `resize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resize {
    /// The volume.
    pub name: String,
    /// The new size in bytes (grow only).
    pub size_bytes: u64,
}

/// `space`: absent fields are left alone; all absent is a query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceRequest {
    /// The volume.
    pub name: String,
    /// New free-space floor.
    #[serde(default)]
    pub free_floor: Option<FreeFloor>,
    /// New `on_full`.
    #[serde(default)]
    pub on_full: Option<OnFull>,
    /// New `full_timeout` in milliseconds.
    #[serde(default)]
    pub full_timeout_ms: Option<u64>,
    /// New cache cap in bytes.
    #[serde(default)]
    pub cache_max: Option<u64>,
}

/// `gc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcRequest {
    /// The volume.
    pub name: String,
    /// Change nothing; report what a pass would do.
    #[serde(default)]
    pub dry_run: bool,
    /// Backend volume: list the bucket and report what it holds by kind.
    #[serde(default)]
    pub remote_scan: bool,
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.len() <= MAX_NAME
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_path(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_PATH && s.starts_with('/') && !s.contains('\0')
}

fn valid_cpus(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_CPUS
        && s.chars()
            .all(|c| c.is_ascii_digit() || c == ',' || c == '-')
}

fn name_ok(n: &str) -> Result<(), RequestInvalid> {
    valid_name(n)
        .then_some(())
        .ok_or(RequestInvalid("volume name"))
}

impl Request {
    /// Checks every bound a server must enforce before acting: name charset
    /// and length, path shape and length, id and chunk geometry, queue ranges,
    /// CPU list, secret and fingerprint shape. Fails closed.
    ///
    /// # Errors
    /// [`RequestInvalid`] naming the first offending field (never its value).
    pub fn validate(&self) -> Result<(), RequestInvalid> {
        match self {
            Self::Ping | Self::VolumeList | Self::QuiesceAll => Ok(()),
            Self::VolumeStatus(p)
            | Self::GcStatus(p)
            | Self::GcBucketCompare(p)
            | Self::BackendList(p) => name_ok(&p.name),
            Self::Detach(d) => {
                name_ok(&d.name)?;
                // A release is a publish-then-release; `no_wait` skips the
                // publish: the two cannot both be honoured, so neither wins.
                if d.release && d.no_wait {
                    return Err(RequestInvalid("release with no_wait"));
                }
                Ok(())
            }
            Self::BackendAdd(a) => {
                name_ok(&a.name)?;
                a.validate()
            }
            Self::VolumeImport(i) => {
                name_ok(&i.name)?;
                if !valid_path(&i.dir) {
                    return Err(RequestInvalid("dir"));
                }
                i.validate()
            }
            Self::Mode(m) => {
                name_ok(&m.name)?;
                m.validate()
            }
            Self::Resize(r) => {
                name_ok(&r.name)?;
                if r.size_bytes == 0 || !r.size_bytes.is_multiple_of(4096) {
                    return Err(RequestInvalid("size"));
                }
                Ok(())
            }
            Self::Space(s) => {
                name_ok(&s.name)?;
                if let Some(FreeFloor::Percent(p)) = &s.free_floor {
                    let ok = p
                        .strip_suffix('%')
                        .and_then(|n| n.parse::<u8>().ok())
                        .is_some_and(|n| n <= 100);
                    if !ok {
                        return Err(RequestInvalid("free_floor"));
                    }
                }
                if s.full_timeout_ms == Some(0) {
                    return Err(RequestInvalid("full_timeout_ms"));
                }
                Ok(())
            }
            Self::Gc(g) => name_ok(&g.name),
            Self::Attach(a) => {
                name_ok(&a.name)?;
                if a.queues.is_some_and(|q| !(1..=16).contains(&q)) {
                    return Err(RequestInvalid("queues"));
                }
                if a.depth.is_some_and(|d| !(1..=4096).contains(&d)) {
                    return Err(RequestInvalid("depth"));
                }
                if a.cpus.as_deref().is_some_and(|c| !valid_cpus(c)) {
                    return Err(RequestInvalid("cpus"));
                }
                if a.max_io_buf_bytes
                    .is_some_and(|b| !(262_144..=MAX_IO_BUF).contains(&b))
                {
                    return Err(RequestInvalid("max_io_buf_bytes"));
                }
                if let Some(c) = &a.credential {
                    c.validate()?;
                }
                Ok(())
            }
            Self::VolumeCreate(c) => {
                name_ok(&c.name)?;
                if !valid_path(&c.dir) {
                    return Err(RequestInvalid("dir"));
                }
                if c.size_bytes == 0 || !c.size_bytes.is_multiple_of(4096) {
                    return Err(RequestInvalid("size"));
                }
                if !c.chunk_size.is_power_of_two()
                    || !(16 * 1024..=1024 * 1024).contains(&c.chunk_size)
                {
                    return Err(RequestInvalid("chunk_size"));
                }
                if !matches!(c.id_len, 0 | 16 | 32) {
                    return Err(RequestInvalid("id_len"));
                }
                if c.map_fanout.is_some_and(|f| f != 256 && f != 512) {
                    return Err(RequestInvalid("map_fanout"));
                }
                if c.store_max_percent
                    .is_some_and(|p| p != 0 && !(100..=10_000).contains(&p))
                {
                    return Err(RequestInvalid("store_max_percent"));
                }
                if let Compress::Zstd { level } = c.compress {
                    if !(-7..=22).contains(&level) {
                        return Err(RequestInvalid("compress level"));
                    }
                }
                if c.key_file.as_deref().is_some_and(|p| !valid_path(p)) {
                    return Err(RequestInvalid("key_file"));
                }
                if c.mode == VolumeMode::Plain && (c.key_file.is_some() || c.passphrase.is_some()) {
                    return Err(RequestInvalid("plain volumes have no key material"));
                }
                Ok(())
            }
        }
    }
}

impl Credential {
    pub(super) fn validate(&self) -> Result<(), RequestInvalid> {
        if self.key_file.as_deref().is_some_and(|p| !valid_path(p)) {
            return Err(RequestInvalid("key_file"));
        }
        let key_material = self.passphrase.is_some() || self.key_file.is_some();
        if key_material && self.mode == Some(VolumeMode::Plain) {
            return Err(RequestInvalid("plain volumes take no key material"));
        }
        if let Some(f) = &self.fingerprint {
            let ok = f.len() == 32 && f.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !ok {
                return Err(RequestInvalid("fingerprint"));
            }
        }
        Ok(())
    }
}

/// Error codes. The CLI maps them to exit codes (M13a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The volume or device is in use (exit 3).
    Busy,
    /// No such volume (exit 4).
    NotFound,
    /// A credential or pin does not match the volume's mode (exit 6).
    Downgrade,
    /// The unlock key does not match the volume (exit 6).
    WrongKmk,
    /// R4: the tip is below this host's rollback floor (exit 6).
    Rollback,
    /// R4: the chain from the tip does not pass through the commit the floor
    /// recorded (exit 6).
    Fork,
    /// R4: the chain from the tip back to the floor cannot be walked (commits
    /// missing); an operator override attaches anyway (exit 6).
    ForkUnverifiable,
    /// Journal damage found and the attach asked to refuse: run `fsck` (exit 7).
    JournalDamage,
    /// No space (exit 5).
    NoSpace,
    /// The request is invalid (exit 2).
    Invalid,
    /// A host I/O error (exit 1).
    Io,
    /// The request is well formed but this release does not do it; the
    /// message says what to do instead (exit 2).
    Unsupported,
    /// A bucket call kept failing transiently past its bound (exit 8).
    BucketUnreachable,
    /// A live lease of another host holds the bucket (exit 9).
    LeaseHeld,
    /// Another owner's lease expired without being released, so waiting does
    /// not help (exit 13).
    LeaseUnreleased,
    /// Rollback evidence in the lease: its epoch is below the chain tip's
    /// (exit 6).
    LeaseStale,
    /// The chain tip's epoch is below the epoch pinned on this host; never
    /// waived (exit 6).
    EpochBelowPin,
    /// The volume's CONFIG names a backend `lunixd.toml` does not configure
    /// (exit 2).
    BackendNotConfigured,
    /// The bucket's `Date` differs from this host's clock by more than the
    /// allowance (exit 2).
    ClockSkew,
    /// A bug or an unclassified failure (exit 1).
    Internal,
    /// A long call outlived the daemon's reply bound for it. The call is not
    /// cancelled and not failed: it goes on in the daemon and ends on its own
    /// bounds (`volume_status` shows it); its result, a detach's lease
    /// hand-off included, is not known to the caller (exit 11).
    StillRunning,
    /// A `gc` on a volume whose index is still loading (an import's warm-up):
    /// ask again later (exit 3, as for `busy`).
    IndexLazy,
    /// A code a newer daemon sent that this client does not know (exit 1).
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// The `lunix` process exit code for this error: 3 busy, 4 not found, 5 no
    /// space, 6 downgrade, wrong key, rollback or fork, 7 journal damage, 2
    /// usage, 1 anything else. Bucket codes: `unsupported`, `backend_not_configured`
    /// and `clock_skew` 2, `lease_stale` and `epoch_below_pin` 6,
    /// `bucket_unreachable` 8, `lease_held` 9, `still_running` 11,
    /// `lease_unreleased` 13.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Busy | Self::IndexLazy => 3,
            Self::NotFound => 4,
            Self::NoSpace => 5,
            Self::Downgrade
            | Self::WrongKmk
            | Self::Rollback
            | Self::Fork
            | Self::ForkUnverifiable
            | Self::LeaseStale
            | Self::EpochBelowPin => 6,
            Self::JournalDamage => 7,
            Self::BucketUnreachable => 8,
            Self::LeaseHeld => 9,
            Self::LeaseUnreleased => 13,
            Self::Invalid | Self::Unsupported | Self::BackendNotConfigured | Self::ClockSkew => 2,
            Self::StillRunning => 11,
            Self::Io | Self::Internal | Self::Unknown => 1,
        }
    }
}

/// Why a `Busy` answer was given, when the daemon knows a reason a client can
/// act on without reading the message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BusyWhy {
    /// An engine of an earlier, abandoned attach round is still in use: the
    /// volume stays locked until nothing else holds it (a retry shortly
    /// finds it free), or until the daemon restarts when the daemon could not
    /// drop it.
    StuckEngine {
        /// The reason, as the daemon states it.
        why: String,
    },
    /// A reason a newer daemon sent that this client does not know.
    #[serde(other)]
    Unknown,
}

/// An error response body. `message` is for people, never contains a secret,
/// and is cut to [`CtlError::MAX_MESSAGE`] characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtlError {
    /// The class.
    pub code: ErrorCode,
    /// A human-readable explanation.
    pub message: String,
    /// The typed reason of a `Busy` answer, when there is one (absent
    /// otherwise, and then not sent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<BusyWhy>,
}

impl CtlError {
    /// Longest message, in characters.
    pub const MAX_MESSAGE: usize = 512;

    /// Builds an error, truncating the message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let message: String = message.into().chars().take(Self::MAX_MESSAGE).collect();
        Self {
            code,
            message,
            busy: None,
        }
    }

    /// A `Busy` answer for a volume an abandoned attach round left locked: the
    /// reason is the typed variant, and the message states it.
    pub fn stuck_engine(why: impl Into<String>) -> Self {
        let why: String = why.into();
        let mut e = Self::new(ErrorCode::Busy, why.clone());
        e.busy = Some(BusyWhy::StuckEngine { why });
        e
    }
}

/// A response on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseFrame {
    /// Protocol version.
    pub v: u32,
    /// The request's id (0 when the request could not be parsed).
    pub id: u64,
    /// `ok` or `err` beside `v` and `id`.
    #[serde(flatten)]
    pub result: Outcome,
}

impl ResponseFrame {
    /// A success frame at the current version.
    pub fn ok(id: u64, body: Response) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            result: Outcome::Ok(body),
        }
    }

    /// An error frame at the current version.
    pub fn err(id: u64, error: CtlError) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            result: Outcome::Err(error),
        }
    }
}

/// Success or failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The call worked.
    Ok(Response),
    /// The call failed.
    Err(CtlError),
}

/// Success bodies, tagged by `"type"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// Answer to `ping`.
    Pong {
        /// The protocol version.
        version: u32,
        /// The daemon's build version.
        daemon: String,
    },
    /// Answer to `volume_create`.
    VolumeCreated(VolumeCreated),
    /// Answer to `volume_list`.
    VolumeList {
        /// All volumes in the registry.
        volumes: Vec<VolumeSummary>,
    },
    /// Answer to `volume_status`.
    VolumeStatus(Box<VolumeStatusBody>),
    /// Answer to `attach`.
    Attached(Attached),
    /// Answer to `detach`.
    Detached {
        /// How it ended on the bucket side; absent for a local volume.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<DetachBody>,
    },
    /// Answer to `resize`.
    Resized {
        /// The size now.
        size_bytes: u64,
    },
    /// Answer to `space`.
    Space(SpaceBody),
    /// Answer to `quiesce_all`.
    Quiesced {
        /// Devices quiesced.
        devices: u32,
    },
    /// Answer to `gc`.
    Gc(GcPassSummary),
    /// Answer to `gc_status`.
    GcStatus(Box<GcStatusSnapshot>),
    /// Answer to `gc_bucket_compare`.
    GcBucketCompare(BucketCompare),
    /// Answer to `backend_add`.
    BackendAdded(BackendAdded),
    /// Answer to `backend_list`.
    BackendList {
        /// The backends of the newest CONFIG.
        backends: Vec<BackendRow>,
    },
    /// Answer to `volume_import`.
    VolumeImported(VolumeImported),
    /// Answer to `mode`.
    Mode {
        /// The mode now configured.
        mode: ModeKind,
        /// When it takes effect.
        applied: ModeApplied,
    },
}

/// `volume_created`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeCreated {
    /// The name.
    pub name: String,
    /// The uuid, hyphenated.
    pub uuid: String,
    /// The volume directory.
    pub dir: String,
    /// The mode created.
    pub mode: VolumeMode,
    /// The key file the daemon generated, for the default integrity volume.
    #[serde(default)]
    pub key_file: Option<String>,
}

/// One row of `volume_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSummary {
    /// The name.
    pub name: String,
    /// The uuid, hyphenated.
    pub uuid: String,
    /// The volume directory.
    pub dir: String,
    /// Size in bytes; 0 when unknown (a detached encrypted volume's size is
    /// sealed in its commits).
    pub size_bytes: u64,
    /// The mode.
    pub mode: VolumeMode,
    /// The device path when attached.
    #[serde(default)]
    pub device: Option<String>,
}

/// Where a volume is in its life.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    /// Not attached.
    Detached,
    /// Serving I/O.
    Attached,
    /// Recovering after a daemon restart.
    Recovering,
    /// Read-only after a fatal host I/O error.
    ReadOnly,
    /// An attach with a backend is in progress.
    Attaching {
        /// The step it is at.
        step: String,
        /// Milliseconds it has waited (for a lease or a dead bucket).
        waited_ms: u64,
    },
    /// A detach is publishing and stopping.
    Detaching,
    /// A `backend_add` is running.
    Adding {
        /// The step it is at.
        step: String,
    },
    /// A `volume_import` is running.
    Importing {
        /// The step it is at.
        step: String,
    },
}

/// The ledger as the socket reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SpaceFigures {
    /// Bytes charged against the limit.
    pub used: u64,
    /// The limit.
    pub limit: u64,
    /// Free bytes on the host file system.
    pub fs_free: u64,
    /// Journal bytes reserved.
    pub journal: u64,
    /// Segment bytes.
    pub segments: u64,
    /// Cache bytes.
    pub cache: u64,
    /// Map pack bytes.
    pub map: u64,
    /// Index run bytes.
    pub index: u64,
    /// Commit bytes.
    pub commits: u64,
    /// Headroom held.
    pub headroom_held: u64,
    /// Requests parked for space.
    pub waiters: u64,
}

impl From<&SpaceSnapshot> for SpaceFigures {
    fn from(s: &SpaceSnapshot) -> Self {
        use crate::space::SpaceKind as K;
        let k = |kind: K| s.by_kind[kind.index()];
        Self {
            used: s.used(),
            limit: s.limit,
            fs_free: s.fs_free,
            journal: k(K::JournalReserved),
            segments: k(K::Segments),
            cache: k(K::Cache),
            map: k(K::Map),
            index: k(K::Index),
            commits: k(K::Commits),
            headroom_held: k(K::Headroom),
            waiters: s.waiters,
        }
    }
}

/// What the collector is getting (ADR-32): the engine's pressure from the
/// gate's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GcPressure {
    /// The configured budget, rate and grace.
    #[default]
    Normal,
    /// Writes are paced: more budget, rate and the floor grace.
    Raised,
    /// Writes wait or fail for space: as raised, the rate uncapped.
    Urgent,
}

/// The write throttle as `volume_status` reports it (ADR-32; the research
/// note section 7). The counters start at the attach.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ThrottleStatus {
    /// `open`, `slowdown`, `stop` or `full`.
    pub state: crate::space::ThrottleState,
    /// Milliseconds of the gate's clock when the state was entered.
    pub state_since_ms: u64,
    /// Milliseconds since the state was entered.
    pub state_for_ms: u64,
    /// `limit - used`, bytes.
    pub headroom: u64,
    /// The soft mark (pacing starts below this headroom); 0 with the band off.
    pub soft: u64,
    /// The latch's resume mark.
    pub resume: u64,
    /// The limit.
    pub limit: u64,
    /// The bucket's rate now, bytes per second; absent when open.
    #[serde(default)]
    pub rate: Option<u64>,
    /// Requests waiting for tokens.
    pub paced_waiters: u64,
    /// Requests waiting for space.
    pub space_waiters: u64,
    /// Writes that waited in the gate and were admitted.
    pub delayed_writes: u64,
    /// Their summed wait, milliseconds.
    pub delayed_ms: u64,
    /// The longest wait of one request, milliseconds.
    pub delay_max_ms: u64,
    /// Requests admitted by the delay cap.
    pub delay_capped: u64,
    /// FUA writes admitted at once inside the band.
    pub bypassed_fua: u64,
    /// Discards and write-zeroes admitted from the reserved region.
    pub holes_admitted: u64,
    /// Requests failed for space.
    pub enospc: u64,
    /// Times the gate entered `stop`.
    pub stops: u64,
    /// Times the volume latched full.
    pub fulls: u64,
    /// Milliseconds spent outside `open`.
    pub throttled_ms: u64,
    /// Bytes admitted per second, a 10 s average (not a control input).
    pub ingest_rate: u64,
    /// Bytes of store freed per second, a 10 s average (not a control input).
    pub reclaim_rate: u64,
    /// What the collector is getting.
    pub gc_pressure: GcPressure,
    /// Store bytes over the live bytes of the last mark; absent before the
    /// first mark.
    #[serde(default)]
    pub amplification: Option<f64>,
}

impl ThrottleStatus {
    /// From the gate's snapshot at `now_ms` (its clock), plus what only the
    /// engine and the collector know.
    pub fn from_snapshot(
        s: &SpaceSnapshot,
        now_ms: u64,
        gc_pressure: GcPressure,
        holes_admitted: u64,
        live_bytes: u64,
    ) -> Self {
        let t = &s.throttle;
        let amplification = (live_bytes > 0).then(|| s.used() as f64 / live_bytes as f64);
        Self {
            state: t.state,
            state_since_ms: t.state_since_ms,
            state_for_ms: now_ms.saturating_sub(t.state_since_ms),
            headroom: t.headroom,
            soft: t.soft,
            resume: t.resume,
            limit: s.limit,
            rate: t.rate,
            paced_waiters: t.paced_waiters,
            space_waiters: t.space_waiters,
            delayed_writes: t.delayed_writes,
            delayed_ms: t.delayed_ms,
            delay_max_ms: t.delay_max_ms,
            delay_capped: t.delay_capped,
            bypassed_fua: t.bypassed_fua,
            holes_admitted,
            enospc: t.enospc,
            stops: t.stops,
            fulls: t.fulls,
            throttled_ms: t.throttled_ms,
            ingest_rate: t.ingest_rate,
            reclaim_rate: t.reclaim_rate,
            gc_pressure,
            amplification,
        }
    }
}

/// `space` response: the policy and the figures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpaceBody {
    /// The policy now in force.
    pub settings: SpaceSettings,
    /// The ledger.
    pub figures: SpaceFigures,
}

/// `attached`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attached {
    /// `/dev/lunix/<name>`.
    pub device: String,
    /// The ublk device id.
    pub dev_id: u32,
    /// Queues in use.
    pub queues: u16,
    /// Queue depth.
    pub depth: u16,
    /// True when an existing device was recovered instead of added.
    pub recovered: bool,
    /// No rollback floor existed on this host: a rollback of history before
    /// this attach cannot be detected (ADR-31). The floor is recorded now.
    pub first_attach: bool,
    /// The lease epoch held; absent for a local volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<u64>,
    /// How the attach reconciled local state with the bucket; absent for a
    /// local volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case: Option<AttachCase>,
    /// Bytes the reconcile set aside.
    #[serde(default)]
    pub set_aside_bytes: u64,
    /// Reconcile rounds the attach took.
    #[serde(default)]
    pub rounds: u32,
}

/// The rollback floor of `state/pins` (ADR-31) as the socket reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackFloorView {
    /// The highest verified tip this host recorded.
    pub max_commit_seq: u64,
    /// BLAKE3-256 of that commit's stored bytes, 64 lowercase hex digits.
    pub tip_hash: String,
}

/// Buckets of [`WritePathStatus::write_latency_log2_us`].
pub const WRITE_LATENCY_BUCKETS: usize = 32;

/// The write path's counters in `volume_status` (ADR-33, milestone jstall).
/// All start at the attach; they are read without the coordinator's mutex, so
/// they answer while a commit runs. All 0 (the lists empty) when the volume
/// is not attached.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WritePathStatus {
    /// Writes waiting now because the journal ring has no free file: the ones
    /// that were refused a ring slot (at most one per queue, the front of its
    /// FIFO, plus a small write that overtook).
    pub ring_waiters: u64,
    /// Every write parked now in a queue that is waiting for the ring: the
    /// waiters and the writes (and holes) queued behind them.
    pub ring_parked_writes: u64,
    /// The longest any write has waited for the ring since the attach, from
    /// the ring's first refusal to its admission or failure (the time in the
    /// space gate before it is not in it; one still waiting included, as of
    /// the last time it was judged), milliseconds.
    pub ring_wait_max_since_attach_ms: u64,
    /// The same over the last 60 s (five-second steps).
    pub ring_wait_max_60s_ms: u64,
    /// Ring files freed so far, by lane number.
    pub freed_files_by_lane: Vec<u64>,
    /// Writes by arrival-to-acknowledgement time inside the daemon: bucket
    /// `b` counts the writes that took `2^(b-1) <= t < 2^b` microseconds
    /// (bucket 0: under 1 us; the last bucket takes everything longer).
    /// [`WRITE_LATENCY_BUCKETS`] entries.
    pub write_latency_log2_us: Vec<u64>,
    /// The rate the gate paces the admission of writes to now because the ring
    /// is nearly full, bytes per second (0: no pace applied, also with the
    /// band off).
    pub ring_pace_rate: u64,
    /// Writes the ring pace delayed in the gate (the space throttle's own
    /// figures are in `throttle`), their summed wait, the longest wait, those
    /// admitted by the delay cap and the FUA writes let through.
    pub ring_paced_writes: u64,
    pub ring_paced_ms: u64,
    pub ring_pace_max_ms: u64,
    pub ring_pace_capped: u64,
    pub ring_pace_bypassed_fua: u64,
    /// The store factor `A_hat` the gate holds, thousandths of a store byte
    /// per journal byte (P1').
    pub store_factor_milli: u64,
    /// `A_hat` with the margin, the factor the curve reads, thousandths.
    pub store_factor_biased_milli: u64,
    /// The journal bytes reserved and not yet in a cut (`J`).
    pub store_journal_uncut: u64,
    /// The projected headroom `headroom - (A_biased - 1) * J`, bytes.
    pub store_h_proj: u64,
    /// The store pace applies although the raw headroom is at or above the
    /// soft mark.
    pub store_paced_above_soft: bool,
    /// Time it applied above the soft mark, milliseconds.
    pub store_above_soft_ms: u64,
    /// Writes admitted after a wait while the raw headroom was at or above
    /// the soft mark, and their summed wait, milliseconds.
    pub store_delayed_writes: u64,
    pub store_delayed_ms: u64,
    /// `A_hat` as it stood when the last cut began, thousandths (0: no cut
    /// yet). Against `store_real_milli` it is the estimator's error.
    pub store_pred_milli: u64,
    /// The last cut's measured store bytes per journal byte, thousandths.
    pub store_real_milli: u64,
    /// Bytes of the resident journal window now (what the journal keeps in
    /// memory of what it wrote until the ring file is reclaimed).
    pub window_resident_bytes: u64,
    /// Journal reads served from the window.
    pub window_hits: u64,
    /// Journal reads that were not (served from the file).
    pub window_misses: u64,
    /// The journal bytes of the last cut.
    pub last_cut_bytes: u64,
    /// How long the last cut took, C1 to C9, milliseconds.
    pub last_cut_ms: u64,
    /// Cuts that drained journal bytes, since the attach (a forced FULL or a
    /// cut that only applies GC moves drains none and is not counted): with
    /// the two sums below, the cut time per journal byte exactly, not
    /// sampled.
    pub cuts: u64,
    /// The journal bytes of those cuts, summed.
    pub cut_bytes_sum: u64,
    /// Their durations, C1 to C9, summed, microseconds.
    pub cut_us_sum: u64,
    /// The time the map transactions of all cuts took, nanoseconds, and the
    /// chunks of all cuts (`map_ns` per chunk is their quotient; the cut
    /// counters above fit the cost per journal byte with the map separated).
    pub cut_map_ns_sum: u64,
    /// See `cut_map_ns_sum`.
    pub cut_chunks_sum: u64,
    /// Segment seals run since the attach (ADR-33 T8: they run beside the
    /// packer, up to a bound).
    pub seals: u64,
    /// The most seals in flight at once in one cut since the attach.
    pub seal_in_flight_max: u64,
    /// Summed duration of the seals, milliseconds. Above `seal_wait_ms` by
    /// what the overlap with packing saved.
    pub seal_busy_ms: u64,
    /// Time cuts waited at the end of packing for seals still running,
    /// milliseconds.
    pub seal_wait_ms: u64,
    /// Time packers waited for a free seal slot, milliseconds.
    pub seal_stall_ms: u64,
}

/// `volume_status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VolumeStatusBody {
    /// The name.
    pub name: String,
    /// The uuid, hyphenated.
    pub uuid: String,
    /// State.
    pub state: VolumeState,
    /// Size in bytes; 0 when unknown (a detached encrypted volume's size is
    /// sealed in its commits).
    pub size_bytes: u64,
    /// Chunk size.
    pub chunk_size: u32,
    /// The mode.
    pub mode: VolumeMode,
    /// The device path when attached.
    #[serde(default)]
    pub device: Option<String>,
    /// Counters.
    pub stats: EngineStats,
    /// The ledger.
    pub space: SpaceFigures,
    /// The write throttle (ADR-32).
    pub throttle: ThrottleStatus,
    /// Journal bytes in use.
    pub journal_used: u64,
    /// Journal capacity.
    pub journal_capacity: u64,
    /// Journal marks written since the attach: the journal's own witnesses
    /// of the flushed watermark (ADR-4, on-disk-formats §5.3).
    pub journal_marks_written: u64,
    /// Watermarks the full mark ring could not take a mark for since the
    /// attach (until a cut frees a mark file).
    pub journal_marks_skipped: u64,
    /// The write path's counters (ADR-33): the ring waits, the resident
    /// journal window and the last cut.
    pub write_path: WritePathStatus,
    /// Bytes this volume holds locked (DESIGN §3, W7): its queues' I/O
    /// buffers and thread stacks and its journal's buffers and flush thread
    /// stack. 0 when detached.
    pub locked_bytes: u64,
    /// The tip's `commit_seq`.
    pub last_commit_seq: u64,
    /// The tip's `created_at`, milliseconds since the epoch.
    #[serde(default)]
    pub last_commit_ms: Option<u64>,
    /// Logical bytes over stored bytes of unique chunks (finite) or absent.
    #[serde(default)]
    pub dedup_ratio: Option<f64>,
    /// Chunk bytes over stored bytes (finite) or absent.
    #[serde(default)]
    pub compression_ratio: Option<f64>,
    /// The rollback floor this host recorded, attached or not; absent when
    /// none was ever recorded.
    #[serde(default)]
    pub rollback_floor: Option<RollbackFloorView>,
    /// The bucket side of a volume with a backend; absent (and omitted on the
    /// wire) for a local volume, and in an answer of an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<BackendStatus>,
}
