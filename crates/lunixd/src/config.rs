//! The daemon's configuration (`/etc/lunix/lunixd.toml`, plan M12a step 1).
//!
//! The file is a flat list of `key = value` lines (a strict subset of TOML:
//! strings in double quotes, integers, `true`/`false`, `#` comments; no
//! tables). The workspace has no TOML crate, and a flat file is all the
//! daemon needs; an unknown key, a section header or a malformed value is an
//! error, never ignored.
//!
//! | key | default | meaning |
//! |---|---|---|
//! | `state_dir` | `/var/lib/lunix` | the registry `volumes.json` and the audit log |
//! | `socket` | `/run/lunix/ctl.sock` | the control socket (mode 0600, root) |
//! | `socket_group` | none | a gid (number or `/etc/group` name): mode 0660 with that group |
//! | `metrics` | none | metrics address; deferred in phase 1 (logged and ignored) |
//! | `log_level` | `info` | `error`, `warn`, `info`, `debug`, `trace` |
//! | `device` | `ublk` | `ublk`, or `none` for tests without root (no block device) |
//! | `on_journal_damage` | `wipe` | `wipe` or `refuse` (DESIGN §4.4 step 7) |
//! | `harden` | `true` | `mlockall`, no core dumps, I/O flusher, own mount namespace |
//! | `queues` | `min(8, cpus / 4)` | queues of a new device when the attach names none |
//! | `cpus` | none | default CPU list of the queue threads |
//! | `call_timeout_ms` | 600000 | per-call timeout of the control server |
//! | `quiesce_timeout_ms` | 45000 | `QUIESCE_DEV` wait per device |
//! | `detach_busy_retry_ms` | 3000 | how long a detach retries `TRY_STOP_DEV` (udev's probe) |
//! | `journal_max` | `volume.json` default | `journal_max` of new volumes |
//! | `destage_workers` | the pool's default, `max(2, cpus / 2)` | destage pool worker threads per attached volume; 1 ..= 64 |
//! | `journal_resident_max` | the volume's `journal_max` | cap on the resident journal window per attached volume (ADR-33): the bytes the journal keeps in memory of what it wrote until the ring file is reclaimed; plaintext, not locked memory; at least 2097152, a larger value than the volume's `journal_max` counts as `journal_max` |
//! | `cut_target_ms` | 1000 | the longest a commit's cut should take (ADR-33): the coordinator cuts at most this long at the drain rate of its last cuts, in journal bytes, never less than one ring file of journal bytes and than what frees a ring file of the fullest lane, never more than half the ring; 10 ..= 60000 |
//! | `commit_interval_ms` | `volume.json` default | commit interval `T` of new volumes |
//! | `argon2_m_kib`, `argon2_t` | 65536, 3 | Argon2id cost of new passphrase slots |
//! | `dev_dir` | `/dev/lunix` | where the `<name>` symlinks go |
//! | `volume_roots` | none | comma-separated directories to scan when the registry is rebuilt |
//! | `max_locked_buffers` | 4 GiB | cap on queues × depth × `max_io_buf_bytes` of one attach |
//! | `idle_trim_ms` | 10000 | once every volume has been idle this long, empty the read caches and trim the heap (0: never) |
//! | `conn_idle_timeout_ms` | 60000 | close a control connection idle this long |
//! | `full_timeout_ms` | 60000 | the wait at the limit of a volume whose `space.full_timeout_ms` is null (ADR-32); 1000 ..= 3600000, a warning above 100000 (the kernel's hung-task threshold is 120 s) |
//! | `store_max_percent` | 200 | `space.cache_max_percent` of new volumes (ADR-32 M2, FREEZE F2); 0 writes no cap, else 100 ..= 10000 |
//! | `throttle` | `true` | the paced admission band below the limit (ADR-32 T3); `false` turns it off, the bounded stop and the latch stay |
//! | `throttle_soft_percent` | 15 | the soft mark, percent of a volume's limit; 1 ..= 50 |
//! | `throttle_soft_min_bytes` | 1073741824 | lower clamp of the soft mark (it stays at most half the limit); at least 67108864 |
//! | `throttle_soft_max_bytes` | 68719476736 | upper clamp of the soft mark; at least `throttle_soft_min_bytes` |
//! | `throttle_min_rate` | 4194304 | `r_min`: the slowest admission rate inside the band, bytes per second per volume; at least 65536 |
//! | `throttle_max_delay_ms` | 10000 | the longest one request is delayed by pacing; 10 ..= `full_timeout_ms` |
//! | `throttle_pace_store_bytes` | `false` | P1': pace the band in store bytes. The engine measures, per cut, the store bytes (segments, map packs, commit) each journal byte became (`A_hat`, 1 to 16, 2.0 before the first cut); the pace is then the curve at the projected headroom `headroom - (A_hat - 1) * J` (`J`: journal bytes not yet cut, the cut in flight left out) divided by `A_hat`, never below `throttle_min_rate`, through the same bucket and delay cap. It applies whenever the projected headroom is below the soft mark, so it starts above the raw soft mark too; the throttle state (`open` there), the pressure level and the soft mark stay on the raw headroom. `delay_capped` can rise on large-block loads (the floor is reached early). `false`: the plain curve, unchanged and without extra work; nothing is sent to the gate |
//! | `throttle_pace_store_margin_percent` | 115 | the bias on `A_hat` when `throttle_pace_store_bytes` is on: the curve reads `A_hat` times this percent (too low an `A_hat` costs far more than too high a one); 100 ..= 300. The status (`write_path.store_*`, `throttle.rate`) reports both and, above the soft mark, `store_paced_above_soft`, `store_above_soft_ms` and `store_delayed_*` |
//! | `gc_fast_recheck` | `true` (since 2026-11-27; `false` turns it off) | recheck-only GC passes while writes are paced or held: once the grace of a condemned object has ended, a pass marks, condemns and deletes without compaction, instead of waiting for the regular pass; regular passes (compaction) keep their schedule |
//! | `gc_fast_recheck_delay_ms` | 1000 | with `gc_fast_recheck`: the delay after the end of the previous pass and after a grace end; 100 ..= 10000 |
//! | `gc_condemn_on_cut` | `on` (since 2026-11-28) | `on`, `shadow` or `off`. `shadow`: the engine keeps a memory-only count of the map entries per segment (fed by the map transactions of every cut), compares it with every mark and records what it would offer for condemnation next to what the marks condemn (`lunix gc --status`: `refs`); nothing is condemned, listed or deleted because of it. `on`: as `shadow`, and a segment the table finds dead (no entry since a cut, and the retained FULLs have rolled past it) is offered to the collector at the first step that finds it between passes; the collector lists, flags and starts the grace of what its own rules accept (never while a pin exists), and the recheck mark that began after the grace ended is still the only judge of a delete. `off`: no table, no extra work (the default until 2026-11-28) |
//! | `gc_pressure_grace_ms` | 2000 | `0` (off) or `2000` ..= `10000` (on by default, ADR-32 amendment of 2026-11-27): while writes are paced or held (and for 5 s after the gate opens), the grace of a condemned **segment** is this many milliseconds, counted from its own flag, instead of the floor (10 s plus twice `read_timeout`, 30 s by default). Map packs, index runs and commit objects keep the floor, as does every delete while writes are not slowed. A segment that was condemned before the pressure began is covered at once if its flag is old enough; a restart starts every grace again. The recheck mark that began after the grace ended is still the only judge of a delete. Without `gc_fast_recheck` the effective delay is still `busy_interval` or three marks, so the two are on together by default (the daemon logs a warning at attach if fast recheck is turned off by hand) |
//! | `gc_resolve_batch` | 16384 | ids per index lookup slice of the GC mark (`get_many` over contiguous sorted ids; about 180 bytes per id of working set); 0 asks the index per entry in leaf order (the oracle path) |
//! | `gc_mark_mem_mb` | 1024 | MiB the entry buffers of all marks of the process may hold (56 bytes per map entry, 72 more for an entry whose index copy is elsewhere, plus a small first block per segment); the bound is divided by the marks that exist, and a mark over its share resolves what it holds and goes on, so a 70 M entry mark (4 GiB unbounded) takes a few passes over the index more; at least 16, `unbounded` is the explicit no-bound setting |
//! | `gc_index_cross_check` | `false` | compare every batched index answer with `get` for the same id and fail the mark on a difference (`index_mismatch` in `lunix gc --status`); costs one `get` per id of the batch; for measurement runs and tests |
//! | `gc_pressure_rate_factor` | 4 | the compaction rate's multiple while writes are slowed (the budget is always 4 times, the grace the floor); 1 ..= 64 |
//! | `s3_threads` | 4 | worker threads of the bucket runtime (`lunixd-s3`), built at the first backend use; 1 ..= 64 |
//! | `gc_remote_grace_ms` | 240000 | backend volumes: the one grace of the tier's delete marks and of the remote half of GC (an object that may be in the bucket waits `max(gc_grace, this)`); at least 72000 (the data client's PUT of a 32 MiB object plus the default clock-skew allowance; an attach refuses a grace below the floor of the client it built) |
//! | `gc_remote_scan_ms` | 604800000 | backend volumes: the longest age of the last full bucket scan before the driver scans again; above 0 |
//! | `gc_remote_get_rate` | `"gc_rate"` | backend volumes: the bytes per second compaction may GET from the bucket; `"gc_rate"` follows the volume's `gc_rate`, an integer above 0 is explicit |
//! | `detach_publish_timeout_ms` | 120000 | the bound of a detach's publish drain (M16) |
//! | `detach_drain_probe_ms` | 5000 | how often a detach with stalled writes probes the device until it is gone |
//! | `detach_cut_bound_ms` | 30000 | the bound of a detach's final cut |
//! | `remote_stop_bound_ms` | 40000 | the bound of the remote half's stop before a release (one DELETE call caps at 30 s) |
//! | `remote_stop_join_ms` | 5000 | the bound of each join while the remote half stops |
//! | `quiesce_publish_ms` | 5000 | best-effort publish drain at a quiesce; 0 turns it off |
//! | `attach_poll_ms` | 2000 | the slice of every wait loop of an attach (SIGTERM waits at most one slice) |
//! | `startup_attach_wait_ms` | 0 | how long the startup recovery of a backend volume waits for the bucket |
//! | `evict_batch_bytes` | 8388608 | slab-entry bytes the evictor drops per maintain step, and beyond what a step was asked for; at least 2 MiB (a pass's forced copy and the plain rewrite stay small against the 64 MiB slab file) |
//! | `evict_segment_batch` | 4 | segments proven (HEAD) and made durable together by one eviction pass; 1 ..= 64 |
//! | `evict_trickle_ms` | 1000 | how long the evictor's background trickle sleeps after a tick |
//! | `evict_guard_margin_ms` | 30000 | the lease time the evictor's guard requires before it frees a local copy: it covers one batch of HEADs between the bucket proof and the unlink. Keep it below `lease.ttl_ms` of the volumes, or they never evict |
//! | `timeouts.engine_ms` | derived | the engine's final-commit watchdog of a device. Unset: 120000 for a local volume, and the detach bound (below) for a backend volume. An explicit value below that bound is refused at load, whatever the volumes |
//! | `backend.<id>.endpoint` | none | endpoint URL of a non-AWS provider (`http://` needs `allow_http`) |
//! | `backend.<id>.region` | none | region; unset leaves it to the AWS chain |
//! | `backend.<id>.path_style` | `false` | path-style addressing |
//! | `backend.<id>.allow_http` | `false` | allow a plain `http://` endpoint (loopback MinIO) |
//! | `backend.<id>.env_prefix` | `LUNIX_S3_<ID>` | the environment-variable prefix of the backend's credentials: `<prefix>_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY`, `_SESSION_TOKEN`. `<ID>` is the id upper-cased, every other character `_`. Two backends may not share a prefix |
//! | `backend.<id>.profile` | none | the name of a profile of the shared credentials file whose static keys are used when the environment has none |
//! | `backend.<id>.chain` | `false` | `true` lets the AWS credential chain (its environment, files and instance role) sign when neither the environment nor a profile gives keys. Unset or `false`, a backend with no keys is refused at open, never silently left to the chain; a profile that cannot give keys is always an error |
//!
//! The detach bound is `remote_stop_bound_ms + detach_cut_bound_ms +
//! detach_publish_timeout_ms + 4 * remote_stop_join_ms` (the four joins of the
//! stop's last phase) plus the 10 s release cap and a 30 s margin (250 s with
//! the defaults). With a backend configured, `quiesce_timeout_ms` must exceed
//! `quiesce_publish_ms + 4 * remote_stop_join_ms` plus a 5 s reserve for the
//! local final commit, one more `remote_stop_join_ms` of headroom for the
//! remote stop and a 2 s slack for the time between the stages (37 s with the
//! defaults); what is left is the budget of the remote stop. The same check
//! runs again at every backend attach. A unit's `TimeoutStopSec` must exceed
//! `quiesce_timeout_ms` times the number of volumes (the daemon warns at start
//! and as volumes are added). The credentials themselves are never keys of
//! this file.
//!
//! The band's middle rate `r_mid` is `max(gc_rate, 16 MiB/s)` of each volume
//! (`volume.json`), not a daemon key. The per-volume policy keys
//! (`space.cache_max`, `on_full`, `full_timeout_ms`, `gc_rate`) stay in
//! `volume.json`; see `docs/reference/gc.md` and DESIGN section 2.
use std::path::{Path, PathBuf};
use std::time::Duration;

