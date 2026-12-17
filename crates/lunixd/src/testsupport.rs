//! The in-process volume builder for the stack tests (M12b), fsck (M14), GC
//! on the real stack (M17.B) and the phase 1 exit tests (M15): a volume made
//! by [`crate::stack`] on a scratch directory, opened as a [`VolumeStack`]
//! without a block device, driven through the engine's queue handlers, and
//! crashed the way the plan's stack model test defines a crash.
//!
//! Test code only: the module exists with the `testsupport` cargo feature.
//!
//! # Stable API (M17.B, M15)
//!
//! | item | what |
//! |---|---|
//! | [`VolumeBuilder`] | the settings of a new volume (mode, chunk size, size, queues, `volume.json` and engine tweaks) and [`VolumeBuilder::create`] |
//! | [`TestVolume`] | a created volume ([`at`](TestVolume::at) for an existing directory): [`open`](TestVolume::open), [`open_with`](TestVolume::open_with), [`params`](TestVolume::params), [`crash`](TestVolume::crash), [`crash_driven`](TestVolume::crash_driven), [`crash_with`](TestVolume::crash_with), [`check`](TestVolume::check), [`fsck_args`](TestVolume::fsck_args), [`copy_as`](TestVolume::copy_as); and [`close`] |
//! | [`Driver`] | the queue driver: requests go to the engine's [`QueueHandler`]s as a ublk queue would hand them over, one at a time, so the order of the writes is the order of their `write_seq` |
//! | [`DeviceModel`], [`ModelOp`] | the flat-device oracle with the crash question: after a crash the device equals the oracle after some prefix of the mutating requests, at least as long as the durable prefix |
//! | [`payload`] | deterministic write data, incompressible, half or highly compressible by seed |
//! | [`damage_journal`], [`damage_unsynced`] | the two halves of a crash, usable on a volume directory nothing has open |
//! | [`SyncTracker`], [`SyncLoss`] | the store's durability record and what a crash undid |
//! | [`TestRng`] | a seeded generator (no `rand` dependency) |
//! | [`Scratch`], [`fsck`], [`fsck_binary`] | a scratch directory on a real file system, and `lunix-fsck` on a closed volume |
//!
//! Additions keep these signatures; a change that breaks them is listed in
//! the milestone report that makes it.
//!
//! # What a crash is (plan M12, stack model test)
//!
//! [`TestVolume::crash_with`] drops the engine without a final commit, then:
//!
//! 1. **Store:** the volume's [`SyncTracker`] (the store's `FsOps` test hook,
//!    installed through `OpenParams::store_fs`) undoes every rename and
//!    unlink no directory `fsync` covered, newest first, and cuts every file
//!    a rename published or `fdatasync` named back to what its last
//!    `fdatasync` covered. A store that reports an object durable before
//!    syncing it loses the object here, and the oracle sees it.
//! 2. **Journal:** every lane's records past its last flush point are damaged
//!    at byte level ([`damage_journal`]). The flush point is the larger of
//!    the caller's bound (what a completed FLUSH or FUA write covered, which
//!    the [`Driver`] tracks) and the flushed watermark the surviving records
//!    and marks carry on disk (ADR-4): a crash cannot touch a record a
//!    completed group flush made durable, so nothing at or below it changes.
//!    Each record above it is kept, zeroed (never written), torn from a
//!    sector boundary, or has one byte flipped, at random, independently in
//!    every lane and in the mark ring.
//! 3. **Files never synced:** `*.tmp` and `*.open` files are deleted,
//!    truncated or kept at random ([`damage_unsynced`]).
//!
//! Outside the hook: `lunix-index` syncs with its own calls, and the journal
//! is the journal's (part 2). [`VolumeBuilder::small_journal`] shrinks the
//! ring files so a short test wraps, reclaims and reinitialises them.
//!
//! # Example
//!
//! ```no_run
//! use lunixd::testsupport::{close, Driver, VolumeBuilder};
//! use lunix_format::CryptoMode;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let vol = VolumeBuilder::new("/scratch/vols")
//!     .manual()
//!     .mode(CryptoMode::Encrypted)
//!     .chunk_size(16 << 10)
//!     .create()?;
//! let stack = vol.open()?;
//! let mut d = Driver::new(&stack)?;
//! assert!(d.write(0, 0, &[7u8; 4096], false).is_ok());
//! assert!(d.flush(0).is_ok());
//! let damage = vol.crash_driven(d, stack, 1);
//! assert!(damage.durable_floor.0 >= 1);
//! let stack = vol.open()?;
//! close(stack)?;
//! # Ok(())
//! # }
//! ```

mod bucket;
mod leak;
mod threadkind;
mod twohosts;

pub use bucket::{
    AssumeAuthority, BackendOpts, BackendSetupError, BackendVolume, HostBucket, HostId, KeyKind,
    MapRegistrar, Prefill, TestBucket,
};
pub use leak::ListLeak;
pub use threadkind::{ThreadProbe, QUEUE_THREAD_PREFIX};
pub use twohosts::{Takeover, TwoHosts, START_WALL_MS};

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use lunix_crypto::keyring::{Argon2Cost, KeyFile};
use lunix_engine::{EngineConfig, OnJournalDamage};
use lunix_format::journal::{scan_file, RecordKind, RECORD_HEADER_LEN};
use lunix_format::local::VolumeJson;
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{CryptoMode, IdLen, VolumeUuid, WriteSeq};
use lunix_iface::block::{
    BlockEngine, Completer, IoOp, IoRequest, IoStatus, QueueConfig, QueueHandler, QueueId, Tag,
};
use lunix_iface::ctl::Secret;
use lunix_iface::journal::Journal;
use lunix_iface::Error;
use lunix_journal::{FileJournal, JournalConfig, DEFAULT_MARK_IDLE};
use lunix_store::{read_volume_file, FsOps, RealFs};

use crate::check::{check_volume, CheckReport};
use crate::stack::{
    create_volume, open_volume, random_bytes, AttachCredential, CreateParams, EngineTweak,
    OpenParams, StackError, VolumeStack,
};

