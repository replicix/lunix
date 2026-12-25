//! M17 size gate (plan M13 "first I/O after an import" and M17 4.2): the cost of
//! an import's first I/O and of the second attach does not grow with the data
//! nor with the address space. Volumes of 8 and 32 GiB of address space hold
//! data D and 4D, written through the real engine (the production map: the
//! chunk index of the daemon, the engine's own FULL/DELTA cut policy), published
//! to a real MinIO by the real add, then imported into a fresh directory and
//! attached by the daemon's own `attach_backend`. Timed, three runs per cell,
//! medians: attach + a first 4 KiB read after the import (`first`), and attach
//! + the same read after a detach with release and a second attach (`second`).
//!
//! The gate: for each address space the median of 4D over the median of D, and
//! for each data size the median of 32 GiB over the median of 8 GiB, is at most
//! 1.5, with no floor (a floor makes two small times equal by construction),
//! for `first` and for `second`. The window of commits each cell holds is
//! printed: the retention policy (the daemon's collector keeps `retain_last`
//! FULLs) is the engine's own cut policy here; the remote collector does not
//! run (its remote grace is longer than the cell), so the window is what a
//! volume of that many cuts holds, reported next to the ratio.
//!
//! `LUNIX_EXIT2_SIZE_MIB` is D in MiB (default 64; smoke 8). It fails without
//! MinIO. `tests/exit2/import-size.sh` runs it.

#![cfg(all(feature = "testsupport", feature = "crashpoints"))]

#[path = "exit2/minio/mod.rs"]
mod minio;
mod wire_k;
#[allow(
    dead_code,
    reason = "the cell uses the bucket handles of the X1 helpers"
)]
#[path = "exit2/x1/mod.rs"]
mod x1;
#[allow(dead_code, reason = "the X1 helpers include the X2 ones")]
#[path = "exit2/x2/mod.rs"]
mod x2;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_crypto::keyring::Unlock;
use lunix_format::{CryptoMode, VolumeUuid};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::{DetachBody, Secret};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::import::{import, ImportCredential, ImportPorts, ImportRequest, NoImportPoints};
use lunix_sync::lease::FsLeaseOwn;
use lunix_sync::publish::FsLocalObjects;
use lunixd::bucket::{BackendFactory as _, BackendKind};
use lunixd::stack::{
    attach_backend, probe_volume, AddRequest, AttachCredential, BackendAttach, Graveyard,
    LeaseMode, LeaseSetup, StackLiveSet,
};
use lunixd::testsupport::{
    close, payload, Driver, MapRegistrar, Scratch, TestRng, TestVolume, VolumeBuilder,
};
use x1::dirbucket::{DirBucket, DirHost};

const URL: &str = "s3://test-bucket/vol";
const PASS: &str = "size-test-passphrase";
const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const CS: u32 = 64 << 10;
/// The gate's ratio (plan M13).
const RATIO_MAX: f64 = 1.5;
/// What one attach plus first read may take at all.
const FIRST_IO_MAX: Duration = Duration::from_secs(30);

fn builder(parent: &Path, size: u64) -> VolumeBuilder {
    VolumeBuilder::new(parent)
        .mode(CryptoMode::Integrity)
        .chunk_size(CS)
        .size_bytes(size)
        .passphrase(PASS)
}

fn credential() -> AttachCredential {
    AttachCredential {
        mode: Some(CryptoMode::Integrity),
        passphrase: Some(Secret::new(PASS.as_bytes().to_vec())),
        ..AttachCredential::default()
    }
}

