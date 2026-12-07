//! The blocking facade (plan M3 tests).

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_iface::Error;
use lunix_s3::{Backend, BackendConfig, CasOutcome, Created, Expect, Lane, ReadClass};
use lunix_s3fault::Bucket;

fn backend(rt: &tokio::runtime::Runtime) -> (Backend, std::sync::Arc<Bucket>) {
    let bucket = Bucket::new();
    let be = Backend::from_store(
        "blk",
        PREFIX,
        bucket.handle("d"),
        rt.handle().clone(),
        BackendConfig::default(),
    )
    .expect("backend")
    .for_volume(&volume());
    (be, bucket)
}

#[test]
fn blocking_call_from_runtime_thread_is_refused_not_deadlocked() {
    for multi in [true, false] {
        let rt = if multi {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        }
        .expect("runtime");
        if !multi {
            // `block_on` from another thread cannot drive a current-thread runtime's IO and timers.
            let r = Backend::from_store(
                "blk",
                PREFIX,
                Bucket::new().handle("d"),
                rt.handle().clone(),
                BackendConfig::default(),
            );
            assert!(matches!(r, Err(Error::Refused { .. })), "{r:?}");
            continue;
        }
        let (be, _bucket) = backend(&rt);
        let key = be.volume_key(&commit_rel(1)).expect("key");
        let out = rt.block_on(async {
            let be2 = be.clone();
            let key2 = key.clone();
            // On a runtime worker thread, and on a blocking-pool thread.
            let on_worker = tokio::spawn(async move { be2.head(&key2) });
            let be3 = be.clone();
            let key3 = key.clone();
            let on_pool = tokio::task::spawn_blocking(move || be3.get(&key3, 100));
            tokio::time::timeout(Duration::from_secs(10), async {
                (on_worker.await.expect("task"), on_pool.await.expect("task"))
            })
            .await
        });
        let (a, b) = out.expect("neither call deadlocked");
        for r in [a.map(|_| ()), b.map(|_| ())] {
            match r {
                Err(Error::Refused { why }) => assert_eq!(why, "blocking call on a runtime thread"),
                other => panic!("expected Refused, got {other:?}"),
            }
        }
        // And the plain `block_on` thread itself is inside the runtime context only
        // while `block_on` runs: after it, the facade works.
        assert!(matches!(be.head(&key), Err(Error::NotFound { .. })));
    }
}

#[test]
fn facade_runs_every_method_from_plain_threads() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let (be, _bucket) = backend(&rt);
    let mut threads = Vec::new();
    for t in 0..4u64 {
        let be = be.clone();
        threads.push(std::thread::spawn(move || {
            let seg = be.volume_key(&segment_rel(t + 1)).expect("key");
            let body = Bytes::from(pattern(10_000));
            assert_eq!(
                be.put_create(&seg, body.clone(), Lane::Bulk)
                    .expect("create"),
                Created::Created
            );
            assert_eq!(
                be.put_create(&seg, body.clone(), Lane::Bulk)
                    .expect("again"),
                Created::Exists { size: 10_000 }
            );
            assert_eq!(be.get(&seg, 20_000).expect("get").body, body);
            assert_eq!(
                &be.get_range(&seg, 100..200, ReadClass::Prefetch)
                    .expect("range")[..],
                &body[100..200]
            );
            assert_eq!(be.head(&seg).expect("head").size, 10_000);
            let c = be.volume_key(&commit_rel(t + 1)).expect("key");
            let won = be
                .put_cas(&c, Bytes::from_static(b"one"), Expect::Absent)
                .expect("cas");
            let CasOutcome::Won(v) = won else {
                panic!("lost our own commit slot")
            };
            let next = be
                .put_cas(&c, Bytes::from_static(b"two"), Expect::Version(v))
                .expect("swap");
            assert!(matches!(next, CasOutcome::Won(_)));
            assert!(!be
                .list("commits/", None, 100)
                .expect("list")
                .entries
                .is_empty());
        }));
    }
    for t in threads {
        t.join().expect("thread");
    }
}
