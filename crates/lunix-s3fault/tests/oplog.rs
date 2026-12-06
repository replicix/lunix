//! The op log: one total order, byte-identical replay.

mod common;

use std::time::Duration;

use common::*;
use futures::future::join_all;
use lunix_s3fault::{Bucket, Calls, Fault, Latency, OpKind, Preset};
use object_store::ObjectStoreExt;

/// A scenario with three handles, latency, faults, a hold and a crash. Every
/// choice comes from `seed`.
pub async fn scenario(seed: u64) -> String {
    let bucket = Bucket::builder().seed(seed).preset(Preset::AwsLike).build();
    let hs: Vec<_> = (0..3).map(|i| bucket.handle(&format!("h{i}"))).collect();
    for (i, h) in hs.iter().enumerate() {
        h.script(
            OpKind::Put,
            "",
            Calls::Every,
            Fault::Latency(Latency::Uniform {
                min: Duration::from_millis(1),
                max: Duration::from_millis(30 + u64::try_from(i).unwrap()),
            }),
        );
        h.script(
            OpKind::Get,
            "",
            Calls::Every,
            Fault::Latency(Latency::Mixture {
                fast: Duration::from_millis(2),
                slow: Duration::from_millis(900),
                slow_per_mille: 100,
            }),
        );
    }
    hs[1].script(OpKind::Put, "k3", Calls::Nth(1), Fault::AppliedThenTimeout);
    hs[2].script(OpKind::Put, "k5", Calls::Nth(1), Fault::Status(503));
    hs[0].script(OpKind::Delete, "k0", Calls::Nth(1), Fault::Hold);
    let mut rng = seed | 1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for round in 0..20 {
        let ops = (0..9)
            .map(|j| {
                let h = hs[usize::try_from(next() % 3).unwrap()].clone();
                let key = format!("k{}", next() % 8);
                let pick = next() % 6;
                let byte = u8::try_from((round * 9 + j) % 251).unwrap();
                async move {
                    let _ = match pick {
                        0 | 1 => put(&h, &key, &[byte; 64]).await.map(|_| ()),
                        2 => create(&h, &key, &[byte; 16]).await.map(|_| ()),
                        3 => read(&h, &key).await.map(|_| ()),
                        4 => h.head(&path(&key)).await.map(|_| ()),
                        _ => h.delete(&path(&key)).await,
                    };
                }
            })
            .collect::<Vec<_>>();
        let batch = join_all(ops);
        let release = async {
            // The held DELETE is let go partway through, on virtual time.
            bucket.wait_held(1).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            bucket.release_all();
        };
        tokio::select! {
            biased;
            _ = batch => {}
            _ = release => {}
        }
        bucket.release_all();
    }
    hs[2].crash_at(lunix_s3fault::CrashPoint::PutAfterApply, 1);
    let _ = put(&hs[2], "last", b"x").await;
    let _ = put(&hs[2], "after-death", b"x").await;
    bucket.release_all();
    bucket.settle().await;
    bucket.ops_text()
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn total_order_across_handles() {
    let bucket = Bucket::builder().preset(Preset::AwsLike).build();
    let hs: Vec<_> = (0..3).map(|i| bucket.handle(&format!("h{i}"))).collect();
    for round in 0..50 {
        let ops = hs
            .iter()
            .enumerate()
            .flat_map(|(i, h)| {
                let key = format!("k{}", (round + i) % 5);
                let h1 = h.clone();
                let h2 = h.clone();
                let h3 = h.clone();
                let (k1, k2, k3) = (key.clone(), key.clone(), key);
                vec![
                    tokio::spawn(async move { put(&h1, &k1, &[1; 8]).await.map(|_| ()) }),
                    tokio::spawn(async move { read(&h2, &k2).await.map(|_| ()) }),
                    tokio::spawn(async move { h3.delete(&path(&k3)).await }),
                ]
            })
            .collect::<Vec<_>>();
        for t in ops {
            let _ = t.await.unwrap();
        }
    }
    let ops = bucket.ops();
    assert_eq!(ops.len(), 450);
    for h in ["h0", "h1", "h2"] {
        let mine = ops.iter().filter(|r| &*r.handle == h).count();
        assert_eq!(mine, 150, "{h}");
    }
    assert!(ops.iter().filter(|r| r.applied).count() > 100);
    assert_total_order(&bucket).await;
}

fn run_once(seed: u64) -> String {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(scenario(seed))
}

#[test]
fn deterministic_replay() {
    let first = run_once(42);
    assert!(
        first.lines().count() > 100,
        "the scenario must do something: {}",
        first.lines().count()
    );
    assert!(
        first.contains("status=503") && first.contains("dead"),
        "faults appear in the log"
    );
    for i in 1..100 {
        assert_eq!(run_once(42), first, "run {i} differs from run 0");
    }
    assert_ne!(run_once(43), first, "another seed is another log");
}