/// Waits until the remote driver of `a` armed the half (a detach before that
/// leaves the lease to expire, C1), or until the list-lost marker stands (the
/// driver then stays unarmed until the clearing pass, and the detach answers
/// not durable at once). A stack with no driver (disabled hooks, no remote
/// half) has nothing to wait for.
///
/// # Panics
/// The driver neither armed nor found the marker within 60 s.
pub fn wait_driver_armed(a: &crate::stack::BackendAttached) {
    let Some(remote) = a.stack.remote.as_ref() else {
        return;
    };
    let shared = remote.shared();
    let t0 = Instant::now();
    while shared.driver_unarmed() {
        if crate::stack::backend_status(&a.stack).is_some_and(|s| s.remote_gc.list_lost) {
            return;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the remote half never armed: {:?}",
            crate::stack::backend_status(&a.stack)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A change to the `volume.json` defaults.
pub type JsonTweak = Box<dyn Fn(&mut VolumeJson) + Send + Sync>;

/// The Argon2id cost of a test passphrase slot (the smallest the keyring
/// takes in tests).
pub const TEST_ARGON2: Argon2Cost = Argon2Cost {
    m_kib: 19_456,
    t: 2,
    p: 1,
};

const BLOCK: u64 = 4096;

/// Builds a new volume under a scratch directory.
///
/// The fields are public; the `#[must_use]` setters are shorthands.
pub struct VolumeBuilder {
    /// The directory that holds the volume directory (and, for an encrypted
    /// volume without a passphrase, its generated key file).
    pub parent: PathBuf,
    /// Chunk size (16 KiB or 64 KiB in the stack tests).
    pub chunk_size: u32,
    /// Size in bytes (a multiple of the chunk size).
    pub size_bytes: u64,
    /// Crypto mode.
    pub mode: CryptoMode,
    /// A passphrase slot. Without one an encrypted volume gets a generated key
    /// file next to the volume directory ([`TestVolume::key_file`]) and an
    /// integrity volume its own `integrity.key` (D16).
    pub passphrase: Option<String>,
    /// Journal lanes (queues).
    pub queues: u16,
    /// `volume.json` changes, applied after the builder's own default
    /// ([`default_journal_max`](Self::default_journal_max)).
    pub json: Option<JsonTweak>,
    /// Engine settings (background coordinator off, manual ticks).
    pub engine: Option<EngineTweak>,
    /// Compression policy (descriptor).
    pub policy: CodecPolicy,
    /// Compression level for `policy`.
    pub level: i8,
    /// Map id-prefix length (16 or 32).
    pub id_len: IdLen,
    /// Map fanout (256 or 512).
    pub map_fanout: u16,
    /// The destage pool's worker threads (`None`: M9's default).
    pub destage_workers: Option<usize>,
    /// What an open does about journal damage.
    pub on_journal_damage: OnJournalDamage,
    /// Small journal ring files: `Some(files_per_lane)` opens the journal with
    /// ring files of [`SMALL_RING_FILE`] bytes, `files_per_lane` per lane, so
    /// a short test fills, reclaims and reinitialises them (and each open
    /// scans little). `None`: the production geometry.
    pub small_journal: Option<u64>,
    /// Record the store's durability calls ([`SyncTracker`]) so a crash
    /// undoes what no `fdatasync` or directory `fsync` covered (default on).
    pub track_syncs: bool,
}

/// The ring file length of [`VolumeBuilder::small_journal`]: the smallest the
/// journal takes (a header block and one maximal record), rounded up to
/// 64 KiB.
pub const SMALL_RING_FILE: u64 = (1 << 20) + (64 << 10);

impl VolumeBuilder {
    /// Defaults: 64 KiB chunks, 1 GiB, `integrity`, one queue, `Auto`
    /// compression at level 1, 16-byte id prefixes, fanout 512, the daemon's
    /// engine settings (background coordinator on).
    pub fn new(parent: impl Into<PathBuf>) -> Self {
        Self {
            parent: parent.into(),
            chunk_size: 64 << 10,
            size_bytes: 1 << 30,
            mode: CryptoMode::Integrity,
            passphrase: None,
            queues: 1,
            json: None,
            engine: None,
            policy: CodecPolicy::Auto,
            level: 1,
            id_len: IdLen::Sixteen,
            map_fanout: 512,
            destage_workers: None,
            on_journal_damage: OnJournalDamage::Wipe,
            small_journal: None,
            track_syncs: true,
        }
    }

    /// Sets the crypto mode.
    #[must_use]
    pub fn mode(mut self, mode: CryptoMode) -> Self {
        self.mode = mode;
        self
    }

    /// Sets the chunk size.
    #[must_use]
    pub fn chunk_size(mut self, bytes: u32) -> Self {
        self.chunk_size = bytes;
        self
    }

    /// Sets the size.
    #[must_use]
    pub fn size_bytes(mut self, bytes: u64) -> Self {
        self.size_bytes = bytes;
        self
    }

    /// Sets the queue (lane) count.
    #[must_use]
    pub fn queues(mut self, queues: u16) -> Self {
        self.queues = queues;
        self
    }

    /// Sets a passphrase slot.
    #[must_use]
    pub fn passphrase(mut self, passphrase: &str) -> Self {
        self.passphrase = Some(passphrase.to_owned());
        self
    }

    /// Small journal ring files, `files_per_lane` per lane (at least 2).
    #[must_use]
    pub fn small_journal(mut self, files_per_lane: u64) -> Self {
        self.small_journal = Some(files_per_lane.max(2));
        self
    }

    /// Deterministic engine for tests: no background coordinator (the test
    /// calls `commit_now` and `tick`), two read helpers, two destage workers.
    /// Replaces any earlier engine tweak.
    #[must_use]
    pub fn manual(mut self) -> Self {
        self.engine = Some(Arc::new(|c: &mut EngineConfig| {
            c.background = false;
            c.read_helpers = 2;
        }));
        self.destage_workers = Some(2);
        self
    }

    /// The `journal_max` the builder writes before the caller's tweak: the
    /// smallest ring the queues fit (`queues` x 128 MiB), at least 256 MiB.
    pub fn default_journal_max(&self) -> u64 {
        (u64::from(self.queues) * (128 << 20)).max(256 << 20)
    }

    /// Creates the volume (descriptor, keys, genesis) without opening it.
    ///
    /// # Errors
    /// What `stack::create_volume` reports, or the key file write.
    pub fn create(self) -> Result<TestVolume, StackError> {
        std::fs::create_dir_all(&self.parent)?;
        let key_file = if self.mode == CryptoMode::Encrypted && self.passphrase.is_none() {
            let r: [u8; 8] = random_bytes()?;
            let path = self.parent.join(format!("key-{}.bin", hex(&r)));
            let kf = KeyFile::generate().map_err(Error::from)?;
            kf.write_new(&path).map_err(Error::from)?;
            Some(path)
        } else {
            None
        };
        let journal_max = self.default_journal_max();
        let tweak = |j: &mut VolumeJson| {
            j.journal_max = journal_max;
            if let Some(t) = &self.json {
                t(j);
            }
        };
        let created = create_volume(&CreateParams {
            name: "test",
            parent: &self.parent,
            size_bytes: self.size_bytes,
            chunk_size: self.chunk_size,
            mode: self.mode,
            policy: self.policy,
            level: self.level,
            id_len: self.id_len,
            map_fanout: self.map_fanout,
            key_file: key_file.as_deref(),
            passphrase: self.passphrase.as_deref().map(str::as_bytes),
            argon2: TEST_ARGON2,
            json: Some(&tweak),
        })?;
        let syncs = self
            .track_syncs
            .then(|| Arc::new(SyncTracker::new(&created.voldir)));
        Ok(TestVolume {
            voldir: created.voldir,
            builder: self,
            uuid: created.uuid,
            key_file,
            syncs,
        })
    }
}

/// A volume made by [`VolumeBuilder`].
pub struct TestVolume {
    /// `<parent>/<uuid>`.
    pub voldir: PathBuf,
    /// The builder's settings, for reopening.
    pub builder: VolumeBuilder,
    /// The volume uuid.
    pub uuid: VolumeUuid,
    /// The generated key file of an encrypted volume made without a
    /// passphrase.
    pub key_file: Option<PathBuf>,
    /// The store's durability calls of every open (when
    /// [`VolumeBuilder::track_syncs`]).
    pub syncs: Option<Arc<SyncTracker>>,
}

impl std::fmt::Debug for TestVolume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestVolume")
            .field("voldir", &self.voldir)
            .field("mode", &self.builder.mode)
            .field("chunk_size", &self.builder.chunk_size)
            .finish_non_exhaustive()
    }
}

impl TestVolume {
    /// An existing volume directory made with `builder`'s settings (a child
    /// process of a crash test, a copy), with the key file of an encrypted
    /// volume made without a passphrase. Reads the uuid from the descriptor.
    ///
    /// # Errors
    /// The descriptor cannot be read or decoded.
    pub fn at(
        voldir: impl Into<PathBuf>,
        builder: VolumeBuilder,
        key_file: Option<PathBuf>,
    ) -> Result<TestVolume, StackError> {
        let voldir = voldir.into();
        let bytes = read_volume_file(&voldir)?;
        let desc = VolumeDescriptor::decode(&bytes).map_err(Error::from)?;
        let syncs = builder
            .track_syncs
            .then(|| Arc::new(SyncTracker::new(&voldir)));
        Ok(TestVolume {
            voldir,
            builder,
            uuid: desc.volume_uuid,
            key_file,
            syncs,
        })
    }

    /// The credential an attach of this volume needs.
    pub fn credential(&self) -> AttachCredential {
        let b = &self.builder;
        let passphrase = b
            .passphrase
            .as_ref()
            .map(|p| Secret::new(p.as_bytes().to_vec()));
        match b.mode {
            CryptoMode::Plain => AttachCredential::default(),
            CryptoMode::Integrity => AttachCredential {
                mode: passphrase.is_some().then_some(CryptoMode::Integrity),
                passphrase,
                ..AttachCredential::default()
            },
            CryptoMode::Encrypted => AttachCredential {
                passphrase,
                key_file: self.key_file.clone(),
                ..AttachCredential::default()
            },
        }
    }

    /// The open parameters the builder implies (credential, queues, engine
    /// tweak, destage workers, journal-damage policy).
    pub fn params(&self) -> OpenParams {
        let b = &self.builder;
        let mut p = OpenParams::new(self.voldir.clone(), b.queues);
        p.credential = self.credential();
        p.tweak.clone_from(&b.engine);
        p.destage_workers = b.destage_workers;
        p.on_journal_damage = b.on_journal_damage;
        if let Some(files) = b.small_journal {
            let lanes = u64::from(b.queues);
            p.journal_tweak = Some(Arc::new(move |j: &mut JournalConfig| {
                j.file_len = SMALL_RING_FILE;
                j.journal_max = lanes * files * SMALL_RING_FILE;
            }));
        }
        if let Some(t) = &self.syncs {
            let fs: Arc<dyn FsOps> = t.clone();
            p.store_fs = Some(fs);
        }
        p
    }

    /// Opens the volume (recovery included) as the daemon would, without a
    /// device: build a [`Driver`] (or queue handlers) from the stack.
    ///
    /// # Errors
    /// What `stack::open_volume` reports (R4, attach check, recovery).
    pub fn open(&self) -> Result<VolumeStack, StackError> {
        self.open_with(|_| {})
    }

    /// Like [`open`](Self::open) with the parameters changed by `f` first.
    ///
    /// # Errors
    /// What `stack::open_volume` reports.
    pub fn open_with(&self, f: impl FnOnce(&mut OpenParams)) -> Result<VolumeStack, StackError> {
        wait_unlocked(&self.voldir);
        let mut p = self.params();
        f(&mut p);
        open_volume(p)
    }

    /// A crash: drops `stack` without a final commit, then damages every
    /// journal lane past its last flush point and handles the files that were
    /// never synced (see the module docs).
    ///
    /// Without a driver's bound, the flush point is the watermark on disk:
    /// this waits three default mark delays first, so the journal has
    /// witnessed every completed flush with a mark (ADR-4; a volume opened
    /// with a longer or no `mark_idle` needs [`crash_with`](Self::crash_with)).
    /// A caller with a [`Driver`] uses [`crash_driven`](Self::crash_driven),
    /// which needs no wait.
    ///
    /// # Panics
    /// While a [`Driver`] of `stack` is alive.
    pub fn crash(&self, stack: VolumeStack, seed: u64) -> CrashDamage {
        assert_no_driver(&stack);
        std::thread::sleep(3 * DEFAULT_MARK_IDLE);
        self.crash_with(stack, WriteSeq(0), seed)
    }

    /// A crash of a volume driven by `driver`: the driver is dropped (nothing
    /// is in flight between its calls), then [`crash_with`](Self::crash_with)
    /// with the driver's durable bound.
    pub fn crash_driven(&self, driver: Driver, stack: VolumeStack, seed: u64) -> CrashDamage {
        let durable = driver.durable();
        drop(driver);
        self.crash_with(stack, durable, seed)
    }

    /// A crash with `durable` known to be durable (every record at or below
    /// it was covered by a completed FLUSH or FUA write).
    ///
    /// # Panics
    /// While a [`Driver`] of `stack` is alive (its handlers would keep the
    /// journal open while its files are damaged).
    pub fn crash_with(&self, stack: VolumeStack, durable: WriteSeq, seed: u64) -> CrashDamage {
        assert_no_driver(&stack);
        drop(stack);
        let released_after = wait_unlocked(&self.voldir);
        let mut rng = TestRng::new(seed);
        let lost = self.syncs.as_ref().map(|t| t.crash()).unwrap_or_default();
        let mut d = damage_journal(&self.voldir, durable, &mut rng);
        d.store_undone = lost;
        d.released_after = released_after;
        let (removed, truncated) = damage_unsynced(&self.voldir, &mut rng);
        d.files_removed = removed;
        d.files_truncated = truncated;
        d
    }

    /// The store-level self-check (`lunixd check`) of the closed volume.
    ///
    /// # Errors
    /// The check could not run (attach refused, `LOCK` held).
    pub fn check(&self) -> Result<CheckReport, StackError> {
        check_volume(&self.voldir, &self.credential())
    }

    /// The credential arguments of `lunix-fsck` for this volume, or `None`
    /// when it needs a passphrase (which `lunix-fsck` reads from a
    /// descriptor only).
    pub fn fsck_args(&self) -> Option<Vec<String>> {
        match (self.builder.mode, &self.builder.passphrase, &self.key_file) {
            (CryptoMode::Plain, _, _) | (CryptoMode::Integrity, None, _) => Some(Vec::new()),
            (CryptoMode::Encrypted, None, Some(k)) => {
                Some(vec!["--key-file".into(), k.to_string_lossy().into_owned()])
            }
            _ => None,
        }
    }

    /// Copies the closed volume directory to `<parent>/<name>` (same parent,
    /// so the family keyring is shared) and returns it as a volume with the
    /// same settings, without the `volume.json` tweak (already applied). The
    /// copy has the same uuid: open one of the two at a time.
    ///
    /// # Errors
    /// A copy failure.
    pub fn copy_as(&self, name: &str) -> Result<TestVolume, StackError> {
        let to = self.builder.parent.join(name);
        copy_tree(&self.voldir, &to)?;
        let b = &self.builder;
        let syncs = b.track_syncs.then(|| Arc::new(SyncTracker::new(&to)));
        Ok(TestVolume {
            voldir: to,
            builder: VolumeBuilder {
                parent: b.parent.clone(),
                chunk_size: b.chunk_size,
                size_bytes: b.size_bytes,
                mode: b.mode,
                passphrase: b.passphrase.clone(),
                queues: b.queues,
                json: None,
                engine: b.engine.clone(),
                policy: b.policy,
                level: b.level,
                id_len: b.id_len,
                map_fanout: b.map_fanout,
                destage_workers: b.destage_workers,
                on_journal_damage: b.on_journal_damage,
                small_journal: b.small_journal,
                track_syncs: b.track_syncs,
            },
            uuid: self.uuid,
            key_file: self.key_file.clone(),
            syncs,
        })
    }
}

/// A clean close: the final commit (`quiesce`), then the drop.
///
/// # Errors
/// The final commit's error (the stack is dropped anyway).
///
/// # Panics
/// While a [`Driver`] of `stack` is alive (drop it first: its handlers must
/// not outlive the close).
pub fn close(stack: VolumeStack) -> Result<(), Error> {
    assert_no_driver(&stack);
    let r = stack.engine.quiesce();
    let voldir = stack.voldir.clone();
    drop(stack);
    wait_unlocked(&voldir);
    r
}

/// Waits until nothing holds the volume's `LOCK` and returns how long that
/// took. In a multi-threaded test process a closed `LOCK` descriptor can stay
/// held for a moment: a child process another test thread is starting
/// (`lunix-fsck`, a kill-loop child) holds a copy of every descriptor until
/// its `exec` closes it, and the `flock` goes with the last copy. A crash
/// must not touch the files before that, and an open would get `Busy`.
///
/// # Panics
/// When the lock is still held after 30 s.
pub fn wait_unlocked(voldir: &Path) -> Duration {
    let start = Instant::now();
    let path = voldir.join("LOCK");
    loop {
        let Ok(f) = std::fs::File::open(&path) else {
            return start.elapsed();
        };
        if rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_ok() {
            let _ = rustix::fs::flock(&f, rustix::fs::FlockOperation::Unlock);
            return start.elapsed();
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{} is still locked 30 s after its stack was dropped",
            voldir.display()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Live [`Driver`]s per engine (keyed by the engine's address), so `close`
/// and the crashes can refuse a stack whose handlers are still out.
fn live_drivers() -> &'static Mutex<HashMap<usize, usize>> {
    static LIVE: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn engine_key(stack: &VolumeStack) -> usize {
    Arc::as_ptr(&stack.engine) as usize
}

fn assert_no_driver(stack: &VolumeStack) {
    let live = live_drivers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&engine_key(stack))
        .copied()
        .unwrap_or(0);
    assert_eq!(
        live, 0,
        "drop every Driver of the volume before closing or crashing it"
    );
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let ty = e.file_type()?;
        let dst = to.join(e.file_name());
        if ty.is_dir() {
            copy_tree(&e.path(), &dst)?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), &dst)?;
        }
    }
    Ok(())
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

// ------------------------------------------------------------------ rng

/// A seeded splitmix64 generator.
#[derive(Clone, Debug)]
pub struct TestRng(u64);

impl TestRng {
    /// A generator from `seed`.
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next 64 bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value in `0..n` (`0` when `n` is 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }
}

/// `len` deterministic bytes from `seed`. The low two bits of the seed pick
/// the kind: 0 and 3 incompressible, 1 half compressible (16 random bytes,
/// 16 zero bytes), 2 highly compressible (a repeated 64-byte pattern). Two
/// writes with one seed and one length carry the same bytes (dedup).
pub fn payload(seed: u64, len: usize) -> Vec<u8> {
    let mut r = TestRng::new(seed ^ 0x6c75_6e69_785f_7374);
    let mut v = Vec::with_capacity(len + 64);
    match seed & 3 {
        1 => {
            while v.len() < len {
                v.extend_from_slice(&r.next_u64().to_le_bytes());
                v.extend_from_slice(&r.next_u64().to_le_bytes());
                v.extend_from_slice(&[0u8; 16]);
            }
        }
        2 => {
            let mut pat = Vec::with_capacity(64);
            for _ in 0..8 {
                pat.extend_from_slice(&r.next_u64().to_le_bytes());
            }
            while v.len() < len {
                v.extend_from_slice(&pat);
            }
        }
        _ => {
            while v.len() < len {
                v.extend_from_slice(&r.next_u64().to_le_bytes());
            }
        }
    }
    v.truncate(len);
    v
}

// --------------------------------------------------------------- driver

/// The completions and tag buffers of a [`Driver`] (the ublk layer's side of
/// [`Completer`]).
#[derive(Debug)]
pub struct Completions {
    buf_len: usize,
    bufs: HashMap<Tag, Vec<u8>>,
    completed: Vec<(Tag, IoStatus)>,
}

impl Completions {
    fn new(buf_len: u32) -> Self {
        Self {
            buf_len: buf_len as usize,
            bufs: HashMap::new(),
            completed: Vec::new(),
        }
    }
}

impl Completer for Completions {
    fn complete(&mut self, tag: Tag, status: IoStatus) {
        assert!(
            !self.completed.iter().any(|(t, _)| *t == tag),
            "tag {tag:?} completed twice"
        );
        self.completed.push((tag, status));
    }

    fn tag_buf(&mut self, tag: Tag) -> &mut [u8] {
        let n = self.buf_len;
        self.bufs.entry(tag).or_insert_with(|| vec![0; n])
    }
}

/// A request [`Driver::submit`] handed over and [`Driver::finish`] has not
/// collected.
#[derive(Debug)]
pub struct Submitted {
    tag: Tag,
    len: u32,
    buf: Vec<u8>,
    inline: Option<IoStatus>,
}

/// Drives an engine's queue handlers directly, the way a ublk queue hands
/// requests over, one request at a time (each completes before the next is
/// submitted), so the order of the writes is the order of their
/// `write_seq`. Requests go to the queue the caller names (modulo the queue
/// count), so several lanes fill.
///
/// The driver tracks the durable bound a crash must respect
/// ([`durable`](Self::durable)). Drop it before closing or crashing the
/// stack; nothing is in flight between its calls.
pub struct Driver {
    queues: Vec<Box<dyn QueueHandler>>,
    done: Completions,
    journal: Arc<FileJournal>,
    depth: u16,
    next: u16,
    durable: WriteSeq,
    timeout: Duration,
    max_io: u32,
    key: usize,
}

impl Drop for Driver {
    fn drop(&mut self) {
        let mut live = live_drivers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = live.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                live.remove(&self.key);
            }
        }
    }
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver")
            .field("queues", &self.queues.len())
            .field("durable", &self.durable)
            .finish_non_exhaustive()
    }
}

