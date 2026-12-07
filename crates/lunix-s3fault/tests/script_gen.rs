//! Random fault scripts never panic and the log stays a total order.

mod common;

use std::time::Duration;

use common::*;
use futures::future::join_all;
use lunix_s3fault::{
    Bucket, Calls, CrashPoint, Fault, FaultyStore, Latency, OpKind, PartitionMode, Preset, Select,
};
use object_store::{MultipartUpload, ObjectStore, ObjectStoreExt};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const HANDLES: usize = 3;

#[derive(Debug, Clone)]
enum Act {
    Put(usize, u8, u8),
    Get(usize),
    Range(usize),
    Head(usize),
    List(usize),
    Delete(usize),
    Copy(usize, usize),
    Multi(usize, bool),
    Batch(usize, usize),
}

#[derive(Debug, Clone)]
struct RuleSpec {
    handle: usize,
    sel: u8,
    key: Option<usize>,
    calls: u8,
    fault: Fault,
}

fn fault() -> impl Strategy<Value = Fault> {
    prop_oneof![
        prop::sample::select(vec![409u16, 412, 500, 503, 403, 404, 501]).prop_map(Fault::Status),
        prop::sample::select(vec![403u16, 404, 500]).prop_map(Fault::Bodiless),
        Just(Fault::Timeout),
        prop::sample::select(vec![409u16, 412, 500]).prop_map(Fault::AppliedThen),
        Just(Fault::AppliedThenTimeout),
        (0usize..40).prop_map(Fault::Truncated),
        (0usize..40, 1u8..=255).prop_map(|(offset, mask)| Fault::Corrupt { offset, mask }),
        (0u64..50).prop_map(|ms| Fault::Latency(Latency::Fixed(Duration::from_millis(ms)))),
        (0u64..10, 10u64..60).prop_map(|(a, b)| Fault::Latency(Latency::Uniform {
            min: Duration::from_millis(a),
            max: Duration::from_millis(b)
        })),
        (1usize..6).prop_map(|ops| Fault::StaleList { ops }),
        (1usize..4).prop_map(|back| Fault::StaleGet { back }),
        Just(Fault::Reject412OnRetry),
        (1u32..4).prop_map(|rps| Fault::Throttle { rps }),
        Just(Fault::LandsLater),
        (0usize..4).prop_map(Fault::AppliedPartial),
    ]
}

fn rule() -> impl Strategy<Value = RuleSpec> {
    (
        0..HANDLES,
        0u8..4,
        prop::option::of(0usize..5),
        0u8..6,
        fault(),
    )
        .prop_map(|(handle, sel, key, calls, fault)| RuleSpec {
            handle,
            sel,
            key,
            calls,
            fault,
        })
}

fn act() -> impl Strategy<Value = (usize, Act)> {
    let key = 0usize..5;
    (
        0..HANDLES,
        prop_oneof![
            (key.clone(), 0u8..64, 0u8..3).prop_map(|(k, n, m)| Act::Put(k, n, m)),
            key.clone().prop_map(Act::Get),
            key.clone().prop_map(Act::Range),
            key.clone().prop_map(Act::Head),
            key.clone().prop_map(Act::List),
            key.clone().prop_map(Act::Delete),
            (key.clone(), key.clone()).prop_map(|(a, b)| Act::Copy(a, b)),
            (key.clone(), any::<bool>()).prop_map(|(k, c)| Act::Multi(k, c)),
            (key.clone(), key).prop_map(|(a, b)| Act::Batch(a, b)),
        ],
    )
}

fn crash() -> impl Strategy<Value = Option<(CrashPoint, u64)>> {
    prop::option::of((
        prop::sample::select(vec![
            CrashPoint::PutBeforeApply,
            CrashPoint::PutAfterApply,
            CrashPoint::DeleteBeforeApply,
            CrashPoint::DeleteAfterApply,
            CrashPoint::ListMidPage,
        ]),
        1u64..6,
    ))
}

fn key(i: usize) -> String {
    format!("k/{i}")
}

