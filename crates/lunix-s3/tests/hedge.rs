//! Hedged reads (plan M3 gate).

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_s3::{Backend, BackendConfig, Expect, Lane, ReadClass, ReqKind};
use lunix_s3fault::{Calls, Fault, Latency, Select};
use object_store::ObjectStoreExt;
use tokio::time::Instant;

fn mixture() -> Fault {
    Fault::Latency(Latency::Mixture {
        fast: Duration::from_millis(20),
        slow: Duration::from_secs(2),
        slow_per_mille: 10,
    })
}

struct Run {
    micros: Vec<u128>,
    gets: u64,
    fired: u64,
    won: u64,
    summary: String,
}

async fn gets(n: usize, budget: f64, class: ReadClass) -> Run {
    let cfg = BackendConfig {
        hedge_budget: budget,
        ..BackendConfig::default()
    };
    let f = fx(cfg);
    f.seed(&segment_rel(1), &pattern(1024)).await;
    f.store.script(Select::AnyGet, "", Calls::Every, mixture());
    let key = f.key(&segment_rel(1));
    let mut micros = Vec::with_capacity(n);
    for _ in 0..n {
        let t0 = Instant::now();
        f.be.get_range(&key, 0..512, class).await.expect("read");
        micros.push(t0.elapsed().as_micros());
    }
    micros.sort_unstable();
    let st = f.be.stats();
    f.bucket.settle().await;
    Run {
        micros,
        gets: st.requests_of(ReqKind::GetRange),
        fired: st.hedges_fired(),
        won: st.hedges_won(),
        summary: st.summary(),
    }
}

#[tokio::test(start_paused = true)]
async fn hedge_cuts_p99_within_budget() {
    let n = 20_000;
    let plain = gets(n, 0.0, ReadClass::Demand).await;
    let hedged = gets(n, 0.05, ReadClass::Demand).await;
    let (p50, p99) = (pct(&hedged.micros, 50), pct(&hedged.micros, 99));
    let (b50, b99) = (pct(&plain.micros, 50), pct(&plain.micros, 99));
    let extra = hedged.gets - u64::try_from(n).expect("fits");
    println!(
        "hedge: without p50={b50}us p99={b99}us; with p50={p50}us p99={p99}us, extra requests {extra} of {} ({:.2}%), fired={} won={}; {}",
        hedged.gets,
        100.0 * extra as f64 / hedged.gets as f64,
        hedged.fired,
        hedged.won,
        hedged.summary
    );
    assert!(
        b99 > 3 * b50,
        "the mixture has a heavy tail without hedging"
    );
    assert!(p99 <= 3 * p50, "p99 {p99} vs p50 {p50}");
    assert_eq!(
        extra, hedged.fired,
        "every extra request is a counted hedge"
    );
    assert!(
        extra * 1000 <= hedged.gets * 55,
        "extra requests {extra} above 5.5% of {}",
        hedged.gets
    );
    assert!(hedged.fired > 0 && hedged.won > 0);
}

#[tokio::test(start_paused = true)]
async fn hedge_budget_zero_sends_none() {
    let r = gets(5000, 0.0, ReadClass::Demand).await;
    assert_eq!(r.fired, 0);
    assert_eq!(r.gets, 5000, "exactly one request per read");
}