impl Driver {
    /// One handler per journal lane, tag buffers of the volume's
    /// `max_io_buf_bytes`.
    ///
    /// # Errors
    /// The engine refused a handler.
    pub fn new(stack: &VolumeStack) -> Result<Self, Error> {
        Self::with_buf(stack, stack.json.max_io_buf_bytes)
    }

    /// Like [`new`](Self::new) with tag buffers of `max_io_buf_bytes` (at
    /// most what the volume was opened with).
    ///
    /// # Errors
    /// The engine refused a handler.
    pub fn with_buf(stack: &VolumeStack, max_io_buf_bytes: u32) -> Result<Self, Error> {
        Self::through(stack, &*stack.engine, max_io_buf_bytes)
    }

    /// Like [`with_buf`](Self::with_buf) with the handlers of `engine`, which
    /// must be `stack`'s engine behind a decorator (a `RemoteEngine`).
    ///
    /// # Errors
    /// The engine refused a handler.
    pub fn through(
        stack: &VolumeStack,
        engine: &dyn BlockEngine,
        max_io_buf_bytes: u32,
    ) -> Result<Self, Error> {
        let n = stack.journal.lanes();
        let depth = 64;
        let mut queues = Vec::with_capacity(usize::from(n));
        for q in 0..n {
            queues.push(engine.queue_handler(&QueueConfig {
                queue: QueueId(q),
                nr_queues: n,
                depth,
                max_io_buf_bytes,
            })?);
        }
        // The first lane open syncs the records recovery kept (journal docs,
        // on-disk-formats section 5.2): everything below the recovery's next
        // number is durable once the handlers exist.
        let recovered = stack.engine.recovery_report().next_seq.0.saturating_sub(1);
        let key = engine_key(stack);
        *live_drivers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_insert(0) += 1;
        Ok(Self {
            queues,
            done: Completions::new(max_io_buf_bytes),
            journal: Arc::clone(&stack.journal),
            depth,
            next: 0,
            durable: WriteSeq(recovered),
            timeout: Duration::from_secs(120),
            max_io: max_io_buf_bytes,
            key,
        })
    }