use lunix_engine::{CondemnOnCut, OnJournalDamage};

/// Smallest `journal_resident_max`: two maximal journal batches.
pub const MIN_RESIDENT_MAX: u64 = 2 << 20;

/// The range of `cut_target_ms`, milliseconds.
pub const MIN_CUT_TARGET_MS: u64 = 10;
/// See [`MIN_CUT_TARGET_MS`].
pub const MAX_CUT_TARGET_MS: u64 = 60_000;

/// The longest one lease release call takes (the lease backend's call cap).
pub const RELEASE_CAP: Duration = Duration::from_secs(10);
/// The bounded joins of the stop's last phase (the retired half, the
/// publisher, the renewer and the tier), each up to `remote_stop_join_ms`.
pub const POST_JOINS: u32 = 4;
/// What a quiesce reserves for the engine's local final commit, which has no
/// bound of its own (disk work; the engine watchdog is the backstop).
pub const QUIESCE_COMMIT: Duration = Duration::from_secs(5);
/// What a quiesce keeps back from `quiesce_timeout_ms` for the time between
/// its stages (thread starts, lock waits, logging): the stages' bounds sum to
/// at most the timeout less this, so a stop that kept every bound still ends
/// before the watchdog.
pub const QUIESCE_SLACK: Duration = Duration::from_secs(2);
/// Slack added to the detach bound for the engine-quiesce watchdog.
pub const DETACH_MARGIN: Duration = Duration::from_secs(30);

/// Most bucket runtime threads the config accepts.
pub const MAX_S3_THREADS: u64 = 64;

/// Default config path.
pub const DEFAULT_CONFIG: &str = "/etc/lunix/lunixd.toml";

/// How devices are put in front of an engine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeviceKind {
    /// A real ublk device (root, `ublk_drv`).
    Ublk,
    /// No block device: the engine runs, lanes open, nothing serves I/O.
    /// For the control-plane tests that run without root.
    None,
}

/// One `backend.<id>.*` block of the file: how to reach a bucket, never the
/// credentials (those come from the environment, see `bucket::creds`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendConf {
    /// `backend.<id>.endpoint`.
    pub endpoint: Option<String>,
    /// `backend.<id>.region`.
    pub region: Option<String>,
    /// `backend.<id>.path_style`.
    pub path_style: bool,
    /// `backend.<id>.allow_http`.
    pub allow_http: bool,
    /// `backend.<id>.env_prefix`; `None` is `LUNIX_S3_<ID>`.
    pub env_prefix: Option<String>,
    /// `backend.<id>.profile`.
    pub profile: Option<String>,
    /// `backend.<id>.chain`: the AWS credential chain may sign when the
    /// environment and the profile give no keys.
    pub chain: bool,
}

impl BackendConf {
    /// The environment-variable prefix of backend `id`'s credentials.
    pub fn env_prefix_for(&self, id: &str) -> String {
        match &self.env_prefix {
            Some(p) => p.clone(),
            None => {
                let up: String = id
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() {
                            c.to_ascii_uppercase()
                        } else {
                            '_'
                        }
                    })
                    .collect();
                format!("LUNIX_S3_{up}")
            }
        }
    }
}

/// The bucket-side bounds of the daemon (M16).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Threads of the bucket runtime.
    pub s3_threads: usize,
    /// Publish drain of a detach.
    pub detach_publish_timeout: Duration,
    /// Probe period of a detach with stalled writes.
    pub detach_drain_probe: Duration,
    /// Final cut of a detach.
    pub detach_cut_bound: Duration,
    /// Stop of the remote half before a release.
    pub remote_stop_bound: Duration,
    /// Each join while it stops.
    pub remote_stop_join: Duration,
    /// Best-effort publish drain at a quiesce (zero: off).
    pub quiesce_publish: Duration,
    /// Slice of an attach's wait loops.
    pub attach_poll: Duration,
    /// Startup recovery's wait for the bucket.
    pub startup_attach_wait: Duration,
    /// An explicit `timeouts.engine_ms`.
    pub engine_timeout: Option<Duration>,
    /// `evict_batch_bytes`.
    pub evict_batch_bytes: u64,
    /// `evict_segment_batch`.
    pub evict_segment_batch: usize,
    /// `evict_trickle_ms`.
    pub evict_trickle: Duration,
    /// `evict_guard_margin_ms`.
    pub evict_guard_margin: Duration,
    /// `gc_remote_grace_ms`, `gc_remote_scan_ms`, `gc_remote_get_rate`: the
    /// one set the tier and the half both get.
    pub gc: crate::stack::RemoteGcSettings,
}

/// Smallest `evict_batch_bytes` (review p2-evict S3: a few MiB at least).
pub const EVICT_BATCH_BYTES_MIN: u64 = 2 << 20;
/// Largest `evict_segment_batch`.
pub const EVICT_SEGMENT_BATCH_MAX: u64 = 64;

/// Room for the container header and the footer envelope beyond the counted
/// parts of [`SEGMENT_WORST_BYTES`].
const SEGMENT_SLACK_BYTES: u64 = 4096;

/// The most a sealed segment can hold, from the format's constants: it closes
/// once its extents reach [`lunix_store::SEGMENT_TARGET`], so the last extent
/// (at most `MAX_DATA_ULEN` plus the encrypted overhead) ends over the target;
/// the footer has one entry per extent, and the most extents are the shortest
/// ones ([`lunix_format::segment::MIN_EXTENT_LEN`]).
pub const SEGMENT_WORST_BYTES: u64 = segment_worst_bytes(lunix_store::SEGMENT_TARGET);

