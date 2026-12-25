//! M17 X1-A in process: "destroy local, import at the latest commit, fsck
//! clean", through the daemon's own functions, with a daemon that is killed
//! at a crash point.
//!
//! An iteration (a seed, a chunk size, a crypto mode) runs as child processes
//! of this test binary over a bucket that survives them (a `LocalFileSystem`
//! under the fault store, `exit2/x1/dirbucket.rs`): a **work** child makes the
//! volume's backend (before the load starts or under it), writes; **attach**
//! children (one to three) take the volume to the bucket through
//! `attach_backend` and write again. One of them is armed with
//! `LUNIX_CRASH_AT=<point>:<hit>` (a point drawn from `lunixd
//! --list-crashpoints`, at a hit the calibration saw it reach) or killed by
//! itself at a random op, in half the iterations after a partition window that
//! leaves an unpublished backlog. Then the parent destroys the local volume,
//! imports (an **import** child when the armed point is an `import.*` one),
//! attaches (a **check** child when the armed point is one of the imported
//! volume's attach) and checks:
//!
//! 1. the import succeeds and `fsck --bucket --deep` has no error (the allowed
//!    warning list is `inv::ALLOWED_WARNINGS`, RC6 orphans);
//! 2. prefix-consistency: the device equals the oracle after exactly the ops
//!    whose `write_seq` is at most the imported tip's `cut_seq`;
//! 3. nothing published is lost: the bucket's tip is at or above the newest
//!    published tip the killed child logged;
//! 4. contiguity: the prefix-writer's records are `0..m`, valid and in order,
//!    with nothing after (the device cells' counter-file check, in process);
//! 5. the volume detaches with release, a second import of the same bucket
//!    attaches and reads the identical device.
//!
//! A restart of a killed child first reads the device and finds the prefix of
//! the plan it holds (at least the flushed one), so the oracle follows the
//! crash.
//!
//! ```text
//! cargo build --release -p lunix-fsck
//! cargo test --release -p lunixd --features testsupport,crashpoints --test exit2_x1 -- --nocapture
//! LUNIX_EXIT2_FULL=1 cargo test --release -p lunixd --features testsupport,crashpoints --test exit2_x1 x1_a_cell -- --nocapture
//! ```
//!
//! Smoke counts by default; `LUNIX_EXIT2_FULL=1` is the gate's count (600
//! iterations: 100 seeds x chunk {16 KiB, 64 KiB} x mode {integrity, plain,
//! encrypted}, then the top-up). `LUNIX_EXIT2_SEED_BASE=n` moves the first
//! seed, `LUNIX_EXIT2_JOBS=n` the iterations in flight. A failing iteration
//! prints its seed and the command to replay it; nothing is retried.
//!
//! # Scripted provocations (S8)
//!
//! One iteration in twenty (the fixed share) runs "landed DELETE plus a later
//! reference" (a tenure lists a segment, it is published, its DELETE is made
//! by hand, the next tenure repairs it) or "corrupted condemned list" (the
//! list is overwritten before an attach: the lost-list marker, the clearing
//! pass), and arms one of the eight points of run A in them. A second share
//! (one in twenty, offset) runs "collector proposals" (`Prov::Gc`: a volume
//! with the overwrite-heavy plan, in its work phase, so the
//! engine's table finds dead segments and offers them: `gc.propose.*`) or "a stray temp file
//! in the volume" (`Prov::Stray`: planted before each attach, the recovery's
//! sweep must remove it: `store.leftover.*`). Those points are counted in
//! provoked iterations only. A tenure of a scripted iteration waits on the
//! engine's own schedule: no pass is forced (the harness runs no collector
//! pass of its own), and what the scripted event repaired is checked against
//! the event's own set.
//!
//! # No silent heal (M5)
//!
//! Every attach of an unprovoked iteration (and of a `Gc` or `Stray` one)
//! asserts `uncondemn_after_send`, `remote_gc.repair.{queued,done,lost}`,
//! `state/gc/lost` and `ReferencedObjectLost` are all zero or absent before
//! it detaches.
//!
//! # Negative controls
//!
//! `control_*` below: a deliberately lost commit, a segment removed with no
//! DELETE of the system's own (an unlogged removal of a referenced object),
//! and the repair disabled (a hook that fails `sync.repair.before_put`) in a
//! scripted-event iteration each turn the cell red. The early-steal control is
//! not here: this cell runs on the real clock (the lease takeover after a kill
//! is `--steal`, counted), so an early steal is X2's F3 control
//! (`exit2_x2::control_an_early_steal_turns_f3_red`, virtual clock).

#![cfg(all(feature = "testsupport", feature = "crashpoints"))]

#[path = "exit2/minio/mod.rs"]
mod minio;
mod wire_k;
#[path = "exit2/x1/mod.rs"]
mod x1;
#[allow(dead_code, reason = "the X1 cell uses a part of the X2 helpers")]
#[path = "exit2/x2/mod.rs"]
mod x2;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::os::unix::process::ExitStatusExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunix_crypto::keyring::Unlock;
use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, CryptoMode, VolumeUuid};
use lunix_fsck::Credentials;
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::{DetachBody, Secret};
use lunix_iface::gc::GcControl as _;
use lunix_iface::index::ChunkIndex as _;
use lunix_iface::store::{CommitStore, CondemnedState, GcStateStore, SegmentStore};
use lunix_journal::DEFAULT_MARK_IDLE;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::import::{
    import, ImportCredential, ImportError, ImportPorts, ImportRequest, NoImportPoints,
};
use lunix_sync::lease::{AcquireError, FsLeaseOwn, LeaseOwn as _};
use lunix_sync::publish::{FsLocalObjects, PublishPoints};
use lunix_sync::reconcile::ReconcileError;
use lunixd::bucket::{BackendFactory as _, BackendKind};
use lunixd::stack::{
    attach_backend, backend_status, probe_volume, AddOpen, AddRequest, AttachBackendError,
    AttachCredential, BackendAttach, BackendAttached, Graveyard, LeaseMode, LeaseSetup,
    StackLiveSet, VolumeStack,
};
use lunixd::testsupport::{
    close, AssumeAuthority, Driver, MapRegistrar, Scratch, TestRng, TestVolume, VolumeBuilder,
};
use x1::dirbucket::{DirBucket, DirHost};
use x1::plan::{self, Op};
use x2::inv::{self, Snap};

const URL: &str = "s3://test-bucket/vol";

/// The volume's size: the workload and the oracle cover the first
/// `plan::SIZE` bytes of it; on MinIO (X1-B) the volume is 4 GiB (plan M17).
fn vol_size() -> u64 {
    if minio::enabled() {
        4 << 30
    } else {
        plan::SIZE
    }
}
const CHILD_ENV: &str = "LUNIX_X1_SPEC";

// ------------------------------------------------------- the point lists

/// The five points of the repair queue and the three of the lost-list marker
/// (run A): reachable only by the scripted events, counted in provoked
/// iterations only. The other provoked kinds follow.
const PROVOKED_REPAIR: [&str; 5] = [
    "sync.repair.before_put",
    "sync.repair.after_put",
    "sync.repair.after_head",
    "gc.remote.repair.before_unlist",
    "gc.remote.repair.after_unlist",
];
const PROVOKED_LOST: [&str; 3] = [
    "gc.lost.after_marker",
    "gc.lost.before_clear",
    "gc.lost.after_clear",
];
/// The collector's proposals and deletes, counted in `Prov::Gc` iterations
/// only. The work phase of such an iteration is an overwrite-heavy local
/// volume with the collector at its floor settings (a pass every few seconds,
/// the smallest grace, recheck-only passes on): the engine's table finds dead
/// segments and offers them (`gc.propose.*`, through the condemned list's write,
/// `gc.condemn.after_list_write`; two cuts age a dead segment at
/// the default `retain_last`, and 1 would make the bucket fsck, which assumes
/// 2, warn on `chain_floor`), and the local deletes follow after the grace.
/// It is the work phase because a volume with a backend never takes an offer:
/// the publisher's window is a pin. These points are armed in the work phase.
const PROVOKED_GC_WORK: [&str; 17] = [
    "gc.propose.before_list_write",
    "gc.condemn.after_list_write",
    "gc.propose.after_list_write",
    "gc.propose.after_flags",
    "gc.delete.before_unlink",
    "gc.delete.after_unlink",
    "gc.delete.after_dirsync",
    "gc.commit_delete.before_unlink",
    "gc.recheck.before_delete",
    "store.delete.before_unlink",
    "store.delete.after_unlink",
    "store.delete.after_dirsync",
    "store.segment_delete.before_unlink",
    "store.segment_delete.after_unlink",
    "store.segment_delete.after_dirsync",
    "index.retire.before_swap",
    "index.retire.after_swap",
];
/// The rest of the collector's: the remote half's deletes, reached by the
/// attach tenures of a `Gc` iteration (remote grace 15 s, the same settings)
/// once the overwrites have made dead objects, armed in the first attach.
const PROVOKED_GC_ATTACH: [&str; 6] = [
    "gc.remote.before_delete_batch",
    "gc.remote.after_delete_batch",
    "gc.remote.commit_delete.after",
    "gc.remote.after_forget",
    "reap.before_send",
    "reap.after_send",
];
/// The recovery's sweep of a stray temp file: reached when one stands in the
/// volume (what an earlier kill leaves), counted in `Prov::Stray` iterations
/// only (the cell plants it and asserts the sweep removed it).
const PROVOKED_STRAY: [&str; 3] = [
    "store.leftover.before_unlink",
    "store.leftover.after_unlink",
    "store.leftover.after_dirsync",
];
/// The stray the `Stray` iterations plant under the volume directory.
const STRAY: &str = "state/x1-stray.tmp";

/// Points that no iteration of this cell reaches, with the reason for each. An
/// exemption is explicit: the cell asserts every name is a registered point
/// (`x1_exempt_list_is_registered`), and a registered point that is neither
/// here, nor a provoked one, nor hit three times fails the cell, so a new
/// point is red until it is listed or reached.
const EXEMPT: &[(&str, &str)] = &[
    // The device layer: no block device in process.
    (
        "ublk.after_fetch",
        "the ublk queue runs only under a real device (X1-C, root)",
    ),
    (
        "ublk.after_update_size",
        "the ublk queue runs only under a real device (X1-C, root)",
    ),
    (
        "ublk.before_commit",
        "the ublk queue runs only under a real device (X1-C, root)",
    ),
    // The collector's deletes, local and remote, are provoked (`Prov::Gc`);
    // what its settings did not reach in the work and attach tenures of such an
    // iteration is here. The phase 1 kill loops (`stack_gc_kill`) cover them.
    (
        "gc.urgent.after_mark",
        "the urgent pass runs only under space pressure (a full local store)",
    ),
    (
        "index.adopt_local.after_swap",
        "adopting a local run follows a compacted run the collector's provocation did not make (not reached in the calibration of the collector iteration)",
    ),
    (
        "compact.fetch.after_get",
        "compaction of a remote segment needs a sparse remote segment past the remote grace; not reached in the collector iteration (X4 and the collector's own tests cover it)",
    ),
    // The cache tier's eviction: only past the cache's high watermark.
    (
        "evict.before_sidecar",
        "the evictor runs past the cache high watermark; these volumes are 8 MiB (X4 covers it)",
    ),
    (
        "evict.before_unlink",
        "the evictor runs past the cache high watermark; these volumes are 8 MiB (X4 covers it)",
    ),
    (
        "evict.after_unlink",
        "the evictor runs past the cache high watermark; these volumes are 8 MiB (X4 covers it)",
    ),
    (
        "slab.rewrite.after_copy",
        "the slab rewrite follows an eviction",
    ),
    (
        "slab.rewrite.after_swap",
        "the slab rewrite follows an eviction",
    ),
    // Set-aside reconcile: a restart whose local state diverges from a chain
    // another host extended; one host never diverges from itself.
    (
        "reconcile.after_adopt",
        "reconcile case (c)/(d): adopting a chain another host wrote (X2 F4, F6)",
    ),
    (
        "reconcile.after_journal",
        "reconcile set-aside of local state against another host's chain (X2 F4)",
    ),
    (
        "reconcile.after_cache_wipe",
        "reconcile set-aside of local state against another host's chain (X2 F4)",
    ),
    (
        "reconcile.after_index",
        "reconcile set-aside of local state against another host's chain (X2 F4)",
    ),
    (
        "reconcile.after_segments",
        "reconcile set-aside of local state against another host's chain (X2 F4)",
    ),
    (
        "reconcile.after_aside",
        "reconcile set-aside of local state against another host's chain (X2 F4)",
    ),
    (
        "reconcile.after_window",
        "reconcile set-aside of local state against another host's chain (X2 F4)",
    ),
    (
        "store.set_aside.before_rename",
        "set-aside of unpublished local state, only in the reconcile above",
    ),
    (
        "store.set_aside.after_rename",
        "set-aside of unpublished local state, only in the reconcile above",
    ),
    (
        "store.set_aside.after_dirsync",
        "set-aside of unpublished local state, only in the reconcile above",
    ),
];

/// The provocation that reaches `point` (`None`: an unprovoked point).
fn provoked_by(point: &str) -> Option<Prov> {
    if PROVOKED_REPAIR.contains(&point) {
        Some(Prov::Repair)
    } else if PROVOKED_LOST.contains(&point) {
        Some(Prov::Lost)
    } else if PROVOKED_GC_WORK.contains(&point) || PROVOKED_GC_ATTACH.contains(&point) {
        Some(Prov::Gc)
    } else if PROVOKED_STRAY.contains(&point) {
        Some(Prov::Stray)
    } else {
        None
    }
}

fn provoked(point: &str) -> bool {
    provoked_by(point).is_some()
}

/// The points a provocation arms.
fn provoked_points(prov: Prov) -> Vec<&'static str> {
    match prov {
        Prov::Repair => PROVOKED_REPAIR.to_vec(),
        Prov::Lost => PROVOKED_LOST.to_vec(),
        Prov::Gc => PROVOKED_GC_WORK
            .iter()
            .chain(PROVOKED_GC_ATTACH.iter())
            .copied()
            .collect(),
        Prov::Stray => PROVOKED_STRAY.to_vec(),
        Prov::None => Vec::new(),
    }
}

fn exempt(point: &str) -> bool {
    EXEMPT.iter().any(|(p, _)| *p == point)
}

/// The points of this build, as `lunixd --list-crashpoints` prints them.
fn list_crashpoints() -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_lunixd"))
        .arg("--list-crashpoints")
        .output()
        .expect("run lunixd --list-crashpoints");
    assert!(
        out.status.success(),
        "lunixd --list-crashpoints: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).expect("utf8");
    let v: Vec<String> = text.lines().map(str::to_owned).collect();
    assert!(!v.is_empty(), "no crash point listed");
    v
}

// ------------------------------------------------------------- the spec

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Work,
    Attach,
    Import,
    Check,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Work => "work",
            Kind::Attach => "attach",
            Kind::Import => "import",
            Kind::Check => "check",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "work" => Kind::Work,
            "attach" => Kind::Attach,
            "import" => Kind::Import,
            "check" => Kind::Check,
            other => panic!("unknown kind {other}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prov {
    None,
    Repair,
    Lost,
    /// Collector proposals and local deletes: the overwrite-heavy plan, provoked in the work phase (a volume with no
    /// backend yet: with one, the publisher's window is a pin and the engine
    /// offers nothing).
    Gc,
    /// A stray temp file planted before each attach.
    Stray,
}

impl Prov {
    fn name(self) -> &'static str {
        match self {
            Prov::None => "none",
            Prov::Repair => "repair",
            Prov::Lost => "lost",
            Prov::Gc => "gc",
            Prov::Stray => "stray",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "repair" => Prov::Repair,
            "lost" => Prov::Lost,
            "gc" => Prov::Gc,
            "stray" => Prov::Stray,
            _ => Prov::None,
        }
    }

    /// An iteration of the unscripted shape: kills at the ends of phases and
    /// the no-silent-heal counters at zero in every tenure.
    fn unscripted(self) -> bool {
        matches!(self, Prov::None | Prov::Stray | Prov::Gc)
    }
}

/// The plan of an iteration: the mixed one, or the overwrite-heavy one of a
/// `Gc` iteration.
fn ops_of(seed: u64, cs: u32, prov: Prov) -> Vec<Op> {
    match prov {
        Prov::Gc => plan::churn_plan(seed, cs),
        Prov::Lost => plan::lost_plan(seed, cs),
        Prov::None | Prov::Repair | Prov::Stray => plan::plan(seed, cs),
    }
}

/// What a provoked iteration's attach does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Plain,
    /// Repair: list a segment, publish, detach, DELETE it by hand.
    Seed,
    /// Repair or lost: the tenure that repairs or clears.
    Run,
}

