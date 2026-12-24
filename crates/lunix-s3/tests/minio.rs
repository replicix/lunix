//! The client against a real S3 server: a local MinIO (plan M3 gate). Ignored
//! by default; run with `--ignored` and the `LUNIX_S3_TEST_*` variables of
//! `tools/minio.sh env`. Without them each test prints `SKIP:` and returns.
//! Nothing here prints a credential.

mod common;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::*;
use futures::future::join_all;
use lunix_iface::gc::DeleteFence;
use lunix_iface::Error;
use lunix_s3::{
    AsyncBackend, Backend, BackendConfig, BackendSpec, CasOutcome, Created, DeleteOutcome, Expect,
    Lane, LargeBody, ObjectKey, ReadClass, ReqKind, S3Credentials,
};
use tokio::time::Instant;

struct Env {
    endpoint: String,
    buckets: [String; 2],
    region: String,
    creds: S3Credentials,
}

fn env() -> Option<Env> {
    let get = |k: &str| {
        std::env::var(format!("LUNIX_S3_TEST_{k}"))
            .ok()
            .filter(|v| !v.is_empty())
    };
    let (Some(endpoint), Some(b), Some(vb), Some(ak), Some(sk)) = (
        get("ENDPOINT"),
        get("BUCKET"),
        get("VBUCKET"),
        get("ACCESS_KEY_ID"),
        get("SECRET_ACCESS_KEY"),
    ) else {
        eprintln!(
            "SKIP: LUNIX_S3_TEST_* is not set (run tools/minio.sh start, then source its env file)"
        );
        return None;
    };
    Some(Env {
        endpoint,
        buckets: [b, vb],
        region: get("REGION").unwrap_or_else(|| "us-east-1".into()),
        creds: S3Credentials {
            access_key_id: ak,
            secret_access_key: sk,
            session_token: None,
        },
    })
}

fn run_id() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("lunix-p2-s3test/{t:x}-{}", std::process::id())
}

fn spec(e: &Env, bucket: &str, prefix: &str) -> BackendSpec {
    BackendSpec {
        bucket: bucket.into(),
        prefix: prefix.into(),
        region: Some(e.region.clone()),
        endpoint: Some(e.endpoint.clone()),
        path_style: true,
        allow_http: true,
    }
}

async fn open(e: &Env, bucket: &str, prefix: &str, cfg: BackendConfig) -> AsyncBackend {
    AsyncBackend::open(
        "minio",
        &spec(e, bucket, prefix),
        Some(e.creds.clone()),
        tokio::runtime::Handle::current(),
        cfg,
    )
    .await
    .expect("open the MinIO backend")
    .for_volume(&volume())
}

fn fence() -> DeleteFence {
    DeleteFence {
        epoch: lunix_format::ids::Epoch(1),
        valid_until: Duration::from_secs(86_400),
    }
}

async fn clean(be: &AsyncBackend, keys: &[ObjectKey]) {
    for k in keys {
        let out = be.delete(k, &fence()).await.expect("cleanup delete");
        assert!(
            matches!(out, DeleteOutcome::Deleted | DeleteOutcome::AlreadyGone),
            "{out:?}"
        );
    }
}