/// [`SEGMENT_WORST_BYTES`] for a segment target.
const fn segment_worst_bytes(target: u64) -> u64 {
    let extents_len = target
        + lunix_format::segment::MAX_DATA_ULEN as u64
        + lunix_format::mode::OVH_ENCRYPTED as u64;
    let count = extents_len.div_ceil(lunix_format::segment::MIN_EXTENT_LEN);
    extents_len
        + count * lunix_format::segment::ENTRY_LEN as u64
        + lunix_format::segment::FOOTER_FIXED_LEN as u64
        + lunix_format::segment::TRAILER_LEN as u64
        + SEGMENT_SLACK_BYTES
}

/// The size the grace floor is built on: the client's bound of a
/// [`lunix_s3::UploadBound::Standard`] upload (one constant, so the floor and
/// the bound cannot drift), which [`SEGMENT_WORST_BYTES`] must stay under
/// (checked at compile time); commits are smaller. Index runs and map packs
/// can be larger: the collector waits [`gc_remote_upload_floor`] of each one's
/// size for them.
pub use lunix_s3::MAX_PUT_BYTES;

const _: () = assert!(
    SEGMENT_WORST_BYTES <= MAX_PUT_BYTES,
    "a sealed segment can outgrow the bound the grace floor assumes"
);

/// The least `gc_remote_grace_ms` of a default backend volume: the data client's
/// PUT of [`MAX_PUT_BYTES`] (30 s call cap plus the bytes at the client's 1 MiB/s
/// minimum rate, 32 s) plus the default clock-skew allowance (10 s). An object a
/// PUT of this host may still be putting must have landed or failed before the
/// grace ends, and the lease's clock may differ from the bucket's by the
/// allowance.
pub const GC_REMOTE_GRACE_FLOOR: Duration = Duration::from_secs(72);

/// The least grace for a volume whose lease allows `skew_allowance` between two
/// clocks and whose data client is built with `cfg`: the client's own deadline
/// span for a PUT of [`MAX_PUT_BYTES`] ([`lunix_s3::call_span`]; a multipart
/// upload has one deadline for the whole upload, so the body size is the whole
/// object) plus the allowance. The attach checks the configured grace against
/// it with the config of the client it built (review m16ifix S9, kfix 9, kfix2
/// S2); with the defaults it is [`GC_REMOTE_GRACE_FLOOR`]. Index runs and map
/// packs may be larger: the collector adds [`gc_remote_upload_floor`] per object.
pub fn gc_remote_grace_floor(cfg: &lunix_s3::BackendConfig, skew_allowance: Duration) -> Duration {
    gc_remote_upload_floor(cfg, skew_allowance, MAX_PUT_BYTES)
}

/// The longest an upload of `bytes` through a client of `cfg` may still land,
/// plus the clock allowance: what an object of that size waits at least.
pub fn gc_remote_upload_floor(
    cfg: &lunix_s3::BackendConfig,
    skew_allowance: Duration,
    bytes: u64,
) -> Duration {
    lunix_s3::call_span(cfg, bytes).saturating_add(skew_allowance)
}

/// The one rule of the remote grace: `grace` must reach `floor`. The config
/// load asks it with [`GC_REMOTE_GRACE_FLOOR`] (the defaults), the attach with
/// [`gc_remote_grace_floor`] of the client it built and the volume's lease
/// allowance; both texts come from here (M17 c, so the two cannot drift).
///
/// # Errors
/// The refusal's text, naming `gc_remote_grace_ms`.
pub(crate) fn check_remote_grace(grace: Duration, floor: Duration) -> Result<(), String> {
    if grace < floor {
        return Err(format!(
            "gc_remote_grace_ms ({} ms) is below {} ms, the data client's longest PUT plus the clock-skew allowance",
            grace.as_millis(),
            floor.as_millis()
        ));
    }
    Ok(())
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            s3_threads: 4,
            detach_publish_timeout: Duration::from_millis(120_000),
            detach_drain_probe: Duration::from_millis(5_000),
            detach_cut_bound: Duration::from_millis(30_000),
            remote_stop_bound: Duration::from_millis(40_000),
            remote_stop_join: Duration::from_millis(5_000),
            quiesce_publish: Duration::from_millis(5_000),
            attach_poll: Duration::from_millis(2_000),
            startup_attach_wait: Duration::ZERO,
            engine_timeout: None,
            evict_batch_bytes: 8 << 20,
            evict_segment_batch: 4,
            evict_trickle: Duration::from_millis(1_000),
            evict_guard_margin: Duration::from_millis(30_000),
            gc: crate::stack::RemoteGcSettings::default(),
        }
    }
}

impl RemoteConfig {
    /// What a backend volume's engine quiesce must outlast: the remote stop,
    /// the final cut, the publish drain, the bounded joins of the stop's last
    /// phase (`POST_JOINS` of `remote_stop_join_ms`, review m16h D5), one
    /// release call and a margin.
    ///
    /// # Errors
    /// The sum does not fit a `Duration`.
    pub fn detach_bound(&self) -> Result<Duration, String> {
        let joins = self
            .remote_stop_join
            .checked_mul(POST_JOINS)
            .ok_or_else(|| "the detach bounds do not add up to a duration".to_owned())?;
        [
            self.remote_stop_bound,
            self.detach_cut_bound,
            self.detach_publish_timeout,
            joins,
            RELEASE_CAP,
            DETACH_MARGIN,
        ]
        .into_iter()
        .try_fold(Duration::ZERO, Duration::checked_add)
        .ok_or_else(|| "the detach bounds do not add up to a duration".to_owned())
    }

    /// The engine-quiesce watchdog of a volume: the explicit value, else the
    /// ublk layer's default for a local volume and the detach bound for a
    /// backend volume.
    ///
    /// # Errors
    /// [`Self::detach_bound`] failed.
    pub fn engine_timeout_for(&self, backend: bool) -> Result<Duration, String> {
        match (self.engine_timeout, backend) {
            (Some(t), _) => Ok(t),
            (None, true) => self.detach_bound(),
            (None, false) => Ok(lunix_ublk::config::Timeouts::default().engine),
        }
    }
}

/// A parsed configuration.
#[derive(Clone, Debug)]
pub struct DaemonConfig {
    /// State directory.
    pub state_dir: PathBuf,
    /// Control socket path.
    pub socket: PathBuf,
    /// Group allowed on the socket.
    pub socket_group: Option<u32>,
    /// Metrics address (deferred).
    pub metrics: Option<String>,
    /// Log level.
    pub log_level: tracing::Level,
    /// Device backend.
    pub device: DeviceKind,
    /// Journal damage policy.
    pub on_journal_damage: OnJournalDamage,
    /// Process hardening.
    pub harden: bool,
    /// Default queues.
    pub queues: Option<u16>,
    /// Default queue CPU list.
    pub cpus: Option<String>,
    /// Per-call timeout.
    pub call_timeout: Duration,
    /// Quiesce timeout per device.
    pub quiesce_timeout: Duration,
    /// Bounded retry of a busy detach.
    pub detach_busy_retry: Duration,
    /// `journal_max` of new volumes.
    pub journal_max: Option<u64>,
    /// Cap on the resident journal window of an attached volume (`None`: its
    /// `journal_max`).
    pub journal_resident_max: Option<u64>,
    /// The cut target of the attached volumes (ADR-33).
    pub cut_target: Duration,
    /// Commit interval of new volumes.
    pub commit_interval_ms: Option<u64>,
    /// Argon2id memory of new passphrase slots (KiB).
    pub argon2_m_kib: u32,
    /// Argon2id iterations.
    pub argon2_t: u32,
    /// Symlink directory.
    pub dev_dir: PathBuf,
    /// Directories scanned to rebuild the registry.
    pub volume_roots: Vec<PathBuf>,
    /// Cap on the locked tag buffers of one attach.
    pub max_locked_buffers: u64,
    /// Idle time before the heap is trimmed (`None`: never).
    pub idle_trim: Option<Duration>,
    /// Idle control connections are closed after this.
    pub conn_idle_timeout: Duration,
    /// Destage pool worker threads per attached volume (`None`: the pool's
    /// default, `max(2, cpus / 2)`).
    pub destage_workers: Option<usize>,
    /// The wait at the limit when a volume's `space.full_timeout_ms` is null.
    pub full_timeout: Duration,
    /// `space.cache_max_percent` of new volumes (0: no cap).
    pub store_max_percent: u32,
    /// The paced band (ADR-32); `mid_rate` is set per volume from its
    /// `gc_rate`.
    pub throttle: lunix_space::ThrottleConfig,
    /// The compaction rate's multiple while writes are slowed.
    pub gc_pressure_rate_factor: u64,
    /// Recheck-only GC passes under pressure (`gc_fast_recheck`).
    pub gc_fast_recheck: bool,
    /// The delay of those passes (`gc_fast_recheck_delay_ms`).
    pub gc_fast_recheck_delay: Duration,
    /// The engine's per-segment reference table (`gc_condemn_on_cut`).
    pub gc_condemn_on_cut: CondemnOnCut,
    /// The short grace of condemned segments while writes are paced or held
    /// (`gc_pressure_grace_ms`; `None`: off; default 2 s).
    pub gc_pressure_grace: Option<Duration>,
    /// Ids per index lookup slice of the mark
    /// (`gc_resolve_batch`; `None`: the collector's default, 16 384; 0: one
    /// `get` per entry).
    pub gc_resolve_batch: Option<usize>,
    /// Bytes the entry buffers of the marks of the process may hold
    /// (`gc_mark_mem_mb`; `None`: the collector's default, 1 GiB;
    /// `Some(usize::MAX)`: `unbounded`).
    pub gc_mark_mem: Option<usize>,
    /// Compare every batched index answer with `get` (`gc_index_cross_check`,
    /// default off; costs one `get` per id and fails the mark on a difference).
    pub gc_index_cross_check: bool,
    /// The bucket-side bounds and the bucket runtime size.
    pub remote: RemoteConfig,
    /// The `backend.<id>.*` blocks, by id.
    pub backends: std::collections::BTreeMap<String, BackendConf>,
}

