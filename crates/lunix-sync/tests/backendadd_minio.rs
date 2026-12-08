//! M9 C14: the MinIO cell (named, not skippable in M17). In-process engine,
//! the real `lunix_s3::Backend` to a real MinIO, no kernel device. A 4 GiB
//! volume gets 2 GiB of incompressible data, then the add runs while a driver
//! writes 1 GiB more, and the barrier (the session's own figure, on the real
//! monotonic clock, from the hold to the release) must take 5 s or less. The
//! bucket afterwards passes the discover-and-verify chain check and holds
//! every object of the live set and the window (`fsck --bucket`, M15, and
//! import, M13, once those merge).
//!
//! It needs the `LUNIX_S3_TEST_*` variables of `tools/minio.sh env`. Without
//! them it prints `SKIPPED backendadd_minio` and returns: a skip is visible,
//! and M17 asserts that the cell ran. `LUNIX_BACKENDADD_MINIO_SCALE` divides the
//! three sizes (a smoke run); the gate runs at the default 1. Nothing here
//! prints a credential.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use chain_common::volume_uuid;
use common::pattern;
use flip::*;
use lunix_format::CryptoMode;
use lunix_iface::clock::SystemClock;
use lunix_s3::{Backend, BackendConfig, BackendSpec, S3Credentials};
use lunix_sync::backendadd::{LeaseDeps, MemIntentStore, Progress};
use lunix_sync::chain::discover_and_verify;
use lunix_sync::lease::{MemLeaseOwn, Owner};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
/// The barrier's bound (plan M9 gate).
const BARRIER_MAX: Duration = Duration::from_secs(5);

struct MinioEnv {
    endpoint: String,
    bucket: String,
    region: String,
    creds: S3Credentials,
}

fn env() -> Option<MinioEnv> {
    let get = |k: &str| {
        std::env::var(format!("LUNIX_S3_TEST_{k}"))
            .ok()
            .filter(|v| !v.is_empty())
    };
    let (Some(endpoint), Some(bucket), Some(ak), Some(sk)) = (
        get("ENDPOINT"),
        get("BUCKET"),
        get("ACCESS_KEY_ID"),
        get("SECRET_ACCESS_KEY"),
    ) else {
        return None;
    };
    Some(MinioEnv {
        endpoint,
        bucket,
        region: get("REGION").unwrap_or_else(|| "us-east-1".into()),
        creds: S3Credentials {
            access_key_id: ak,
            secret_access_key: sk,
            session_token: None,
        },
    })
}

