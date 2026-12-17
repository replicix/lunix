//! Shared pieces of the M16 run K stack tests: two hosts over one fault-store
//! bucket, the daemon's own attach and detach, an oracle of the device. A
//! module of each test target that declares it, not a target of its own.

#![allow(dead_code, reason = "each test target uses a part of this module")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lunix_format::CryptoMode;
use lunix_iface::block::BlockEngine;
use lunix_iface::clock::Clock;
use lunix_iface::ctl::DetachBody;
use lunix_sync::lease::{AuditEvent, AuditSink, LeaseConfig};
use lunixd::stack::{
    attach_backend, probe_volume, AttachCredential, BackendAttach, BackendAttached, DetachMode,
    Graveyard, LeaseMode, LeaseSetup, RemoteEngine,
};
use lunixd::testsupport::{
    payload, Driver, HostBucket, MapRegistrar, TestRng, TestVolume, VolumeBuilder,
};

pub const URL: &str = "s3://test-bucket/vol";
pub const MODES: [CryptoMode; 3] = [
    CryptoMode::Plain,
    CryptoMode::Integrity,
    CryptoMode::Encrypted,
];
pub const CHUNK_SIZES: [u32; 2] = [16 << 10, 64 << 10];
pub const BLOCK: u64 = 4096;

pub struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _event: &AuditEvent) -> lunix_iface::Result<()> {
        Ok(())
    }
}

/// A short lease so that a renewer's life shows in a test: a renewal every
/// 500 ms, a validity of 15 s, a grace of 2 s.
pub fn lease_config() -> LeaseConfig {
    LeaseConfig {
        ttl: Duration::from_secs(20),
        renew: Duration::from_millis(500),
        skew_allowance: Duration::from_secs(5),
        fence_grace: Duration::from_secs(2),
    }
}

/// The credential an attach of a copy of `origin` needs on another host (the
/// key files are the origin's).
pub fn credential(origin: &TestVolume) -> AttachCredential {
    match origin.builder.mode {
        CryptoMode::Plain => AttachCredential::default(),
        CryptoMode::Integrity => AttachCredential {
            key_file: Some(origin.voldir.join("integrity.key")),
            mode: Some(CryptoMode::Integrity),
            ..AttachCredential::default()
        },
        CryptoMode::Encrypted => AttachCredential {
            key_file: origin.key_file.clone(),
            ..AttachCredential::default()
        },
    }
}

/// The builder of a volume of the same settings as `origin` under `parent`.
pub fn builder_like(origin: &TestVolume, parent: &Path) -> VolumeBuilder {
    VolumeBuilder::new(parent)
        .mode(origin.builder.mode)
        .chunk_size(origin.builder.chunk_size)
        .size_bytes(origin.builder.size_bytes)
        .queues(origin.builder.queues)
        .small_journal(4)
}

/// The attach request of `tv` (a volume of `origin`'s credential) as `host`.
pub fn attach_request(
    origin: &TestVolume,
    tv: &TestVolume,
    host: &HostBucket,
    clock: &Arc<dyn Clock>,
    mode: LeaseMode,
) -> BackendAttach {
    let cred = credential(origin);
    let mut op = tv.params();
    op.credential = cred.clone();
    op.clock = Some(Arc::clone(clock));
    let probe = probe_volume(&tv.voldir, &cred).expect("probe");
    let lease = LeaseSetup {
        owner: host.owner(),
        config: lease_config(),
        own: host.own().clone(),
        audit: Arc::new(NullAudit),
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

/// The daemon's own attach function, as `host`.
pub fn attach(
    origin: &TestVolume,
    tv: &TestVolume,
    host: &HostBucket,
    clock: &Arc<dyn Clock>,
    mode: LeaseMode,
) -> BackendAttached {
    attach_tuned(origin, tv, host, clock, mode, |_| {})
}

/// As [`attach`], with the request changed by `tune` first.
pub fn attach_tuned(
    origin: &TestVolume,
    tv: &TestVolume,
    host: &HostBucket,
    clock: &Arc<dyn Clock>,
    mode: LeaseMode,
    tune: impl FnOnce(&mut BackendAttach),
) -> BackendAttached {
    let mut req = attach_request(origin, tv, host, clock, mode);
    tune(&mut req);
    attach_backend(req).expect("the attach")
}

/// What the ublk layer does at `detach --release`: the mode cell, then the
/// engine's quiesce through the decorator; then the stack is dropped (its
/// `LOCK` is free). The answer of the detach.
pub fn detach_release(a: BackendAttached) -> DetachBody {
    detach(a, Duration::from_secs(60), true)
}

/// As [`detach_release`] with the publish bound and the release flag of
/// `detach` given.
pub fn detach(a: BackendAttached, publish_bound: Duration, release: bool) -> DetachBody {
    let body = detach_ref(&a, publish_bound, release);
    drop(a);
    body
}

/// The detach of `a` (the mode cell, the engine's quiesce through the
/// decorator) without dropping the stack, so that its status can be asked
/// meanwhile. The answer of the detach.
pub fn detach_ref(a: &BackendAttached, publish_bound: Duration, release: bool) -> DetachBody {
    // A detach before the driver armed leaves the lease to expire (C1).
    lunixd::testsupport::wait_driver_armed(a);
    let shared = a.stack.remote.as_ref().expect("a remote half").shared();
    shared.set_mode(DetachMode::Detach {
        publish_bound: Some(publish_bound),
        release,
    });
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&shared))
        .quiesce()
        .expect("the engine's quiesce");
    shared.take_outcome().expect("the detach answered")
}

