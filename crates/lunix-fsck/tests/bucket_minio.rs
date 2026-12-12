//! The named integration cell of M15: on MinIO the map walk of a 32 GiB
//! volume completes in at most two minutes.
//!
//! The volume is 32 GiB of address space (524 288 chunks of 64 KiB, every one
//! mapped, so 1 024 leaves under their interior nodes), written by the real
//! crates with 700 distinct chunk contents (the disk of the build host is the
//! bound, as in the M13 cell); what the walk costs is the number of nodes, not
//! the data. The cell is `#[ignore]`: it needs the `LUNIX_S3_TEST_*` variables
//! of `tools/minio.sh env` and prints `SKIPPED` without them. Nothing here
//! prints a credential. The objects are removed afterwards.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use std::time::{Duration, Instant};

use bytes::Bytes;
use common::*;
use lunix_format::paths;
use lunix_format::CryptoMode;
use lunix_fsck::{check_bucket, BucketOptions};
use lunix_iface::gc::DeleteFence;
use lunix_s3::{Backend, BackendConfig, BackendSpec, Lane, S3Credentials};

/// The gate: the map walk of a 32 GiB volume (plan M15).
const WALK_MAX: Duration = Duration::from_secs(120);
const CHUNK: u32 = 64 << 10;
const CHUNKS: u64 = (32 << 30) / CHUNK as u64;

fn env(k: &str) -> Option<String> {
    std::env::var(format!("LUNIX_S3_TEST_{k}"))
        .ok()
        .filter(|v| !v.is_empty())
}

#[test]
#[ignore = "needs MinIO: LUNIX_S3_TEST_* of tools/minio.sh env"]
fn bucket_minio_map_walk_32gib() {
    let (Some(endpoint), Some(bucket), Some(id), Some(secret)) = (
        env("ENDPOINT"),
        env("BUCKET"),
        env("ACCESS_KEY_ID"),
        env("SECRET_ACCESS_KEY"),
    ) else {
        println!("SKIPPED bucket_minio_map_walk_32gib: no LUNIX_S3_TEST_* variables");
        return;
    };
    let mut spec = Spec::new(CryptoMode::Integrity, CHUNK);
    spec.chunks = CHUNKS;
    spec.blobs = 700;
    spec.per_commit = CHUNKS;
    spec.commits = 1;
    spec.journal_records = 0;
    spec.segment_target = 4 << 20;
    let built = build(&spec);
    assert_eq!(built.known.mapped, CHUNKS, "every chunk is mapped");

    let prefix = format!(
        "fsck2-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    let bspec = BackendSpec {
        bucket,
        prefix,
        region: Some(env("REGION").unwrap_or_else(|| "us-east-1".into())),
        endpoint: Some(endpoint),
        path_style: true,
        allow_http: true,
    };
    let backend = Backend::open(
        "fsck-minio",
        &bspec,
        Some(S3Credentials {
            access_key_id: id,
            secret_access_key: secret,
            session_token: None,
        }),
        rt.handle().clone(),
        BackendConfig::default(),
    )
    .expect("open the MinIO backend");
    let vb = backend.for_volume(&built.desc.volume_uuid);
    let mut keys = Vec::new();
    for sub in ["state/commits", "segments", "map", "index"] {
        for name in list(&built.dir, sub) {
            let rel = format!("{sub}/{name}");
            let Ok(Some(key)) = paths::local_to_bucket(&rel) else {
                continue;
            };
            let k = vb.volume_key(&key).expect("key");
            vb.put_plain(&k, Bytes::from(built.read(&rel)), Lane::Flush)
                .expect("put");
            keys.push(k);
        }
    }
    let k = vb.volume_key("volume").expect("key");
    vb.put_plain(&k, Bytes::from(built.desc_bytes.clone()), Lane::Flush)
        .expect("put volume");
    keys.push(k);
    // Integrity mode keeps its keyring in the bucket too.
    let kr = built.keyring_path.as_ref().expect("keyring");
    let k = vb.keyring_key(&built.desc.family_id).expect("keyring key");
    vb.put_plain(
        &k,
        Bytes::from(std::fs::read(kr).expect("keyring")),
        Lane::Flush,
    )
    .expect("put keyring");

    let mut opts = BucketOptions::default();
    opts.credentials.key_file = built.key_file.clone();
    let t = Instant::now();
    let r = check_bucket(&backend, built.desc.volume_uuid, &opts);
    let took = t.elapsed();
    println!(
        "bucket_minio_map_walk_32gib: {} map nodes, {} segments, {} packs in {:.1} s; exit {}",
        r.stats.map_nodes,
        r.stats.segments,
        r.stats.packs,
        took.as_secs_f64(),
        r.exit_code()
    );
    // Remove what was put, whatever the verdict.
    let fence = DeleteFence {
        epoch: lunix_format::Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    for k in keys {
        let _ = vb.delete(&k, &fence);
    }
    assert!(r.stats.map_nodes >= CHUNKS / 512, "{}", r.render_text());
    assert!(
        r.worst().is_none_or(|s| s < lunix_fsck::Severity::Error),
        "{}",
        r.render_text()
    );
    assert!(
        took <= WALK_MAX,
        "the walk took {took:?}, the gate is {WALK_MAX:?}"
    );
}