    /// The journal's highest issued `write_seq` now. Read right after a
    /// write completed, it is an upper bound of that write's number (the
    /// journal's own marks take numbers too): a commit whose cut is at or
    /// above it covers the write.
    pub fn issued(&self) -> WriteSeq {
        self.journal.last_issued()
    }

    /// The queue count.
    pub fn queues(&self) -> usize {
        self.queues.len()
    }

    /// The largest request the tag buffers take.
    pub fn max_io(&self) -> u32 {
        self.max_io
    }

    /// Every write at or below this `write_seq` is durable: recovery kept it
    /// (the first lane open synced it), or a FLUSH covering it or a FUA
    /// write at or above it completed successfully.
    pub fn durable(&self) -> WriteSeq {
        self.durable
    }

    /// Runs one request on queue `q` (modulo the queue count) and waits for
    /// its completion. Returns the status and, for a successful read, the
    /// data.
    ///
    /// # Panics
    /// When the request does not complete within two minutes, or the engine
    /// completes a tag twice or one that is not outstanding.
    pub fn run(
        &mut self,
        q: usize,
        op: IoOp,
        fua: bool,
        offset_bytes: u64,
        len: u32,
        data: &[u8],
    ) -> (IoStatus, Vec<u8>) {
        // Nothing is in flight: every write acknowledged so far has a number
        // at or below this, and a FLUSH's group covers at least this much.
        let before = self.journal.last_issued();
        let tag = Tag(self.next % self.depth);
        self.next = self.next.wrapping_add(1);
        let req = IoRequest {
            tag,
            op,
            fua,
            offset_bytes,
            len,
        };
        let mut buf = match op {
            IoOp::Write => data.to_vec(),
            IoOp::Read => vec![0u8; len as usize],
            _ => Vec::new(),
        };
        let qi = q % self.queues.len();
        self.queues[qi].on_request(req, &mut buf, &mut self.done);
        let start = Instant::now();
        let mut inline = true;
        let status = loop {
            if let Some(i) = self.done.completed.iter().position(|(t, _)| *t == tag) {
                break self.done.completed.swap_remove(i).1;
            }
            assert!(
                self.done.completed.is_empty(),
                "a tag completed that was not outstanding: {:?}",
                self.done.completed
            );
            inline = false;
            for h in &mut self.queues {
                h.poll(&mut self.done);
            }
            if !self.done.completed.iter().any(|(t, _)| *t == tag) {
                assert!(
                    start.elapsed() < self.timeout,
                    "{op:?} at {offset_bytes} (len {len}) on queue {qi} never completed"
                );
                std::thread::sleep(Duration::from_micros(20));
            }
        };
        let out = if op == IoOp::Read && status.is_ok() {
            if inline {
                buf
            } else {
                self.done.tag_buf(tag)[..len as usize].to_vec()
            }
        } else {
            Vec::new()
        };
        if status.is_ok() {
            match op {
                IoOp::Flush => self.durable = self.durable.max(before),
                // A FUA write waits for every lower number and its own. Its
                // number is above `before`, and a mark may take numbers
                // around it; the journal's counter read now is at or above
                // it; a number between them is a mark issued after the write,
                // which this bound only spares from the crash damage.
                IoOp::Write if fua => {
                    let after = self.journal.last_issued().max(WriteSeq(before.0 + 1));
                    self.durable = self.durable.max(after);
                }
                _ => {}
            }
        }
        (status, out)
    }

