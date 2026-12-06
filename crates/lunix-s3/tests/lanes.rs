//! The flush lane is never queued behind bulk uploads (plan M3 gate).

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_format::ids::CommitSeq;
use lunix_format::paths;
use lunix_s3::{AsyncBackend, BackendConfig, Lane};
use lunix_s3fault::{Bucket, Calls, Fault, Latency, OpKind, Select};
use tokio::time::Instant;

const SAMPLES: usize = 200;

async fn flush_samples(be: &AsyncBackend, base: u64, n: usize) -> Vec<u128> {
    let body = Bytes::from(vec![0xC5u8; 4096]);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        // Create-only objects: every sample needs its own key (`heat/` is
        // what the fault rules time as a small PUT).
        let seq = CommitSeq(base + u64::try_from(i).expect("fits"));
        let key = be.volume_key(&paths::heat(seq)).expect("key");
        let t0 = Instant::now();
        be.put_create(&key, body.clone(), Lane::Flush)
            .await
            .expect("flush put");
        out.push(t0.elapsed().as_micros());
    }
    out.sort_unstable();
    out
}

#[tokio::test(start_paused = true)]
async fn flush_lane_not_queued_behind_bulk() {
    let bucket = Bucket::builder().seed(11).build();
    let store = bucket.handle("daemon");
    // Small PUTs take 15-25 ms, a 16 MiB segment 1.2 s.
    store.script(
        Select::Kind(OpKind::Put),
        "heat/",
        Calls::Every,
        Fault::Latency(Latency::Uniform {
            min: Duration::from_millis(15),
            max: Duration::from_millis(25),
        }),
    );
    store.script(
        Select::Kind(OpKind::Put),
        "segments/",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(1200))),
    );
    let be = AsyncBackend::from_store(
        "lanes",
        PREFIX,
        store.clone(),
        tokio::runtime::Handle::current(),
        BackendConfig::default(),
    )
    .expect("backend")
    .for_volume(&volume());

    let idle = flush_samples(&be, 1, SAMPLES).await;

    let stop = Arc::new(AtomicBool::new(false));
    let counter = Arc::new(AtomicU64::new(1));
    let seg = Bytes::from(vec![0xABu8; 16 << 20]);
    let mut uploaders = Vec::new();
    for _ in 0..8 {
        let (be, stop, counter, seg) = (be.clone(), stop.clone(), counter.clone(), seg.clone());
        uploaders.push(tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let n = counter.fetch_add(1, Ordering::Relaxed);
                let key = be.volume_key(&segment_rel(n)).expect("key");
                be.put_create(&key, seg.clone(), Lane::Bulk)
                    .await
                    .expect("bulk put");
            }
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        be.stats().in_flight() >= 2,
        "bulk uploads are in flight while the flush PUTs are timed"
    );
    let loaded = flush_samples(&be, 1_000_000, SAMPLES).await;
    let bulk_in_flight_after = be.stats().in_flight();
    stop.store(true, Ordering::Relaxed);
    for u in uploaders {
        u.await.expect("uploader");
    }
    let (i50, i99) = (pct(&idle, 50), pct(&idle, 99));
    let (l50, l99) = (pct(&loaded, 50), pct(&loaded, 99));
    println!(
        "lanes: idle p50={i50}us p99={i99}us, loaded p50={l50}us p99={l99}us, bulk requests in flight at the end={bulk_in_flight_after}, {}",
        be.stats().summary()
    );
    assert!(l50 * 2 <= i50 * 3, "p50 {l50} vs idle {i50}");
    assert!(l99 * 2 <= i99 * 3, "p99 {l99} vs idle {i99}");
    assert!(bulk_in_flight_after >= 1, "the bulk lane stayed busy");
}