/// The device as the oracle knows it.
pub struct Oracle {
    bytes: Vec<u8>,
    n: u64,
    rng: TestRng,
    chunk: u64,
}

impl Oracle {
    pub fn new(size: u64, chunk: u32, seed: u64) -> Self {
        Self {
            bytes: vec![0; usize::try_from(size).expect("a small device")],
            n: 0,
            rng: TestRng::new(seed),
            chunk: u64::from(chunk),
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// One random write: a whole chunk or a run of blocks inside one, applied
    /// to the device and recorded.
    pub fn write(&mut self, d: &mut Driver, fua: bool) {
        let chunks = u64::try_from(self.bytes.len()).expect("size") / self.chunk;
        let chunk = self.rng.below(chunks);
        let blocks = self.chunk / BLOCK;
        let (off, len) = if self.rng.below(2) == 0 {
            (chunk * self.chunk, self.chunk)
        } else {
            let first = self.rng.below(blocks);
            let n = 1 + self.rng.below(blocks - first);
            (chunk * self.chunk + first * BLOCK, n * BLOCK)
        };
        self.n += 1;
        let data = payload(self.n, usize::try_from(len).expect("len"));
        let st = d.write(0, off, &data, fua);
        assert!(st.is_ok(), "write {} at {off}+{len}: {st:?}", self.n);
        let at = usize::try_from(off).expect("off");
        self.bytes[at..at + data.len()].copy_from_slice(&data);
    }

    /// A discard of one random chunk.
    pub fn discard(&mut self, d: &mut Driver) {
        let chunks = u64::try_from(self.bytes.len()).expect("size") / self.chunk;
        let off = self.rng.below(chunks) * self.chunk;
        let st = d.discard(0, off, u32::try_from(self.chunk).expect("chunk"));
        assert!(st.is_ok(), "discard at {off}: {st:?}");
        let at = usize::try_from(off).expect("off");
        self.bytes[at..at + usize::try_from(self.chunk).expect("chunk")].fill(0);
    }

    /// Reads the whole device and compares it, naming the first difference.
    pub fn assert_device(&self, d: &mut Driver, what: &str) {
        let got = d
            .read_all(u64::try_from(self.bytes.len()).expect("size"))
            .unwrap_or_else(|s| panic!("{what}: the device did not read: {s:?}"));
        assert_eq!(got.len(), self.bytes.len(), "{what}: length");
        if let Some(i) = got.iter().zip(&self.bytes).position(|(a, b)| a != b) {
            panic!(
                "{what}: the device differs from the oracle at byte {i} (chunk {})",
                u64::try_from(i).expect("i") / self.chunk
            );
        }
    }
}

/// The real import of `origin` as `host` into `dir`, and the imported volume
/// as a test volume with the settings of `origin`.
pub fn import(origin: &TestVolume, host: &HostBucket, dir: &Path) -> TestVolume {
    std::fs::create_dir_all(dir).expect("import dir");
    let registry = MapRegistrar::default();
    let journal_max = VolumeBuilder::new(dir).default_journal_max();
    let tweak = move |j: &mut lunix_format::local::VolumeJson| {
        j.journal_max = journal_max;
    };
    let imported = origin
        .import_into_with(host, URL, dir, &registry, Some(&tweak))
        .expect("the real import");
    assert_eq!(imported.volume, origin.uuid);
    TestVolume::at(
        imported.dir,
        builder_like(origin, dir),
        origin.key_file.clone(),
    )
    .expect("the imported volume")
}

/// Waits (bounded) until the index of an imported volume is whole locally: the
/// warm-up fetched every run.
pub fn wait_index_complete(a: &BackendAttached) {
    let t0 = std::time::Instant::now();
    loop {
        let st = lunixd::stack::backend_status(&a.stack).expect("a backend volume");
        if st.index_state == lunix_iface::ctl::IndexState::Complete {
            return;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the index did not become whole: {:?}",
            st.index_state
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