/// Most destage worker threads the config accepts.
pub const MAX_DESTAGE_WORKERS: u64 = 64;

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            state_dir: PathBuf::from("/var/lib/lunix"),
            socket: PathBuf::from("/run/lunix/ctl.sock"),
            socket_group: None,
            metrics: None,
            log_level: tracing::Level::INFO,
            device: DeviceKind::Ublk,
            on_journal_damage: OnJournalDamage::Wipe,
            harden: true,
            queues: None,
            cpus: None,
            call_timeout: Duration::from_secs(600),
            quiesce_timeout: Duration::from_secs(45),
            detach_busy_retry: Duration::from_secs(3),
            journal_max: None,
            journal_resident_max: None,
            cut_target: Duration::from_secs(1),
            commit_interval_ms: None,
            argon2_m_kib: 65_536,
            argon2_t: 3,
            dev_dir: PathBuf::from("/dev/lunix"),
            volume_roots: Vec::new(),
            max_locked_buffers: 4 << 30,
            idle_trim: Some(Duration::from_secs(10)),
            conn_idle_timeout: Duration::from_secs(60),
            destage_workers: None,
            full_timeout: lunix_space::DEFAULT_FULL_TIMEOUT,
            store_max_percent: 200,
            throttle: lunix_space::ThrottleConfig::default(),
            gc_pressure_rate_factor: 4,
            gc_fast_recheck: true,
            gc_fast_recheck_delay: Duration::from_secs(1),
            gc_condemn_on_cut: CondemnOnCut::On,
            gc_pressure_grace: Some(Duration::from_millis(2_000)),
            gc_resolve_batch: None,
            gc_mark_mem: None,
            gc_index_cross_check: false,
            remote: RemoteConfig::default(),
            backends: std::collections::BTreeMap::new(),
        }
    }
}

/// Why a configuration was refused.
#[derive(Debug, thiserror::Error)]
#[error("config line {line}: {why}")]
pub struct ConfigError {
    /// 1-based line number (0 for the file as a whole).
    pub line: usize,
    /// What is wrong.
    pub why: String,
}

enum Value {
    Str(String),
    Int(u64),
    Bool(bool),
}

fn parse_value(raw: &str) -> Result<Value, String> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('"') {
        let body = rest.strip_suffix('"').ok_or("unterminated string")?;
        if body.contains('"') || body.contains('\\') {
            return Err("escapes and inner quotes are not supported".into());
        }
        return Ok(Value::Str(body.to_owned()));
    }
    match raw {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        _ => {}
    }
    let digits: String = raw.chars().filter(|c| *c != '_').collect();
    digits
        .parse::<u64>()
        .map(Value::Int)
        .map_err(|_| format!("cannot parse value {raw:?}"))
}

fn strip_comment(line: &str) -> &str {
    // A `#` inside a string ends nothing: strings here never contain one in
    // practice, but be exact anyway.
    let mut in_str = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
    }
    line
}

/// A gid from a number or a name in `/etc/group`.
fn resolve_group(s: &str) -> Result<u32, String> {
    if let Ok(n) = s.parse::<u32>() {
        return Ok(n);
    }
    let text = std::fs::read_to_string("/etc/group").map_err(|e| format!("/etc/group: {e}"))?;
    for line in text.lines() {
        let mut f = line.split(':');
        if f.next() == Some(s) {
            let gid = f.nth(1).and_then(|g| g.parse::<u32>().ok());
            return gid.ok_or_else(|| format!("group {s:?} has no numeric gid"));
        }
    }
    Err(format!("no group {s:?}"))
}