#[derive(Clone, Debug)]
struct Spec {
    kind: Kind,
    role: Role,
    prov: Prov,
    voldir: PathBuf,
    bucket: PathBuf,
    progress: PathBuf,
    counts: PathBuf,
    mode: CryptoMode,
    cs: u32,
    seed: u64,
    passphrase: bool,
    key_file: Option<PathBuf>,
    integ_key: PathBuf,
    /// Ops of the plan run when the phase ends (absolute index).
    ops_to: usize,
    kill_end: bool,
    under_load: bool,
    /// Partition the bucket from this op on (and heal before a graceful end).
    partition_at: Option<usize>,
    /// The volume to import (hex) and where.
    uuid: [u8; 16],
    imp_dir: PathBuf,
    /// The add did not finish in an earlier phase: this one runs it again
    /// before the attach.
    redo_add: bool,
    /// The repair is disabled by a hook that fails `sync.repair.before_put`.
    no_repair: bool,
    /// Seconds a repair or a clearing pass may take.
    wait_s: u64,
    /// This phase is armed at a mark point: see `MARK_PAUSE`.
    mark_pause: bool,
}

fn mode_name(m: CryptoMode) -> &'static str {
    match m {
        CryptoMode::Plain => "plain",
        CryptoMode::Integrity => "integrity",
        CryptoMode::Encrypted => "encrypted",
    }
}

fn hex16(b: &[u8; 16]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Spec {
    fn write(&self, path: &Path) {
        let kf = self
            .key_file
            .as_ref()
            .map_or(String::new(), |p| p.display().to_string());
        let text = format!(
            "kind={}\nrole={}\nprov={}\nvoldir={}\nbucket={}\nprogress={}\ncounts={}\nmode={}\ncs={}\nseed={}\npassphrase={}\nkey_file={kf}\ninteg_key={}\nops_to={}\nkill_end={}\nunder_load={}\npartition_at={}\nuuid={}\nimp_dir={}\nredo_add={}\nno_repair={}\nwait_s={}\nmark_pause={}\n",
            self.kind.name(),
            match self.role {
                Role::Plain => "plain",
                Role::Seed => "seed",
                Role::Run => "run",
            },
            self.prov.name(),
            self.voldir.display(),
            self.bucket.display(),
            self.progress.display(),
            self.counts.display(),
            mode_name(self.mode),
            self.cs,
            self.seed,
            u8::from(self.passphrase),
            self.integ_key.display(),
            self.ops_to,
            u8::from(self.kill_end),
            u8::from(self.under_load),
            self.partition_at.map_or(-1, |p| i64::try_from(p).expect("op")),
            hex16(&self.uuid),
            self.imp_dir.display(),
            u8::from(self.redo_add),
            u8::from(self.no_repair),
            self.wait_s,
            u8::from(self.mark_pause),
        );
        std::fs::write(path, text).expect("write the spec");
    }

    fn read(path: &Path) -> Self {
        let text = std::fs::read_to_string(path).expect("read the spec");
        let m: BTreeMap<&str, &str> = text.lines().filter_map(|l| l.split_once('=')).collect();
        let g = |k: &str| *m.get(k).unwrap_or_else(|| panic!("spec key {k}"));
        let mut uuid = [0u8; 16];
        let h = g("uuid");
        for (i, b) in uuid.iter_mut().enumerate() {
            *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).expect("uuid hex");
        }
        let part: i64 = g("partition_at").parse().expect("partition_at");
        Self {
            kind: Kind::parse(g("kind")),
            role: match g("role") {
                "seed" => Role::Seed,
                "run" => Role::Run,
                _ => Role::Plain,
            },
            prov: Prov::parse(g("prov")),
            voldir: g("voldir").into(),
            bucket: g("bucket").into(),
            progress: g("progress").into(),
            counts: g("counts").into(),
            mode: match g("mode") {
                "plain" => CryptoMode::Plain,
                "integrity" => CryptoMode::Integrity,
                _ => CryptoMode::Encrypted,
            },
            cs: g("cs").parse().expect("cs"),
            seed: g("seed").parse().expect("seed"),
            passphrase: g("passphrase") == "1",
            key_file: (!g("key_file").is_empty()).then(|| g("key_file").into()),
            integ_key: g("integ_key").into(),
            ops_to: g("ops_to").parse().expect("ops_to"),
            kill_end: g("kill_end") == "1",
            under_load: g("under_load") == "1",
            partition_at: usize::try_from(part).ok(),
            uuid,
            imp_dir: g("imp_dir").into(),
            redo_add: g("redo_add") == "1",
            no_repair: g("no_repair") == "1",
            wait_s: g("wait_s").parse().expect("wait_s"),
            mark_pause: g("mark_pause") == "1",
        }
    }

    fn builder(&self, parent: &Path) -> VolumeBuilder {
        let b = VolumeBuilder::new(parent)
            .mode(self.mode)
            .chunk_size(self.cs)
            .size_bytes(vol_size())
            .small_journal(4);
        if self.passphrase {
            b.passphrase(PASSPHRASE)
        } else {
            b
        }
    }

    /// The credential an attach of this iteration's volume needs.
    fn credential(&self) -> AttachCredential {
        let pass = self
            .passphrase
            .then(|| Secret::new(PASSPHRASE.as_bytes().to_vec()));
        match self.mode {
            CryptoMode::Plain => AttachCredential::default(),
            CryptoMode::Integrity if pass.is_some() => AttachCredential {
                mode: Some(CryptoMode::Integrity),
                passphrase: pass,
                ..AttachCredential::default()
            },
            CryptoMode::Integrity => AttachCredential {
                mode: Some(CryptoMode::Integrity),
                key_file: Some(self.integ_key.clone()),
                ..AttachCredential::default()
            },
            CryptoMode::Encrypted => AttachCredential {
                passphrase: pass,
                key_file: self.key_file.clone(),
                ..AttachCredential::default()
            },
        }
    }

    fn fsck_credentials(&self) -> Credentials {
        match self.mode {
            CryptoMode::Plain => Credentials::default(),
            CryptoMode::Integrity | CryptoMode::Encrypted if self.passphrase => Credentials {
                key_file: None,
                passphrase: Some(Secret::new(PASSPHRASE.as_bytes().to_vec())),
            },
            CryptoMode::Integrity => Credentials {
                key_file: Some(self.integ_key.clone()),
                passphrase: None,
            },
            CryptoMode::Encrypted => Credentials {
                key_file: self.key_file.clone(),
                passphrase: None,
            },
        }
    }
}

const PASSPHRASE: &str = "x1-test-passphrase";

/// The journal writes a mark only when a flush raised its watermark and then
/// `mark_idle` passes with no newer durable record and no covering cut; the
/// workload's next cut or op comes at once. A phase armed at a
/// `journal.mark.` point waits this long after such a flush, so that the mark
/// is written. Every other phase keeps its timing.
const MARK_PAUSE: Duration = DEFAULT_MARK_IDLE.saturating_mul(4);
const MARK_POINTS: &str = "journal.mark.";

/// Set in a child process whose phase is armed at a mark point.
static MARK_ARMED: AtomicBool = AtomicBool::new(false);
/// A write (or discard, or write-zeroes) with no completed flush after it.
static UNFLUSHED: AtomicBool = AtomicBool::new(false);

/// After a completed flush was logged.
fn pause_for_mark() {
    if UNFLUSHED.swap(false, Ordering::SeqCst) && MARK_ARMED.load(Ordering::SeqCst) {
        std::thread::sleep(MARK_PAUSE);
    }
}

// ------------------------------------------------------------ progress log

/// One op's `write_seq` as far as the writer knows it: `Driver::issued` before
/// (`lo`) and after (`hi`) the op, so the number is in `(lo, hi]`. The
/// journal's marks take numbers too: `hi - lo <= 1` is exact (`hi`), a wider
/// range does not say which number was the op's. A flush takes none and is
/// logged as `(lo, lo]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seq {
    lo: u64,
    hi: u64,
}

/// The prefixes of the plan a commit with cut `cut` may hold.
#[derive(Debug, PartialEq, Eq)]
struct Allowed {
    prefixes: Vec<usize>,
    /// The one of them that only an op's open range allows.
    open: Option<usize>,
}

/// The ops whose number is certainly at or below `cut`; one more when that
/// op's range is open around the cut (`lo < cut < hi`: its number may lie on
/// either side; an exact range never is), or when the op in flight at the kill
/// (`in_flight` is `issued` before it, so its number is above that) could be in
/// it.
fn allowed_prefixes(seqs: &[Seq], in_flight: Option<u64>, cut: u64) -> Allowed {
    let k = seqs.iter().take_while(|s| s.hi <= cut).count();
    let mut a = Allowed {
        prefixes: vec![k],
        open: None,
    };
    if seqs.get(k).is_some_and(|s| s.lo < cut && cut < s.hi) {
        a.prefixes.push(k + 1);
        a.open = Some(k + 1);
    }
    if in_flight.is_some_and(|lo| cut > lo) {
        a.prefixes.push(k + 1);
    }
    a
}

/// What a phase did, as the progress file says (a killed process leaves it).
#[derive(Default, Debug, Clone)]
struct Prog {
    /// Ops begun in the current lineage.
    begun: usize,
    /// `issued` before the op begun last.
    begun_lo: u64,
    /// The `write_seq` of each completed op of the current lineage.
    seq_of: Vec<Seq>,
    /// Ops covered by a completed flush.
    flushed: usize,
    /// The newest published tip a process saw.
    published: u64,
    /// The last phase killed itself (not a crash point).
    selfkill: bool,
    /// The backend add returned.
    added: bool,
}

impl Prog {
    fn read(path: &Path) -> Self {
        Self::parse(&std::fs::read_to_string(path).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let mut p = Prog::default();
        for line in text.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            let num = |i: usize| -> u64 { f.get(i).and_then(|s| s.parse().ok()).expect(line) };
            match f[0] {
                "phase" => p.selfkill = false,
                "base" => {
                    // The device holds `k` ops; the recovery's last number is `r`.
                    let k = usize::try_from(num(1)).expect("base");
                    let r = num(2);
                    p.begun = k;
                    // An op in flight at the kill that the device holds (the
                    // plan runs one op at a time).
                    if k > p.seq_of.len() {
                        assert_eq!(k, p.seq_of.len() + 1, "two ops in flight: {line}");
                        p.seq_of.push(Seq {
                            lo: p.begun_lo,
                            hi: r,
                        });
                    }
                    p.seq_of.truncate(k);
                    // A kill can lose a mark (its number is taken before its
                    // record is written), and the recovery hands that number
                    // out again: an old `hi` may lie above the numbers of the
                    // next tenure. An op the device holds has its number at or
                    // below `r`, so every range is cut to `r`; the next tenure
                    // logs from `r` on, so the ranges stay in order.
                    for s in &mut p.seq_of {
                        s.hi = s.hi.min(r);
                        s.lo = s.lo.min(s.hi);
                    }
                    p.flushed = p.flushed.min(k);
                }
                "b" => {
                    p.begun = usize::try_from(num(1)).expect("op") + 1;
                    p.begun_lo = num(2);
                }
                "d" => {
                    let i = usize::try_from(num(1)).expect("op");
                    assert_eq!(i, p.seq_of.len(), "progress gap at op {i}");
                    p.seq_of.push(Seq {
                        lo: num(2),
                        hi: num(3),
                    });
                }
                "f" => p.flushed = usize::try_from(num(1)).expect("op") + 1,
                "p" => p.published = p.published.max(num(1)),
                "selfkill" => p.selfkill = true,
                "added" => p.added = true,
                _ => {}
            }
        }
        p
    }

    fn done(&self) -> usize {
        self.seq_of.len()
    }

    /// The lower bound of the op in flight at the kill, if one was.
    fn in_flight(&self) -> Option<u64> {
        (self.begun > self.seq_of.len()).then_some(self.begun_lo)
    }
}

/// The progress file's own lines around op `k` (the last op begun when
/// `None`): its tenure's `base` line, then from the op before through the op
/// after, numbered, to judge a case from the log alone.
fn lines_around(text: &str, k: Option<usize>) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    // The op a `b <i> <lo>` line begins.
    let begins =
        |l: &str| -> Option<usize> { l.strip_prefix("b ")?.split(' ').next()?.parse().ok() };
    let Some(at) = lines
        .iter()
        .rposition(|l| begins(l).is_some_and(|i| k.is_none_or(|k| i <= k)))
    else {
        return Vec::new();
    };
    let from = lines[..at]
        .iter()
        .rposition(|l| begins(l).is_some())
        .unwrap_or(at);
    let to = lines
        .iter()
        .enumerate()
        .skip(at + 1)
        .filter(|(_, l)| begins(l).is_some())
        .nth(1)
        .map_or(lines.len(), |(n, _)| n);
    let base = lines[..at]
        .iter()
        .rposition(|l| l.starts_with("base "))
        .filter(|n| *n < from);
    base.into_iter()
        .chain(from..to)
        .map(|n| format!("progress line {}: {}", n + 1, lines[n]))
        .collect()
}

struct Log(std::fs::File);

impl Log {
    fn open(path: &Path) -> Self {
        Self(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("progress file"),
        )
    }

    fn clone_handle(&self) -> Self {
        Self(self.0.try_clone().expect("progress handle"))
    }

    fn line(&mut self, s: &str) {
        self.0
            .write_all(format!("{s}\n").as_bytes())
            .expect("progress write");
    }
}

fn self_kill(log: &mut Log) -> ! {
    log.line("selfkill");
    // The hit counts so far reach the parent: it learns what a phase reaches.
    lunix_iface::crashpoint::dump_counts().expect("dump counts");
    // SIGKILL to this process: the same end a crash point gives.
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL)
        .expect("kill self");
    loop {
        std::thread::park();
    }
}

// ---------------------------------------------------------- the children

/// The child entry: does nothing unless this process was started by the cell.
#[test]
fn x1_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let spec = Spec::read(Path::new(&path));
    MARK_ARMED.store(spec.mark_pause, Ordering::SeqCst);
    match spec.kind {
        Kind::Work => child_work(&spec),
        Kind::Attach => child_attach(&spec),
        Kind::Import => child_import(&spec),
        Kind::Check => child_check(&spec),
    }
    lunix_iface::crashpoint::dump_counts().expect("dump counts");
}

fn volume_at(spec: &Spec) -> TestVolume {
    let parent = spec.voldir.parent().expect("parent");
    TestVolume::at(&spec.voldir, spec.builder(parent), spec.key_file.clone()).expect("the volume")
}

fn host_of(spec: &Spec, name: &str) -> (DirBucket, DirHost) {
    let b = DirBucket::open(&spec.bucket);
    let h = b.host(name);
    (b, h)
}

/// Runs ops `from..to` of the plan, logging each; `before` is called with the
/// index before each op (the partition window).
#[allow(
    clippy::too_many_arguments,
    reason = "one helper of the phases; a struct would only rename the arguments"
)]
fn run_ops(
    stack: &VolumeStack,
    d: &mut Driver,
    ops: &[Op],
    from: usize,
    to: usize,
    log: &mut Log,
    before: &mut dyn FnMut(usize),
    published: &mut u64,
) {
    for (i, op) in ops.iter().enumerate().take(to).skip(from) {
        before(i);
        let lo = d.issued().0;
        log.line(&format!("b {i} {lo}"));
        let st = match op {
            Op::Write { off, .. } => d.write(0, *off, &plan::data(op), false),
            Op::Append { k, .. } => {
                d.write(0, plan::LOG_START + k * plan::BLOCK, &plan::data(op), false)
            }
            Op::Discard { off, len } => d.discard(0, *off, u32::try_from(*len).expect("len")),
            Op::Zero { off, len } => d.write_zeroes(0, *off, u32::try_from(*len).expect("len")),
            Op::Flush => d.flush(0),
        };
        assert!(st.is_ok(), "op {i} {op:?}: {st:?}");
        let hi = if matches!(op, Op::Flush) {
            lo
        } else {
            d.issued().0
        };
        log.line(&format!("d {i} {lo} {hi}"));
        if matches!(op, Op::Flush) {
            log.line(&format!("f {i}"));
            pause_for_mark();
        } else {
            UNFLUSHED.store(true, Ordering::SeqCst);
        }
        if i % 16 == 15 {
            stack.engine.commit_now(true).expect("a cut");
        }
        if let Some(t) = stack.engine.async_status().authority_tip {
            if t.0 > *published {
                *published = t.0;
                log.line(&format!("p {}", t.0));
            }
        }
    }
}

/// A completed flush of everything done so far.
fn flush_all(d: &mut Driver, log: &mut Log, done: usize) {
    let st = d.flush(0);
    assert!(st.is_ok(), "final flush: {st:?}");
    if done > 0 {
        log.line(&format!("f {}", done - 1));
    }
    pause_for_mark();
}

fn arm_partition<'a>(host: &'a DirHost, spec: &'a Spec) -> impl FnMut(usize) + 'a {
    let at = spec.partition_at;
    move |i: usize| {
        if Some(i) == at {
            host.partition();
        }
    }
}