    /// Submits one request on queue `q` and returns at once, as a queue thread
    /// hands a request over: [`finish`](Self::finish) collects it. Meant for a
    /// request the engine answers later (a read that waits for the bucket);
    /// until it is collected, [`run`](Self::run) must not be used on this
    /// driver after the request could have completed.
    pub fn submit(&mut self, q: usize, op: IoOp, offset_bytes: u64, len: u32) -> Submitted {
        let tag = Tag(self.next % self.depth);
        self.next = self.next.wrapping_add(1);
        let req = IoRequest {
            tag,
            op,
            fua: false,
            offset_bytes,
            len,
        };
        let mut buf = vec![0u8; len as usize];
        let qi = q % self.queues.len();
        self.queues[qi].on_request(req, &mut buf, &mut self.done);
        let inline = self
            .done
            .completed
            .iter()
            .position(|(t, _)| *t == tag)
            .map(|i| self.done.completed.swap_remove(i).1);
        Submitted {
            tag,
            len,
            buf,
            inline,
        }
    }

    /// Blocks (no polling of the handler) until queue `q`'s wake fd is
    /// readable or `timeout` ran out; true when it was signalled. What a
    /// queue thread asleep in its ring does between requests.
    pub fn wait_wake(&self, q: usize, timeout: Duration) -> bool {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        let qi = q % self.queues.len();
        let fd = self.queues[qi].wake_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let ts = Timespec {
            tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(timeout.subsec_nanos()),
        };
        matches!(poll(&mut fds, Some(&ts)), Ok(n) if n > 0)
    }

    /// Polls every handler once and returns the status and the data of
    /// `pending` when it has completed.
    pub fn finish(&mut self, pending: &mut Submitted) -> Option<(IoStatus, Vec<u8>)> {
        if let Some(status) = pending.inline.take() {
            return Some((status, std::mem::take(&mut pending.buf)));
        }
        for h in &mut self.queues {
            h.poll(&mut self.done);
        }
        let i = self
            .done
            .completed
            .iter()
            .position(|(t, _)| *t == pending.tag)?;
        let status = self.done.completed.swap_remove(i).1;
        let data = self.done.tag_buf(pending.tag)[..pending.len as usize].to_vec();
        Some((status, data))
    }

    /// A write of `data` at `offset_bytes`.
    pub fn write(&mut self, q: usize, offset_bytes: u64, data: &[u8], fua: bool) -> IoStatus {
        let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        self.run(q, IoOp::Write, fua, offset_bytes, len, data).0
    }

    /// A read.
    ///
    /// # Errors
    /// The engine's status when it is not success.
    pub fn read(&mut self, q: usize, offset_bytes: u64, len: u32) -> Result<Vec<u8>, IoStatus> {
        let (s, d) = self.run(q, IoOp::Read, false, offset_bytes, len, &[]);
        if s.is_ok() {
            Ok(d)
        } else {
            Err(s)
        }
    }

    /// Reads `[0, size_bytes)` in requests of at most the buffer size,
    /// spread over the queues.
    ///
    /// # Errors
    /// The first failed read's status.
    pub fn read_all(&mut self, size_bytes: u64) -> Result<Vec<u8>, IoStatus> {
        let mut out = Vec::with_capacity(usize::try_from(size_bytes).unwrap_or(0));
        let step = u64::from(self.max_io).max(BLOCK);
        let mut off = 0;
        let mut q = 0;
        while off < size_bytes {
            let len = step.min(size_bytes - off);
            out.extend(self.read(q, off, u32::try_from(len).unwrap_or(u32::MAX))?);
            off += len;
            q += 1;
        }
        Ok(out)
    }

    /// A FLUSH on queue `q`.
    pub fn flush(&mut self, q: usize) -> IoStatus {
        self.run(q, IoOp::Flush, false, 0, 0, &[]).0
    }

    /// A DISCARD.
    pub fn discard(&mut self, q: usize, offset_bytes: u64, len: u32) -> IoStatus {
        self.run(q, IoOp::Discard, false, offset_bytes, len, &[]).0
    }

    /// A WRITE_ZEROES.
    pub fn write_zeroes(&mut self, q: usize, offset_bytes: u64, len: u32) -> IoStatus {
        self.run(q, IoOp::WriteZeroes, false, offset_bytes, len, &[])
            .0
    }
}

// ---------------------------------------------------------------- oracle

/// One mutating request (or a grow) in the order the engine accepted it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModelOp {
    /// A write of [`payload`]`(seed, len)`.
    Write {
        /// Byte offset.
        offset: u64,
        /// Length in bytes.
        len: u32,
        /// The payload seed.
        seed: u64,
    },
    /// A DISCARD or WRITE_ZEROES (reads as zeros).
    Zero {
        /// Byte offset.
        offset: u64,
        /// Length in bytes.
        len: u32,
    },
    /// The device grew to this size.
    Grow(u64),
}

/// The flat-device oracle with an operation log.
///
/// Requests are applied in the order the engine accepted them (with the
/// [`Driver`], the submission order). After a crash the device must equal
/// the oracle after some prefix of the log at least [`durable`](Self::durable)
/// long (every request a completed FLUSH, FUA write or durable commit
/// covered); [`first_match`](Self::first_match) finds it and
/// [`truncate`](Self::truncate) makes it the new state.
#[derive(Clone, Debug)]
pub struct DeviceModel {
    initial: u64,
    ops: Vec<ModelOp>,
    cur: Vec<u8>,
    durable: usize,
    /// The state after the first `snap.0` entries: prefix replays start
    /// here instead of at the empty device (long runs stay linear).
    snap: std::cell::RefCell<(usize, Vec<u8>)>,
}