impl DaemonConfig {
    /// Parses a configuration text.
    ///
    /// # Errors
    /// [`ConfigError`] for any line that is not a known `key = value`.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut c = Self::default();
        let mut delay_set = false;
        for (i, line) in text.lines().enumerate() {
            let line_no = i + 1;
            let err = |why: String| ConfigError { line: line_no, why };
            let line = strip_comment(line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') {
                return Err(err("tables are not supported".into()));
            }
            let (k, v) = line
                .split_once('=')
                .ok_or_else(|| err("expected key = value".into()))?;
            let key = k.trim();
            delay_set |= key == "throttle_max_delay_ms";
            let val = parse_value(v).map_err(err)?;
            c.set(key, val).map_err(err)?;
        }
        c.check(delay_set)
            .map_err(|why| ConfigError { line: 0, why })?;
        Ok(c)
    }

    /// The rules that span keys.
    fn check(&self, delay_set: bool) -> Result<(), String> {
        let t = &self.throttle;
        if t.soft_max < t.soft_min {
            return Err("throttle_soft_max_bytes is below throttle_soft_min_bytes".into());
        }
        // The default delay cap yields to a shorter full timeout (the gate
        // takes the smaller); one that is set must fit under it.
        if delay_set && t.max_delay > self.full_timeout {
            return Err("throttle_max_delay_ms is above full_timeout_ms".into());
        }
        // At load, not at the first attach: a value the half would refuse (a
        // zero) or one below the floor fails here with its key's name.
        check_remote_grace(self.remote.gc.grace, GC_REMOTE_GRACE_FLOOR)?;
        self.remote
            .gc
            .config()
            .map_err(|e| format!("the gc_remote_* settings: {e}"))?;
        // A quiesce of a backend volume runs the remote stop, the local final
        // commit, the publish drain and every join of `post` inside
        // `quiesce_timeout_ms`; a sum that does not leave room refuses here
        // instead of saturating the stop's budget to nothing at SIGTERM. The
        // attach asks the same function again (a backend volume needs no key
        // here).
        if !self.backends.is_empty() {
            crate::stack::DetachSettings::from_config(self).check_quiesce_budget()?;
        }
        let bound = self.remote.detach_bound()?;
        if self.remote.engine_timeout.is_some_and(|t| t < bound) {
            return Err(format!(
                "timeouts.engine_ms is below the detach bound of {} ms (remote_stop_bound_ms + detach_cut_bound_ms + detach_publish_timeout_ms + {POST_JOINS} * remote_stop_join_ms + {} ms release cap + {} ms margin)",
                bound.as_millis(),
                RELEASE_CAP.as_millis(),
                DETACH_MARGIN.as_millis()
            ));
        }
        // Checked here, not per key, so the order of the keys does not matter.
        for (id, b) in &self.backends {
            if b.endpoint
                .as_deref()
                .is_some_and(|e| e.starts_with("http://"))
                && !b.allow_http
            {
                return Err(format!(
                    "backend.{id}.endpoint is a plain http:// URL; set backend.{id}.allow_http"
                ));
            }
        }
        let mut seen: std::collections::BTreeMap<String, &str> = std::collections::BTreeMap::new();
        for (id, b) in &self.backends {
            if let Some(other) = seen.insert(b.env_prefix_for(id), id) {
                return Err(format!(
                    "backends {other:?} and {id:?} share the credential prefix {:?}; set backend.<id>.env_prefix",
                    b.env_prefix_for(id)
                ));
            }
        }
        Ok(())
    }

    fn set(&mut self, key: &str, v: Value) -> Result<(), String> {
        let s = |v: Value| match v {
            Value::Str(s) => Ok(s),
            _ => Err(format!("{key} must be a string")),
        };
        let n = |v: Value| match v {
            Value::Int(n) => Ok(n),
            _ => Err(format!("{key} must be an integer")),
        };
        let b = |v: Value| match v {
            Value::Bool(b) => Ok(b),
            _ => Err(format!("{key} must be true or false")),
        };
        let ms = |v: Value| n(v).map(Duration::from_millis);
        let positive_ms = |v: Value| -> Result<Duration, String> {
            match n(v)? {
                0 => Err(format!("{key} must be above 0")),
                t => Ok(Duration::from_millis(t)),
            }
        };
        if let Some(rest) = key.strip_prefix("backend.") {
            return self.set_backend(rest, v);
        }
        match key {
            "s3_threads" => {
                let t = n(v)?;
                if !(1..=MAX_S3_THREADS).contains(&t) {
                    return Err(format!("s3_threads must be 1 to {MAX_S3_THREADS}"));
                }
                self.remote.s3_threads =
                    usize::try_from(t).map_err(|_| "s3_threads does not fit".to_string())?;
            }
            "detach_publish_timeout_ms" => self.remote.detach_publish_timeout = positive_ms(v)?,
            "detach_drain_probe_ms" => self.remote.detach_drain_probe = positive_ms(v)?,
            "detach_cut_bound_ms" => self.remote.detach_cut_bound = positive_ms(v)?,
            "remote_stop_bound_ms" => self.remote.remote_stop_bound = positive_ms(v)?,
            "remote_stop_join_ms" => self.remote.remote_stop_join = positive_ms(v)?,
            "quiesce_publish_ms" => self.remote.quiesce_publish = ms(v)?,
            "attach_poll_ms" => self.remote.attach_poll = positive_ms(v)?,
            "startup_attach_wait_ms" => self.remote.startup_attach_wait = ms(v)?,
            "evict_batch_bytes" => {
                let b = n(v)?;
                if b < EVICT_BATCH_BYTES_MIN {
                    return Err(format!(
                        "evict_batch_bytes must be at least {EVICT_BATCH_BYTES_MIN}"
                    ));
                }
                self.remote.evict_batch_bytes = b;
            }
            "evict_segment_batch" => {
                let b = n(v)?;
                if !(1..=EVICT_SEGMENT_BATCH_MAX).contains(&b) {
                    return Err(format!(
                        "evict_segment_batch must be 1 to {EVICT_SEGMENT_BATCH_MAX}"
                    ));
                }
                self.remote.evict_segment_batch = usize::try_from(b)
                    .map_err(|_| "evict_segment_batch does not fit".to_string())?;
            }
            "evict_trickle_ms" => self.remote.evict_trickle = positive_ms(v)?,
            "evict_guard_margin_ms" => self.remote.evict_guard_margin = positive_ms(v)?,
            "gc_remote_grace_ms" => self.remote.gc.grace = positive_ms(v)?,
            "gc_remote_scan_ms" => self.remote.gc.scan = positive_ms(v)?,
            "gc_remote_get_rate" => {
                self.remote.gc.get_rate = match v {
                    Value::Str(w) if w == "gc_rate" => {
                        lunix_gc::remote::config::RemoteGetRate::SameAsGc
                    }
                    Value::Int(r) => lunix_gc::remote::config::RemoteGetRate::BytesPerSecond(
                        std::num::NonZeroU64::new(r)
                            .ok_or_else(|| "gc_remote_get_rate must be above 0".to_string())?,
                    ),
                    _ => return Err("gc_remote_get_rate must be \"gc_rate\" or a byte rate".into()),
                }
            }
            "timeouts.engine_ms" => self.remote.engine_timeout = Some(positive_ms(v)?),
            "state_dir" => self.state_dir = abs(&s(v)?, key)?,
            "socket" => self.socket = abs(&s(v)?, key)?,
            "socket_group" => {
                self.socket_group = Some(match v {
                    Value::Int(g) => u32::try_from(g).map_err(|_| "gid too large".to_string())?,
                    Value::Str(name) => resolve_group(&name)?,
                    Value::Bool(_) => return Err("socket_group must be a gid or a name".into()),
                });
            }
            "metrics" => self.metrics = Some(s(v)?),
            "log_level" => {
                self.log_level = match s(v)?.as_str() {
                    "error" => tracing::Level::ERROR,
                    "warn" => tracing::Level::WARN,
                    "info" => tracing::Level::INFO,
                    "debug" => tracing::Level::DEBUG,
                    "trace" => tracing::Level::TRACE,
                    other => return Err(format!("unknown log level {other:?}")),
                }
            }
            "device" => {
                self.device = match s(v)?.as_str() {
                    "ublk" => DeviceKind::Ublk,
                    "none" => DeviceKind::None,
                    other => return Err(format!("unknown device kind {other:?}")),
                }
            }
            "on_journal_damage" => {
                self.on_journal_damage = match s(v)?.as_str() {
                    "wipe" => OnJournalDamage::Wipe,
                    "refuse" => OnJournalDamage::Refuse,
                    other => return Err(format!("unknown on_journal_damage {other:?}")),
                }
            }
            "harden" => self.harden = b(v)?,
            "queues" => {
                let q = n(v)?;
                if !(1..=16).contains(&q) {
                    return Err("queues must be 1 to 16".into());
                }
                self.queues = u16::try_from(q).ok();
            }
            "cpus" => self.cpus = Some(s(v)?),
            "call_timeout_ms" => self.call_timeout = ms(v)?,
            "quiesce_timeout_ms" => self.quiesce_timeout = ms(v)?,
            "detach_busy_retry_ms" => self.detach_busy_retry = ms(v)?,
            "journal_max" => self.journal_max = Some(n(v)?),
            "journal_resident_max" => {
                let m = n(v)?;
                if m < MIN_RESIDENT_MAX {
                    return Err(format!(
                        "journal_resident_max must be at least {MIN_RESIDENT_MAX}"
                    ));
                }
                self.journal_resident_max = Some(m);
            }
            "cut_target_ms" => {
                let t = n(v)?;
                if !(MIN_CUT_TARGET_MS..=MAX_CUT_TARGET_MS).contains(&t) {
                    return Err(format!(
                        "cut_target_ms must be {MIN_CUT_TARGET_MS} to {MAX_CUT_TARGET_MS}"
                    ));
                }
                self.cut_target = Duration::from_millis(t);
            }
            "commit_interval_ms" => self.commit_interval_ms = Some(n(v)?),
            "argon2_m_kib" => {
                self.argon2_m_kib = u32::try_from(n(v)?).map_err(|_| "too large".to_string())?;
            }
            "argon2_t" => {
                self.argon2_t = u32::try_from(n(v)?).map_err(|_| "too large".to_string())?;
            }
            "dev_dir" => self.dev_dir = abs(&s(v)?, key)?,
            "volume_roots" => {
                self.volume_roots = s(v)?
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| abs(p, key))
                    .collect::<Result<_, _>>()?;
            }
            "max_locked_buffers" => self.max_locked_buffers = n(v)?,
            "idle_trim_ms" => {
                let t = n(v)?;
                self.idle_trim = (t > 0).then(|| Duration::from_millis(t));
            }
            "conn_idle_timeout_ms" => self.conn_idle_timeout = ms(v)?,
            "full_timeout_ms" => {
                let t = n(v)?;
                if !(1000..=3_600_000).contains(&t) {
                    return Err("full_timeout_ms must be 1000 to 3600000".into());
                }
                self.full_timeout = Duration::from_millis(t);
            }
            "store_max_percent" => {
                let p = n(v)?;
                if p != 0 && !(100..=10_000).contains(&p) {
                    return Err("store_max_percent must be 0, or 100 to 10000".into());
                }
                self.store_max_percent = u32::try_from(p).map_err(|_| "too large".to_string())?;
            }
            "throttle" => self.throttle.enabled = b(v)?,
            "throttle_soft_percent" => {
                let p = n(v)?;
                if !(1..=50).contains(&p) {
                    return Err("throttle_soft_percent must be 1 to 50".into());
                }
                self.throttle.soft_percent =
                    u8::try_from(p).map_err(|_| "too large".to_string())?;
            }
            "throttle_soft_min_bytes" => {
                let m = n(v)?;
                if m < 64 << 20 {
                    return Err("throttle_soft_min_bytes must be at least 67108864".into());
                }
                self.throttle.soft_min = m;
            }
            "throttle_soft_max_bytes" => self.throttle.soft_max = n(v)?,
            "throttle_min_rate" => {
                let r = n(v)?;
                if r < 65_536 {
                    return Err("throttle_min_rate must be at least 65536".into());
                }
                self.throttle.min_rate = r;
            }
            "destage_workers" => {
                let w = n(v)?;
                if !(1..=MAX_DESTAGE_WORKERS).contains(&w) {
                    return Err(format!(
                        "destage_workers must be 1 to {MAX_DESTAGE_WORKERS}"
                    ));
                }
                self.destage_workers = usize::try_from(w).ok();
            }
            "throttle_pace_store_bytes" => self.throttle.pace_store_bytes = b(v)?,
            "throttle_pace_store_margin_percent" => {
                let p = n(v)?;
                if !(100..=300).contains(&p) {
                    return Err("throttle_pace_store_margin_percent must be 100 to 300".into());
                }
                self.throttle.store_margin_percent = p;
            }
            "throttle_max_delay_ms" => {
                let t = n(v)?;
                if t < 10 {
                    return Err("throttle_max_delay_ms must be at least 10".into());
                }
                self.throttle.max_delay = Duration::from_millis(t);
            }
            "gc_pressure_rate_factor" => {
                let f = n(v)?;
                if !(1..=64).contains(&f) {
                    return Err("gc_pressure_rate_factor must be 1 to 64".into());
                }
                self.gc_pressure_rate_factor = f;
            }
            "gc_fast_recheck" => self.gc_fast_recheck = b(v)?,
            "gc_resolve_batch" => {
                self.gc_resolve_batch = Some(
                    usize::try_from(n(v)?)
                        .map_err(|_| "gc_resolve_batch does not fit".to_string())?,
                );
            }
            "gc_mark_mem_mb" => {
                self.gc_mark_mem = Some(match v {
                    Value::Str(ref t) if t == "unbounded" => usize::MAX,
                    other => {
                        let mb = usize::try_from(n(other)?)
                            .map_err(|_| "gc_mark_mem_mb does not fit".to_string())?;
                        if mb < 16 {
                            return Err(
                                "gc_mark_mem_mb must be at least 16 (or \"unbounded\")".to_string()
                            );
                        }
                        mb.checked_mul(1 << 20)
                            .ok_or_else(|| "gc_mark_mem_mb does not fit".to_string())?
                    }
                });
            }
            "gc_index_cross_check" => self.gc_index_cross_check = b(v)?,
            "gc_fast_recheck_delay_ms" => {
                let t = n(v)?;
                if !(100..=10_000).contains(&t) {
                    return Err("gc_fast_recheck_delay_ms must be 100 to 10000".into());
                }
                self.gc_fast_recheck_delay = Duration::from_millis(t);
            }
            "gc_pressure_grace_ms" => {
                let t = n(v)?;
                self.gc_pressure_grace = match t {
                    0 => None,
                    2_000..=10_000 => Some(Duration::from_millis(t)),
                    _ => return Err("gc_pressure_grace_ms must be 0 (off) or 2000 to 10000".into()),
                };
            }
            "gc_condemn_on_cut" => {
                self.gc_condemn_on_cut = match s(v)?.as_str() {
                    "off" => CondemnOnCut::Off,
                    "shadow" => CondemnOnCut::Shadow,
                    "on" => CondemnOnCut::On,
                    other => return Err(format!("unknown gc_condemn_on_cut {other:?}")),
                };
            }
            other => return Err(format!("unknown key {other:?}")),
        }
        Ok(())
    }

    /// One `backend.<rest>` key: `<id>.<field>`; an id may contain dots, a
    /// field never does.
    fn set_backend(&mut self, rest: &str, v: Value) -> Result<(), String> {
        let (id, field) = rest
            .rsplit_once('.')
            .ok_or_else(|| "backend keys are backend.<id>.<field>".to_string())?;
        if !lunix_iface::ctl::valid_backend_id(id) {
            return Err(format!("backend id {id:?} is not valid"));
        }
        let key = format!("backend.{id}.{field}");
        let s = |v: Value| match v {
            Value::Str(s) if !s.is_empty() => Ok(s),
            _ => Err(format!("{key} must be a non-empty string")),
        };
        let b = |v: Value| match v {
            Value::Bool(b) => Ok(b),
            _ => Err(format!("{key} must be true or false")),
        };
        let conf = self.backends.entry(id.to_owned()).or_default();
        match field {
            "endpoint" => {
                let e = s(v)?;
                if !(e.starts_with("https://") || e.starts_with("http://")) {
                    return Err(format!("{key} must start with http:// or https://"));
                }
                conf.endpoint = Some(e);
            }
            "region" => conf.region = Some(s(v)?),
            "path_style" => conf.path_style = b(v)?,
            "allow_http" => conf.allow_http = b(v)?,
            "env_prefix" => {
                let p = s(v)?;
                if !p
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                    || p.starts_with(|c: char| c.is_ascii_digit())
                {
                    return Err(format!(
                        "{key} must be an environment variable prefix such as LUNIX_S3_MAIN"
                    ));
                }
                conf.env_prefix = Some(p);
            }
            "profile" => conf.profile = Some(s(v)?),
            "chain" => conf.chain = b(v)?,
            other => return Err(format!("unknown backend key {other:?}")),
        }
        Ok(())
    }

    /// Reads `path`; a missing file at the default path gives the defaults.
    ///
    /// # Errors
    /// An unreadable or invalid file.
    pub fn load(path: &Path, explicit: bool) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(t) => Self::parse(&t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => Ok(Self::default()),
            Err(e) => Err(ConfigError {
                line: 0,
                why: format!("{}: {e}", path.display()),
            }),
        }
    }

    /// The audit log, one JSON object per mutating call.
    pub fn audit_log(&self) -> PathBuf {
        self.state_dir.join("audit.log")
    }

    /// The registry.
    pub fn registry(&self) -> PathBuf {
        self.state_dir.join("volumes.json")
    }
}