fn attach_request(voldir: &Path, size: u64, host: &DirHost, mode: LeaseMode) -> BackendAttach {
    let tv = TestVolume::at(
        voldir,
        builder(voldir.parent().expect("parent"), size),
        None,
    )
    .expect("volume");
    let cred = credential();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let mut op = tv.params();
    op.credential = cred.clone();
    op.clock = Some(Arc::clone(&clock));
    let probe = probe_volume(voldir, &cred).expect("probe");
    let lease = LeaseSetup {
        owner: host.owner(),
        config: lunix_sync::lease::LeaseConfig::default(),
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

struct Timing {
    first: Duration,
    second: Duration,
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// One cell: `size` of address space, `mib` MiB of data. Returns the medians
/// of `first` and `second` and the commits of the window.
fn cell(tag: &str, size: u64, mib: u64, runs: usize) -> (Duration, Duration, usize) {
    let scratch = Scratch::new(&format!("size-{tag}"));
    let root: PathBuf = scratch.path().to_path_buf();
    let name = format!("size-{tag}");
    let bucket = DirBucket::named(&name);
    let host_o = bucket.host("origin");
    let vol = builder(&root.join("o"), size).create().expect("create");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let stack = vol
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    // Data D: 1 MiB writes of incompressible bytes at random offsets across the
    // address space, a cut every 8 MiB.
    let mut rng = TestRng::new(0x517e ^ size ^ (mib << 8));
    {
        let mut d = Driver::new(&stack).expect("driver");
        let slots = size / MIB - 1;
        for i in 0..mib {
            let off = rng.below(slots) * MIB;
            let st = d.write(
                0,
                off,
                &payload(0x9000 + i, usize::try_from(MIB).expect("MiB")),
                false,
            );
            assert!(st.is_ok(), "write {i}: {st:?}");
            if i % 8 == 7 {
                assert!(d.flush(0).is_ok());
                stack.engine.commit_now(true).expect("a cut");
            }
        }
        assert!(d.flush(0).is_ok());
    }
    stack.engine.commit_now(true).expect("the last cut");
    let lease = host_o
        .lease_deps(
            "main",
            URL,
            &vol.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
            Arc::new(FsLeaseOwn::new(&vol.voldir)),
        )
        .expect("lease deps");
    let probe = host_o.authority_probe("main", URL).expect("the doctor");
    let mut cfg = AddConfig::new("main", URL, 1 << 20);
    cfg.ack_plain = false;
    let req = AddRequest::new(
        cfg,
        lease,
        probe,
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add");
    close(stack).expect("the local detach");
    // Attach once as the origin, so that the chain has an owner's tip, and
    // release.
    let a = attach_backend(attach_request(
        &vol.voldir,
        size,
        &host_o,
        LeaseMode::Reclaim,
    ))
    .expect("origin attach");
    let body = wire_k::detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let window = bucket
        .image()
        .objects()
        .filter(|(k, _)| k.contains("commits/"))
        .count();
    let uuid: VolumeUuid = vol.uuid;
    let mut timings = Vec::new();
    for run in 0..runs {
        let dir = root.join(format!("imp{run}"));
        std::fs::create_dir_all(&dir).expect("dir");
        let host = bucket.host(&format!("importer{run}"));
        let backend = host
            .open("main", URL, BackendKind::Data, Arc::clone(&clock))
            .expect("client");
        let registry = MapRegistrar::default();
        let journal_max = VolumeBuilder::new(&dir).default_journal_max();
        let tweak = move |j: &mut lunix_format::local::VolumeJson| j.journal_max = journal_max;
        let req = ImportRequest {
            name: "imp",
            dir: &dir,
            backend_url: URL,
            volume: uuid,
            credential: Some(ImportCredential::Integrity(Unlock::Passphrase(
                PASS.as_bytes(),
            ))),
            fingerprint: None,
            pin: None,
            keyring_seq_seen: 0,
            force: false,
            at_commit: None,
            json: Some(&tweak),
        };
        let ports = ImportPorts {
            backend: &backend,
            points: &NoImportPoints,
            registrar: &registry,
            store: lunix_store::StoreOptions::default(),
        };
        let imported = import(&req, &ports).unwrap_or_else(|e| panic!("import: {e}"));
        let voldir = imported.dir.clone();
        let t0 = Instant::now();
        let a = attach_backend(attach_request(&voldir, size, &host, LeaseMode::Normal))
            .expect("first attach");
        let mut d = Driver::new(&a.stack).expect("driver");
        let r = d.read(0, 0, 4096);
        assert!(r.is_ok(), "the first read: {r:?}");
        let first = t0.elapsed();
        drop(d);
        let body = wire_k::detach_release(a);
        assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
        let t1 = Instant::now();
        let a = attach_backend(attach_request(&voldir, size, &host, LeaseMode::Normal))
            .expect("second attach");
        let mut d = Driver::new(&a.stack).expect("driver");
        let r = d.read(0, 0, 4096);
        assert!(r.is_ok(), "the first read after the second attach: {r:?}");
        let second = t1.elapsed();
        drop(d);
        let body = wire_k::detach_release(a);
        assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
        assert!(first <= FIRST_IO_MAX, "first I/O {first:?}");
        assert!(second <= FIRST_IO_MAX, "second attach {second:?}");
        println!(
            "size-gate {tag}: volume {} GiB, data {mib} MiB, window {window} commits, run {run}: first {:.3} s, second {:.3} s",
            size / GIB,
            first.as_secs_f64(),
            second.as_secs_f64()
        );
        timings.push(Timing { first, second });
    }
    if let Some(m) = bucket.minio() {
        m.empty();
    }
    (
        median(timings.iter().map(|t| t.first).collect()),
        median(timings.iter().map(|t| t.second).collect()),
        window,
    )
}

fn ratio(base: Duration, other: Duration) -> f64 {
    other.as_secs_f64() / base.as_secs_f64()
}

/// The ratios of four cells, or the reasons they are over the bound. A pair
/// with a zero base is a failure (no measurement).
fn judge(c: &[(&str, (Duration, Duration, usize)); 4]) -> Vec<String> {
    let [(_, d8), (_, d32), (_, x8), (_, x32)] = c;
    let mut bad = Vec::new();
    let pairs = [
        ("data 4D/D at 8 GiB", d8, x8),
        ("data 4D/D at 32 GiB", d32, x32),
        ("address space 32/8 GiB at D", d8, d32),
        ("address space 32/8 GiB at 4D", x8, x32),
    ];
    for (what, base, other) in pairs {
        for (kind, b, o) in [
            ("first I/O", base.0, other.0),
            ("second attach", base.1, other.1),
        ] {
            if b.is_zero() {
                bad.push(format!("{what}, {kind}: no measurement"));
                continue;
            }
            let r = ratio(b, o);
            println!(
                "size-gate ratio {what}, {kind}: {r:.2} ({:.3} s -> {:.3} s)",
                b.as_secs_f64(),
                o.as_secs_f64()
            );
            if r > RATIO_MAX {
                bad.push(format!("{what}, {kind}: ratio {r:.2} > {RATIO_MAX}"));
            }
        }
    }
    bad
}

fn data_mib() -> u64 {
    std::env::var("LUNIX_EXIT2_SIZE_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64)
}

fn runs() -> usize {
    std::env::var("LUNIX_EXIT2_SIZE_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
}

#[test]
fn minio_size_gate() {
    assert!(
        minio::enabled(),
        "blocked: the size gate needs LUNIX_EXIT2_MINIO=1 and the LUNIX_S3_TEST_* environment (tests/exit2/import-size.sh); it fails, it does not skip"
    );
    let _ = minio::env();
    let (d, n) = (data_mib(), runs());
    let t0 = Instant::now();
    let cells = [
        ("8-D", cell("8d", 8 * GIB, d, n)),
        ("32-D", cell("32d", 32 * GIB, d, n)),
        ("8-4D", cell("8x", 8 * GIB, 4 * d, n)),
        ("32-4D", cell("32x", 32 * GIB, 4 * d, n)),
    ];
    let bad = judge(&cells);
    println!(
        "size-gate cells: 4, runs per cell {n}, D {d} MiB, wall {:.0} s",
        t0.elapsed().as_secs_f64()
    );
    assert!(bad.is_empty(), "the size gate is red:\n{}", bad.join("\n"));
}

/// An oversized ratio turns the gate red (a cell that cannot go red proves
/// nothing).
#[test]
fn size_control_an_oversized_ratio_is_red() {
    let s = Duration::from_millis;
    let ok = (s(100), s(100), 3);
    let cells = [("a", ok), ("b", ok), ("c", ok), ("d", ok)];
    assert!(judge(&cells).is_empty(), "equal times are green");
    let slow = (s(100), s(100), 3);
    let big = (s(260), s(100), 3);
    let cells = [("a", slow), ("b", slow), ("c", big), ("d", slow)];
    let bad = judge(&cells);
    assert!(!bad.is_empty(), "a 2.6x first I/O stayed green");
    let none = (Duration::ZERO, s(100), 3);
    let cells = [("a", none), ("b", slow), ("c", slow), ("d", slow)];
    assert!(!judge(&cells).is_empty(), "a zero base stayed green");
}