async fn method_set(e: &Env, bucket: &str, label: &str) {
    let prefix = run_id();
    let cfg = BackendConfig {
        multipart_threshold: 16 << 20,
        ..BackendConfig::default()
    };
    let be = open(e, bucket, &prefix, cfg).await;
    let mut made: Vec<ObjectKey> = Vec::new();

    // create-only, twice
    let seg = be.volume_key(&segment_rel(1)).expect("key");
    made.push(seg.clone());
    let body = Bytes::from(pattern(300_000));
    assert_eq!(
        be.put_create(&seg, body.clone(), Lane::Bulk)
            .await
            .expect("create"),
        Created::Created
    );
    assert_eq!(
        be.put_create(&seg, Bytes::from(pattern(10)), Lane::Bulk)
            .await
            .expect("exists"),
        Created::Exists { size: 300_000 }
    );
    // get, head, ranged edges
    let got = be.get(&seg, 1 << 20).await.expect("get");
    assert_eq!(got.body, body);
    let head = be.head(&seg).await.expect("head");
    assert_eq!(head.size, 300_000);
    assert_eq!(head.version.e_tag(), got.version.e_tag());
    for (a, b) in [
        (0u64, 300_000u64),
        (0, 1),
        (299_999, 300_000),
        (4096, 8192),
        (1, 299_999),
    ] {
        let r = be
            .get_range(&seg, a..b, ReadClass::Demand)
            .await
            .expect("range");
        let (a_us, b_us) = (usize::try_from(a).unwrap(), usize::try_from(b).unwrap());
        assert_eq!(&r[..], &body[a_us..b_us], "{a}..{b}");
    }
    for (a, b) in [
        (299_999u64, 300_001u64),
        (300_000, 300_001),
        (400_000, 400_100),
    ] {
        let err = be
            .get_range(&seg, a..b, ReadClass::Demand)
            .await
            .expect_err("beyond the end");
        assert!(matches!(err, Error::Corrupt { .. }), "{a}..{b}: {err:?}");
        println!("minio[{label}]: range {a}..{b} of a 300000-byte object -> {err}");
    }
    assert!(matches!(
        be.get_range(
            &be.volume_key(&segment_rel(99)).expect("key"),
            0..10,
            ReadClass::Demand
        )
        .await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        be.get(&be.volume_key(&segment_rel(99)).expect("key"), 10)
            .await,
        Err(Error::NotFound { .. })
    ));

    // conditional writes: create, swap, stale swap, swap of a deleted object
    let c = be.volume_key(&commit_rel(1)).expect("key");
    made.push(c.clone());
    let CasOutcome::Won(v1) = be
        .put_cas(&c, Bytes::from_static(b"v1"), Expect::Absent)
        .await
        .expect("cas")
    else {
        panic!("first create must win")
    };
    assert_eq!(
        be.put_cas(&c, Bytes::from_static(b"other"), Expect::Absent)
            .await
            .expect("cas"),
        CasOutcome::Lost
    );
    let CasOutcome::Won(v2) = be
        .put_cas(&c, Bytes::from_static(b"v2"), Expect::Version(v1.clone()))
        .await
        .expect("swap")
    else {
        panic!("swap from the current version must win")
    };
    assert_eq!(
        be.put_cas(&c, Bytes::from_static(b"v3"), Expect::Version(v1))
            .await
            .expect("stale"),
        CasOutcome::Lost
    );
    assert_eq!(
        be.get(&c, 100).await.expect("get").body,
        Bytes::from_static(b"v2")
    );
    assert_eq!(
        be.delete(&c, &fence()).await.expect("delete"),
        DeleteOutcome::Deleted
    );
    assert_eq!(
        be.put_cas(&c, Bytes::from_static(b"v4"), Expect::Version(v2))
            .await
            .expect("swap of a deleted object"),
        CasOutcome::Missing
    );

    // put_plain overwrites
    let h = be.volume_key(&paths_head()).expect("key");
    made.push(h.clone());
    be.put_plain(&h, Bytes::from_static(b"a"), Lane::Flush)
        .await
        .expect("plain");
    be.put_plain(&h, Bytes::from_static(b"bb"), Lane::Flush)
        .await
        .expect("plain again");
    assert_eq!(be.head(&h).await.expect("head").size, 2);

    // list, paged
    for n in 10..35u64 {
        let k = be.volume_key(&commit_rel(n)).expect("key");
        made.push(k.clone());
        be.put_create(&k, Bytes::from_static(b"c"), Lane::Flush)
            .await
            .expect("create");
    }
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    loop {
        let p = be
            .list("commits/", after.as_deref(), 10)
            .await
            .expect("page");
        pages += 1;
        seen.extend(p.entries.into_iter().map(|e| e.key));
        match p.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, (10..35).map(commit_rel).collect::<Vec<_>>());

    // delete: present, then absent (S3 answers 204 either way)
    println!(
        "minio[{label}]: delete of a missing key -> {:?}",
        be.delete(&seg, &fence()).await.expect("delete")
    );
    println!(
        "minio[{label}]: second delete -> {:?}",
        be.delete(&seg, &fence()).await.expect("delete")
    );

    // multipart: 24 MiB (a Standard put_large is at most 32 MiB; the threshold
    // is lowered to the part size so that it goes multipart)
    let big_len = 24usize << 20;
    let big = Bytes::from(pattern(big_len));
    let bk = be.volume_key(&segment_rel(2)).expect("key");
    made.push(bk.clone());
    let t0 = Instant::now();
    let r = be
        .put_large(
            &bk,
            LargeBody::Bytes(big.clone()),
            u64::try_from(big_len).unwrap(),
            lunix_s3::UploadBound::Standard,
            &|| false,
        )
        .await
        .expect("multipart");
    assert_eq!(r, Created::Created);
    println!("minio[{label}]: 24 MiB multipart in {:?}", t0.elapsed());
    assert_eq!(
        be.head(&bk).await.expect("head").size,
        u64::try_from(big_len).unwrap()
    );
    let (a, b) = ((16usize << 20) - 100, (16usize << 20) + 100);
    let across = be
        .get_range(
            &bk,
            u64::try_from(a).unwrap()..u64::try_from(b).unwrap(),
            ReadClass::Prefetch,
        )
        .await
        .expect("range across a part boundary");
    assert_eq!(&across[..], &big[a..b]);
    let whole = be
        .get(&bk, u64::try_from(big_len).unwrap())
        .await
        .expect("get whole");
    assert!(whole.body == big, "multipart object differs");
    // The same large object from a file.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("big.bin");
    std::fs::write(&path, &big).expect("write file");
    let fk = be.volume_key(&segment_rel(3)).expect("key");
    made.push(fk.clone());
    assert_eq!(
        be.put_large(
            &fk,
            LargeBody::File(path),
            u64::try_from(big_len).unwrap(),
            lunix_s3::UploadBound::Standard,
            &|| false
        )
        .await
        .expect("from file"),
        Created::Created
    );
    assert_eq!(
        be.head(&fk).await.expect("head").size,
        u64::try_from(big_len).unwrap()
    );

    // A run above the Standard bound, under the Multipart one.
    let run_len = 40usize << 20;
    let run = Bytes::from(pattern(run_len));
    let n = u64::try_from(run_len).unwrap();
    let rk = be.volume_key(&segment_rel(4)).expect("key");
    made.push(rk.clone());
    assert_eq!(
        be.put_large(
            &rk,
            LargeBody::Bytes(run.clone()),
            n,
            lunix_s3::UploadBound::Multipart,
            &|| false
        )
        .await
        .expect("multipart above the standard bound"),
        Created::Created
    );
    assert_eq!(be.head(&rk).await.expect("head").size, n);
    assert!(be.get(&rk, n).await.expect("get").body == run, "differs");
    println!("minio[{label}]: 40 MiB multipart ok");

    clean(&be, &made).await;
    println!("minio[{label}]: method set ok; {}", be.stats().summary());
}