fn scale() -> u64 {
    std::env::var("LUNIX_BACKENDADD_MINIO_SCALE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|d| *d >= 1)
        .unwrap_or(1)
}

/// Writes `bytes` of incompressible data in writes of 1 MiB from `base`.
fn fill(r: &mut common::Running, base: u64, bytes: u64, seed: u64) {
    let mut off = 0;
    while off < bytes {
        let len = MIB.min(bytes - off);
        let d = pattern(seed + off / MIB, usize::try_from(len).expect("1 MiB"));
        let q = usize::try_from((off / MIB) % 2).expect("queue");
        assert!(r.write(q, base + off, &d, false).is_ok(), "write at {off}");
        off += len;
    }
}

#[test]
fn backendadd_minio() {
    let Some(e) = env() else {
        eprintln!("SKIPPED backendadd_minio: LUNIX_S3_TEST_* is not set");
        return;
    };
    let div = scale();
    let (volume, data, during) = (4 * GIB / div, 2 * GIB / div, GIB / div);
    let mode = CryptoMode::Encrypted;
    let chunks = volume / u64::from(CS);
    let l = Local::new(mode, chunks, 2);
    let mut r = l.open();

    // 2 GiB first, cut into FULLs as the volume would.
    let slice = (data / 8).max(MIB);
    let mut written = 0;
    while written < data {
        let n = slice.min(data - written);
        fill(&mut r, written, n, 1_000 + written);
        assert!(matches!(
            r.engine.commit_now(true).expect("cut"),
            lunix_engine::CommitOutcome::Committed { .. }
        ));
        written += n;
    }

    // The real client to MinIO, on its own prefix, and the real clock for the
    // lease and the barrier's time.
    let prefix = format!(
        "lunix-p2-backendadd/{:x}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        std::process::id()
    );
    let spec = BackendSpec {
        bucket: e.bucket.clone(),
        prefix,
        region: Some(e.region.clone()),
        endpoint: Some(e.endpoint.clone()),
        path_style: true,
        allow_http: true,
    };
    let backend = Backend::open(
        "minio",
        &spec,
        Some(e.creds.clone()),
        chain_common::shared_rt().handle().clone(),
        BackendConfig::default(),
    )
    .expect("open the MinIO backend")
    .for_volume(&volume_uuid());

    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let mut deps = l.add_deps(&r, intents, &host, open_space());
    deps.lease = LeaseDeps {
        lease: backend.clone(),
        data: backend.clone(),
        codec: l.rig.vol.crypto.meta().clone(),
        clock: Arc::new(SystemClock),
        owner: Owner {
            host: "a".to_owned(),
            cluster: String::new(),
        },
        // A lease that outlives the cell (the client's call caps make the
        // default's spacing rule refuse).
        config: stack::long_lease(),
        own: Arc::new(MemLeaseOwn::new()),
        audit: Arc::new(NullAudit),
    };
    let mut cfg = l.add_config();
    cfg.barrier_bytes = 64 * MIB / div;
    let mut add = lunix_sync::backendadd::BackendAdd::open(cfg, deps).expect("open the add");

    // The copy runs on a thread of its own while the driver writes 1 GiB.
    let copy_done = AtomicBool::new(false);
    let copy = std::thread::scope(|s| {
        let copier = s.spawn(|| {
            let out = loop {
                match add.step() {
                    Ok(Progress::CopyDone { .. }) => break Ok(()),
                    Ok(_) => {}
                    Err(e) => break Err(e),
                }
            };
            copy_done.store(true, Ordering::SeqCst);
            out
        });
        let mut at = 0;
        let mut k = 0;
        while at < during {
            let n = (during / 16).max(MIB).min(during - at);
            fill(&mut r, (data + at) % (volume - n), n, 9_000_000 + at);
            at += n;
            k += 1;
            if k % 4 == 0 {
                // A cut now and then, as the engine's own timers would.
                let _ = r.engine.commit_now(true);
            }
        }
        copier.join().expect("the copy thread")
    });
    copy.unwrap_or_else(|e| panic!("the copy: {e}"));

    // The barrier and the flip, with the writes going on between the steps.
    let mut config_slot = None;
    let mut extra = 0;
    let mut claiming = false;
    for _ in 0..512 {
        match add.step_with(&l.eng(&r.engine)).expect("step") {
            Progress::Done { config_slot: s } => {
                config_slot = Some(s);
                break;
            }
            Progress::EpochClaimed { .. } => claiming = true,
            Progress::Stuck { reason } => panic!("stuck: {reason:?}"),
            _ => {}
        }
        // Under `Claiming` a write parks until the CONFIG confirms.
        if !claiming && extra < 8 {
            fill(&mut r, extra * MIB, MIB, 77_000 + extra);
            extra += 1;
        }
    }
    let config_slot = config_slot.expect("the add ended");
    let f = add.finish().unwrap_or_else(|_| panic!("done"));
    let took = f.status.barrier_time.expect("the barrier's time");
    let verified = discover_and_verify(
        &lunix_sync::chain::RemoteCommitStore::new(backend.clone()),
        &*l.codec(),
        &l.codec().object_hash(&descriptor_bytes(mode)),
    );
    let deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    let have = data_keys(&backend);
    let want = expected_keys(&deps);
    f.publisher.shutdown();
    f.authority.stop_renewer();

    eprintln!(
        "backendadd_minio: barrier {took:?} (bound {BARRIER_MAX:?}), volume {} MiB, data {} MiB, written during {} MiB, scale {div}",
        volume / MIB,
        data / MIB,
        during / MIB
    );
    assert!(took <= BARRIER_MAX, "the barrier took {took:?}");
    let (found, v) = verified.unwrap_or_else(|e| panic!("the bucket's chain verifies: {e}"));
    assert_eq!((found.seq.0, v.tip.seq.0), (config_slot, config_slot));
    assert!(!want.is_empty());
    for (key, size) in &want {
        assert_eq!(have.get(key), Some(size), "{key} is on the bucket");
    }
}