fn abs(s: &str, key: &str) -> Result<PathBuf, String> {
    if s.starts_with('/') && !s.contains('\0') {
        Ok(PathBuf::from(s))
    } else {
        Err(format!("{key} must be an absolute path"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_segment_of_minimum_size_extents_seals_within_the_put_bound() {
        // The worst case is derived from the format's constants (a model of the
        // sealing rule, not a real segment): more than the target, because of
        // the footer, and at most the bound.
        let target = lunix_store::SEGMENT_TARGET;
        let worst = segment_worst_bytes(target);
        assert!(worst > target, "{worst}");
        assert!(worst <= MAX_PUT_BYTES, "{worst} over {MAX_PUT_BYTES}");
        assert!(MAX_PUT_BYTES > std::hint::black_box(target));
    }

    use super::*;

    #[test]
    fn gc_mark_mem_mb_is_validated() {
        let mem = |t: &str| DaemonConfig::parse(t).map(|c| c.gc_mark_mem);
        assert_eq!(mem("").unwrap(), None);
        assert_eq!(mem("gc_mark_mem_mb = 1024").unwrap(), Some(1 << 30));
        assert_eq!(mem("gc_mark_mem_mb = 16").unwrap(), Some(16 << 20));
        assert_eq!(
            mem("gc_mark_mem_mb = \"unbounded\"").unwrap(),
            Some(usize::MAX)
        );
        assert!(mem("gc_mark_mem_mb = 0").is_err());
        assert!(mem("gc_mark_mem_mb = 15").is_err());
        assert!(mem("gc_mark_mem_mb = \"foo\"").is_err());
        assert!(mem("gc_mark_mem_mb = true").is_err());
        assert!(
            mem("gc_mark_mem_mb = 18446744073709551615").is_err(),
            "overflows"
        );
    }

    #[test]
    fn journal_resident_max_is_validated() {
        assert_eq!(DaemonConfig::default().journal_resident_max, None);
        assert!(DaemonConfig::parse("journal_resident_max = 2097152").is_ok());
        assert!(DaemonConfig::parse("journal_resident_max = 2097151").is_err());
        assert!(DaemonConfig::parse("journal_resident_max = 0").is_err());
        assert!(DaemonConfig::parse("journal_resident_max = \"big\"").is_err());
    }

    #[test]
    fn gc_pressure_grace_ms_defaults_to_2000_and_is_validated() {
        let ms = |t: &str| DaemonConfig::parse(t).unwrap().gc_pressure_grace;
        assert_eq!(
            DaemonConfig::default().gc_pressure_grace,
            Some(Duration::from_millis(2_000))
        );
        assert_eq!(ms(""), Some(Duration::from_millis(2_000)));
        assert_eq!(ms("gc_pressure_grace_ms = 0"), None);
        assert_eq!(
            ms("gc_pressure_grace_ms = 10000"),
            Some(Duration::from_millis(10_000))
        );
        assert!(DaemonConfig::parse("gc_pressure_grace_ms = 1999").is_err());
        assert!(DaemonConfig::parse("gc_pressure_grace_ms = 10001").is_err());
    }

    #[test]
    fn cut_target_ms_is_validated() {
        assert_eq!(DaemonConfig::default().cut_target, Duration::from_secs(1));
        let c = DaemonConfig::parse("cut_target_ms = 250").unwrap();
        assert_eq!(c.cut_target, Duration::from_millis(250));
        assert!(DaemonConfig::parse("cut_target_ms = 10").is_ok());
        assert!(DaemonConfig::parse("cut_target_ms = 60000").is_ok());
        assert!(DaemonConfig::parse("cut_target_ms = 9").is_err());
        assert!(DaemonConfig::parse("cut_target_ms = 60001").is_err());
        assert!(DaemonConfig::parse("cut_target_ms = 0").is_err());
        assert!(DaemonConfig::parse("cut_target_ms = \"1s\"").is_err());
    }

    #[test]
    fn a_full_file_parses() {
        let c = DaemonConfig::parse(
            r#"
# comment
state_dir = "/tmp/st"   # trailing
socket = "/tmp/st/ctl.sock"
socket_group = 0
log_level = "debug"
device = "none"
on_journal_damage = "refuse"
harden = false
queues = 4
call_timeout_ms = 1_000
journal_max = 268435456
journal_resident_max = 4194304
cut_target_ms = 500
volume_roots = "/a, /b"
"#,
        )
        .unwrap();
        assert_eq!(c.state_dir, PathBuf::from("/tmp/st"));
        assert_eq!(c.socket_group, Some(0));
        assert_eq!(c.log_level, tracing::Level::DEBUG);
        assert_eq!(c.device, DeviceKind::None);
        assert_eq!(c.on_journal_damage, OnJournalDamage::Refuse);
        assert!(!c.harden);
        assert_eq!(c.queues, Some(4));
        assert_eq!(c.call_timeout, Duration::from_secs(1));
        assert_eq!(c.journal_max, Some(256 << 20));
        assert_eq!(c.journal_resident_max, Some(4 << 20));
        assert_eq!(c.cut_target, Duration::from_millis(500));
        assert_eq!(
            c.volume_roots,
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
    }

    #[test]
    fn unknown_keys_tables_and_bad_values_are_refused() {
        for bad in [
            "nope = 1",
            "[section]",
            "state_dir = relative",
            "state_dir = \"relative\"",
            "queues = 17",
            "harden = 1",
            "log_level = \"loud\"",
            "socket = \"/a",
            "just text",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_throttle_keys_parse_and_are_validated() {
        let d = DaemonConfig::default();
        assert!(d.throttle.enabled);
        assert_eq!(d.throttle.soft_percent, 15);
        assert_eq!(d.throttle.soft_min, 1 << 30);
        assert_eq!(d.throttle.soft_max, 64 << 30);
        assert_eq!(d.throttle.min_rate, 4 << 20);
        assert_eq!(d.throttle.max_delay, Duration::from_secs(10));
        assert_eq!(d.gc_pressure_rate_factor, 4);
        assert!(!d.throttle.pace_store_bytes, "off by default");
        assert!(
            DaemonConfig::parse("throttle_pace_store_bytes = true\n")
                .unwrap()
                .throttle
                .pace_store_bytes
        );
        assert!(DaemonConfig::parse("throttle_pace_store_bytes = 1\n").is_err());
        assert_eq!(d.throttle.store_margin_percent, 115);
        assert_eq!(
            DaemonConfig::parse("throttle_pace_store_margin_percent = 100\n")
                .unwrap()
                .throttle
                .store_margin_percent,
            100
        );
        for bad in [
            "throttle_pace_store_margin_percent = 99",
            "throttle_pace_store_margin_percent = 301",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
        let c = DaemonConfig::parse(
            "throttle = false\nthrottle_soft_percent = 30\nthrottle_soft_min_bytes = 134217728\n\
             throttle_soft_max_bytes = 1073741824\nthrottle_min_rate = 1_000_000\n\
             throttle_max_delay_ms = 500\ngc_pressure_rate_factor = 8\n",
        )
        .unwrap();
        assert!(!c.throttle.enabled);
        assert_eq!(c.throttle.soft_percent, 30);
        assert_eq!(c.throttle.soft_min, 128 << 20);
        assert_eq!(c.throttle.soft_max, 1 << 30);
        assert_eq!(c.throttle.min_rate, 1_000_000);
        assert_eq!(c.throttle.max_delay, Duration::from_millis(500));
        assert_eq!(c.gc_pressure_rate_factor, 8);
        for bad in [
            "throttle_soft_percent = 0",
            "throttle_soft_percent = 51",
            "throttle_soft_min_bytes = 1000",
            "throttle_soft_max_bytes = 1000\n",
            "throttle_min_rate = 65535",
            "throttle_max_delay_ms = 9",
            "throttle_max_delay_ms = 61000",
            "throttle_max_delay_ms = 6000\nfull_timeout_ms = 5000",
            "gc_pressure_rate_factor = 0",
            "gc_pressure_rate_factor = 65",
            "throttle = 1",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
        // The default delay cap yields to a shorter full timeout.
        assert!(DaemonConfig::parse("full_timeout_ms = 5000").is_ok());
        // The delay cap follows a longer full timeout; order does not matter.
        assert!(
            DaemonConfig::parse("throttle_max_delay_ms = 61000\nfull_timeout_ms = 120000").is_ok()
        );
    }

    #[test]
    fn the_destage_workers_key_parses_and_is_validated() {
        assert_eq!(DaemonConfig::default().destage_workers, None);
        assert_eq!(
            DaemonConfig::parse("destage_workers = 8\n")
                .unwrap()
                .destage_workers,
            Some(8)
        );
        for bad in ["destage_workers = 0", "destage_workers = 65"] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_fast_recheck_keys_parse_and_are_validated() {
        let d = DaemonConfig::default();
        assert!(d.gc_fast_recheck, "on by default");
        assert!(
            !DaemonConfig::parse("gc_fast_recheck = false\n")
                .unwrap()
                .gc_fast_recheck
        );
        assert_eq!(d.gc_fast_recheck_delay, Duration::from_secs(1));
        let c = DaemonConfig::parse("gc_fast_recheck = true\ngc_fast_recheck_delay_ms = 250\n")
            .unwrap();
        assert!(c.gc_fast_recheck);
        assert_eq!(c.gc_fast_recheck_delay, Duration::from_millis(250));
        for bad in [
            "gc_fast_recheck = 1",
            "gc_fast_recheck_delay_ms = 99",
            "gc_fast_recheck_delay_ms = 10001",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn gc_condemn_on_cut_parses_off_shadow_and_on() {
        assert_eq!(
            DaemonConfig::default().gc_condemn_on_cut,
            CondemnOnCut::On,
            "on by default"
        );
        let c = DaemonConfig::parse("gc_condemn_on_cut = \"shadow\"\n").unwrap();
        assert_eq!(c.gc_condemn_on_cut, CondemnOnCut::Shadow);
        let c = DaemonConfig::parse("gc_condemn_on_cut = \"off\"\n").unwrap();
        assert_eq!(c.gc_condemn_on_cut, CondemnOnCut::Off);
        let c = DaemonConfig::parse("gc_condemn_on_cut = \"on\"\n").unwrap();
        assert_eq!(c.gc_condemn_on_cut, CondemnOnCut::On);
        for bad in [
            "gc_condemn_on_cut = \"yes\"",
            "gc_condemn_on_cut = true",
            "gc_condemn_on_cut = shadow",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_missing_default_file_gives_defaults_but_an_explicit_one_fails() {
        let p = Path::new("/nonexistent/lunixd.toml");
        assert!(DaemonConfig::load(p, false).is_ok());
        assert!(DaemonConfig::load(p, true).is_err());
    }
    // ------------------------------------------------------- M16 run A keys

    fn err_of(t: &str) -> String {
        DaemonConfig::parse(t).expect_err(t).why
    }

    #[test]
    fn backend_keys_parse_with_dotted_ids() {
        let c = DaemonConfig::parse(
            "backend.main.endpoint = \"https://s3.example\"\n\
             backend.main.region = \"eu-west-1\"\n\
             backend.main.path_style = true\n\
             backend.my.id-2.allow_http = true\n\
             backend.my.id-2.endpoint = \"http://127.0.0.1:9000\"\n\
             backend.my.id-2.env_prefix = \"SMOKE\"\n\
             backend.my.id-2.profile = \"lunix\"\n",
        )
        .expect("parses");
        assert_eq!(c.backends.len(), 2);
        let m = &c.backends["main"];
        assert_eq!(m.endpoint.as_deref(), Some("https://s3.example"));
        assert_eq!(m.region.as_deref(), Some("eu-west-1"));
        assert!(m.path_style && !m.allow_http);
        assert_eq!(m.env_prefix_for("main"), "LUNIX_S3_MAIN");
        let d = &c.backends["my.id-2"];
        assert!(d.allow_http);
        assert_eq!(d.env_prefix_for("my.id-2"), "SMOKE");
        assert_eq!(d.profile.as_deref(), Some("lunix"));
        assert_eq!(
            BackendConf::default().env_prefix_for("eu-west.1"),
            "LUNIX_S3_EU_WEST_1"
        );
    }

    #[test]
    fn backend_keys_are_validated() {
        for bad in [
            "backend.main = 1",
            "backend.main.bogus = true",
            "backend.Main.region = \"x\"",
            "backend..region = \"x\"",
            "backend.main.endpoint = \"s3.example\"",
            "backend.main.endpoint = 5",
            "backend.main.region = \"\"",
            "backend.main.path_style = \"yes\"",
            "backend.main.allow_http = 1",
            "backend.main.env_prefix = \"lower\"",
            "backend.main.env_prefix = \"1ABC\"",
            "backend.main.env_prefix = \"A-B\"",
            "backend.main.secret_access_key = \"x\"",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
        // A plain http endpoint needs allow_http, whatever the key order.
        let http = "backend.m.endpoint = \"http://127.0.0.1:9000\"\n";
        assert!(err_of(http).contains("allow_http"));
        assert!(DaemonConfig::parse(&format!("{http}backend.m.allow_http = true")).is_ok());
        assert!(DaemonConfig::parse(&format!("backend.m.allow_http = true\n{http}")).is_ok());
    }

    #[test]
    fn no_backend_key_can_carry_a_credential() {
        for k in [
            "access_key_id",
            "secret_access_key",
            "session_token",
            "password",
        ] {
            let e = err_of(&format!("backend.main.{k} = \"canary\""));
            assert!(e.contains("unknown backend key"), "{k}: {e}");
            assert!(!e.contains("canary"), "{e}");
        }
    }

    #[test]
    fn two_backends_may_not_share_a_credential_prefix() {
        let e = err_of("backend.a-b.region = \"x\"\nbackend.a_b.region = \"x\"");
        assert!(e.contains("share the credential prefix"), "{e}");
        let e = err_of("backend.one.env_prefix = \"SAME\"\nbackend.two.env_prefix = \"SAME\"");
        assert!(e.contains("SAME"), "{e}");
        // An explicit prefix that differs resolves the clash.
        assert!(DaemonConfig::parse(
            "backend.a-b.region = \"x\"\nbackend.a_b.region = \"x\"\nbackend.a_b.env_prefix = \"OTHER\""
        )
        .is_ok());
    }

    #[test]
    fn the_remote_bounds_default_and_validate() {
        let d = RemoteConfig::default();
        assert_eq!(DaemonConfig::default().remote, d);
        assert_eq!(d.s3_threads, 4);
        assert_eq!(d.detach_publish_timeout, Duration::from_millis(120_000));
        assert_eq!(d.detach_drain_probe, Duration::from_millis(5_000));
        assert_eq!(d.detach_cut_bound, Duration::from_millis(30_000));
        assert_eq!(d.remote_stop_bound, Duration::from_millis(40_000));
        assert_eq!(d.remote_stop_join, Duration::from_millis(5_000));
        assert_eq!(d.quiesce_publish, Duration::from_millis(5_000));
        assert_eq!(d.attach_poll, Duration::from_millis(2_000));
        assert_eq!(d.startup_attach_wait, Duration::ZERO);
        let c = DaemonConfig::parse(
            "s3_threads = 8\ndetach_publish_timeout_ms = 1000\ndetach_drain_probe_ms = 10\n\
             detach_cut_bound_ms = 20\nremote_stop_bound_ms = 30\nremote_stop_join_ms = 40\n\
             quiesce_publish_ms = 0\nattach_poll_ms = 50\nstartup_attach_wait_ms = 60\n",
        )
        .expect("parses");
        assert_eq!(c.remote.s3_threads, 8);
        assert_eq!(c.remote.detach_publish_timeout, Duration::from_millis(1000));
        assert_eq!(c.remote.quiesce_publish, Duration::ZERO);
        assert_eq!(c.remote.startup_attach_wait, Duration::from_millis(60));
        assert_eq!(c.remote.attach_poll, Duration::from_millis(50));
        for bad in [
            "s3_threads = 0",
            "s3_threads = 65",
            "s3_threads = \"4\"",
            "detach_publish_timeout_ms = 0",
            "detach_drain_probe_ms = 0",
            "detach_cut_bound_ms = 0",
            "remote_stop_bound_ms = 0",
            "remote_stop_join_ms = 0",
            "attach_poll_ms = 0",
            "timeouts.engine_ms = 0",
            "quiesce_publish_ms = true",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
    }

    /// M16 Ib item 2: the remote GC keys default to the plan's values, parse,
    /// and refuse a zero or a word that is not `gc_rate`.
    #[test]
    fn the_remote_gc_keys_default_and_validate() {
        use lunix_gc::remote::config::RemoteGetRate;
        let d = DaemonConfig::default().remote.gc;
        assert_eq!(d.grace, Duration::from_secs(240));
        assert_eq!(d.scan, Duration::from_secs(7 * 24 * 3600));
        assert_eq!(d.get_rate, RemoteGetRate::SameAsGc);
        let c = DaemonConfig::parse(
            "gc_remote_grace_ms = 90000\ngc_remote_scan_ms = 2500\ngc_remote_get_rate = 4096\n",
        )
        .expect("parses");
        assert_eq!(c.remote.gc.grace, Duration::from_millis(90_000));
        assert_eq!(c.remote.gc.scan, Duration::from_millis(2500));
        assert_eq!(
            c.remote.gc.get_rate,
            RemoteGetRate::BytesPerSecond(std::num::NonZeroU64::new(4096).expect("nonzero"))
        );
        let c = DaemonConfig::parse("gc_remote_get_rate = \"gc_rate\"").expect("word");
        assert_eq!(c.remote.gc.get_rate, RemoteGetRate::SameAsGc);
        for bad in [
            "gc_remote_grace_ms = 0",
            "gc_remote_grace_ms = 1",
            "gc_remote_grace_ms = 71999",
            "gc_remote_scan_ms = 0",
            "gc_remote_get_rate = 0",
            "gc_remote_get_rate = \"fast\"",
            "gc_remote_get_rate = true",
            "gc_remote_grace_ms = \"1\"",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
        // The floor itself is allowed (review m16i S10).
        let at = DaemonConfig::parse("gc_remote_grace_ms = 72000").expect("the floor parses");
        assert_eq!(at.remote.gc.grace, GC_REMOTE_GRACE_FLOOR);
        // The floor of a volume is the same rule with its own allowance.
        assert_eq!(
            gc_remote_grace_floor(
                &crate::bucket::backend_config(
                    crate::bucket::BackendKind::Data,
                    std::sync::Arc::new(lunix_iface::clock::SystemClock),
                ),
                lunix_sync::lease::LeaseConfig::default().skew_allowance
            ),
            GC_REMOTE_GRACE_FLOOR
        );
        // Both halves of the daemon read this one value: the settings are
        // what a config carries into every attach.
        assert!(c.remote.gc.config().is_ok());
    }

    /// M17 c: the one grace rule. The config load and the attach both ask it
    /// (a grep test in `tools/tests` pins that neither has a copy), so the
    /// edge and the text are checked once here.
    #[test]
    fn the_remote_grace_rule_refuses_below_the_floor_and_names_the_key() {
        let floor = Duration::from_secs(72);
        check_remote_grace(floor, floor).expect("the floor itself");
        check_remote_grace(floor + Duration::from_millis(1), floor).expect("above the floor");
        let e = check_remote_grace(floor - Duration::from_millis(1), floor)
            .expect_err("one millisecond under");
        assert!(e.contains("gc_remote_grace_ms"), "{e}");
        assert!(e.contains("71999 ms") && e.contains("72000 ms"), "{e}");
        // The load goes through it.
        let e = DaemonConfig::parse("gc_remote_grace_ms = 71999").expect_err("below the floor");
        assert!(e.why.contains("72000 ms"), "{e:?}");
    }

    /// Carry 53: the evictor's batch is a few MiB at least and the trickle
    /// sleeps one second.
    #[test]
    fn evictor_config_defaults() {
        let d = RemoteConfig::default();
        assert_eq!(d.evict_batch_bytes, 8 << 20);
        assert!(d.evict_batch_bytes >= EVICT_BATCH_BYTES_MIN);
        assert_eq!(d.evict_segment_batch, 4);
        assert_eq!(d.evict_trickle, Duration::from_secs(1));
        assert_eq!(d.evict_guard_margin, Duration::from_secs(30));
        let c = DaemonConfig::parse(
            "evict_batch_bytes = 4194304\nevict_segment_batch = 8\nevict_trickle_ms = 250\n\
             evict_guard_margin_ms = 5000\n",
        )
        .expect("parses");
        assert_eq!(c.remote.evict_batch_bytes, 4 << 20);
        assert_eq!(c.remote.evict_segment_batch, 8);
        assert_eq!(c.remote.evict_trickle, Duration::from_millis(250));
        assert_eq!(c.remote.evict_guard_margin, Duration::from_secs(5));
        for bad in [
            "evict_batch_bytes = 1048576",
            "evict_batch_bytes = 0",
            "evict_segment_batch = 0",
            "evict_segment_batch = 65",
            "evict_trickle_ms = 0",
            "evict_guard_margin_ms = 0",
            "evict_trickle_ms = \"1\"",
        ] {
            assert!(DaemonConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn engine_timeout_above_detach_bound_validates() {
        let d = RemoteConfig::default();
        // 40 + 30 + 120 + 4 * 5 + 10 + 30 s.
        assert_eq!(d.detach_bound(), Ok(Duration::from_secs(250)));
        assert_eq!(d.engine_timeout_for(true), Ok(Duration::from_secs(250)));
        assert_eq!(d.engine_timeout_for(false), Ok(Duration::from_secs(120)));
        let e = err_of("timeouts.engine_ms = 249999");
        assert!(e.contains("250000"), "the sum is named: {e}");
        assert_eq!(
            DaemonConfig::parse("timeouts.engine_ms = 250000")
                .expect("equal is enough")
                .remote
                .engine_timeout_for(true),
            Ok(Duration::from_secs(250))
        );
        // The bound follows the other keys, in any order.
        let long = "detach_publish_timeout_ms = 300000\n";
        assert!(DaemonConfig::parse(&format!("timeouts.engine_ms = 250000\n{long}")).is_err());
        assert!(DaemonConfig::parse(&format!("{long}timeouts.engine_ms = 430000")).is_ok());
        // An explicit value applies to local volumes too.
        let c = DaemonConfig::parse("timeouts.engine_ms = 500000").expect("ok");
        assert_eq!(
            c.remote.engine_timeout_for(false),
            Ok(Duration::from_secs(500))
        );
        // Unset: derived from the keys, per kind.
        let c = DaemonConfig::parse(long).expect("ok");
        assert_eq!(
            c.remote.engine_timeout_for(true),
            Ok(Duration::from_secs(430))
        );
        assert_eq!(
            c.remote.engine_timeout_for(false),
            Ok(Duration::from_secs(120))
        );
        // D5: the joins of the stop's last phase are in the sum, and the sum
        // follows `remote_stop_join_ms`.
        let c = DaemonConfig::parse("remote_stop_join_ms = 15000").expect("ok");
        assert_eq!(
            c.remote.detach_bound(),
            Ok(Duration::from_secs(290)),
            "40 + 30 + 120 + 4 * 15 + 10 + 30 s"
        );
        assert!(
            DaemonConfig::parse("remote_stop_join_ms = 15000\ntimeouts.engine_ms = 289999")
                .is_err()
        );
    }

    /// Final review S2: with a backend configured the quiesce's fixed parts
    /// (publish drain, local final commit, every join of `post`) and one join
    /// of headroom for the remote stop must leave room inside
    /// `quiesce_timeout_ms`; the defaults do.
    #[test]
    fn quiesce_budget_adds_up_at_load() {
        let b = "backend.main.path_style = true\n";
        let c = DaemonConfig::parse(b).expect("the defaults fit");
        // 5 s drain + 5 s final commit + 4 * 5 s joins + 5 s headroom + 2 s slack.
        assert!(crate::stack::DetachSettings::from_config(&c)
            .check_quiesce_budget()
            .is_ok());
        let e = err_of(&format!("{b}quiesce_timeout_ms = 37000"));
        assert!(e.contains("quiesce_timeout_ms"), "{e}");
        assert!(DaemonConfig::parse(&format!("{b}quiesce_timeout_ms = 37001")).is_ok());
        let e = err_of(&format!("{b}remote_stop_join_ms = 9000"));
        assert!(e.contains("quiesce_timeout_ms"), "{e}");
        // No backend: a local-only daemon keeps its short quiesce timeouts.
        assert!(DaemonConfig::parse("quiesce_timeout_ms = 500").is_ok());
    }
}