#[tokio::test(start_paused = true)]
async fn prefetch_not_hedged() {
    for class in [ReadClass::Prefetch, ReadClass::Gc] {
        let r = gets(3000, 0.05, class).await;
        assert_eq!(r.fired, 0, "{class:?}");
        assert_eq!(r.gets, 3000, "{class:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn hedge_never_on_put_or_cas() {
    let f = fx(BackendConfig::default());
    f.store.script(Select::Any, "", Calls::Every, mixture());
    let body = Bytes::from_static(b"payload");
    let mut ops = 0u64;
    for i in 0..400u64 {
        let c = f.key(&commit_rel(i + 1));
        f.be.put_cas(&c, body.clone(), Expect::Absent)
            .await
            .expect("cas");
        let s = f.key(&segment_rel(i + 1));
        f.be.put_create(&s, body.clone(), Lane::Bulk)
            .await
            .expect("create");
        f.be.put_plain(&f.key(&format!("heat/{i:016x}")), body.clone(), Lane::Flush)
            .await
            .expect("plain");
        f.be.head(&c).await.expect("head");
        ops += 4;
    }
    let st = f.be.stats();
    assert_eq!(st.hedges_fired(), 0, "{}", st.summary());
    assert_eq!(st.requests_of(ReqKind::Put), 3 * 400);
    assert_eq!(st.requests_of(ReqKind::Head), 400);
    assert_eq!(
        st.total_requests(),
        ops,
        "one request per call: no retry, no hedge"
    );
}

/// The blocking facade hedges like the async one (a demand read through it).
#[test]
fn blocking_demand_read_is_hedged_too() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let bucket = lunix_s3fault::Bucket::new();
    let store = bucket.handle("d");
    let cfg = BackendConfig {
        hedge_min: Duration::from_millis(5),
        ..BackendConfig::default()
    };
    let be = Backend::from_store("blk", PREFIX, store.clone(), rt.handle().clone(), cfg)
        .expect("backend")
        .for_volume(&volume());
    let key = be.volume_key(&segment_rel(1)).expect("key");
    rt.block_on(async {
        bucket
            .inner()
            .put(
                &object_store::path::Path::from(key.full()),
                object_store::PutPayload::from(Bytes::from(pattern(64))),
            )
            .await
            .expect("seed");
    });
    for _ in 0..200 {
        be.get_range(&key, 0..16, ReadClass::Demand).expect("read");
    }
    assert_eq!(be.stats().requests_of(ReqKind::GetRange), 200);
}

/// Rule 12 with a deterministic slow tail on every call: nothing but a demand
/// read may be hedged, whatever is slow.
#[tokio::test(start_paused = true)]
async fn no_hedge_for_anything_but_a_demand_read_even_when_every_call_is_slow() {
    use lunix_iface::gc::DeleteFence;
    let cfg = BackendConfig {
        hedge_min: Duration::from_millis(1),
        ..BackendConfig::default()
    };
    let f = fx(cfg);
    f.seed(&segment_rel(1), &pattern(1024)).await;
    f.store.script(
        lunix_s3fault::Select::Any,
        "",
        Calls::Every,
        Fault::Latency(Latency::Mixture {
            fast: Duration::from_millis(5),
            slow: Duration::from_millis(500),
            slow_per_mille: 20,
        }),
    );
    let key = f.key(&segment_rel(1));
    let fence = DeleteFence {
        epoch: lunix_format::ids::Epoch(1),
        valid_until: Duration::from_secs(3600),
    };
    for i in 0..60u64 {
        f.be.head(&key).await.expect("head");
        f.be.put_plain(
            &f.key(&format!("heat/{i:016x}")),
            Bytes::from_static(b"p"),
            Lane::Flush,
        )
        .await
        .expect("plain");
        f.be.put_cas(
            &f.key(&commit_rel(i + 1)),
            Bytes::from_static(b"c"),
            Expect::Absent,
        )
        .await
        .expect("cas");
        f.be.get_with(&key, ReadClass::Prefetch, 4096)
            .await
            .expect("prefetch");
        f.be.get_range(&key, 0..16, ReadClass::Gc)
            .await
            .expect("gc read");
        f.be.delete(&f.key(&format!("heat/{i:016x}")), &fence)
            .await
            .expect("delete");
    }
    assert_eq!(f.be.stats().hedges_fired(), 0, "{}", f.be.stats().summary());
    // The control: the same slow store does hedge demand reads (after the
    // estimate has warmed up).
    for _ in 0..600 {
        f.be.get_range(&key, 0..16, ReadClass::Demand)
            .await
            .expect("demand");
    }
    assert!(f.be.stats().hedges_fired() > 0, "the control must hedge");
}