fn child_work(spec: &Spec) {
    let mut log = Log::open(&spec.progress);
    log.line("phase work");
    let vol = volume_at(spec);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let stack = vol
        .open_with(|p| {
            p.clock = Some(Arc::clone(&clock));
            if spec.prov == Prov::Gc {
                fast_local_gc(p);
            }
        })
        .expect("open");
    let (_bucket, host) = host_of(spec, "host0");
    let ops = ops_of(spec.seed, spec.cs, spec.prov);
    let mut published = 0u64;
    let prefill = (spec.ops_to / 3).max(4);
    {
        let mut d = Driver::new(&stack).expect("driver");
        run_ops(
            &stack,
            &mut d,
            &ops,
            0,
            prefill,
            &mut log,
            &mut |_| {},
            &mut published,
        );
        flush_all(&mut d, &mut log, prefill);
    }
    stack.engine.commit_now(true).expect("a cut before the add");
    let lease = host
        .lease_deps(
            "main",
            URL,
            &vol.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
            Arc::new(FsLeaseOwn::new(&vol.voldir)),
        )
        .expect("lease deps");
    let mut cfg = AddConfig::new("main", URL, 1 << 20);
    cfg.ack_plain = spec.mode == CryptoMode::Plain;
    let req = AddRequest::new(
        cfg,
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    let mut next = prefill;
    if spec.prov == Prov::Gc {
        next = provoke_collector(&stack, &ops, next, &mut log, &mut published, spec.wait_s);
    }
    if spec.under_load {
        // The load runs before the add starts and until it returns.
        let stop = std::sync::atomic::AtomicBool::new(false);
        let started = AtomicUsize::new(0);
        let reached = std::thread::scope(|sc| {
            let (stop, started, st, ops) = (&stop, &started, &stack, &ops);
            let mut lg = log.clone_handle();
            let load = sc.spawn(move || {
                let mut d = Driver::new(st).expect("driver");
                let mut i = next;
                let mut published = 0u64;
                while !stop.load(Ordering::SeqCst) && i < ops.len() {
                    run_ops(
                        st,
                        &mut d,
                        ops,
                        i,
                        i + 1,
                        &mut lg,
                        &mut |_| {},
                        &mut published,
                    );
                    i += 1;
                    started.store(i, Ordering::SeqCst);
                }
                i
            });
            while started.load(Ordering::SeqCst) < next + 3 && !load.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let r = stack.run_add(req);
            stop.store(true, Ordering::SeqCst);
            let reached = load.join().expect("the load thread");
            r.expect("the add under load");
            reached
        });
        next = reached;
    } else {
        stack.run_add(req).expect("the add");
    }
    log.line("added");
    let to = spec.ops_to.max(next + 4);
    let mut part = arm_partition(&host, spec);
    {
        let mut d = Driver::new(&stack).expect("driver");
        run_ops(
            &stack,
            &mut d,
            &ops,
            next,
            to,
            &mut log,
            &mut part,
            &mut published,
        );
        if spec.kill_end {
            self_kill(&mut log);
        }
        flush_all(&mut d, &mut log, to);
    }
    host.heal();
    close(stack).expect("the local detach");
    log.line("end");
}

/// The collector's settings of a `Gc` iteration's work phase: the smallest
/// local grace it takes, a pass a second, the engine's offers on.
fn fast_local_gc(p: &mut lunixd::stack::OpenParams) {
    p.gc = Some(lunix_gc::GcConfig {
        pass_interval: Duration::from_secs(10),
        busy_interval: Duration::from_secs(5),
        fast_recheck: Some(Duration::from_secs(1)),
        fast_recheck_always: true,
        ..lunix_gc::GcConfig::daemon()
    });
    p.gc_condemn_on_cut = lunix_engine::CondemnOnCut::On;
    p.gc_fast_recheck = lunixd::stack::FastRecheck::On(Duration::from_secs(1));
    p.tweak = Some(Arc::new(|c: &mut lunix_engine::EngineConfig| {
        if let Some(g) = &mut c.gc_params {
            g.read_timeout = Duration::ZERO;
            g.grace = Duration::from_secs(10);
        }
    }));
}

/// The provocation of a `Gc` iteration (S8 style), on the local volume of the
/// work phase (the overwrite-heavy plan): rounds of four
/// writes, a flush and a cut, one a second, until the engine's table finds the
/// older segments dead and offers them (`gc.propose.*`), the collector
/// condemns them and, after the grace, deletes one (`gc.delete.*`,
/// `store.delete.*`); then no more writes. Nothing is forced. Fails when no
/// segment was proposed in `wait_s`. Returns the next op of the plan.
fn provoke_collector(
    stack: &VolumeStack,
    ops: &[Op],
    from: usize,
    log: &mut Log,
    published: &mut u64,
    wait_s: u64,
) -> usize {
    let mut d = Driver::new(stack).expect("driver");
    let g0 = stack.engine.gc_status_handle().get().reclaim;
    let t0 = Instant::now();
    let mut next = from;
    let mut rounds = 0u32;
    loop {
        let r = stack.engine.gc_status_handle().get().reclaim;
        let condemned = r.proposal_condemned > g0.proposal_condemned;
        if condemned && r.proposal_deleted > g0.proposal_deleted {
            break;
        }
        if t0.elapsed() >= Duration::from_secs(wait_s) {
            assert!(
                condemned,
                "no segment was proposed in {wait_s} s of overwrites ({rounds} rounds): {r:?}"
            );
            break;
        }
        if rounds < 12 {
            assert!(next + 4 <= ops.len(), "the plan ran out before a proposal");
            run_ops(
                stack,
                &mut d,
                ops,
                next,
                next + 4,
                log,
                &mut |_| {},
                published,
            );
            next += 4;
            rounds += 1;
            flush_all(&mut d, log, next);
            stack.engine.commit_now(true).expect("a cut");
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    // One more grace: the commits below the floor are condemned too, and go.
    let commits = || CommitStore::list(&stack.store).expect("commits").len();
    let peak = commits();
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_secs(20) && commits() >= peak {
        std::thread::sleep(Duration::from_secs(1));
    }
    let r = stack.engine.gc_status_handle().get().reclaim;
    println!(
        "x1-a gc: {} offered, {} rejected for pins, {} condemned, {} deleted after a proposal in {:.1} s ({rounds} rounds)",
        r.proposals_offered - g0.proposals_offered,
        r.proposal_rejected_pins - g0.proposal_rejected_pins,
        r.proposal_condemned - g0.proposal_condemned,
        r.proposal_deleted - g0.proposal_deleted,
        t0.elapsed().as_secs_f64()
    );
    next
}

/// The add of an earlier phase did not finish (the work child was killed
/// before it returned): the operator runs `backend add` again, with no load.
fn redo_add(spec: &Spec, host: &DirHost, log: &mut Log) {
    let vol = volume_at(spec);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let mut cfg = AddConfig::new("main", URL, 1 << 20);
    cfg.ack_plain = spec.mode == CryptoMode::Plain;
    let own: Arc<dyn lunix_sync::lease::LeaseOwn> = Arc::new(FsLeaseOwn::new(&vol.voldir));
    let stack = match vol.open_with(|p| p.clock = Some(Arc::clone(&clock))) {
        Ok(s) => s,
        // The CONFIG names the backend already: only an attach (a lease)
        // opens the volume, as the daemon's restart does; the attach finishes
        // the add (class C).
        Err(e) if format!("{e:?}").contains("BackendWithoutAuthority") => {
            log.line("added");
            return;
        }
        // The add is past its flip with no CONFIG naming the backend (class
        // B): the open needs the lease, and the add resumes on it, as the
        // daemon's restart does.
        Err(e) if format!("{e:?}").contains("past its flip") => {
            let probe = probe_volume(&spec.voldir, &spec.credential()).expect("probe");
            let lease = host
                .lease_deps(
                    "main",
                    URL,
                    &vol.uuid,
                    probe.unlocked.crypto().meta().clone(),
                    Arc::clone(&clock),
                    Arc::clone(&own),
                )
                .expect("lease deps");
            vol.open_with(|p| {
                p.clock = Some(Arc::clone(&clock));
                p.add = Some(AddOpen {
                    cfg: cfg.clone(),
                    lease,
                });
            })
            .expect("open the class B volume with its lease")
        }
        Err(e) => panic!("open for the add again: {e:?}"),
    };
    let lease = host
        .lease_deps(
            "main",
            URL,
            &vol.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
            own,
        )
        .expect("lease deps");
    let req = AddRequest::new(
        cfg,
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add again");
    close(stack).expect("the local detach after the add");
    log.line("added");
}

fn attach_request(spec: &Spec, voldir: &Path, host: &DirHost, mode: LeaseMode) -> BackendAttach {
    let parent = voldir.parent().expect("parent");
    let tv = TestVolume::at(voldir, spec.builder(parent), spec.key_file.clone()).expect("volume");
    let cred = spec.credential();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let mut op = tv.params();
    op.credential = cred.clone();
    op.clock = Some(Arc::clone(&clock));
    let probe = probe_volume(voldir, &cred).expect("probe");
    let lease = LeaseSetup {
        owner: host.owner(),
        config: wire_k::lease_config(),
        own: Arc::new(FsLeaseOwn::new(voldir)),
        audit: Arc::new(wire_k::NullAudit),
    };
    let mut a = BackendAttach::with_graveyard(
        op,
        probe,
        Arc::new(host.clone()),
        lease,
        Graveyard::new(Arc::new(|| false)),
    );
    a.mode = mode;
    a.poll = Duration::from_millis(100);
    a
}

/// The attach of a volume of this iteration: `first` (`Reclaim` takes this
/// host's own lease, proven by `state/lease-own`), else `Steal` when the lease
/// is held (the killed holder is gone; a steal is counted by the cell). Every
/// other refusal fails the cell: a steal would hide a wrong one.
fn attach_tenure(
    spec: &Spec,
    voldir: &Path,
    host: &DirHost,
    first: LeaseMode,
    tune: &dyn Fn(&mut BackendAttach),
) -> (BackendAttached, bool) {
    let mut req = attach_request(spec, voldir, host, first);
    tune(&mut req);
    match attach_backend(req) {
        Ok(a) => (a, false),
        Err(e) => {
            // Nothing of the failed attach may be left (checked at once, no
            // sleep): a stack that is still alive is a zombie that could put
            // commits or renew with the lease it lost.
            let ops_at_error = host.op_count();
            let text = e.to_string();
            assert!(
                matches!(
                    e,
                    AttachBackendError::Reconcile(ReconcileError::Lease(
                        AcquireError::LeaseHeld { .. }
                    ))
                ),
                "the attach failed with something other than LeaseHeld: {text}; {}",
                lease_state(spec, voldir, host)
            );
            nothing_left_of(voldir, host, ops_at_error, &text);
            println!("x1-a busy: a failed first attach left no LOCK, no engine thread and no call ({text})");
            let mut req = attach_request(spec, voldir, host, LeaseMode::Steal);
            tune(&mut req);
            (
                attach_backend(req).unwrap_or_else(|e2| {
                    panic!(
                        "the steal attach failed: {e2} (first: {text}); this process is {}, \
                         the holders of the volume's files: {}",
                        std::process::id(),
                        open_holders(voldir)
                    )
                }),
                true,
            )
        }
    }
}

/// The standing lease body and this directory's `lease-own` entries, for a
/// failure message. It reports what it cannot read instead of failing.
fn lease_state(spec: &Spec, voldir: &Path, host: &DirHost) -> String {
    let body = probe_volume(voldir, &spec.credential())
        .map_err(|e| e.to_string())
        .and_then(|probe| {
            let meta = probe.unlocked.crypto().meta().clone();
            let parent = voldir.parent().expect("parent");
            let tv = TestVolume::at(voldir, spec.builder(parent), spec.key_file.clone())
                .map_err(|e| e.to_string())?;
            let be = host
                .open("main", URL, BackendKind::Lease, Arc::new(SystemClock))
                .map_err(|e| e.to_string())?
                .for_volume(&tv.uuid);
            let key = be.volume_key("lease").map_err(|e| e.to_string())?;
            let got = be.get(&key, 4096).map_err(|e| e.to_string())?;
            let lease = meta.open_lease(&got.body).map_err(|e| e.to_string())?;
            let own = FsLeaseOwn::new(voldir).load().map_err(|e| e.to_string())?;
            Ok(format!(
                "lease {lease:?}, recorded in lease-own: {}",
                own.holds(&got.body)
            ))
        })
        .unwrap_or_else(|e| format!("lease not read: {e}"));
    let own = FsLeaseOwn::new(voldir).load().map_or_else(
        |e| format!("not read: {e}"),
        |r| {
            let epochs: Vec<u64> = r.entries().iter().map(|e| e.epoch).collect();
            format!("{epochs:?}")
        },
    );
    format!("{body}; lease-own entry epochs: {own}")
}

/// Set by a replay: the process holds one iteration, so the whole-process
/// checks (thread names) are exact.
static SOLO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A child process holds one iteration; so does a replay.
fn solo() -> bool {
    std::env::var_os(CHILD_ENV).is_some() || SOLO.load(Ordering::SeqCst)
}

/// The threads of this process whose name an engine, publisher, lease or
/// collector gives them (`lunix...`).
fn engine_threads() -> Vec<String> {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
        .map(|c| c.trim().to_owned())
        .filter(|c| c.starts_with("lunix"))
        .collect()
}

/// After an attach returned `Err`: `LOCK` is free, no engine-named thread is
/// left, and the handle's op log has no entry past the error. The steal that
/// follows must not meet `Busy` from a late engine.
fn nothing_left_of(voldir: &Path, host: &DirHost, ops_at_error: usize, why: &str) {
    // A forked child another iteration is starting holds a copy of every
    // descriptor until its exec: a process that runs several iterations looks
    // for a moment longer, a solo one not at all.
    let patience = if solo() {
        Duration::ZERO
    } else {
        Duration::from_secs(1)
    };
    let t0 = Instant::now();
    loop {
        let free = match std::fs::File::open(voldir.join("LOCK")) {
            Ok(f) => {
                let ok =
                    rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive)
                        .is_ok();
                if ok {
                    let _ = rustix::fs::flock(&f, rustix::fs::FlockOperation::Unlock);
                }
                ok
            }
            Err(_) => true,
        };
        if free {
            break;
        }
        assert!(
            t0.elapsed() < patience,
            "the failed attach ({why}) left LOCK held; this process is {}, holders: {}",
            std::process::id(),
            open_holders(voldir)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    if solo() {
        let left = engine_threads();
        assert!(
            left.is_empty(),
            "the failed attach ({why}) left engine threads running: {left:?}"
        );
    }
    let after = host.op_count();
    let calls = if minio::enabled() {
        // The gate counts, it does not log each call.
        Vec::new()
    } else {
        host.ops()
            .iter()
            .skip(ops_at_error)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        after, ops_at_error,
        "the failed attach ({why}) left a stack that went on calling the bucket: {calls:?}"
    );
}

/// The processes that hold a file of `dir` open (the evidence of a busy
/// volume): `pid:exe` of each, from `/proc`.
fn open_holders(dir: &Path) -> String {
    let mut out = Vec::new();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return "unknown".into();
    };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(p.path().join("fd")) else {
            continue;
        };
        let n = fds
            .flatten()
            .filter_map(|f| std::fs::read_link(f.path()).ok())
            .filter(|l| l.starts_with(dir))
            .count();
        if n > 0 {
            let state = std::fs::read_to_string(p.path().join("stat"))
                .ok()
                .and_then(|t| t.split(' ').nth(2).map(str::to_owned))
                .unwrap_or_default();
            out.push(format!("{pid}({state}, {n} files)"));
        }
    }
    out.join(" ")
}

/// The prefix of the plan the device holds after a restart: at least the
/// flushed one, at most the ops begun.
fn find_prefix(ops: &[Op], from: usize, to: usize, device: &[u8]) -> Option<usize> {
    let mut state = plan::state_after(ops, from);
    let mut k = from;
    loop {
        if state == device {
            return Some(k);
        }
        let op = ops.get(k).filter(|_| k < to)?;
        apply(&mut state, op);
        k += 1;
    }
}

fn apply(state: &mut [u8], op: &Op) {
    let r = |off: u64, len: u64| {
        let a = usize::try_from(off).expect("off");
        a..a + usize::try_from(len).expect("len")
    };
    match op {
        Op::Write { off, len, .. } => state[r(*off, *len)].copy_from_slice(&plan::data(op)),
        Op::Append { k, .. } => {
            state[r(plan::LOG_START + k * plan::BLOCK, plan::BLOCK)]
                .copy_from_slice(&plan::data(op));
        }
        Op::Discard { off, len } | Op::Zero { off, len } => state[r(*off, *len)].fill(0),
        Op::Flush => {}
    }
}

/// The segments the newest FULL that introduced any names (none: a cut with
/// no new data follows the last one that did).
fn newest_new_segments(stack: &VolumeStack) -> Vec<lunix_format::SegId> {
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let mut fulls = Vec::new();
    for info in CommitStore::list(&stack.store).expect("commits") {
        let bytes = CommitStore::get(&stack.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            fulls.push(f);
        }
    }
    fulls.sort_by_key(|f| f.common.commit_seq);
    fulls
        .into_iter()
        .rev()
        .map(|f| f.new_segments)
        .find(|n| !n.is_empty())
        .unwrap_or_default()
}

fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !done() {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "timed out after {secs} s: {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What the repair path did in a scripted tenure, against the keys the
/// scripted event owns. The engine's repair queue shows counts only, so the
/// keys come from the tenure's own op log: an object PUT again after a DELETE
/// of it in this tenure is a repair of it (the scripted DELETE of the repair
/// event was made by another process, so its key is the event's set).
struct RepairWatch {
    /// The `segments/<id>` paths of the scripted event (empty: none).
    scripted: Vec<String>,
    /// `repair.queued` has reached zero since the event resolved.
    zero: bool,
    /// Keys PUT after a DELETE in this tenure, when the event resolved.
    at_clear: BTreeSet<String>,
}

impl RepairWatch {
    fn new(scripted: Vec<String>) -> Self {
        Self {
            scripted,
            zero: false,
            at_clear: BTreeSet::new(),
        }
    }

    /// The scripted event resolved: remember the keys repaired so far.
    fn resolved(&mut self, host: &DirHost) {
        self.at_clear = repaired_after_delete(host);
    }

    /// Red when a repair outside the scripted set shows, or the queue rises
    /// again after it reached zero.
    fn sample(&mut self, a: &BackendAttached, host: &DirHost, what: &str) {
        let st = backend_status(&a.stack).expect("a backend volume");
        let r = st.remote_gc.repair;
        let keys = repaired_after_delete(host);
        let stray = unscripted(&keys, &self.scripted);
        assert!(
            stray.is_empty(),
            "{what}: an object outside the scripted event was repaired (PUT after a DELETE of it in this tenure): {stray:?}; scripted {:?}; repair {r:?}; at marker clear {:?}",
            self.scripted,
            self.at_clear
        );
        assert!(
            r.lost == 0 && r.done <= u64::try_from(self.scripted.len()).expect("count"),
            "{what}: repair counters beyond the scripted event: {r:?}, scripted {:?}",
            self.scripted
        );
        assert!(
            !(self.zero && r.queued > 0),
            "{what}: repair.queued rose to {} after it reached 0 (repair {r:?}, keys put again after a delete {keys:?}, at marker clear {:?})",
            r.queued,
            self.at_clear
        );
        if self.zero {
            assert!(
                keys.is_superset(&self.at_clear),
                "{what}: a key repaired at the marker clear vanished from the log"
            );
        }
        if r.queued == 0 {
            self.zero = true;
        }
    }
}

/// The keys outside the scripted event's `segments/<id>` paths.
fn unscripted<'a>(keys: &'a BTreeSet<String>, scripted: &[String]) -> Vec<&'a String> {
    keys.iter()
        .filter(|k| !scripted.iter().any(|s| k.ends_with(s.as_str())))
        .collect()
}

/// The keys of this host handle's op log that were PUT (applied) after an
/// applied DELETE of the same key (single or batch).
fn repaired_after_delete(host: &DirHost) -> BTreeSet<String> {
    puts_after_delete(host.ops())
}

/// [`repaired_after_delete`] over an op log.
fn puts_after_delete(ops: Vec<lunix_s3fault::OpRecord>) -> BTreeSet<String> {
    let mut deleted: BTreeSet<String> = BTreeSet::new();
    let mut out = BTreeSet::new();
    for r in ops.into_iter().filter(|r| r.applied) {
        match r.kind {
            lunix_s3fault::OpKind::Delete => {
                deleted.insert(r.key);
            }
            lunix_s3fault::OpKind::DeleteBatch => deleted.extend(r.applied_keys),
            lunix_s3fault::OpKind::Put if deleted.remove(&r.key) => {
                out.insert(r.key);
            }
            _ => {}
        }
    }
    out
}

/// The detach of a scripted tenure: it answers `NotDurable` while a repair is
/// pending or the marker stands (the stack goes on serving; the operator asks
/// again). Asked again on the engine's own schedule (no pass is forced) until
/// it releases or `secs` pass; every answer is checked against the scripted
/// event.
fn detach_when_durable(
    a: BackendAttached,
    secs: u64,
    host: &DirHost,
    watch: &mut RepairWatch,
) -> DetachBody {
    let t0 = Instant::now();
    loop {
        let body = wire_k::detach_ref(&a, Duration::from_secs(60), true);
        watch.sample(&a, host, "at detach");
        if matches!(body, DetachBody::Released { .. }) || t0.elapsed() > Duration::from_secs(secs) {
            drop(a);
            return body;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn marker(voldir: &Path) -> bool {
    voldir.join("state/gc/lost").exists()
}

/// The condemned list of the volume names `rel` (a `segments/<id>` path).
fn list_names(stack: &VolumeStack, rel: &str) -> bool {
    match stack.store.condemned_state().expect("state") {
        CondemnedState::List(f) => CondemnedList::from_file(&f).is_some_and(|l| {
            l.entries.keys().any(|k| match k {
                ObjectRef::Segment(s) => lunix_format::paths::segment(*s) == rel,
                _ => false,
            })
        }),
        _ => false,
    }
}

struct DenyRepair;

impl PublishPoints for DenyRepair {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if name == "sync.repair.before_put" {
            return Err(lunix_iface::Error::Io(std::io::Error::other(
                "the repair is disabled (negative control)",
            )));
        }
        Ok(())
    }
}

fn child_attach(spec: &Spec) {
    let mut log = Log::open(&spec.progress);
    log.line("phase attach");
    let (_bucket, host) = host_of(spec, "host0");
    let voldir = spec.voldir.clone();
    let ops = ops_of(spec.seed, spec.cs, spec.prov);
    let prog = Prog::read(&spec.progress);
    if spec.redo_add {
        redo_add(spec, &host, &mut log);
    }
    let damaged = spec.progress.with_extension("damaged");
    if spec.prov == Prov::Lost && spec.role == Role::Run && !damaged.exists() {
        std::fs::write(voldir.join("state/gc/condemned"), b"not a list").expect("damage the list");
        std::fs::write(&damaged, b"").expect("note the damage");
    }
    if spec.prov == Prov::Stray {
        // What an earlier kill leaves behind (a temp file of a rename that
        // never came): the recovery's sweep removes it (`store.leftover.*`).
        std::fs::write(voldir.join(STRAY), b"a stray").expect("a stray temp file");
    }
    let no_repair = spec.no_repair;
    let tune = move |r: &mut BackendAttach| {
        if matches!(spec.prov, Prov::Repair | Prov::Lost) {
            // A short remote grace: the passes reach the entry in seconds.
            r.gc.grace = Duration::from_secs(15);
        }
        if spec.prov == Prov::Gc {
            // The same, and the collector's fast settings of the work phase.
            r.gc.grace = Duration::from_secs(15);
            fast_local_gc(&mut r.open);
        }
        if no_repair {
            r.publish_points = Arc::new(DenyRepair);
        }
    };
    let (a, _stolen) = attach_tenure(spec, &voldir, &host, LeaseMode::Reclaim, &tune);
    if spec.prov == Prov::Stray {
        assert!(
            !voldir.join(STRAY).exists(),
            "the recovery's sweep left the stray temp file"
        );
    }
    let mut published = prog.published;
    // The restart reads the device: it holds a prefix of the plan, at least
    // the flushed one.
    let mut d = Driver::new(&a.stack).expect("driver");
    let device = d.read_all(plan::SIZE).expect("the device reads");
    let k = find_prefix(&ops, prog.flushed, prog.begun.max(prog.done()), &device).unwrap_or_else(|| {
        panic!(
            "the device after a restart is no prefix of the plan between the flushed {} and the begun {} ops",
            prog.flushed, prog.begun
        )
    });
    // Not `issued()`: a mark of this tenure may have fired already.
    let recovered = a
        .stack
        .engine
        .recovery_report()
        .next_seq
        .0
        .saturating_sub(1);
    log.line(&format!("base {k} {recovered}"));
    let to = spec.ops_to.max(k + 2);
    let mut part = arm_partition(&host, spec);
    // What the scripted event of this tenure owns, and whether it resolved.
    let mut scripted: Vec<String> = Vec::new();
    let mut resolved = false;
    match (spec.prov, spec.role) {
        (Prov::Repair, Role::Seed) => {
            run_ops(
                &a.stack,
                &mut d,
                &ops,
                k,
                to,
                &mut log,
                &mut |_| {},
                &mut published,
            );
            flush_all(&mut d, &mut log, to);
            a.stack.engine.commit_now(true).expect("a cut");
            // A cut with no new data introduces no segment: more ops, until
            // one does.
            let mut to = to;
            while newest_new_segments(&a.stack).is_empty() {
                assert!(to + 8 <= ops.len(), "the plan ran out before a segment");
                run_ops(
                    &a.stack,
                    &mut d,
                    &ops,
                    to,
                    to + 8,
                    &mut log,
                    &mut |_| {},
                    &mut published,
                );
                to += 8;
                flush_all(&mut d, &mut log, to);
                a.stack.engine.commit_now(true).expect("a cut");
            }
            let seg = *newest_new_segments(&a.stack)
                .first()
                .expect("a FULL introduced a segment");
            let size = SegmentStore::size(&a.stack.store, seg)
                .expect("size")
                .expect("local");
            let mut list = CondemnedList::default();
            list.entries.insert(
                ObjectRef::Segment(seg),
                CondemnedEntry {
                    condemned_at: lunix_format::TimeMs(1),
                    bytes: size,
                },
            );
            a.stack
                .store
                .store_condemned(&list.to_file().expect("encode"))
                .expect("the list is stored");
            let rel = lunix_format::paths::segment(seg);
            std::fs::write(spec.progress.with_extension("seg"), &rel).expect("seg note");
            let tip = a.stack.engine.tip().0;
            wait_for("the cut is published", 60, || {
                a.stack.engine.async_status().authority_tip == Some(tip)
            });
            drop(d);
            let tip_now = a.stack.engine.tip().0;
            let body = wire_k::detach_release(a);
            assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
            log.line(&format!("p {}", tip_now.0));
            // The DELETE lands (by hand: the daemon's reaper sends only what
            // the collector admits).
            let clock: Arc<dyn Clock> = Arc::new(SystemClock);
            let uuid = volume_at(spec).uuid;
            let be = host
                .open("main", URL, BackendKind::Data, clock)
                .expect("a client")
                .for_volume(&uuid);
            let fence = lunix_iface::gc::DeleteFence {
                epoch: lunix_format::Epoch(0),
                valid_until: Duration::from_secs(1 << 40),
            };
            be.delete(&be.volume_key(&rel).expect("key"), &fence)
                .expect("the DELETE");
            log.line("end");
            return;
        }
        (Prov::Repair, Role::Run) => {
            let rel =
                std::fs::read_to_string(spec.progress.with_extension("seg")).expect("seg note");
            scripted = vec![rel.clone()];
            let uuid = volume_at(spec).uuid;
            let bucket = DirBucket::open(&spec.bucket);
            let on_bucket = |bucket: &DirBucket| {
                bucket
                    .image()
                    .objects()
                    .any(|(k, _)| k.contains(&uuid.to_string()) && k.ends_with(&rel))
            };
            wait_for(
                "the repair: the object is back and unlisted",
                spec.wait_s,
                || {
                    // No new writes: the segment must stay referenced while the
                    // passes run. A pass on request runs the collector, the
                    // remote half included (the event's own wait; the lost-list
                    // and detach waits below force none).
                    a.stack.engine.run_pass(false).expect("a pass on request");
                    on_bucket(&bucket) && !list_names(&a.stack, &rel)
                },
            );
            resolved = true;
        }
        (Prov::Lost, Role::Run) => {
            // The clearing pass needs a reason to run (a new tip, a listed
            // object), and an index run the bucket lacks waits for the next
            // FULL that names it (`BucketCompare::unaccounted`): the tail of
            // the plan is prefix-writer records only (`lost_plan`), so the ops
            // and the cut every few seconds that give both never overwrite an
            // extent an earlier object holds. No pass is forced: the marker
            // must clear on the engine's own schedule.
            let bucket = DirBucket::open(&spec.bucket);
            let runs0 = local_runs_off_bucket(&a, &bucket);
            println!(
                "x1-a lost: marker {}, {} local index run(s) the bucket lacks: {runs0:?}",
                marker(&voldir),
                runs0.len()
            );
            let t0 = Instant::now();
            let mut next = k;
            let mut last_cut = Instant::now();
            while marker(&voldir) {
                if last_cut.elapsed() >= Duration::from_secs(5) && next + 2 <= ops.len() {
                    run_ops(
                        &a.stack,
                        &mut d,
                        &ops,
                        next,
                        next + 2,
                        &mut log,
                        &mut |_| {},
                        &mut published,
                    );
                    next += 2;
                    flush_all(&mut d, &mut log, next);
                    a.stack.engine.commit_now(true).expect("a cut");
                    last_cut = Instant::now();
                }
                if t0.elapsed() >= Duration::from_secs(spec.wait_s) {
                    // The evidence of a standing marker: what a compare on
                    // request finds (what `gc --bucket-compare` answers).
                    let compare = a
                        .stack
                        .remote
                        .as_ref()
                        .map(|r| format!("{:?}", r.shared().compare_desk().ask()));
                    panic!(
                        "timed out after {} s: the marker clears on the engine's own schedule (no pass forced); runs the bucket lacked at the start {runs0:?}, now {:?}; compare on request: {compare:?}; status: {:?}",
                        spec.wait_s,
                        local_runs_off_bucket(&a, &bucket),
                        backend_status(&a.stack)
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            println!(
                "x1-a lost: the marker cleared after {:.1} s",
                t0.elapsed().as_secs_f64()
            );
            // What became of each index run the bucket lacked: it is on the
            // bucket now (a FULL named it and the publisher put it), still
            // local (named only above the published tip, the publisher's to
            // upload), or the index merged it into a newer run on its own
            // (a run no FULL ever named; nothing references it). Nothing
            // else removes a local run in this tenure, no repair is pending
            // or was done (the watch below), and the end of the iteration is
            // `fsck --bucket --deep` clean.
            let on: BTreeSet<String> = bucket
                .image()
                .objects()
                .map(|(k, _)| k.to_owned())
                .collect();
            let local = local_runs(&a);
            let (mut published, mut pending, mut merged) = (0, 0, 0);
            for r in &runs0 {
                if on.iter().any(|k| k.ends_with(r.as_str())) {
                    published += 1;
                } else if local.contains(r) {
                    pending += 1;
                } else {
                    merged += 1;
                }
            }
            println!(
                "x1-a lost: {} run(s) the bucket lacked: {published} published by a FULL, {pending} still local above the tip, {merged} merged away by the index",
                runs0.len()
            );
            resolved = true;
            wait_for("no repair is pending", spec.wait_s, || {
                backend_status(&a.stack).is_some_and(|s| s.remote_gc.repair.queued == 0)
            });
        }
        _ => {
            run_ops(
                &a.stack,
                &mut d,
                &ops,
                k,
                to,
                &mut log,
                &mut part,
                &mut published,
            );
            if spec.prov == Prov::Gc {
                await_remote_delete(&a, 60);
            }
            if spec.kill_end {
                self_kill(&mut log);
            }
            flush_all(&mut d, &mut log, to);
        }
    }
    let mut watch = RepairWatch::new(scripted);
    if resolved {
        watch.resolved(&host);
        watch.sample(&a, &host, "when the scripted event resolved");
    }
    if spec.prov.unscripted() {
        let bad = inv::no_silent_heal(&a, "an unprovoked tenure");
        assert!(bad.is_empty(), "silent heal: {bad:?}");
    }
    host.heal();
    drop(d);
    let tip = a.stack.engine.tip().0;
    let body = if spec.prov.unscripted() {
        wire_k::detach_release(a)
    } else {
        detach_when_durable(a, spec.wait_s, &host, &mut watch)
    };
    assert!(
        matches!(body, DetachBody::Released { .. }),
        "the detach did not release: {body:?}"
    );
    // A released detach published everything up to the tip it had.
    log.line(&format!("p {}", tip.0));
    log.line("end");
}

/// A `Gc` iteration's tenure after its overwrites: waits (on the engine's own
/// schedule, nothing forced) for the remote half to send a DELETE of a dead
/// object, up to `secs`; the hit table says whether it got there.
fn await_remote_delete(a: &BackendAttached, secs: u64) {
    let t0 = Instant::now();
    loop {
        let st = backend_status(&a.stack).expect("a backend volume");
        if st.remote_gc.sent > 0 || t0.elapsed() >= Duration::from_secs(secs) {
            println!(
                "x1-a gc: remote half sent {} DELETE(s) after {:.1} s",
                st.remote_gc.sent,
                t0.elapsed().as_secs_f64()
            );
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The index runs of the volume's local index, as `index/<run>` paths.
fn local_runs(a: &BackendAttached) -> BTreeSet<String> {
    a.stack
        .index
        .all_runs()
        .expect("the local runs")
        .iter()
        .map(|r| lunix_format::paths::index_run(r.id))
        .collect()
}

/// The local index runs the bucket does not hold (a run waits there for the
/// next FULL that names it).
fn local_runs_off_bucket(a: &BackendAttached, bucket: &DirBucket) -> BTreeSet<String> {
    let on: Vec<String> = bucket
        .image()
        .objects()
        .map(|(k, _)| k.to_owned())
        .collect();
    local_runs(a)
        .into_iter()
        .filter(|r| !on.iter().any(|k| k.ends_with(r.as_str())))
        .collect()
}

/// The import of the volume into `dir`; `force` for a volume whose holder was
/// killed.
fn do_import(
    spec: &Spec,
    host: &DirHost,
    dir: &Path,
    force: bool,
) -> Result<lunix_sync::import::Imported, ImportError> {
    std::fs::create_dir_all(dir).expect("import dir");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let backend = host
        .open("main", URL, BackendKind::Data, clock)
        .map_err(|e| ImportError::Store {
            op: "open the backend",
            source: lunix_iface::Error::Io(std::io::Error::other(e.to_string())),
        })?;
    let registry = MapRegistrar::default();
    let pass = PASSPHRASE.as_bytes();
    let credential = match spec.mode {
        CryptoMode::Plain => None,
        CryptoMode::Integrity if spec.passphrase => {
            Some(ImportCredential::Integrity(Unlock::Passphrase(pass)))
        }
        CryptoMode::Integrity => Some(ImportCredential::Integrity(Unlock::KeyFilePath(
            &spec.integ_key,
        ))),
        CryptoMode::Encrypted if spec.passphrase => {
            Some(ImportCredential::Key(Unlock::Passphrase(pass)))
        }
        CryptoMode::Encrypted => Some(ImportCredential::Key(Unlock::KeyFilePath(
            spec.key_file.as_deref().expect("a key file"),
        ))),
    };
    let journal_max = VolumeBuilder::new(dir).default_journal_max();
    let tweak = move |j: &mut lunix_format::local::VolumeJson| j.journal_max = journal_max;
    let req = ImportRequest {
        name: "imported",
        dir,
        backend_url: URL,
        volume: VolumeUuid(spec.uuid),
        credential,
        fingerprint: None,
        pin: None,
        keyring_seq_seen: 0,
        force,
        at_commit: None,
        json: Some(&tweak),
    };
    let ports = ImportPorts {
        backend: &backend,
        points: &NoImportPoints,
        registrar: &registry,
        store: lunix_store::StoreOptions::default(),
    };
    import(&req, &ports)
}

fn child_import(spec: &Spec) {
    let mut log = Log::open(&spec.progress);
    log.line("phase import");
    let (_bucket, host) = host_of(spec, "importer");
    do_import(spec, &host, &spec.imp_dir, true).expect("the import");
}

fn child_check(spec: &Spec) {
    let mut log = Log::open(&spec.progress);
    log.line("phase check");
    let (_bucket, host) = host_of(spec, "importer");
    let tune = |_: &mut BackendAttach| {};
    let (a, _) = attach_tenure(spec, &spec.voldir, &host, LeaseMode::Steal, &tune);
    let mut d = Driver::new(&a.stack).expect("driver");
    let _ = d.read_all(plan::SIZE).expect("the device reads");
    drop(d);
    let body = wire_k::detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

// ------------------------------------------------------------ the parent

enum ChildEnd {
    /// Killed by a crash point (not by itself).
    Fired,
    /// Killed by its own `self_kill`; the hit counts it dumped first.
    SelfKilled(BTreeMap<String, u64>),
    /// Ended; the hit counts it dumped.
    Exited(BTreeMap<String, u64>),
}

fn spawn_child(
    spec: &Spec,
    dir: &Path,
    tag: &str,
    crash_at: Option<&str>,
) -> Result<ChildEnd, String> {
    let spec_path = dir.join(format!("spec-{tag}"));
    spec.write(&spec_path);
    let _ = std::fs::remove_file(&spec.counts);
    let mut cmd = Command::new(std::env::current_exe().expect("current exe"));
    cmd.args(["--exact", "x1_child", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, &spec_path)
        .env("LUNIX_CRASH_COUNT", &spec.counts)
        .env_remove("LUNIX_CRASH_AT");
    if let Some(p) = crash_at {
        cmd.env("LUNIX_CRASH_AT", p);
    }
    let log = dir.join(format!("child-{tag}.log"));
    let out = std::fs::File::create(&log).expect("child log");
    let err = out.try_clone().expect("child log");
    let mut child = cmd
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().expect("wait") {
            break st;
        }
        if start.elapsed() > Duration::from_secs(spec.wait_s + 240) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "the {tag} child ({crash_at:?}) hung:\n{}",
                tail(&log)
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if solo() {
        // A replay shows what the child said about itself.
        for l in std::fs::read_to_string(&log).unwrap_or_default().lines() {
            if let Some(i) = l.find("x1-a ") {
                println!("  [{tag}] {}", &l[i..]);
            }
        }
    }
    let read_counts = || -> BTreeMap<String, u64> {
        std::fs::read_to_string(&spec.counts)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (k, v) = l.split_once(' ')?;
                Some((k.to_owned(), v.parse().ok()?))
            })
            .collect()
    };
    if minio::enabled() {
        gate_after_child(tag, status.success())?;
    }
    if status.signal() == Some(libc::SIGKILL) {
        return Ok(if Prog::read(&spec.progress).selfkill {
            ChildEnd::SelfKilled(read_counts())
        } else {
            ChildEnd::Fired
        });
    }
    if !status.success() {
        return Err(format!(
            "the {tag} child ({crash_at:?}, redo_add {}) failed ({status}):\n{}\nprogress of the iteration (tail):\n{}",
            spec.redo_add,
            tail(&log),
            tail(&spec.progress)
        ));
    }
    Ok(ChildEnd::Exited(read_counts()))
}

/// After a child on MinIO: the bucket gate passes traffic again. A child that
/// was killed in a partition window leaves the gate partitioned (its own heal
/// never ran): that is healed here, as a dead process's fault state would
/// vanish. A child that **ended cleanly** with the partition still on did not
/// heal it itself: the cell is red.
fn gate_after_child(tag: &str, clean_exit: bool) -> Result<(), String> {
    let g = minio::Gate::from_env(minio::env())
        .ok_or("blocked: no bucket gate (LUNIX_EXIT2_GATE_CTL is not set)")?;
    if g.mode()? != "pass" {
        g.partition(false)?;
        if clean_exit {
            return Err(format!(
                "the {tag} child ended cleanly with the bucket partition still on"
            ));
        }
    }
    Ok(())
}

fn tail(path: &Path) -> String {
    let t = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = t.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

/// What the cell learned and counted, across iterations.
#[derive(Default)]
struct Tally {
    /// Per point: iterations killed there (provoked and unprovoked apart).
    fired: BTreeMap<String, u64>,
    fired_provoked: BTreeMap<String, u64>,
    /// Per point and phase kind: the most hits a phase that ended saw.
    learned: BTreeMap<(String, Kind), u64>,
    iterations: u64,
    provoked_iterations: u64,
    steals: u64,
    forced_imports: u64,
    kills_self: u64,
    kills_point: u64,
    /// Iterations whose device matched only through an op's open range.
    open_range: u64,
    failures: Vec<String>,
}

struct Arm {
    point: String,
    hit: u64,
    kind: Kind,
    /// Which attach phase (0-based) when `kind` is `Attach`.
    nth: usize,
}

struct Plan {
    n: u64,
    seed: u64,
    mode: CryptoMode,
    cs: u32,
    passphrase: bool,
    restarts: usize,
    n_ops: usize,
    under_load: bool,
    partition: bool,
    prov: Prov,
    /// Every child runs, and the counts of the ones that end are learned.
    calibrate: bool,
    /// No phase is killed by itself: every one ends with its detach.
    graceful: bool,
    arm: Option<Arm>,
    no_repair: bool,
    wait_s: u64,
}

const CONFIGS: [(CryptoMode, u32); 6] = [
    (CryptoMode::Integrity, 16 << 10),
    (CryptoMode::Plain, 16 << 10),
    (CryptoMode::Encrypted, 16 << 10),
    (CryptoMode::Integrity, 64 << 10),
    (CryptoMode::Plain, 64 << 10),
    (CryptoMode::Encrypted, 64 << 10),
];

fn full() -> bool {
    std::env::var("LUNIX_EXIT2_FULL").is_ok_and(|v| v == "1")
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Red iterations whose directories a run keeps.
const KEPT_RED: usize = 3;

struct Cell {
    /// Red iterations still to keep (`LUNIX_EXIT2_KEEP` keeps every one).
    keep_red: AtomicUsize,
    /// Print every iteration's whole progress file (the replay tool).
    show_progress: bool,
    root: PathBuf,
    tally: Mutex<Tally>,
    points: Vec<String>,
    base_seed: u64,
}

/// The crash phases of an iteration, done: what the checks start from.
struct Phased {
    vol: TestVolume,
    specs: Vec<Spec>,
    prog: Prog,
}

/// The violations the checks found after the crash phases (the cell asserts
/// none; a negative control demands some).
struct Outcome {
    violations: Vec<String>,
    /// The first op not certainly in the cut, once a cut was read.
    focus: Option<usize>,
    /// The bucket at the end of the checks and the codec that opens its
    /// commits (the controls of the chain check start from them).
    end: Option<(Snap, Arc<lunix_crypto::meta::MetaSuite>)>,
}

impl Cell {
    fn plan_for(&self, n: u64, calibrate: bool, prov: Prov, arm: Option<Arm>) -> Plan {
        let (mode, cs) = if minio::enabled() {
            // X1-B: the chunk alternates, the modes rotate.
            (
                [
                    CryptoMode::Integrity,
                    CryptoMode::Plain,
                    CryptoMode::Encrypted,
                ][usize::try_from((n / 2) % 3).expect("mode")],
                [16 << 10, 64 << 10][usize::try_from(n % 2).expect("chunk")],
            )
        } else {
            CONFIGS[usize::try_from(n % 6).expect("config")]
        };
        let seed = self.base_seed + n / 6;
        let mut rng = TestRng::new(seed.wrapping_mul(0x9e37_79b9).wrapping_add(n));
        let n_ops = 40 + usize::try_from(rng.below(80)).expect("ops");
        Plan {
            n,
            seed,
            mode,
            cs,
            passphrase: mode != CryptoMode::Plain && (n / 6) % 2 == 1,
            restarts: usize::try_from(rng.below(3)).expect("restarts"),
            n_ops,
            // A collector iteration's work phase is the provocation: no load.
            under_load: rng.below(2) == 1 && prov != Prov::Gc,
            partition: rng.below(2) == 1,
            prov,
            calibrate,
            graceful: false,
            arm,
            no_repair: false,
            // A collector iteration also waits for a proposal's delete.
            wait_s: if prov == Prov::Gc { 100 } else { 300 },
        }
    }

    /// Runs one iteration; the violations it found, or the reason it broke.
    fn iterate(&self, p: &Plan) -> Result<Outcome, String> {
        let dir = self.root.join(format!("it{}", p.n));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let r = catch_unwind(AssertUnwindSafe(|| self.iterate_inner(p, &dir)));
        let out = match r {
            Ok(r) => r,
            Err(e) => Err(e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_else(|| "a panic".to_owned())),
        };
        let red = red(&out);
        let text = std::fs::read_to_string(dir.join("progress")).unwrap_or_default();
        if self.show_progress {
            for (n, l) in text.lines().enumerate() {
                println!("x1-a progress line {}: {l}", n + 1);
            }
        }
        if red {
            let focus = out.as_ref().ok().and_then(|o| o.focus);
            for l in lines_around(&text, focus) {
                println!("x1-a RED iteration {} {l}", p.n);
            }
        }
        let keep = red
            && (std::env::var_os("LUNIX_EXIT2_KEEP").is_some()
                || self
                    .keep_red
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok());
        if keep {
            self.keep(p, &dir);
        } else {
            if minio::enabled() {
                if let Some(m) = DirBucket::open(&dir.join("bucket")).minio() {
                    m.empty();
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        out
    }

    /// Moves a red iteration's directory out of the run's scratch root, which
    /// is removed when the run ends, and says where it is.
    fn keep(&self, p: &Plan, dir: &Path) {
        // The bucket's key prefix comes from the path it had while it ran.
        if let Some(m) = minio::enabled()
            .then(|| DirBucket::open(&dir.join("bucket")))
            .as_ref()
            .and_then(DirBucket::minio)
        {
            println!("x1-a RED iteration {} objects at {m:?}", p.n);
        }
        let mut name = self.root.file_name().unwrap_or_default().to_owned();
        name.push(format!("-red-it{}", p.n));
        let to = self.root.with_file_name(name);
        match std::fs::rename(dir, &to) {
            Ok(()) => println!("x1-a RED iteration {} kept in {}", p.n, to.display()),
            Err(e) => println!("x1-a RED iteration {} not kept: {e}", p.n),
        }
    }

    fn spec(&self, p: &Plan, dir: &Path, vol: &TestVolume, kind: Kind) -> Spec {
        let integ = dir.join("keep-integrity.key");
        Spec {
            kind,
            role: Role::Plain,
            prov: p.prov,
            voldir: vol.voldir.clone(),
            bucket: dir.join("bucket"),
            progress: dir.join("progress"),
            counts: dir.join(format!("counts-{}", kind.name())),
            mode: p.mode,
            cs: p.cs,
            seed: p.seed,
            passphrase: p.passphrase,
            key_file: vol.key_file.clone(),
            integ_key: integ,
            ops_to: p.n_ops,
            kill_end: false,
            under_load: p.under_load,
            partition_at: None,
            uuid: vol.uuid.0,
            imp_dir: dir.join("imp1"),
            redo_add: false,
            no_repair: p.no_repair,
            wait_s: p.wait_s,
            mark_pause: false,
        }
    }

    fn learn(&self, kind: Kind, counts: &BTreeMap<String, u64>) {
        let mut t = self.tally.lock().expect("tally");
        for (k, v) in counts {
            if *v > 0 {
                let e = t.learned.entry((k.clone(), kind)).or_default();
                *e = (*e).max(*v);
            }
        }
    }

    fn phases(&self, p: &Plan, dir: &Path) -> Result<Phased, String> {
        let parent = dir.join("vol");
        let builder = {
            let b = VolumeBuilder::new(&parent)
                .mode(p.mode)
                .chunk_size(p.cs)
                .size_bytes(vol_size())
                .small_journal(4);
            if p.passphrase {
                b.passphrase(PASSPHRASE)
            } else {
                b
            }
        };
        let vol = builder.create().map_err(|e| format!("create: {e}"))?;
        if p.mode == CryptoMode::Integrity && !p.passphrase {
            std::fs::copy(
                vol.voldir.join("integrity.key"),
                dir.join("keep-integrity.key"),
            )
            .map_err(|e| format!("keep the integrity key: {e}"))?;
        }
        let mut rng = TestRng::new(p.seed ^ (p.n << 32) ^ 0x7e57);
        let n_attach = match p.prov {
            Prov::None | Prov::Stray | Prov::Gc => 1 + p.restarts,
            // A plain tenure, the seeding one, the armed one that repairs and
            // a second that finishes what a kill left.
            Prov::Repair => 4,
            // A plain tenure, the armed one that clears the marker and a
            // second that finishes.
            Prov::Lost => 3,
        };
        let mut specs: Vec<Spec> = Vec::new();
        let mut w = self.spec(p, dir, &vol, Kind::Work);
        w.ops_to = (p.n_ops / 3).max(8);
        specs.push(w);
        for j in 0..n_attach {
            let mut a = self.spec(p, dir, &vol, Kind::Attach);
            a.ops_to = p.n_ops * (j + 2) / 3 + 10 * j;
            specs.push(a);
        }
        let last = specs.len() - 1;
        // The ends: a kill at the end of a phase, in half of the phases of an
        // unprovoked, non-calibration iteration.
        if p.prov.unscripted() && !p.graceful {
            for (j, s) in specs.iter_mut().enumerate() {
                s.kill_end = rng.below(2) == 1 || j == last && rng.below(2) == 1;
            }
            if p.partition {
                // The window opens near the end of a phase that is killed.
                if let Some(s) = specs
                    .iter_mut()
                    .rev()
                    .find(|s| s.kill_end && s.kind == Kind::Attach)
                {
                    s.partition_at = Some(s.ops_to.saturating_sub(6));
                }
            }
        }
        match p.prov {
            Prov::None | Prov::Stray | Prov::Gc => {}
            Prov::Repair => {
                specs[1].role = Role::Plain;
                specs[2].role = Role::Seed;
                for s in &mut specs[3..] {
                    s.role = Role::Run;
                }
            }
            Prov::Lost => {
                for s in &mut specs[2..] {
                    s.role = Role::Run;
                }
            }
        }
        // The armed phase.
        let mut armed: Option<usize> = None;
        if let Some(arm) = &p.arm {
            armed = match arm.kind {
                Kind::Work => Some(0),
                Kind::Attach => {
                    if p.prov.unscripted() {
                        Some(1 + arm.nth % n_attach)
                    } else {
                        // The tenure that repairs or clears.
                        Some(match p.prov {
                            Prov::Repair => 3.min(last),
                            _ => 2.min(last),
                        })
                    }
                }
                _ => None,
            };
        }
        let mut fired: Option<String> = None;
        let mut killed_any = false;
        for (j, s) in specs.iter().enumerate() {
            let mut s = s.clone();
            if s.kind == Kind::Attach {
                s.redo_add = !Prog::read(&s.progress).added;
            }
            let is_armed = armed == Some(j);
            s.mark_pause = is_armed
                && p.arm
                    .as_ref()
                    .is_some_and(|a| a.point.starts_with(MARK_POINTS));
            let s = &s;
            let crash = is_armed.then(|| {
                let a = p.arm.as_ref().expect("arm");
                format!("{}:{}", a.point, a.hit)
            });
            let tag = format!("p{j}-{}", s.kind.name());
            match spawn_child(s, dir, &tag, crash.as_deref())? {
                ChildEnd::Fired => {
                    killed_any = true;
                    if is_armed {
                        fired = Some(p.arm.as_ref().expect("arm").point.clone());
                    } else {
                        return Err(format!("{tag} was killed with no crash point armed"));
                    }
                }
                ChildEnd::SelfKilled(counts) => {
                    killed_any = true;
                    self.tally.lock().expect("tally").kills_self += 1;
                    if p.calibrate {
                        self.learn(s.kind, &counts);
                    }
                }
                ChildEnd::Exited(counts) => {
                    if p.calibrate {
                        self.learn(s.kind, &counts);
                    }
                }
            }
            // A killed child that was meant to finish its tenure (a provoked
            // phase) is followed by the next phase's restart; the provoked
            // plan has a spare Run tenure for it.
        }
        let _ = killed_any;
        if let Some(point) = &fired {
            let mut t = self.tally.lock().expect("tally");
            t.kills_point += 1;
            if provoked(point) {
                *t.fired_provoked.entry(point.clone()).or_default() += 1;
            } else {
                *t.fired.entry(point.clone()).or_default() += 1;
            }
        }
        let prog = Prog::read(&specs[0].progress);
        Ok(Phased { vol, specs, prog })
    }

    fn iterate_inner(&self, p: &Plan, dir: &Path) -> Result<Outcome, String> {
        let ph = self.phases(p, dir)?;
        self.post_checks(p, dir, &ph.vol, &ph.specs, &ph.prog, true)
    }

    /// Destroy local, import, attach, compare, detach, import again.
    /// The checks after the crash phases. A step that cannot go on (an import
    /// the bucket refuses, a device that does not read) is a violation too: it
    /// ends the checks with what was found so far and the reason.
    fn post_checks(
        &self,
        p: &Plan,
        dir: &Path,
        vol: &TestVolume,
        specs: &[Spec],
        prog: &Prog,
        armed: bool,
    ) -> Result<Outcome, String> {
        let mut bad: Vec<String> = Vec::new();
        let mut end = None;
        let mut focus = None;
        let r = self.post_inner(
            p, dir, vol, specs, prog, armed, &mut bad, &mut end, &mut focus,
        );
        if let Err(e) = r {
            bad.push(format!("the checks stopped: {e}"));
        }
        Ok(Outcome {
            violations: bad,
            focus,
            end,
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one step of the cell, one call site"
    )]
    fn post_inner(
        &self,
        p: &Plan,
        dir: &Path,
        vol: &TestVolume,
        specs: &[Spec],
        prog: &Prog,
        _armed: bool,
        bad: &mut Vec<String>,
        end_out: &mut Option<(Snap, Arc<lunix_crypto::meta::MetaSuite>)>,
        focus_out: &mut Option<usize>,
    ) -> Result<(), String> {
        let spec = specs[0].clone();
        let bucket = DirBucket::open(&spec.bucket);
        let observer = bucket.host("observer");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let backend = observer
            .open("main", URL, BackendKind::Data, Arc::clone(&clock))
            .map_err(|e| format!("observer client: {e}"))?;
        // The bucket after the crashes: fsck deep clean, tip at or above the
        // newest published tip.
        bad.extend(inv::fsck_backend(
            &backend,
            vol.uuid,
            spec.fsck_credentials(),
            clock.now(),
            &[],
        ));
        let snap0 = Snap {
            objects: bucket
                .image()
                .objects()
                .map(|(k, v)| (k.to_owned(), v.to_vec()))
                .collect(),
            ops: Vec::new(),
        };
        bad.extend(inv::tip_not_lost(&snap0, prog.published));
        if prog.published > 0 && !snap0.commits().contains_key(&prog.published) {
            bad.push(format!(
                "the published commit {} is not in the bucket (below the published tip)",
                prog.published
            ));
        }
        let tip0 = snap0.commits().keys().next_back().copied().unwrap_or(0);
        // Destroy local: the volume directory (journal, state, cache), with
        // the credential kept outside it.
        std::fs::remove_dir_all(&vol.voldir).map_err(|e| format!("destroy local: {e}"))?;
        // Import, in a child when a point of the import is armed.
        let imp1 = dir.join("imp1");
        let mut imp_spec = spec.clone();
        imp_spec.kind = Kind::Import;
        imp_spec.imp_dir = imp1.clone();
        imp_spec.counts = dir.join("counts-import");
        let host = bucket.host("importer");
        let arm_here = |k: Kind| p.arm.as_ref().filter(|a| a.kind == k);
        if p.calibrate || arm_here(Kind::Import).is_some() {
            let crash = arm_here(Kind::Import).map(|a| format!("{}:{}", a.point, a.hit));
            match spawn_child(&imp_spec, dir, "import", crash.as_deref())? {
                ChildEnd::Fired => {
                    let a = arm_here(Kind::Import).expect("armed");
                    let mut t = self.tally.lock().expect("tally");
                    *t.fired.entry(a.point.clone()).or_default() += 1;
                    t.kills_point += 1;
                    drop(t);
                    // The leftover scratch is the import's to clean up.
                }
                ChildEnd::SelfKilled(_) => return Err("an import child killed itself".into()),
                ChildEnd::Exited(c) => {
                    self.learn(Kind::Import, &c);
                    let _ = std::fs::remove_dir_all(&imp1);
                }
            }
        }
        let mut forced = false;
        let imported = match do_import(&spec, &host, &imp1, false) {
            Ok(i) => i,
            Err(e) => {
                let first = e.to_string();
                forced = true;
                do_import(&spec, &host, &imp1, true)
                    .map_err(|e2| format!("the import failed: {e2} (without force: {first})"))?
            }
        };
        if forced {
            self.tally.lock().expect("tally").forced_imports += 1;
        }
        let ivol_parent = imp1.clone();
        let ivol_builder = || {
            let b = VolumeBuilder::new(&ivol_parent)
                .mode(spec.mode)
                .chunk_size(spec.cs)
                .size_bytes(vol_size())
                .small_journal(4);
            if spec.passphrase {
                b.passphrase(PASSPHRASE)
            } else {
                b
            }
        };
        let _ = ivol_builder;
        // A check child (the attach of an imported volume) when armed there.
        if p.calibrate || arm_here(Kind::Check).is_some() {
            let mut cs = spec.clone();
            cs.kind = Kind::Check;
            cs.voldir = imported.dir.clone();
            cs.counts = dir.join("counts-check");
            let crash = arm_here(Kind::Check).map(|a| format!("{}:{}", a.point, a.hit));
            match spawn_child(&cs, dir, "check", crash.as_deref())? {
                ChildEnd::Fired => {
                    let a = arm_here(Kind::Check).expect("armed");
                    let mut t = self.tally.lock().expect("tally");
                    *t.fired.entry(a.point.clone()).or_default() += 1;
                    t.kills_point += 1;
                }
                ChildEnd::SelfKilled(_) => return Err("a check child killed itself".into()),
                ChildEnd::Exited(c) => self.learn(Kind::Check, &c),
            }
        }
        // The attach and the device compare, in process.
        let mut ispec = spec.clone();
        ispec.voldir = imported.dir.clone();
        let (a, stolen) = attach_tenure(&ispec, &imported.dir, &host, LeaseMode::Normal, &|_| {});
        if stolen {
            self.tally.lock().expect("tally").steals += 1;
        }
        let ops = ops_of(spec.seed, spec.cs, spec.prov);
        let mut d = Driver::new(&a.stack).expect("driver");
        let device = d
            .read_all(plan::SIZE)
            .map_err(|e| format!("read the device: {e:?}"))?;
        // The tip's cut_seq: the newest FULL or DELTA at or below the tip the
        // import read.
        let meta = a.stack.crypto.meta().clone();
        let mut cut = None;
        for (seq, bytes) in snap0.commits().into_iter().filter(|(s, _)| *s <= tip0) {
            match meta.open_commit(CommitSeq(seq), bytes) {
                Ok(Commit::Full(f)) => {
                    cut = Some(cut.map_or(f.cut_seq.0, |c: u64| c.max(f.cut_seq.0)))
                }
                Ok(Commit::Delta(dl)) => {
                    cut = Some(cut.map_or(dl.cut_seq.0, |c: u64| c.max(dl.cut_seq.0)))
                }
                Ok(_) => {}
                Err(e) => bad.push(format!("commit {seq} does not open: {e}")),
            }
        }
        let cut = cut.unwrap_or(0);
        // Prefix-consistency at the cut: the ops with write_seq <= cut, and
        // the one in flight at the kill when it could be among them.
        let Allowed {
            prefixes: allowed,
            open,
        } = allowed_prefixes(&prog.seq_of, prog.in_flight(), cut);
        *focus_out = Some(prog.seq_of.iter().take_while(|s| s.hi <= cut).count());
        let mut matched = None;
        for k in &allowed {
            if plan::state_after(&ops, (*k).min(ops.len())) == device {
                matched = Some(*k);
                break;
            }
        }
        if let Some(k) = open.filter(|_| matched == open) {
            // The open range is the last op of that prefix.
            let i = k - 1;
            let Seq { lo, hi } = prog.seq_of[i];
            println!(
                "x1-a open range: iteration {} matched prefix {k} at cut_seq {cut}: op {i} lo {lo} hi {hi}",
                p.n
            );
            let text = std::fs::read_to_string(&spec.progress).unwrap_or_default();
            for l in lines_around(&text, Some(i)) {
                println!("x1-a open range: iteration {} {l}", p.n);
            }
            self.tally.lock().expect("tally").open_range += 1;
        }
        if matched.is_none() {
            let first =
                (0..=prog.begun.min(ops.len())).find(|k| plan::state_after(&ops, *k) == device);
            bad.push(format!(
                "prefix-consistency: the device is not the oracle after {allowed:?} ops (cut_seq {cut}, {} ops done, {} begun, first matching prefix {first:?})",
                prog.done(),
                prog.begun,
            ));
        }
        // Contiguity of the prefix-writer's records.
        let (m, log_bad) = plan::log_prefix(&device, spec.seed);
        bad.extend(log_bad);
        if let Some(k) = matched {
            let want = plan::appended_after(&ops, k.min(ops.len()));
            if m != want {
                bad.push(format!(
                    "contiguity: {m} records on the device, {want} appended by the matched prefix"
                ));
            }
        }
        if p.prov.unscripted() {
            bad.extend(inv::no_silent_heal(&a, "the imported tenure"));
        }
        drop(d);
        let body = wire_k::detach_release(a);
        if !matches!(body, DetachBody::Released { .. }) {
            bad.push(format!(
                "the detach of the imported volume did not release: {body:?}"
            ));
        }
        // A second import of the same bucket reads identically.
        let imp2 = dir.join("imp2");
        let imported2 = do_import(&spec, &host, &imp2, false)
            .map_err(|e| format!("the second import failed: {e}"))?;
        let mut spec2 = spec.clone();
        spec2.voldir = imported2.dir.clone();
        let (a2, _) = attach_tenure(&spec2, &imported2.dir, &host, LeaseMode::Normal, &|_| {});
        let mut d2 = Driver::new(&a2.stack).expect("driver");
        let device2 = d2
            .read_all(plan::SIZE)
            .map_err(|e| format!("read the second device: {e:?}"))?;
        if device2 != device {
            bad.push("a second import reads a different device".to_owned());
        }
        drop(d2);
        let body2 = wire_k::detach_release(a2);
        if !matches!(body2, DetachBody::Released { .. }) {
            bad.push(format!("the second import did not release: {body2:?}"));
        }
        // The bucket at the end: fsck deep, the chain.
        bad.extend(inv::fsck_backend(
            &backend,
            vol.uuid,
            spec.fsck_credentials(),
            clock.now(),
            &[],
        ));
        let end = Snap {
            objects: bucket
                .image()
                .objects()
                .map(|(k, v)| (k.to_owned(), v.to_vec()))
                .collect(),
            ops: Vec::new(),
        };
        // The chain: every slot from GC's retained floor to the tip, the
        // retained FULLs below the newest FULL's floor included. What is
        // missing must lie below it (a replay prints the floors).
        if let Some((f, missing)) = inv::gc_gaps(&end, &meta) {
            println!(
                "x1-a gc floors: chain_floor {} retained floor {} missing slots {missing:?}",
                f.floor, f.keep
            );
        }
        bad.extend(inv::chain_with(&end, &meta, inv::ChainMode::AfterGc));
        *end_out = Some((end, meta));
        Ok(())
    }
}

fn scratch_root(tag: &str) -> (Scratch, PathBuf) {
    let s = Scratch::new(tag);
    let p = s.path().to_path_buf();
    (s, p)
}

/// Runs one iteration again, as a red one's line names it:
/// `LUNIX_EXIT2_REPLAY=<n>:<none|repair|lost|gc|stray>:<point>:<hit>:<kind>:<nth>`
/// (or `...:unarmed`), with `LUNIX_EXIT2_KEEP=1` to keep the directory. Does
/// nothing without the variable. A calibration is not repeated: the line
/// carries the hit number it drew.
///
/// A tool, not a cell: it runs through `Cell::iterate`, never `run_stage`, so
/// it adds to no iteration total, no hit table and no gate; without the
/// variable it passes having run nothing, and says so.
#[test]
fn x1_replay_one_iteration() {
    let Ok(v) = std::env::var("LUNIX_EXIT2_REPLAY") else {
        println!("x1-a replay: LUNIX_EXIT2_REPLAY is not set, nothing ran (a tool, not counted)");
        return;
    };
    // The process holds this one iteration: the whole-process checks of a
    // failed attach (thread names) are exact.
    SOLO.store(true, Ordering::SeqCst);
    let f: Vec<&str> = v.split(':').collect();
    let n: u64 = f.first().and_then(|x| x.parse().ok()).expect("n");
    let prov = Prov::parse(f.get(1).copied().unwrap_or("none"));
    let arm = (f.get(2).copied() != Some("unarmed")).then(|| Arm {
        point: f.get(2).expect("point").to_string(),
        hit: f.get(3).and_then(|x| x.parse().ok()).expect("hit"),
        kind: Kind::parse(f.get(4).expect("kind")),
        nth: f.get(5).and_then(|x| x.parse().ok()).expect("nth"),
    });
    let (_s, root) = scratch_root("x1-replay");
    let mut cell = Cell::new(root, list_crashpoints());
    cell.show_progress = true;
    let p = cell.plan_for(n, false, prov, arm);
    println!("x1-a replay {}", describe(&p));
    let r = cell.iterate(&p);
    {
        let t = cell.tally.lock().expect("tally");
        println!(
            "x1-a replay: killed at a crash point {:?}, in a provoked iteration {:?}, by itself {}, steals {}",
            t.fired, t.fired_provoked, t.kills_self, t.steals
        );
    }
    match r {
        Ok(o) => assert!(o.violations.is_empty(), "red: {:?}", o.violations),
        Err(e) => panic!("red: {e}"),
    }
}

#[test]
fn x1_exempt_list_is_registered() {
    let points = list_crashpoints();
    let set: BTreeSet<&str> = points.iter().map(String::as_str).collect();
    for (p, why) in EXEMPT {
        assert!(set.contains(p), "exempt point {p} is not registered");
        assert!(!why.is_empty(), "exempt point {p} has no reason");
        assert!(!provoked(p), "{p} is a provoked point");
    }
    for p in PROVOKED_REPAIR.iter().chain(PROVOKED_LOST.iter()) {
        assert!(set.contains(p), "the run-A point {p} is not registered");
    }
}

// ------------------------------------------------------ the cell driver

impl Cell {
    fn new(root: PathBuf, points: Vec<String>) -> Self {
        Self {
            keep_red: AtomicUsize::new(KEPT_RED),
            show_progress: false,
            root,
            tally: Mutex::new(Tally::default()),
            points,
            base_seed: env_u64("LUNIX_EXIT2_SEED_BASE", 0),
        }
    }

    /// The points an unprovoked iteration may be armed at: registered, not
    /// exempt, not one of the eight.
    fn drawable(&self) -> Vec<&str> {
        self.points
            .iter()
            .map(String::as_str)
            .filter(|p| !provoked(p) && !exempt(p))
            .collect()
    }

    /// An arm at `point`: a phase kind that reached it in the calibration (any
    /// of work and attach when none did) and a hit up to the most seen.
    fn arm_at(&self, rng: &mut TestRng, point: &str) -> Arm {
        let t = self.tally.lock().expect("tally");
        let seen: Vec<(Kind, u64)> = [Kind::Work, Kind::Attach, Kind::Import, Kind::Check]
            .into_iter()
            .filter_map(|k| t.learned.get(&(point.to_owned(), k)).map(|n| (k, *n)))
            .collect();
        let (kind, max) = if seen.is_empty() {
            let k = if rng.below(2) == 0 {
                Kind::Work
            } else {
                Kind::Attach
            };
            (k, 1)
        } else {
            seen[usize::try_from(rng.below(seen.len() as u64)).expect("pick")]
        };
        Arm {
            point: point.to_owned(),
            hit: 1 + rng.below(max.min(6)),
            kind,
            nth: usize::try_from(rng.below(3)).expect("nth"),
        }
    }

    /// The top-up's arm at a mark point, in a phase that exists in every plan:
    /// the work phase writes a mark after its prefill's flush (hit 1); an
    /// attach phase (`nth` is taken modulo their number) runs enough flushes
    /// for a second.
    fn arm_at_mark(rng: &mut TestRng, point: &str, kind: Kind) -> Arm {
        let hit = match kind {
            Kind::Work => 1,
            _ => 1 + rng.below(2),
        };
        Arm {
            point: point.to_owned(),
            hit,
            kind,
            nth: usize::try_from(rng.below(3)).expect("nth"),
        }
    }

    /// The provoked iteration number `q` of the pair `kinds` (they alternate),
    /// or the one that reaches `want`. Every provoked iteration arms its
    /// point's first hit in the first attach tenure that can reach it.
    fn arm_for_provoked(&self, kinds: [Prov; 2], q: u64, want: Option<&str>) -> (Prov, Arm) {
        let prov = want.map_or(kinds[usize::from(!q.is_multiple_of(2))], |w| {
            provoked_by(w).expect("a provoked point")
        });
        let list = provoked_points(prov);
        let point = want.map_or_else(
            || list[usize::try_from(q / 2).expect("q") % list.len()],
            |w| {
                list.iter()
                    .copied()
                    .find(|p| *p == w)
                    .expect("a provoked point")
            },
        );
        (
            prov,
            Arm {
                point: point.to_owned(),
                hit: 1,
                // The collector's provocation is in the work phase, the
                // others in the first attach tenure that can reach the point.
                kind: if PROVOKED_GC_WORK.contains(&point) {
                    Kind::Work
                } else {
                    Kind::Attach
                },
                nth: 0,
            },
        )
    }

    /// Runs `plans` on `jobs` threads; failures go to the tally.
    fn run_stage(&self, plans: Vec<Plan>, jobs: usize) {
        let next = AtomicUsize::new(0);
        let plans = &plans;
        std::thread::scope(|sc| {
            for _ in 0..jobs.max(1) {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(p) = plans.get(i) else { break };
                    let t0 = Instant::now();
                    let r = self.iterate(p);
                    let mut t = self.tally.lock().expect("tally");
                    t.iterations += 1;
                    if p.prov != Prov::None {
                        t.provoked_iterations += 1;
                    }
                    let what = describe(p);
                    match r {
                        Ok(o) if o.violations.is_empty() => {
                            println!("x1-a ok   {what} ({:.1} s)", t0.elapsed().as_secs_f64());
                        }
                        Ok(o) => {
                            let m = format!("{what}: {}", o.violations.join("; "));
                            println!("x1-a RED  {m}");
                            t.failures.push(m);
                        }
                        Err(e) => {
                            let m = format!("{what}: {e}");
                            println!("x1-a RED  {m}");
                            t.failures.push(m);
                        }
                    }
                });
            }
        });
    }

    fn deficient(&self) -> Vec<String> {
        let t = self.tally.lock().expect("tally");
        let mut v = Vec::new();
        for p in &self.points {
            if exempt(p) {
                continue;
            }
            let n = if provoked(p) {
                t.fired_provoked.get(p).copied().unwrap_or(0)
            } else {
                t.fired.get(p).copied().unwrap_or(0)
            };
            if n < 3 {
                v.push(p.clone());
            }
        }
        v
    }
}

fn describe(p: &Plan) -> String {
    let arm = p.arm.as_ref().map_or_else(
        || "unarmed".to_owned(),
        |a| format!("arm {}:{} {} #{}", a.point, a.hit, a.kind.name(), a.nth),
    );
    let replay = format!(
        "LUNIX_EXIT2_REPLAY={}:{}:{}",
        p.n,
        p.prov.name(),
        p.arm.as_ref().map_or_else(
            || "unarmed".to_owned(),
            |a| format!("{}:{}:{}:{}", a.point, a.hit, a.kind.name(), a.nth)
        ),
    );
    format!(
        "iteration {} seed {} {} cs {} prov {:?} {} ops {} restarts {} load {} partition {} [{replay}]",
        p.n,
        p.seed,
        mode_name(p.mode),
        p.cs,
        p.prov,
        arm,
        p.n_ops,
        p.restarts,
        p.under_load,
        p.partition,
    )
}

/// The cell: calibration, the base iterations, the top-up, the table.
#[test]
fn x1_a_cell() {
    let t0 = Instant::now();
    let points = list_crashpoints();
    let (_scratch, root) = scratch_root("x1a");
    let cell = Cell::new(root, points.clone());
    let jobs =
        usize::try_from(env_u64("LUNIX_EXIT2_JOBS", if full() { 4 } else { 2 })).expect("jobs");
    let base: u64 = env_u64("LUNIX_EXIT2_ITERS", if full() { 600 } else { 12 });
    let calib: u64 = env_u64("LUNIX_EXIT2_CALIB", if full() { 12 } else { 6 });
    let prov_every: u64 = 20;
    let smoke_prov: u64 = env_u64("LUNIX_EXIT2_PROV", if full() { 0 } else { 1 });
    let smoke_gc: u64 = env_u64("LUNIX_EXIT2_GC", if full() { 0 } else { 1 });
    let smoke_stray: u64 = env_u64("LUNIX_EXIT2_STRAY", if full() { 0 } else { 1 });
    // Stage 1: calibration, unarmed, every child run: it learns
    // which phase reaches which point and how often. The last one is a
    // collector iteration, so that its hits are learned too.
    let calibration: Vec<Plan> = (0..calib)
        .map(|n| {
            let prov = if n + 1 == calib && calib > 1 {
                Prov::Gc
            } else {
                Prov::None
            };
            cell.plan_for(n, true, prov, None)
        })
        .collect();
    cell.run_stage(calibration, jobs);
    // Stage 2: the base iterations.
    let mut rng = TestRng::new(0x5eed_0001 ^ cell.base_seed);
    let drawable: Vec<String> = cell.drawable().into_iter().map(str::to_owned).collect();
    assert!(!drawable.is_empty(), "no point to draw");
    let mut plans = Vec::new();
    let (mut q, mut q2) = (0u64, 0u64);
    for n in calib..base {
        if full() && n % prov_every == 7 {
            let (prov, arm) = cell.arm_for_provoked([Prov::Repair, Prov::Lost], q, None);
            q += 1;
            plans.push(cell.plan_for(n, false, prov, Some(arm)));
        } else if full() && n % prov_every == 17 {
            let (prov, arm) = cell.arm_for_provoked([Prov::Gc, Prov::Stray], q2, None);
            q2 += 1;
            plans.push(cell.plan_for(n, false, prov, Some(arm)));
        } else {
            let point = &drawable[usize::try_from(rng.below(drawable.len() as u64)).expect("draw")];
            let arm = cell.arm_at(&mut rng, point);
            plans.push(cell.plan_for(n, false, Prov::None, Some(arm)));
        }
    }
    // The smoke's provoked iterations.
    let mut smoke_n = base;
    for k in 0..smoke_prov {
        // Odd indexes: the lost-list kind first (the repair's takes minutes).
        let (prov, arm) = cell.arm_for_provoked([Prov::Repair, Prov::Lost], 1 + 2 * k, None);
        plans.push(cell.plan_for(smoke_n, false, prov, Some(arm)));
        smoke_n += 1;
    }
    for k in 0..smoke_gc {
        let (prov, arm) = cell.arm_for_provoked([Prov::Gc, Prov::Stray], 2 * k, None);
        plans.push(cell.plan_for(smoke_n, false, prov, Some(arm)));
        smoke_n += 1;
    }
    for k in 0..smoke_stray {
        let (prov, arm) = cell.arm_for_provoked([Prov::Gc, Prov::Stray], 1 + 2 * k, None);
        plans.push(cell.plan_for(smoke_n, false, prov, Some(arm)));
        smoke_n += 1;
    }
    cell.run_stage(plans, jobs);
    // Stage 3: the top-up, in the gate only.
    let mut next_n = smoke_n;
    let mut rounds = 0;
    if full() {
        loop {
            let need = cell.deficient();
            if need.is_empty() || rounds >= 12 {
                break;
            }
            rounds += 1;
            let mut plans = Vec::new();
            for (i, point) in need.iter().enumerate() {
                let plan = if provoked(point) {
                    let (prov, arm) =
                        cell.arm_for_provoked([Prov::Repair, Prov::Lost], 0, Some(point));
                    cell.plan_for(next_n, false, prov, Some(arm))
                } else if point.starts_with(MARK_POINTS) {
                    let kind = if (rounds + i) % 2 == 0 {
                        Kind::Work
                    } else {
                        Kind::Attach
                    };
                    let arm = Cell::arm_at_mark(&mut rng, point, kind);
                    cell.plan_for(next_n, false, Prov::None, Some(arm))
                } else {
                    let arm = cell.arm_at(&mut rng, point);
                    cell.plan_for(next_n, false, Prov::None, Some(arm))
                };
                next_n += 1;
                plans.push(plan);
            }
            cell.run_stage(plans, jobs);
        }
    }
    let t = cell.tally.lock().expect("tally");
    println!("x1-a iterations: {} (base {base}, provoked {}, calibration {calib}, top-up rounds {rounds})", t.iterations, t.provoked_iterations);
    println!(
        "x1-a kills: {} at a crash point, {} by the child itself; steals {}, forced imports {}",
        t.kills_point, t.kills_self, t.steals, t.forced_imports
    );
    println!(
        "x1-a open-range allowance used by {} of {} iterations",
        t.open_range, t.iterations
    );
    println!("x1-a points ({}):", points.len());
    for p in &points {
        let reason = EXEMPT.iter().find(|(e, _)| e == p).map(|(_, r)| *r);
        println!(
            "  {p:<44} killed {:>3}  provoked {:>3}{}",
            t.fired.get(p).copied().unwrap_or(0),
            t.fired_provoked.get(p).copied().unwrap_or(0),
            reason.map_or(String::new(), |r| format!("  exempt: {r}")),
        );
    }
    println!("x1-a learned (point, phase kind, most hits a phase saw):");
    for ((point, kind), n) in &t.learned {
        println!("  learned {point} {} {n}", kind.name());
    }
    println!("x1-a wall time {:.0} s", t0.elapsed().as_secs_f64());
    let failures = t.failures.clone();
    let iterations = t.iterations;
    drop(t);
    assert!(
        failures.is_empty(),
        "{} red iteration(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
    // Every planned iteration ran: the base, the provoked ones and the top-up
    // (`next_n` counts them all).
    assert_eq!(iterations, next_n, "the iteration count");
    if full() {
        let need = cell.deficient();
        assert!(
            need.is_empty(),
            "points below three hits after the top-up (reach them or list them as exempt with a reason): {need:?}"
        );
    }
}

// ------------------------------------------------- negative controls (4.1)

fn red(r: &Result<Outcome, String>) -> bool {
    match r {
        Ok(o) => !o.violations.is_empty(),
        Err(_) => true,
    }
}

fn text(r: &Result<Outcome, String>) -> String {
    match r {
        Ok(o) => o.violations.join("; "),
        Err(e) => e.clone(),
    }
}

/// The crash phases of a calm iteration (graceful ends), for a control to
/// damage before the checks.
fn calm(tag: &str) -> (Scratch, Cell, Plan, PathBuf, Phased) {
    calm_ops(tag, None)
}

/// [`calm`] with `n_ops` ops in the plan (more cuts, more FULLs).
fn calm_ops(tag: &str, n_ops: Option<usize>) -> (Scratch, Cell, Plan, PathBuf, Phased) {
    let (scratch, root) = scratch_root(tag);
    let cell = Cell::new(root.clone(), Vec::new());
    let mut p = cell.plan_for(1, true, Prov::None, None);
    if let Some(n) = n_ops {
        p.n_ops = n;
    }
    p.graceful = true;
    let dir = root.join("it");
    std::fs::create_dir_all(&dir).expect("dir");
    let ph = cell.phases(&p, &dir).expect("the phases");
    (scratch, cell, p, dir, ph)
}

fn keys_of(bucket: &DirBucket) -> Vec<String> {
    bucket
        .image()
        .objects()
        .map(|(k, _)| k.to_owned())
        .collect()
}

/// The positive control: the same calm iteration, undamaged, is green.
#[test]
fn control_a_calm_iteration_is_green() {
    let (_s, cell, p, dir, ph) = calm("x1-n0");
    let r = cell.post_checks(&p, &dir, &ph.vol, &ph.specs, &ph.prog, false);
    assert!(!red(&r), "{}", text(&r));
    assert!(
        ph.prog.published > 0,
        "the calm phases published nothing: {:?}",
        ph.prog
    );
}

/// A deliberately lost commit (the published tip removed behind the bucket's
/// back) turns the cell red.
#[test]
fn control_a_lost_commit_turns_the_cell_red() {
    let (_s, cell, p, dir, ph) = calm("x1-n1");
    let bucket = DirBucket::open(&ph.specs[0].bucket);
    let tip = keys_of(&bucket)
        .into_iter()
        .find(|k| k.ends_with(&lunix_format::paths::commit(CommitSeq(ph.prog.published))))
        .expect("the published commit");
    let before = keys_of(&bucket).len();
    bucket.tamper_delete(&tip);
    let after = keys_of(&DirBucket::open(&ph.specs[0].bucket)).len();
    assert_eq!(after + 1, before, "the tamper removed {tip}");
    let r = cell.post_checks(&p, &dir, &ph.vol, &ph.specs, &ph.prog, false);
    assert!(red(&r), "the cell stayed green with the tip commit lost");
    assert!(text(&r).contains("published commit"), "{}", text(&r));
}

/// An object the chain names removed with no DELETE of the system's own (an
/// unlogged removal) turns the cell red: `fsck --bucket --deep` names it.
#[test]
fn control_an_unlogged_removal_turns_the_cell_red() {
    let (_s, cell, p, dir, ph) = calm("x1-n2");
    let bucket = DirBucket::open(&ph.specs[0].bucket);
    // Every segment: the ones the chain names are among them.
    let segs: Vec<String> = keys_of(&bucket)
        .into_iter()
        .filter(|k| lunixd::testsupport::KeyKind::of(k) == lunixd::testsupport::KeyKind::Segments)
        .collect();
    assert!(!segs.is_empty(), "the calm phases published no segment");
    for seg in &segs {
        bucket.tamper_delete(seg);
    }
    let r = cell.post_checks(&p, &dir, &ph.vol, &ph.specs, &ph.prog, false);
    assert!(
        red(&r),
        "the cell stayed green with a referenced segment removed"
    );
    assert!(text(&r).contains("fsck"), "{}", text(&r));
}

/// With the repair disabled (a hook that fails `sync.repair.before_put`) a
/// scripted "landed DELETE plus a later reference" iteration is red: the
/// object never comes back.
#[test]
fn control_the_repair_disabled_turns_a_scripted_iteration_red() {
    let (_scratch, root) = scratch_root("x1-n3");
    let mut cell = Cell::new(root, Vec::new());
    // Red on purpose: nothing to keep.
    cell.keep_red = AtomicUsize::new(0);
    let mut p = cell.plan_for(2, false, Prov::Repair, None);
    p.no_repair = true;
    p.wait_s = 45;
    let r = cell.iterate(&p);
    assert!(red(&r), "the cell stayed green with the repair disabled");
    assert!(text(&r).contains("timed out"), "{}", text(&r));
}

/// An oracle that is a few ops short (the ops the cut covers, forgotten) is
/// not the device the import reads: prefix-consistency turns the cell red.
#[test]
fn control_a_wrong_prefix_turns_the_cell_red() {
    let (_s, cell, p, dir, ph) = calm("x1-n4");
    let mut prog = ph.prog.clone();
    let n = prog.seq_of.len();
    assert!(n > 20, "the calm phases ran {n} ops");
    prog.seq_of.truncate(n - 8);
    let r = cell.post_checks(&p, &dir, &ph.vol, &ph.specs, &prog, false);
    assert!(red(&r), "the cell stayed green with a wrong oracle prefix");
    assert!(text(&r).contains("prefix-consistency"), "{}", text(&r));
}

// The prefix check by itself.

fn seqs(ranges: &[(u64, u64)]) -> Vec<Seq> {
    ranges.iter().map(|&(lo, hi)| Seq { lo, hi }).collect()
}

/// An exact range above the cut is not in it: the op is (35, 36], the cut 35.
#[test]
fn x1_prefix_exact_range_takes_no_op_more() {
    let a = allowed_prefixes(&seqs(&[(33, 34), (34, 35), (35, 36)]), None, 35);
    assert_eq!(a.prefixes, [2]);
    assert_eq!(a.open, None);
}

/// A mark took one of 35 and 36: the op may be either side of the cut. Only
/// that one op: not the one after it, and never one less.
#[test]
fn x1_prefix_open_range_takes_one_op_more() {
    let s = seqs(&[(33, 34), (34, 36), (36, 37)]);
    let a = allowed_prefixes(&s, None, 35);
    assert_eq!(a.prefixes, [1, 2]);
    assert_eq!(a.open, Some(2));
    assert!(!a.prefixes.contains(&0), "one op less");
    assert!(!a.prefixes.contains(&3), "two ops more");
    // A cut at the range's upper end holds the op for certain.
    assert_eq!(allowed_prefixes(&s, None, 36).prefixes, [2]);
    // A cut at the lower end cannot hold it.
    assert_eq!(allowed_prefixes(&s, None, 34).prefixes, [1]);
}

/// The op in flight at the kill counts only above its own lower bound.
#[test]
fn x1_prefix_in_flight_op() {
    let s = seqs(&[(33, 34), (34, 35)]);
    assert_eq!(allowed_prefixes(&s, Some(35), 36).prefixes, [2, 3]);
    assert_eq!(allowed_prefixes(&s, Some(35), 35).prefixes, [2]);
    assert_eq!(allowed_prefixes(&s, None, 36).prefixes, [2]);
}

/// A mark took 35 between the last completed op and the one in flight, which
/// therefore has 36 or more: a cut at 35 cannot hold it.
#[test]
fn x1_prefix_in_flight_op_after_a_mark() {
    let p = Prog::parse("b 0 33\nd 0 33 34\nb 1 35\n");
    assert_eq!(p.in_flight(), Some(35));
    assert_eq!(allowed_prefixes(&p.seq_of, p.in_flight(), 35).prefixes, [1]);
    assert_eq!(
        allowed_prefixes(&p.seq_of, p.in_flight(), 36).prefixes,
        [1, 2]
    );
}

/// The lines printed for a case: the tenure's `base` line and the ops around
/// the one in question, the latest run of it.
#[test]
fn x1_prefix_lines_around_an_op() {
    let text =
        "b 0 1\nd 0 1 2\nb 1 2\nbase 1 2\nb 1 2\nd 1 2 3\nb 2 3\nd 2 3 4\nb 3 4\nd 3 4 5\nb 4 5\n";
    let n = |v: Vec<String>| -> Vec<usize> {
        v.iter()
            .map(|l| {
                let l = l.strip_prefix("progress line ").expect("the prefix");
                l.split(':')
                    .next()
                    .expect("a number")
                    .parse()
                    .expect("a number")
            })
            .collect()
    };
    // Op 2: lines of ops 1 (its rerun), 2 and 3, and the `base` before them.
    assert_eq!(n(lines_around(text, Some(2))), [4, 5, 6, 7, 8, 9, 10]);
    // Op 3: the `base` line lies before the window and is printed first.
    assert_eq!(n(lines_around(text, Some(3))), [4, 7, 8, 9, 10, 11]);
    // Past the last op, or none named: the last begun.
    assert_eq!(n(lines_around(text, None)), [4, 9, 10, 11]);
    assert_eq!(n(lines_around(text, Some(9))), [4, 9, 10, 11]);
    assert!(lines_around("", None).is_empty());
}

/// Op 1 took 35 and a mark 36, which the kill lost: recovery ends at 35 and
/// hands 36 out again. The `base` line cuts op 1's range to 35, so a cut at 35
/// wants op 1 and not the next tenure's op at 36.
#[test]
fn x1_prefix_lost_mark_is_cut_at_the_recovered_number() {
    let p = Prog::parse("b 0 33\nd 0 33 34\nb 1 34\nd 1 34 36\nbase 2 35\nb 2 35\nd 2 35 36\n");
    assert_eq!(p.seq_of, seqs(&[(33, 34), (34, 35), (35, 36)]));
    let a = allowed_prefixes(&p.seq_of, None, 35);
    assert_eq!(a.prefixes, [2]);
    assert_eq!(a.open, None);
}

/// The op in flight at the kill that the device holds lies between what was
/// read before it and the recovered number, open when a mark is between.
#[test]
fn x1_prefix_base_bounds_the_op_in_flight() {
    let p = Prog::parse("b 0 33\nd 0 33 34\nb 1 34\nbase 2 35\n");
    assert_eq!(p.seq_of, seqs(&[(33, 34), (34, 35)]));
    let p = Prog::parse("b 0 33\nd 0 33 34\nb 1 34\nbase 2 36\n");
    assert_eq!(p.seq_of, seqs(&[(33, 34), (34, 36)]));
    assert_eq!(p.begun, 2);
    // Not on the device: nothing is added.
    let p = Prog::parse("b 0 33\nd 0 33 34\nb 1 34\nbase 1 34\n");
    assert_eq!(p.seq_of, seqs(&[(33, 34)]));
}

/// A hole in the prefix-writer's records (record 3 missing, 4 present) and a
/// record past the end are both seen; an intact log is not.
#[test]
fn control_a_hole_in_the_log_is_seen() {
    let seed = 9;
    let mut dev = vec![0u8; usize::try_from(plan::SIZE).expect("size")];
    let at = |k: u64| usize::try_from(plan::LOG_START + k * plan::BLOCK).expect("at");
    for k in 0..5u64 {
        dev[at(k)..at(k) + 4096].copy_from_slice(&plan::record(k, seed));
    }
    let (m, bad) = plan::log_prefix(&dev, seed);
    assert_eq!((m, bad.len()), (5, 0), "an intact log: {bad:?}");
    dev[at(3)..at(3) + 4096].fill(0);
    let (m, bad) = plan::log_prefix(&dev, seed);
    assert_eq!(m, 3, "the records end at the hole");
    assert!(!bad.is_empty(), "record 4 stands past the hole: {bad:?}");
    // A flipped byte inside a record ends the prefix there too.
    let mut dev2 = dev.clone();
    dev2[at(3)..at(3) + 4096].copy_from_slice(&plan::record(3, seed));
    dev2[at(1) + 100] ^= 1;
    let (m, bad) = plan::log_prefix(&dev2, seed);
    assert_eq!(m, 1);
    assert!(!bad.is_empty(), "{bad:?}");
}

/// The chain check after GC wants every slot from GC's retained floor to the
/// tip, the retained FULLs below the newest FULL's `chain_floor` included. A
/// commit lost at the floor, above it, or a retained one below it turns the
/// check red; one GC may delete (below the retained floor) does not.
#[test]
fn control_the_chain_check_after_gc_wants_the_retained_commits() {
    let (_s, cell, p, dir, ph) = calm_ops("x1-n5", Some(120));
    let r = cell.post_checks(&p, &dir, &ph.vol, &ph.specs, &ph.prog, false);
    assert!(!red(&r), "{}", text(&r));
    let (end, meta) = r
        .expect("the checks ran")
        .end
        .expect("the checks reached the end of the bucket");
    let commits = end.commits();
    let f = inv::gc_floors(&commits, &meta).expect("a FULL in the bucket");
    let (lo, tip) = (
        *commits.keys().next().expect("a commit"),
        *commits.keys().next_back().expect("a commit"),
    );
    assert!(
        f.keep < f.floor && f.floor < tip,
        "the calm run keeps retained commits below the floor: {f:?}, slots {lo}..={tip}"
    );
    assert!(
        inv::chain_with(&end, &meta, inv::ChainMode::AfterGc).is_empty(),
        "the untouched bucket is green"
    );
    let without = |slot: u64| Snap {
        objects: end
            .objects
            .iter()
            .filter(|(k, _)| {
                !(lunixd::testsupport::KeyKind::of(k) == lunixd::testsupport::KeyKind::Commits
                    && k.rsplit('/')
                        .next()
                        .and_then(|h| u64::from_str_radix(h, 16).ok())
                        == Some(slot))
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        ops: Vec::new(),
    };
    // Slots GC may delete: below the retained floor.
    if lo < f.keep {
        let bad = inv::chain_with(&without(lo), &meta, inv::ChainMode::AfterGc);
        assert!(
            bad.is_empty(),
            "slot {lo} is below the retained floor: {bad:?}"
        );
    }
    // A lost commit at the floor, strictly above it, and a retained one
    // below it (a FULL the retained set keeps) are red.
    let mid = f.floor + (tip - f.floor) / 2;
    for (what, slot) in [
        ("at the chain_floor", f.floor),
        ("above the chain_floor", mid),
        ("retained below the chain_floor", f.keep),
    ] {
        assert!(commits.contains_key(&slot), "slot {slot} ({what}) exists");
        let bad = inv::chain_with(&without(slot), &meta, inv::ChainMode::AfterGc);
        assert!(
            bad.iter()
                .any(|b| b.contains(&format!("slot {slot} is missing"))),
            "a commit lost {what} (slot {slot}, floors {f:?}) left the chain check green: {bad:?}"
        );
    }
}

/// A repair of an object the scripted event does not own is seen: an object
/// DELETEd and PUT again in the tenure (single or batch DELETE) is repaired,
/// one the event owns is allowed, one PUT with no DELETE before it is not a
/// repair.
#[test]
fn control_a_repair_outside_the_scripted_set_is_seen() {
    use lunix_s3fault::{OpKind, OpRecord, Outcome};
    let rec = |n: u64, kind: OpKind, key: &str, keys: &[&str]| OpRecord {
        n,
        handle: "host0".into(),
        kind,
        key: key.to_owned(),
        range: None,
        outcome: Outcome::Ok,
        applied: true,
        applied_seq: Some(n),
        t_applied: None,
        applied_keys: keys.iter().map(|k| (*k).to_owned()).collect(),
        t_start: Duration::ZERO,
        t_end: Duration::ZERO,
        bytes: 0,
    };
    let ops = vec![
        rec(1, OpKind::Put, "vol/segments/0000000000000001", &[]),
        rec(2, OpKind::Delete, "vol/segments/0000000000000002", &[]),
        rec(
            3,
            OpKind::DeleteBatch,
            "",
            &[
                "vol/segments/0000000000000003",
                "vol/segments/0000000000000004",
            ],
        ),
        rec(4, OpKind::Put, "vol/segments/0000000000000002", &[]),
        rec(5, OpKind::Put, "vol/segments/0000000000000004", &[]),
        rec(6, OpKind::Put, "vol/segments/0000000000000009", &[]),
    ];
    let keys = puts_after_delete(ops);
    assert_eq!(
        keys.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "vol/segments/0000000000000002",
            "vol/segments/0000000000000004"
        ],
        "an object PUT again after a DELETE of it is a repair, one never deleted is not"
    );
    let owned = vec!["segments/0000000000000002".to_owned()];
    assert_eq!(
        unscripted(&keys, &owned),
        [&"vol/segments/0000000000000004".to_owned()],
        "the event owns the first, not the second"
    );
    assert!(
        unscripted(&keys, &[]).len() == 2,
        "with no scripted event every repair is unscripted"
    );
}

/// What a failed attach must leave behind is checked: a held `LOCK`, an
/// engine-named thread and a call on the bucket after the error are each seen.
#[test]
fn control_a_failed_attach_that_left_something_is_seen() {
    let (_s, root) = scratch_root("x1-busy");
    let bucket = DirBucket::open(&root.join("bucket"));
    let host = bucket.host("host0");
    let voldir = root.join("vol");
    std::fs::create_dir_all(&voldir).expect("voldir");
    SOLO.store(true, Ordering::SeqCst);
    // Nothing left: green.
    nothing_left_of(&voldir, &host, host.op_count(), "a control");
    // A held LOCK.
    let lock = std::fs::File::create(voldir.join("LOCK")).expect("LOCK");
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("take LOCK");
    let held = catch_unwind(AssertUnwindSafe(|| {
        nothing_left_of(&voldir, &host, host.op_count(), "a control");
    }));
    assert!(held.is_err(), "a held LOCK went unseen");
    drop(lock);
    // An engine-named thread.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t = {
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("lunix-zombie".into())
            .spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
            .expect("a thread")
    };
    // The thread's comm may take a moment to show.
    let t0 = Instant::now();
    while engine_threads().is_empty() && t0.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let seen = catch_unwind(AssertUnwindSafe(|| {
        nothing_left_of(&voldir, &host, host.op_count(), "a control");
    }));
    stop.store(true, Ordering::SeqCst);
    t.join().expect("the thread ends");
    assert!(seen.is_err(), "an engine-named thread went unseen");
    // A call on the bucket after the error: the log is longer than it was.
    let object = host.fault_store();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        use object_store::ObjectStoreExt as _;
        object
            .head(&object_store::path::Path::from("vol/none"))
            .await
            .ok();
    });
    assert!(!host.ops().is_empty(), "the handle logged the call");
    let late = catch_unwind(AssertUnwindSafe(|| {
        nothing_left_of(&voldir, &host, 0, "a control");
    }));
    assert!(late.is_err(), "a call after the error went unseen");
    SOLO.store(false, Ordering::SeqCst);
}

// ------------------------------------------------- X1-B: the same cell on MinIO

/// The gate of an X1-B cell. A MinIO cell **fails** without MinIO (plan M17
/// "Common conditions"); `tests/exit2/x1b.sh` sets the environment up.
fn require_minio() -> minio::Gate {
    assert!(
        minio::enabled(),
        "blocked: a MinIO cell needs LUNIX_EXIT2_MINIO=1 and the LUNIX_S3_TEST_* environment of \
         tools/minio.sh (run it through tests/exit2/x1b.sh); it fails, it does not skip"
    );
    minio::Gate::from_env(minio::env()).expect(
        "blocked: LUNIX_EXIT2_GATE_CTL is not set (the bucket gate of tests/exit2/tcpgate.py)",
    )
}

/// X1-B: real clients against MinIO, no device. The iterations of X1-A over
/// the bucket gate: the same children, the same kill points, the same five
/// checks, with MinIO as the bucket and the gate for partitions and request
/// counts. One iteration at a time (the gate is one bucket). Counts:
/// `LUNIX_EXIT2_FULL=1` is the gate's 100 iterations (chunk alternating, modes
/// rotating, volume 4 GiB), smoke 3. Provocations are X1-A's (they need the
/// fault store's op log).
///
/// ```text
/// tests/exit2/x1b.sh
/// ```
#[test]
fn minio_x1_b_cell() {
    let gate = require_minio();
    let t0 = Instant::now();
    gate.reset().expect("the gate's counters reset");
    let points = list_crashpoints();
    let (_scratch, root) = scratch_root("x1b");
    let cell = Cell::new(root, points);
    let base: u64 = env_u64("LUNIX_EXIT2_ITERS", if full() { 100 } else { 3 });
    let calib: u64 = env_u64("LUNIX_EXIT2_CALIB", if full() { 6 } else { 1 }).min(base);
    let calibration: Vec<Plan> = (0..calib)
        .map(|n| cell.plan_for(n, true, Prov::None, None))
        .collect();
    cell.run_stage(calibration, 1);
    let mut rng = TestRng::new(0x5eed_00b1 ^ cell.base_seed);
    let drawable: Vec<String> = cell.drawable().into_iter().map(str::to_owned).collect();
    assert!(!drawable.is_empty(), "no point to draw");
    let mut plans = Vec::new();
    for n in calib..base {
        let point = &drawable[usize::try_from(rng.below(drawable.len() as u64)).expect("draw")];
        let arm = cell.arm_at(&mut rng, point);
        plans.push(cell.plan_for(n, false, Prov::None, Some(arm)));
    }
    cell.run_stage(plans, 1);
    let mode = gate.mode().expect("the gate answers");
    let counts = gate.counts().expect("the gate counts");
    let t = cell.tally.lock().expect("tally");
    println!(
        "x1-b iterations: {} of {base} (calibration {calib}, configs: chunk alternating, modes rotating, volume 4 GiB)",
        t.iterations
    );
    println!(
        "x1-b kills: {} at a crash point, {} by the child itself; steals {}, forced imports {}",
        t.kills_point, t.kills_self, t.steals, t.forced_imports
    );
    println!("x1-b points killed at: {:?}", t.fired);
    println!(
        "x1-b open-range allowance used by {} of {} iterations",
        t.open_range, t.iterations
    );
    println!("x1-b requests: {counts:?}");
    println!("x1-b wall time {:.0} s", t0.elapsed().as_secs_f64());
    let failures = t.failures.clone();
    let iterations = t.iterations;
    drop(t);
    assert!(
        failures.is_empty(),
        "{} red iteration(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(iterations, base, "the iteration count");
    assert_eq!(mode, "pass", "the bucket partition was left on at the end");
    assert!(
        counts.put > 0 && counts.get > 0,
        "the cell sent no requests: {counts:?}"
    );
}

/// A child that ends cleanly with the partition left on turns the cell red,
/// and the check heals the gate.
#[test]
fn minio_x1_b_control_a_partition_left_on_turns_it_red() {
    let gate = require_minio();
    gate.partition(true).expect("the gate partitions");
    let r = gate_after_child("control", true);
    assert!(
        r.is_err(),
        "a clean exit with the partition on stayed green"
    );
    assert_eq!(
        gate.mode().expect("mode"),
        "pass",
        "the check heals the gate"
    );
    // A killed child's leftover partition is healed without a verdict.
    gate.partition(true).expect("the gate partitions");
    assert!(gate_after_child("control", false).is_ok());
    assert_eq!(gate.mode().expect("mode"), "pass");
}