fn to_usize(v: u64) -> usize {
    usize::try_from(v).expect("a test device fits in memory")
}

impl DeviceModel {
    /// A zeroed device of `size_bytes`.
    ///
    /// # Panics
    /// When the size does not fit in memory.
    pub fn new(size_bytes: u64) -> Self {
        Self {
            initial: size_bytes,
            ops: Vec::new(),
            cur: vec![0; to_usize(size_bytes)],
            durable: 0,
            snap: std::cell::RefCell::new((0, vec![0; to_usize(size_bytes)])),
        }
    }

    /// The current size.
    pub fn size(&self) -> u64 {
        self.cur.len() as u64
    }

    /// The current contents.
    pub fn bytes(&self) -> &[u8] {
        &self.cur
    }

    /// The log.
    pub fn ops(&self) -> &[ModelOp] {
        &self.ops
    }

    /// Log length.
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// True when nothing is logged.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// The durable prefix length.
    pub fn durable(&self) -> usize {
        self.durable
    }

    /// Everything logged so far is durable (a completed FLUSH, a durable
    /// commit, a grow).
    pub fn all_durable(&mut self) {
        self.durable = self.ops.len();
    }

    /// The first `n` entries are durable (never lowers the bound).
    pub fn durable_upto(&mut self, n: usize) {
        self.durable = self.durable.max(n.min(self.ops.len()));
    }

    fn apply_to(state: &mut Vec<u8>, op: &ModelOp) {
        match *op {
            ModelOp::Write { offset, len, seed } => {
                let o = to_usize(offset);
                state[o..o + len as usize].copy_from_slice(&payload(seed, len as usize));
            }
            ModelOp::Zero { offset, len } => {
                let o = to_usize(offset);
                state[o..o + len as usize].fill(0);
            }
            ModelOp::Grow(size) => state.resize(to_usize(size), 0),
        }
    }

    /// Logs and applies `op`; returns the log length.
    ///
    /// # Panics
    /// A range past the end, or a grow that shrinks.
    pub fn apply(&mut self, op: ModelOp) -> usize {
        match op {
            ModelOp::Write { offset, len, .. } | ModelOp::Zero { offset, len } => {
                assert!(
                    offset + u64::from(len) <= self.size(),
                    "{op:?} past the end"
                );
            }
            ModelOp::Grow(size) => assert!(size >= self.size(), "{op:?} shrinks"),
        }
        Self::apply_to(&mut self.cur, &op);
        self.ops.push(op);
        self.ops.len()
    }

    /// `len` bytes at `offset` of the current state.
    ///
    /// # Panics
    /// A range past the end.
    pub fn read(&self, offset: u64, len: u64) -> &[u8] {
        &self.cur[to_usize(offset)..to_usize(offset + len)]
    }

    /// The device after the first `n` entries.
    ///
    /// # Panics
    /// If `n` is past the end of the log.
    pub fn state_after(&self, n: usize) -> Vec<u8> {
        let snap = self.snap.borrow();
        let (from, mut s) = if snap.0 <= n {
            (snap.0, snap.1.clone())
        } else {
            (0, vec![0u8; to_usize(self.initial)])
        };
        drop(snap);
        for op in &self.ops[from..n] {
            Self::apply_to(&mut s, op);
        }
        s
    }

    /// The smallest `n >= durable` such that `actual` equals the device
    /// after the first `n` entries, size included.
    pub fn first_match(&self, actual: &[u8]) -> Option<usize> {
        let mut cur = self.state_after(self.durable);
        // The durable prefix never shrinks except by `truncate`: keep it.
        *self.snap.borrow_mut() = (self.durable, cur.clone());
        let mut bad = count_bad(&cur, actual);
        if bad == 0 {
            return Some(self.durable);
        }
        for (i, op) in self.ops.iter().enumerate().skip(self.durable) {
            match *op {
                ModelOp::Write { offset, len, .. } | ModelOp::Zero { offset, len } => {
                    let first = to_usize(offset / BLOCK);
                    let last = to_usize((offset + u64::from(len)) / BLOCK);
                    let before = (first..last)
                        .filter(|&b| !block_eq(&cur, actual, b))
                        .count();
                    Self::apply_to(&mut cur, op);
                    let after = (first..last)
                        .filter(|&b| !block_eq(&cur, actual, b))
                        .count();
                    bad = bad + after - before;
                }
                ModelOp::Grow(_) => {
                    Self::apply_to(&mut cur, op);
                    bad = count_bad(&cur, actual);
                }
            }
            if bad == 0 {
                return Some(i + 1);
            }
        }
        None
    }

    /// Keeps the first `n` entries (what a crash left) and makes them the
    /// durable prefix.
    ///
    /// # Panics
    /// If `n` is past the end of the log.
    pub fn truncate(&mut self, n: usize) {
        self.cur = self.state_after(n);
        self.ops.truncate(n);
        self.durable = n;
        *self.snap.borrow_mut() = (n, self.cur.clone());
    }
}

fn block_eq(a: &[u8], b: &[u8], block: usize) -> bool {
    let bs = BLOCK as usize;
    let r = block * bs..(block + 1) * bs;
    match (a.get(r.clone()), b.get(r)) {
        (Some(x), Some(y)) => x == y,
        (None, None) => true,
        _ => false,
    }
}

fn count_bad(a: &[u8], b: &[u8]) -> usize {
    let blocks = a.len().max(b.len()).div_ceil(BLOCK as usize);
    (0..blocks).filter(|&i| !block_eq(a, b, i)).count()
}

// ----------------------------------------------------------------- crash

/// What a crash did to the volume directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrashDamage {
    /// The flush point used: the larger of the caller's bound and the
    /// watermark the journal carries on disk. Nothing at or below it changed.
    pub durable_floor: WriteSeq,
    /// The highest `write_seq` found in the journal before the damage.
    pub highest: WriteSeq,
    /// Records above the flush point left as they were.
    pub records_kept: usize,
    /// Records above the flush point zeroed, torn or flipped.
    pub records_damaged: usize,
    /// Unsynced files deleted.
    pub files_removed: usize,
    /// Unsynced files truncated.
    pub files_truncated: usize,
    /// What the [`SyncTracker`] undid in the store.
    pub store_undone: SyncLoss,
    /// How long after the drop the volume `LOCK` was free (threads of the
    /// dropped stack still held the store until then).
    pub released_after: Duration,
}

fn journal_files(voldir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(voldir.join("journal")) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "j"))
        .collect();
    v.sort();
    v
}