fn paths_head() -> String {
    lunix_format::paths::head()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the MinIO of tools/minio.sh (LUNIX_S3_TEST_*)"]
async fn minio_full_method_set_unversioned_and_versioned() {
    let Some(e) = env() else { return };
    for (i, label) in ["unversioned", "versioned"].iter().enumerate() {
        method_set(&e, &e.buckets[i].clone(), label).await;
    }
}

async fn races(e: &Env, bucket: &str, label: &str) {
    let prefix = run_id();
    let be = open(e, bucket, &prefix, BackendConfig::default()).await;
    let rounds = 100u64;
    let mut keys = Vec::new();
    let (mut create_losers, mut swap_losers) = (0u64, 0u64);
    for round in 0..rounds {
        // 8-way create of one commit slot
        let k = be.volume_key(&commit_rel(round + 1)).expect("key");
        keys.push(k.clone());
        let outs = join_all((0..8u8).map(|w| {
            let (be, k) = (be.clone(), k.clone());
            async move {
                be.put_cas(
                    &k,
                    Bytes::from(format!("create-{round}-{w}").into_bytes()),
                    Expect::Absent,
                )
                .await
                .expect("create race call")
            }
        }))
        .await;
        let winners: Vec<_> = outs
            .iter()
            .filter(|o| matches!(o, CasOutcome::Won(_)))
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: {outs:?}");
        create_losers +=
            u64::try_from(outs.iter().filter(|o| **o == CasOutcome::Lost).count()).unwrap();
        let CasOutcome::Won(v) = winners[0].clone() else {
            unreachable!()
        };

        // 8-way swap of the version the winner got
        let outs = join_all((0..8u8).map(|w| {
            let (be, k, v) = (be.clone(), k.clone(), v.clone());
            async move {
                be.put_cas(
                    &k,
                    Bytes::from(format!("swap-{round}-{w}").into_bytes()),
                    Expect::Version(v),
                )
                .await
                .expect("swap race call")
            }
        }))
        .await;
        let won = outs
            .iter()
            .filter(|o| matches!(o, CasOutcome::Won(_)))
            .count();
        assert_eq!(won, 1, "round {round}: {outs:?}");
        swap_losers +=
            u64::try_from(outs.iter().filter(|o| **o == CasOutcome::Lost).count()).unwrap();
        // the stored body is the winner's, whole
        let stored = be.get(&k, 100).await.expect("get").body;
        assert!(
            stored.starts_with(format!("swap-{round}-").as_bytes()),
            "{stored:?}"
        );
    }
    let st = be.stats();
    println!(
        "minio[{label}]: {rounds} rounds of 8-way create and 8-way swap: one winner every round; losers create={create_losers} swap={swap_losers}; 409 seen={} (MinIO never answers ConditionalRequestConflict: not applicable), 412 seen={}; {}",
        st.conflicts_409(),
        st.precondition_412(),
        st.summary()
    );
    clean(&be, &keys).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the MinIO of tools/minio.sh (LUNIX_S3_TEST_*)"]
async fn minio_8way_create_and_swap_100_rounds() {
    let Some(e) = env() else { return };
    for (i, label) in ["unversioned", "versioned"].iter().enumerate() {
        races(&e, &e.buckets[i].clone(), label).await;
    }
}

/// Recorded, not gated: the lane cell of the plan against a real server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the MinIO of tools/minio.sh (LUNIX_S3_TEST_*)"]
async fn minio_flush_lane_cell_recorded() {
    let Some(e) = env() else { return };
    let prefix = run_id();
    let be = open(&e, &e.buckets[0].clone(), &prefix, BackendConfig::default()).await;
    let body = Bytes::from(vec![5u8; 4096]);
    let mut made = Vec::new();
    async fn samples(
        be: &AsyncBackend,
        body: &Bytes,
        base: u64,
        n: u64,
        made: &mut Vec<ObjectKey>,
    ) -> Vec<u128> {
        let mut v = Vec::new();
        for i in 0..n {
            let k = be
                .volume_key(&lunix_format::paths::heat(lunix_format::ids::CommitSeq(
                    base + i,
                )))
                .expect("key");
            made.push(k.clone());
            let t0 = Instant::now();
            be.put_create(&k, body.clone(), Lane::Flush)
                .await
                .expect("put");
            v.push(t0.elapsed().as_micros());
        }
        v.sort_unstable();
        v
    }
    let idle = samples(&be, &body, 1, 200, &mut made).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ctr = Arc::new(std::sync::atomic::AtomicU64::new(100));
    let seg = Bytes::from(pattern(16 << 20));
    let bulk_keys = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut ups = Vec::new();
    for _ in 0..8 {
        let (be, stop, ctr, seg, bk) = (
            be.clone(),
            stop.clone(),
            ctr.clone(),
            seg.clone(),
            bulk_keys.clone(),
        );
        ups.push(tokio::spawn(async move {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let n = ctr.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let k = be.volume_key(&segment_rel(n)).expect("key");
                bk.lock().expect("lock").push(k.clone());
                be.put_create(&k, seg.clone(), Lane::Bulk)
                    .await
                    .expect("bulk");
            }
        }));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let loaded = samples(&be, &body, 10_000, 200, &mut made).await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for u in ups {
        u.await.expect("uploader");
    }
    println!(
        "minio: flush lane idle p50={}us p99={}us, during 8 bulk uploads p50={}us p99={}us (recorded, not gated); {}",
        pct(&idle, 50), pct(&idle, 99), pct(&loaded, 50), pct(&loaded, 99), be.stats().summary()
    );
    let bulk: Vec<ObjectKey> = bulk_keys.lock().expect("lock").clone();
    made.extend(bulk);
    clean(&be, &made).await;
}

/// The blocking facade over a real server, from plain threads.
#[test]
#[ignore = "needs the MinIO of tools/minio.sh (LUNIX_S3_TEST_*)"]
fn minio_blocking_facade() {
    let Some(e) = env() else { return };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let be = Backend::open(
        "minio-blk",
        &spec(&e, &e.buckets[0], &run_id()),
        Some(e.creds.clone()),
        rt.handle().clone(),
        BackendConfig::default(),
    )
    .expect("open")
    .for_volume(&volume());
    let k = be.volume_key(&segment_rel(1)).expect("key");
    assert_eq!(
        be.put_create(&k, Bytes::from_static(b"blocking"), Lane::Bulk)
            .expect("create"),
        Created::Created
    );
    assert_eq!(
        be.get(&k, 100).expect("get").body,
        Bytes::from_static(b"blocking")
    );
    assert_eq!(
        be.delete(&k, &fence()).expect("delete"),
        DeleteOutcome::Deleted
    );
    println!("minio: blocking facade ok; {}", be.stats().summary());
}

#[test]
fn request_kind_names_are_stable() {
    // Keeps ReqKind in the public surface the report scripts rely on.
    assert_eq!(ReqKind::GetRange.name(), "get_range");
}