async fn exec(h: Arc<FaultyStore>, act: Act) {
    // Every outcome is allowed; the property is that nothing panics or hangs.
    match act {
        Act::Put(k, n, m) => {
            let body = vec![n; usize::from(n)];
            let _ = match m {
                0 => put(&h, &key(k), &body).await,
                1 => create(&h, &key(k), &body).await,
                _ => swap(&h, &key(k), &body, "1").await,
            };
        }
        Act::Get(k) => {
            let _ = read(&h, &key(k)).await;
        }
        Act::Range(k) => {
            let _ = h.get_range(&path(&key(k)), 0..8).await;
        }
        Act::Head(k) => {
            let _ = h.head(&path(&key(k))).await;
        }
        Act::List(k) => {
            use futures::TryStreamExt;
            let p = path("k");
            let _ = h.list(Some(&p)).try_collect::<Vec<_>>().await;
            let _ = h.list_with_delimiter(Some(&p)).await;
            let _ = k;
        }
        Act::Delete(k) => {
            let _ = h.delete(&path(&key(k))).await;
        }
        Act::Copy(a, b) => {
            let _ = h.copy(&path(&key(a)), &path(&key(b))).await;
        }
        Act::Batch(a, b) => {
            use futures::StreamExt;
            let paths = vec![Ok(path(&key(a))), Ok(path(&key(b)))];
            let _ = h
                .delete_stream(futures::stream::iter(paths).boxed())
                .collect::<Vec<_>>()
                .await;
        }
        Act::Multi(k, conditional) => {
            let mode = if conditional {
                lunix_s3fault::CompleteMode::IfNoneMatch
            } else {
                lunix_s3fault::CompleteMode::Overwrite
            };
            if let Ok(mut up) = h.begin_multipart(&path(&key(k)), mode).await {
                let _ = up.put_part(payload(b"abc")).await;
                let _ = up.put_part(payload(b"def")).await;
                let _ = up.complete().await;
            }
        }
    }
}

async fn case(
    preset: Preset,
    seed: u64,
    rules: Vec<RuleSpec>,
    crashes: Vec<Option<(CrashPoint, u64)>>,
    parts: Vec<Option<(u64, u64, bool)>>,
    acts: Vec<(usize, Act)>,
) {
    let bucket = Bucket::builder()
        .preset(preset)
        .seed(seed)
        .min_part_size(0)
        .build();
    let hs: Vec<_> = (0..HANDLES)
        .map(|i| bucket.handle(&format!("h{i}")))
        .collect();
    for r in rules {
        let sel = match r.sel {
            0 => Select::Any,
            1 => Select::AnyGet,
            2 => Select::AnyPut,
            _ => Select::Kind(OpKind::List),
        };
        let calls = match r.calls {
            0 => Calls::Every,
            n @ 1..=3 => Calls::Nth(usize::from(n)),
            n => Calls::First(usize::from(n)),
        };
        let pattern = r.key.map(key).unwrap_or_default();
        hs[r.handle].script(sel, &pattern, calls, r.fault);
    }
    for (h, c) in hs.iter().zip(crashes) {
        if let Some((point, nth)) = c {
            h.crash_at(point, nth);
        }
    }
    for (h, p) in hs.iter().zip(parts) {
        if let Some((from, len, after)) = p {
            let mode = if after {
                PartitionMode::After
            } else {
                PartitionMode::Before
            };
            h.partition(
                Duration::from_millis(from),
                Duration::from_millis(from + len),
                mode,
            );
        }
    }
    for batch in acts.chunks(5) {
        join_all(batch.iter().map(|(h, a)| exec(hs[*h].clone(), a.clone()))).await;
        tokio::time::sleep(Duration::from_millis(7)).await;
    }
    // Whatever is parked (a hold, a LandsLater) lands now.
    bucket.release_all();
    bucket.settle().await;
    assert_eq!(bucket.held().len(), 0);
    assert_total_order(&bucket).await;
}

static RAN: AtomicUsize = AtomicUsize::new(0);

#[test]
fn random_scripts_never_panic_and_log_is_total_order() {
    let config = ProptestConfig {
        cases: 512,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let strategy = (
        prop::sample::select(vec![
            Preset::MinioLike,
            Preset::AwsLike,
            Preset::OvhLike,
            Preset::NoConditional,
            Preset::VersionedNonAtomic,
            Preset::B2Like,
        ]),
        any::<u64>(),
        prop::collection::vec(rule(), 0..8),
        prop::collection::vec(crash(), HANDLES),
        prop::collection::vec(
            prop::option::of((0u64..60, 1u64..40, any::<bool>())),
            HANDLES,
        ),
        prop::collection::vec(act(), 1..40),
    );
    let mut runner = TestRunner::new(config);
    runner
        .run(&strategy, |(preset, seed, rules, crashes, parts, acts)| {
            RAN.fetch_add(1, Ordering::SeqCst);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .expect("a current-thread runtime");
            rt.block_on(case(preset, seed, rules, crashes, parts, acts));
            Ok(())
        })
        .expect("every generated script keeps the log a total order");
    assert_eq!(
        RAN.load(Ordering::SeqCst),
        512,
        "the proptest runs 512 cases"
    );
}