/// Damages, at byte level, every journal record (lane records and marks)
/// whose `write_seq` is above the flush point: the larger of `durable` and
/// the flushed watermark any record or mark on disk carries. Each such record
/// is kept, zeroed, torn from a 512-byte boundary, or has one byte flipped,
/// independently. Nothing at or below the flush point is touched.
///
/// The volume must not be open.
///
/// # Panics
/// On an I/O error on the journal files (a test cannot go on).
pub fn damage_journal(voldir: &Path, durable: WriteSeq, rng: &mut TestRng) -> CrashDamage {
    struct Rec {
        file: usize,
        off: u64,
        len: usize,
        seq: u64,
    }
    let files = journal_files(voldir);
    let mut recs = Vec::new();
    let mut watermark = 0u64;
    let mut highest = 0u64;
    for (fi, path) in files.iter().enumerate() {
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("read journal file {}: {e}", path.display()));
        let Ok(scan) = scan_file(&bytes, WriteSeq(0)) else {
            continue;
        };
        for r in &scan.records {
            let h = &r.header;
            watermark = watermark.max(h.flushed.0);
            highest = highest.max(h.write_seq.0);
            let data = if h.kind == RecordKind::Write {
                r.data.len()
            } else {
                0
            };
            recs.push(Rec {
                file: fi,
                off: h.off,
                len: RECORD_HEADER_LEN + data,
                seq: h.write_seq.0,
            });
        }
    }
    let floor = watermark.max(durable.0);
    let mut out = CrashDamage {
        durable_floor: WriteSeq(floor),
        highest: WriteSeq(highest),
        ..CrashDamage::default()
    };
    for r in recs.iter().filter(|r| r.seq > floor) {
        let path = &files[r.file];
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap_or_else(|e| panic!("open journal file {}: {e}", path.display()));
        let mut rec = vec![0u8; r.len];
        f.read_exact_at(&mut rec, r.off)
            .unwrap_or_else(|e| panic!("read record: {e}"));
        match rng.below(8) {
            0..=2 => {
                out.records_kept += 1;
                continue;
            }
            3 | 4 => rec.fill(0),
            5 | 6 => {
                // Torn: the sectors from a 512-byte boundary inside the
                // record on never reached the disk.
                let end = r.off + r.len as u64;
                let first = (r.off / 512 + 1) * 512;
                if first >= end {
                    rec.fill(0);
                } else {
                    let n = (end - 1 - first) / 512 + 1;
                    let cut = first + 512 * rng.below(n) - r.off;
                    rec[to_usize(cut)..].fill(0);
                }
            }
            _ => {
                let i = to_usize(rng.below(r.len as u64));
                rec[i] ^= 1 << rng.below(8);
            }
        }
        f.write_all_at(&rec, r.off)
            .unwrap_or_else(|e| panic!("write record: {e}"));
        f.sync_data().unwrap_or_else(|e| panic!("sync: {e}"));
        out.records_damaged += 1;
    }
    out
}

/// Deletes, truncates or keeps (at random) every `*.tmp` and `*.open` file
/// below `voldir` outside `journal/` and `cache/`: the objects whose
/// directory entry or data was never synced. Returns (removed, truncated).
///
/// # Panics
/// On an I/O error.
pub fn damage_unsynced(voldir: &Path, rng: &mut TestRng) -> (usize, usize) {
    fn walk(dir: &Path, top: bool, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut v: Vec<_> = rd.flatten().collect();
        v.sort_by_key(std::fs::DirEntry::file_name);
        for e in v {
            let p = e.path();
            let name = e.file_name();
            let name = name.to_string_lossy();
            let skip = top && (name == "journal" || name == "cache");
            let unsynced = name.ends_with(".tmp") || name.ends_with(".open");
            match e.file_type() {
                Ok(t) if t.is_dir() && !skip => walk(&p, false, out),
                Ok(t) if t.is_file() && unsynced => out.push(p),
                _ => {}
            }
        }
    }
    let mut files = Vec::new();
    walk(voldir, true, &mut files);
    let (mut removed, mut truncated) = (0, 0);
    for p in files {
        match rng.below(3) {
            0 => {
                std::fs::remove_file(&p).unwrap_or_else(|e| panic!("remove {}: {e}", p.display()));
                removed += 1;
            }
            1 => {
                let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                let f = OpenOptions::new()
                    .write(true)
                    .open(&p)
                    .unwrap_or_else(|e| panic!("open {}: {e}", p.display()));
                f.set_len(rng.below(len.max(1)))
                    .unwrap_or_else(|e| panic!("truncate {}: {e}", p.display()));
                truncated += 1;
            }
            _ => {}
        }
    }
    (removed, truncated)
}

// ------------------------------------------------------- scratch, fsck

/// A scratch directory on a real file system, removed on drop: under
/// `LUNIX_SPIKE_DIR` (the test host's scratch) or the system temporary
/// directory.
#[derive(Debug)]
pub struct Scratch {
    path: PathBuf,
}

impl Scratch {
    /// Makes `<base>/<prefix>-<random>`.
    ///
    /// # Panics
    /// When the directory cannot be made, or lies on tmpfs (the journal needs
    /// `O_DIRECT`; a test that cannot run must not pass).
    pub fn new(prefix: &str) -> Self {
        let base =
            std::env::var_os("LUNIX_SPIKE_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        std::fs::create_dir_all(&base).expect("scratch base");
        let r: [u8; 8] = random_bytes().expect("random");
        let path = base.join(format!("{prefix}-{}", hex(&r)));
        std::fs::create_dir(&path).expect("scratch dir");
        let st = rustix::fs::statfs(&path).expect("statfs");
        #[allow(clippy::unnecessary_cast)]
        let tmpfs = st.f_type as u64 == 0x0102_1994;
        assert!(
            !tmpfs,
            "{} is tmpfs: the journal needs O_DIRECT; set LUNIX_SPIKE_DIR to a real file system",
            path.display()
        );
        Self { path }
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// What `lunix-fsck` said about a volume.
#[derive(Clone, Debug)]
pub struct FsckOutcome {
    /// 0 clean, 1 warnings only, 2 errors.
    pub exit: i32,
    /// The findings (one per finding line), severity first:
    /// `("warning", "journal_file")`.
    pub findings: Vec<(String, String)>,
    /// The whole text report.
    pub text: String,
}

impl FsckOutcome {
    /// No finding of severity `error`.
    pub fn no_errors(&self) -> bool {
        self.exit < 2 && !self.findings.iter().any(|(s, _)| s == "error")
    }
}

/// The `lunix-fsck` binary, if it is built: `LUNIX_FSCK`, else
/// `lunix-fsck` in the target directory of the running test binary (build it
/// with `cargo build -p lunix-fsck` first).
pub fn fsck_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LUNIX_FSCK") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join("lunix-fsck"), dir.parent()?.join("lunix-fsck")]
        .into_iter()
        .find(|p| p.exists())
}

/// Runs `lunix-fsck` (read-only) on a closed volume. `None` when the binary is
/// not built or the volume needs a passphrase.
///
/// # Panics
/// When the binary cannot be run.
pub fn fsck(vol: &TestVolume) -> Option<FsckOutcome> {
    let bin = fsck_binary()?;
    let args = vol.fsck_args()?;
    let out = std::process::Command::new(&bin)
        .args(args)
        .arg(&vol.voldir)
        .output()
        .unwrap_or_else(|e| panic!("run {}: {e}", bin.display()));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let findings = text
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let sev = w.next()?;
            matches!(sev, "warning" | "error" | "note")
                .then(|| (sev.to_owned(), w.next().unwrap_or("").to_owned()))
        })
        .collect();
    Some(FsckOutcome {
        exit: out.status.code().unwrap_or(-1),
        findings,
        text,
    })
}

/// The leak check at rest: `lunix-fsck --json` ran the GC hook's dry run
/// (the report carries `gc_dry_run`) and a pass would condemn and delete
/// nothing.
///
/// # Panics
/// When the binary is not built or cannot run, the dry run did not run, or
/// GC has work left.
pub fn assert_no_gc_work(vol: &TestVolume, what: &str) {
    let bin = fsck_binary().unwrap_or_else(|| panic!("{what}: lunix-fsck is not built"));
    let args = vol
        .fsck_args()
        .unwrap_or_else(|| panic!("{what}: lunix-fsck cannot open this volume"));
    let out = std::process::Command::new(&bin)
        .args(args)
        .arg("--json")
        .arg(&vol.voldir)
        .output()
        .unwrap_or_else(|e| panic!("run {}: {e}", bin.display()));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{what}: lunix-fsck --json: {e}"));
    let d = &v["gc_dry_run"];
    assert!(
        d.is_object(),
        "{what}: the GC hook's dry run did not run: {v}"
    );
    for k in [
        "segments_condemned",
        "segments_deleted",
        "packs_deleted",
        "runs_deleted",
        "commits_deleted",
    ] {
        assert_eq!(
            d[k].as_u64(),
            Some(0),
            "{what}: GC left work at rest ({k}): {d}"
        );
    }
}

// ------------------------------------------------------------ sync tracker

/// What [`SyncTracker::crash`] undid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncLoss {
    /// Renames no directory `fsync` covered, reverted.
    pub renames: usize,
    /// Unlinks no directory `fsync` covered, reverted.
    pub unlinks: usize,
    /// Files cut back to what their last `fdatasync` covered (or emptied when
    /// a rename published them without one).
    pub truncated: usize,
}

#[derive(Debug)]
enum Pending {
    Rename {
        from: PathBuf,
        to: PathBuf,
        /// The file `to` replaced (a replacing rename), restored on undo.
        old: Option<Vec<u8>>,
    },
    Unlink {
        path: PathBuf,
        grave: PathBuf,
        key: Option<(u64, u64)>,
    },
}

/// True when `p` names a file directly in `dir` (the store builds both from
/// the volume directory; canonical forms settle any difference in spelling).
fn parent_is(p: &Path, dir: &Path) -> bool {
    let Some(parent) = p.parent() else {
        return false;
    };
    parent == dir
        || match (parent.canonicalize(), dir.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

#[derive(Debug, Default)]
struct TrackerState {
    pending: Vec<Pending>,
    /// Bytes each file (by device and inode) had at its last `fdatasync`.
    synced: HashMap<(u64, u64), u64>,
    /// Files a rename published (by device and inode).
    published: std::collections::HashSet<(u64, u64)>,
    graves: u64,
}

/// The store's test hook (`StoreOptions::fs` through
/// [`OpenParams::store_fs`]): [`RealFs`] plus a record of what is durable.
/// A rename or unlink is durable once its directory is `fsync`ed; a file's
/// data once it is `fdatasync`ed. [`crash`](Self::crash) undoes the rest, in
/// reverse order, so a store that publishes a commit, pack or segment before
/// the sync that makes it durable loses it in the model test.
///
/// Limits: `FsOps` sees no create and no write, so a file is checked only
/// once a rename publishes it or `fdatasync` names it; `lunix-index` syncs
/// with its own calls and the journal is separate, so `index/` and
/// `journal/` are outside the hook.
#[derive(Debug)]
pub struct SyncTracker {
    voldir: PathBuf,
    graveyard: PathBuf,
    st: Mutex<TrackerState>,
}

fn file_key(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

impl SyncTracker {
    /// A tracker for the volume at `voldir` (its graveyard for unlinked files
    /// lies next to it).
    pub fn new(voldir: &Path) -> Self {
        let name = voldir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            voldir: voldir.to_path_buf(),
            // One per tracker (a killed child process leaves its own).
            graveyard: voldir.with_file_name(format!(
                ".m12b-graves-{name}-{}",
                hex(&random_bytes::<8>().unwrap_or_default())
            )),
            st: Mutex::new(TrackerState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.st
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Renames and unlinks not yet made durable by a directory `fsync`.
    pub fn pending(&self) -> usize {
        self.state().pending.len()
    }

    /// The crash: reverts every pending unlink and rename (newest first) and
    /// cuts every published or synced file back to its synced length. Call it
    /// with the volume closed. The record then starts afresh.
    ///
    /// # Panics
    /// On an I/O error (a test cannot go on).
    pub fn crash(&self) -> SyncLoss {
        let mut st = self.state();
        let mut loss = SyncLoss::default();
        while let Some(p) = st.pending.pop() {
            match p {
                Pending::Rename { from, to, old } => {
                    if to.exists() {
                        std::fs::rename(&to, &from)
                            .unwrap_or_else(|e| panic!("undo rename {}: {e}", to.display()));
                        if let Some(bytes) = old {
                            std::fs::write(&to, bytes)
                                .unwrap_or_else(|e| panic!("restore {}: {e}", to.display()));
                        }
                        loss.renames += 1;
                    }
                }
                Pending::Unlink { path, grave, .. } => {
                    if !path.exists() {
                        std::fs::rename(&grave, &path)
                            .unwrap_or_else(|e| panic!("undo unlink {}: {e}", path.display()));
                        loss.unlinks += 1;
                    } else {
                        let _ = std::fs::remove_file(&grave);
                    }
                }
            }
        }
        let mut files = Vec::new();
        walk_files(&self.voldir, true, &mut files);
        for f in files {
            let Ok(m) = std::fs::metadata(&f) else {
                continue;
            };
            let k = file_key(&m);
            let keep = match st.synced.get(&k) {
                Some(&n) => n,
                None if st.published.contains(&k) => 0,
                None => continue,
            };
            if m.len() > keep {
                OpenOptions::new()
                    .write(true)
                    .open(&f)
                    .and_then(|h| h.set_len(keep))
                    .unwrap_or_else(|e| panic!("truncate {}: {e}", f.display()));
                loss.truncated += 1;
            }
        }
        st.published.clear();
        let _ = std::fs::remove_dir_all(&self.graveyard);
        loss
    }

    fn forget(st: &mut TrackerState, path: &Path) {
        if let Ok(m) = std::fs::metadata(path) {
            let k = file_key(&m);
            st.synced.remove(&k);
            st.published.remove(&k);
        }
    }
}

/// Every regular file below `dir`, outside the top-level `journal/`,
/// `index/` and `cache/` (not the store's).
fn walk_files(dir: &Path, top: bool, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let skip = top && matches!(name.to_str(), Some("journal" | "index" | "cache"));
        match e.file_type() {
            Ok(t) if t.is_dir() && !skip => walk_files(&e.path(), false, out),
            Ok(t) if t.is_file() => out.push(e.path()),
            _ => {}
        }
    }
}

impl FsOps for SyncTracker {
    fn fdatasync(&self, file: &std::fs::File) -> std::io::Result<()> {
        RealFs.fdatasync(file)?;
        let m = file.metadata()?;
        self.state().synced.insert(file_key(&m), m.len());
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path, noreplace: bool) -> std::io::Result<()> {
        let mut st = self.state();
        let old = if noreplace {
            None
        } else {
            std::fs::read(to).ok()
        };
        if old.is_some() {
            Self::forget(&mut st, to);
        }
        let moved = std::fs::metadata(from).map(|m| file_key(&m));
        RealFs.rename(from, to, noreplace)?;
        if let Ok(k) = moved {
            st.published.insert(k);
        }
        st.pending.push(Pending::Rename {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            old,
        });
        Ok(())
    }

    fn fsync_dir(&self, dir: &Path) -> std::io::Result<()> {
        RealFs.fsync_dir(dir)?;
        let mut st = self.state();
        let pending = std::mem::take(&mut st.pending);
        let mut keep = Vec::with_capacity(pending.len());
        for p in pending {
            let in_dir = match &p {
                Pending::Rename { to, .. } => parent_is(to, dir),
                Pending::Unlink { path, .. } => parent_is(path, dir),
            };
            if !in_dir {
                keep.push(p);
            } else if let Pending::Unlink { grave, key, .. } = p {
                // The unlink is durable: the inode goes, its record with it.
                let _ = std::fs::remove_file(grave);
                if let Some(k) = key {
                    st.synced.remove(&k);
                    st.published.remove(&k);
                }
            }
        }
        st.pending = keep;
        Ok(())
    }

    fn unlink(&self, path: &Path) -> std::io::Result<()> {
        let mut st = self.state();
        std::fs::create_dir_all(&self.graveyard)?;
        st.graves += 1;
        let grave = self.graveyard.join(format!("{}", st.graves));
        let key = std::fs::metadata(path).ok().map(|m| file_key(&m));
        // Keep the data until the directory is synced: a crash before that
        // brings the file back.
        std::fs::hard_link(path, &grave)?;
        if let Err(e) = RealFs.unlink(path) {
            let _ = std::fs::remove_file(&grave);
            return Err(e);
        }
        st.pending.push(Pending::Unlink {
            path: path.to_path_buf(),
            grave,
            key,
        });
        Ok(())
    }
}
