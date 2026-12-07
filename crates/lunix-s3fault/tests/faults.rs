//! One test per fault kind (plan 02, M1).

mod common;

use std::time::Duration;

use common::*;
use lunix_iface::clock::ManualClock;
use lunix_s3fault::{
    Bucket, Calls, ClockOffset, Fault, Latency, OpKind, Outcome, PartitionMode, Select,
};
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt};
use std::sync::Arc;

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn applied_then_timeout_create_only() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.script(
        OpKind::Put,
        "commit/1",
        Calls::Nth(1),
        Fault::AppliedThenTimeout,
    );
    let err = create(&a, "commit/1", b"mine")
        .await
        .expect_err("the reply is lost");
    assert!(chain_text(&err).contains("timed out"), "{err}");
    // The write landed although the caller saw a failure.
    assert_eq!(
        stored(&bucket, "commit/1").await.as_deref(),
        Some(&b"mine"[..])
    );
    // The retry meets its own write: the ambiguity the CAS read-back resolves.
    let retry = create(&a, "commit/1", b"mine")
        .await
        .expect_err("already there");
    assert!(
        matches!(retry, object_store::Error::AlreadyExists { .. }),
        "{retry}"
    );
    let ops = bucket.ops();
    assert_eq!(ops.len(), 2);
    assert!(ops[0].applied && ops[0].outcome == Outcome::Timeout);
    assert!(!ops[1].applied && ops[1].outcome == Outcome::Rejected("AlreadyExists"));
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn applied_then_status_and_reject_412_on_retry() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.script(OpKind::Put, "k5xx", Calls::Nth(1), Fault::AppliedThen(500));
    let err = put(&a, "k5xx", b"x").await.expect_err("5xx after landing");
    assert!(chain_text(&err).contains("500"), "{err}");
    assert!(stored(&bucket, "k5xx").await.is_some());
    a.script(
        OpKind::Put,
        "kretry",
        Calls::Nth(1),
        Fault::Reject412OnRetry,
    );
    let err = create(&a, "kretry", b"y")
        .await
        .expect_err("the retry's 412");
    assert!(
        matches!(err, object_store::Error::AlreadyExists { .. }),
        "{err}"
    );
    assert!(chain_text(&err).contains("412"), "{err}");
    assert!(
        stored(&bucket, "kretry").await.is_some(),
        "the first attempt landed"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn status_faults_have_no_effect() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    for status in [409u16, 412, 500, 503, 403, 404] {
        let key = format!("s{status}");
        a.script(OpKind::Put, &key, Calls::Nth(1), Fault::Status(status));
        let err = put(&a, &key, b"x").await.expect_err("injected");
        assert!(
            chain_text(&err).contains(&status.to_string()),
            "{status}: {err}"
        );
        assert!(
            stored(&bucket, &key).await.is_none(),
            "status {status} had an effect"
        );
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn truncated_get() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    let body: Vec<u8> = (0..100u8).collect();
    put(&a, "obj", &body).await.unwrap();
    a.script(OpKind::Get, "obj", Calls::Nth(1), Fault::Truncated(10));
    let torn = a.get(&path("obj")).await.unwrap();
    assert_eq!((torn.meta.size, torn.range.clone()), (10, 0..10));
    assert_eq!(torn.bytes().await.unwrap().as_ref(), &body[..10]);
    assert_eq!(
        read(&a, "obj").await.unwrap().as_ref(),
        &body[..],
        "only the first GET"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn corrupt_ranged_get() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    let body: Vec<u8> = (0..=255u8).collect();
    put(&a, "obj", &body).await.unwrap();
    a.script(
        OpKind::GetRange,
        "obj",
        Calls::Every,
        Fault::Corrupt {
            offset: 1,
            mask: 0xff,
        },
    );
    let got = a.get_range(&path("obj"), 10..20).await.unwrap();
    assert_eq!(got.len(), 10);
    for (i, b) in got.iter().enumerate() {
        let want = body[10 + i] ^ if i == 1 { 0xff } else { 0 };
        assert_eq!(*b, want, "byte {i}");
    }
    // A whole-object GET is not a ranged GET: untouched by this rule.
    assert_eq!(read(&a, "obj").await.unwrap().as_ref(), &body[..]);
    // `AnyGet` reaches both.
    a.clear();
    a.script(
        Select::AnyGet,
        "obj",
        Calls::Every,
        Fault::Corrupt { offset: 0, mask: 1 },
    );
    let all = read(&a, "obj").await.unwrap();
    assert_eq!(all[0], body[0] ^ 1);
    assert_eq!(&all[1..], &body[1..]);
    let opts = GetOptions {
        range: Some(GetRange::Bounded(0..4)),
        ..GetOptions::default()
    };
    let r = a.get_opts(&path("obj"), opts).await.unwrap();
    assert_eq!(r.range, 0..4);
    assert_eq!(r.bytes().await.unwrap()[0], body[0] ^ 1);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn partition_window() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.partition(
        Duration::from_secs(10),
        Duration::from_secs(20),
        PartitionMode::Before,
    );
    put(&a, "before", b"1").await.expect("outside the window");
    tokio::time::sleep(Duration::from_secs(10)).await;
    let err = put(&a, "inside", b"2").await.expect_err("partitioned");
    assert!(chain_text(&err).contains("timed out"), "{err}");
    assert!(
        stored(&bucket, "inside").await.is_none(),
        "before-mode: never arrived"
    );
    assert!(read(&a, "before").await.is_err(), "reads time out too");
    tokio::time::sleep(Duration::from_secs(10)).await;
    put(&a, "after", b"3").await.expect("the window is over");
    assert!(stored(&bucket, "after").await.is_some());

    // After-mode: an in-flight request that lands during the partition.
    let b = bucket.handle("b");
    b.partition(
        Duration::ZERO,
        Duration::from_secs(1000),
        PartitionMode::After,
    );
    put(&b, "landed", b"4")
        .await
        .expect_err("the caller times out");
    assert!(
        stored(&bucket, "landed").await.is_some(),
        "after-mode: it landed"
    );
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn partition_follows_the_injected_clock_and_the_handle_offset() {
    let clock = Arc::new(ManualClock::new(lunix_format::TimeMs(0)));
    let bucket = Bucket::builder().clock(clock.clone()).build();
    let a = bucket.handle("a");
    let skewed = bucket.handle("skewed");
    skewed.set_clock_offset(Some(ClockOffset::Ahead(Duration::from_secs(100))));
    for h in [&a, &skewed] {
        h.partition(
            Duration::from_secs(50),
            Duration::from_secs(60),
            PartitionMode::Before,
        );
    }
    clock.advance(Duration::from_secs(55));
    assert!(
        put(&a, "x", b"1").await.is_err(),
        "inside the window on the bucket clock"
    );
    assert!(
        put(&skewed, "y", b"1").await.is_ok(),
        "its own clock is past the window"
    );
    assert_eq!(skewed.now(), Duration::from_secs(155));
    skewed.set_clock_offset(Some(ClockOffset::Behind(Duration::from_secs(10))));
    assert_eq!(skewed.now(), Duration::from_secs(45));
    assert!(put(&skewed, "z", b"1").await.is_ok(), "before the window");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn hold_then_release_delete_lands_late() {
    let bucket = Bucket::new();
    let zombie = bucket.handle("zombie");
    let live = bucket.handle("live");
    put(&live, "obj", b"v1").await.unwrap();
    zombie.script(OpKind::Delete, "obj", Calls::Nth(1), Fault::Hold);
    let z = zombie.clone();
    let late = tokio::spawn(async move { z.delete(&path("obj")).await });
    bucket.wait_held(1).await;
    let held = bucket.held();
    assert_eq!(held.len(), 1);
    assert_eq!(
        (&*held[0].handle, held[0].kind, held[0].key.as_str()),
        ("zombie", OpKind::Delete, "obj")
    );
    assert!(
        stored(&bucket, "obj").await.is_some(),
        "a parked DELETE has not landed"
    );
    // The live daemon moves on while the zombie is parked.
    put(&live, "obj", b"v2").await.unwrap();
    assert!(!late.is_finished());
    assert!(bucket.release(held[0].id));
    late.await.unwrap().expect("the late delete is answered");
    assert!(
        stored(&bucket, "obj").await.is_none(),
        "it landed late and removed v2"
    );
    let ops = bucket.ops();
    let del = ops.iter().find(|r| r.kind == OpKind::Delete).unwrap();
    let v2 = ops.iter().filter(|r| r.kind == OpKind::Put).nth(1).unwrap();
    assert!(del.n < v2.n, "the DELETE started first");
    assert!(del.applied_seq > v2.applied_seq, "and landed last");
    assert!(bucket.held().is_empty());
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn hold_all_not_sent_vanishes_when_the_caller_drops_it() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.hold_all_not_sent(true);
    let a1 = a.clone();
    let t1 = tokio::spawn(async move { put(&a1, "p1", b"1").await });
    let a2 = a.clone();
    let t2 = tokio::spawn(async move { put(&a2, "p2", b"2").await });
    bucket.wait_held(2).await;
    t2.abort();
    let _ = t2.await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        bucket.held().len(),
        1,
        "a cancelled unsent op leaves the gate"
    );
    assert_eq!(a.release_all(), 1);
    t1.await.unwrap().unwrap();
    bucket.settle().await;
    assert!(stored(&bucket, "p1").await.is_some());
    assert!(
        stored(&bucket, "p2").await.is_none(),
        "never sent: it never lands"
    );
    let dropped: Vec<_> = bucket
        .ops()
        .into_iter()
        .filter(|r| r.outcome == Outcome::Dropped)
        .collect();
    assert_eq!(dropped.len(), 1);
    assert!(!dropped[0].applied);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn hold_all_sent_lands_on_release_even_if_the_caller_left() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.hold_all(true);
    let a1 = a.clone();
    let t1 = tokio::spawn(async move { put(&a1, "p1", b"1").await });
    let a2 = a.clone();
    let t2 = tokio::spawn(async move { put(&a2, "p2", b"2").await });
    bucket.wait_held(2).await;
    t2.abort();
    let _ = t2.await;
    assert_eq!(
        bucket.held().len(),
        2,
        "a sent request stays parked at the server"
    );
    assert_eq!(a.release_all(), 2);
    t1.await.unwrap().unwrap();
    bucket.settle().await;
    assert!(
        stored(&bucket, "p2").await.is_some(),
        "it landed with nobody waiting"
    );
    let dropped: Vec<_> = bucket
        .ops()
        .into_iter()
        .filter(|r| r.outcome == Outcome::Dropped)
        .collect();
    assert_eq!(dropped.len(), 1);
    assert!(dropped[0].applied, "dropped caller, applied request");
    a.hold_all(true);
    let a3 = a.clone();
    let t3 = tokio::spawn(async move { put(&a3, "p3", b"3").await });
    bucket.wait_held(1).await;
    assert_eq!(bucket.release_all(), 1);
    t3.await.unwrap().unwrap();
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn client_timeout_put_still_lands() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.script(
        OpKind::Put,
        "obj",
        Calls::Nth(1),
        Fault::Latency(Latency::Fixed(Duration::from_secs(2))),
    );
    let waited = tokio::time::timeout(Duration::from_secs(1), put(&a, "obj", b"late")).await;
    assert!(waited.is_err(), "the client gave up");
    assert!(
        stored(&bucket, "obj").await.is_none(),
        "not yet: the request is still in flight"
    );
    bucket.settle().await;
    assert_eq!(stored(&bucket, "obj").await.as_deref(), Some(&b"late"[..]));
    let ops = bucket.ops();
    assert_eq!(ops.len(), 1);
    assert!(
        ops[0].applied && ops[0].outcome == Outcome::Dropped,
        "{}",
        ops[0]
    );
    assert_eq!(ops[0].t_applied, Some(Duration::from_secs(2)));
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn timed_out_put_lands_after_a_newer_write() {
    let bucket = Bucket::new();
    let slow = bucket.handle("slow");
    let live = bucket.handle("live");
    slow.script(
        OpKind::Put,
        "k",
        Calls::Nth(1),
        Fault::Latency(Latency::Fixed(Duration::from_secs(5))),
    );
    let s = slow.clone();
    let waiter = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(1), put(&s, "k", b"old")).await
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(waiter.await.unwrap().is_err(), "the caller timed out");
    put(&live, "k", b"new").await.unwrap();
    assert_eq!(read(&live, "k").await.unwrap().as_ref(), b"new");
    bucket.settle().await;
    assert_eq!(
        stored(&bucket, "k").await.as_deref(),
        Some(&b"old"[..]),
        "the timed-out PUT landed last and won"
    );
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn lands_later_readback_absent_then_present() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.script(OpKind::Put, "commit/7", Calls::Nth(1), Fault::LandsLater);
    let err = create(&a, "commit/7", b"mine")
        .await
        .expect_err("the client times out");
    assert!(chain_text(&err).contains("timed out"), "{err}");
    // The read-back (rule 11) finds nothing: the request is still in flight.
    let reader = bucket.handle("reader");
    assert!(read(&reader, "commit/7").await.is_err());
    bucket.wait_held(1).await;
    let held = bucket.held();
    assert_eq!(
        (held[0].kind, held[0].key.as_str()),
        (OpKind::Put, "commit/7")
    );
    assert!(bucket.release(held[0].id));
    bucket.settle().await;
    assert_eq!(read(&reader, "commit/7").await.unwrap().as_ref(), b"mine");
    let ops = bucket.ops();
    let put = ops.iter().find(|r| r.kind == OpKind::Put).unwrap();
    assert!(put.applied && put.outcome == Outcome::Timeout);
    assert!(a.counters().count(OpKind::Put) == 1);
    // A read under LandsLater is a plain timeout.
    a.script(OpKind::Get, "commit/7", Calls::Nth(1), Fault::LandsLater);
    assert!(read(&a, "commit/7").await.is_err());
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn dropped_held_delete_lands_on_release() {
    let bucket = Bucket::new();
    let zombie = bucket.handle("zombie");
    let live = bucket.handle("live");
    put(&live, "seg/9", b"v1").await.unwrap();
    zombie.script(OpKind::Delete, "seg/9", Calls::Nth(1), Fault::Hold);
    let z = zombie.clone();
    let caller = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(3), z.delete(&path("seg/9"))).await
    });
    bucket.wait_held(1).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(caller.await.unwrap().is_err(), "the client's timeout fired");
    assert_eq!(
        bucket.held().len(),
        1,
        "the DELETE is still parked at the server"
    );
    put(&live, "seg/9", b"v2").await.unwrap();
    bucket.release_all();
    bucket.settle().await;
    assert!(
        stored(&bucket, "seg/9").await.is_none(),
        "the zombie DELETE removed v2"
    );
    let del = bucket
        .ops()
        .into_iter()
        .find(|r| r.kind == OpKind::Delete)
        .unwrap();
    assert!(del.applied && del.outcome == Outcome::Dropped);
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn applied_faults_are_failures_on_reads_and_corrupt_past_the_end_fails() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    put(&a, "o", b"abc").await.unwrap();
    a.script(Select::Any, "", Calls::Every, Fault::AppliedThenTimeout);
    assert!(read(&a, "o").await.is_err());
    assert!(a.head(&path("o")).await.is_err());
    assert!(a.list_with_delimiter(None).await.is_err());
    a.clear();
    a.script(Select::Any, "", Calls::Every, Fault::AppliedThen(503));
    let e = read(&a, "o").await.expect_err("a 503 for the caller");
    assert!(chain_text(&e).contains("503"), "{e}");
    a.clear();
    a.script(
        OpKind::Get,
        "o",
        Calls::Every,
        Fault::Corrupt {
            offset: 99,
            mask: 1,
        },
    );
    let e = read(&a, "o")
        .await
        .expect_err("nothing to corrupt: the script is wrong");
    assert!(chain_text(&e).contains("beyond"), "{e}");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn stale_list() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    for k in ["d/a", "d/b", "d/c"] {
        put(&a, k, b"x").await.unwrap();
    }
    let keys = |metas: Vec<object_store::ObjectMeta>| -> Vec<String> {
        metas.into_iter().map(|m| m.location.to_string()).collect()
    };
    use futures::TryStreamExt;
    a.script(OpKind::List, "", Calls::Nth(1), Fault::StaleList { ops: 1 });
    let stale: Vec<_> = a.list(Some(&path("d"))).try_collect().await.unwrap();
    assert_eq!(
        keys(stale),
        ["d/a", "d/b"],
        "the newest PUT is not listed yet"
    );
    let fresh: Vec<_> = a.list(Some(&path("d"))).try_collect().await.unwrap();
    assert_eq!(fresh.len(), 3);
    // A delete the listing has not seen yet, and an overwrite seen as the old one.
    a.delete(&path("d/a")).await.unwrap();
    a.script(OpKind::List, "", Calls::Nth(1), Fault::StaleList { ops: 1 });
    let stale: Vec<_> = a.list(Some(&path("d"))).try_collect().await.unwrap();
    assert_eq!(
        keys(stale),
        ["d/a", "d/b", "d/c"],
        "the deleted object is still listed"
    );
    a.script(OpKind::List, "", Calls::Nth(1), Fault::StaleList { ops: 2 });
    let r = a.list_with_delimiter(Some(&path("d"))).await.unwrap();
    assert_eq!(
        r.objects.len(),
        2,
        "two mutations back: no d/c, d/a still there"
    );
    // The tip probe must not trust LIST alone: GET is immediate.
    assert!(a.get(&path("d/a")).await.is_err());
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn throttle_slowdown() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    a.script(Select::Any, "", Calls::Every, Fault::Throttle { rps: 3 });
    for i in 0..3 {
        put(&a, &format!("t{i}"), b"x")
            .await
            .expect("under the rate");
    }
    let err = put(&a, "t3", b"x").await.expect_err("over the rate");
    assert!(chain_text(&err).contains("SlowDown"), "{err}");
    assert!(chain_text(&err).contains("503"), "{err}");
    assert!(stored(&bucket, "t3").await.is_none());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    put(&a, "t4", b"x").await.expect("the window moved on");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn latency_is_virtual_and_mixture_is_seeded() {
    let wall = std::time::Instant::now();
    let run = |seed| async move {
        let bucket = Bucket::builder().seed(seed).build();
        let a = bucket.handle("a");
        put(&a, "obj", b"x").await.unwrap();
        a.script(
            OpKind::Get,
            "obj",
            Calls::Every,
            Fault::Latency(Latency::Mixture {
                fast: Duration::from_millis(20),
                slow: Duration::from_secs(2),
                slow_per_mille: 10,
            }),
        );
        let mut slow = 0;
        for _ in 0..1000 {
            read(&a, "obj").await.unwrap();
        }
        for r in bucket.ops().iter().filter(|r| r.kind == OpKind::Get) {
            let d = r.t_end - r.t_start;
            if d == Duration::from_secs(2) {
                slow += 1;
            } else {
                assert_eq!(d, Duration::from_millis(20));
            }
        }
        slow
    };
    let first = run(7).await;
    assert!((1..=40).contains(&first), "about 1% of 1000: {first}");
    assert_eq!(
        run(7).await,
        first,
        "the same seed draws the same latencies"
    );
    assert!(
        wall.elapsed() < Duration::from_secs(10),
        "virtual time costs no wall time"
    );
    // Uniform and fixed.
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    put(&a, "o", b"x").await.unwrap();
    a.script(
        OpKind::Get,
        "o",
        Calls::Every,
        Fault::Latency(Latency::Uniform {
            min: Duration::from_millis(5),
            max: Duration::from_millis(9),
        }),
    );
    a.script(
        OpKind::Get,
        "o",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(100))),
    );
    read(&a, "o").await.unwrap();
    let r = bucket
        .ops()
        .into_iter()
        .find(|r| r.kind == OpKind::Get)
        .unwrap();
    let d = r.t_end - r.t_start;
    assert!(
        d >= Duration::from_millis(105) && d <= Duration::from_millis(109),
        "{d:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn counters_per_handle_and_kind() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    let b = bucket.handle("b");
    put(&a, "k", b"12345").await.unwrap();
    read(&a, "k").await.unwrap();
    a.get_range(&path("k"), 1..3).await.unwrap();
    a.head(&path("k")).await.unwrap();
    put(&b, "k2", b"123").await.unwrap();
    let ca = a.counters();
    assert_eq!(
        [
            ca.count(OpKind::Put),
            ca.count(OpKind::Get),
            ca.count(OpKind::GetRange),
            ca.count(OpKind::Head)
        ],
        [1, 1, 1, 1]
    );
    assert_eq!((ca.bytes_up, ca.bytes_down), (5, 7));
    assert_eq!(b.counters().total(), 1);
    assert_eq!(bucket.counters().total(), 5);
    assert_eq!(bucket.counters().bytes_up, 8);
    assert_eq!(a.calls(OpKind::Put, "k"), 1);
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn stale_get_serves_an_older_version_of_one_key() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    let mut etags = Vec::new();
    for body in [&b"v1"[..], b"v2", b"v3"] {
        put(&a, "lease", body).await.unwrap();
        etags.push(a.head(&path("lease")).await.unwrap().e_tag.unwrap());
    }
    // Another key's writes are not counted.
    put(&a, "other", b"o").await.unwrap();
    let etag_of = |b: &[u8]| match b {
        b"v1" => etags[0].clone(),
        b"v2" => etags[1].clone(),
        _ => etags[2].clone(),
    };
    let get = |a: &Arc<lunix_s3fault::FaultyStore>| {
        let a = a.clone();
        async move { a.get(&path("lease")).await }
    };

    a.script(
        OpKind::Get,
        "lease",
        Calls::Nth(1),
        Fault::StaleGet { back: 1 },
    );
    let r = get(&a).await.unwrap();
    assert_eq!(r.meta.e_tag.as_deref(), Some(etag_of(b"v2").as_str()));
    assert_eq!(r.bytes().await.unwrap().as_ref(), b"v2");

    a.script(
        OpKind::Get,
        "lease",
        Calls::Nth(1),
        Fault::StaleGet { back: 2 },
    );
    assert_eq!(
        get(&a).await.unwrap().bytes().await.unwrap().as_ref(),
        b"v1"
    );

    // Before the first write the key did not exist.
    a.script(
        OpKind::Get,
        "lease",
        Calls::Nth(1),
        Fault::StaleGet { back: 3 },
    );
    let e = get(&a).await.expect_err("it did not exist then");
    assert!(matches!(e, object_store::Error::NotFound { .. }), "{e}");

    // Beyond the history, and after the script is spent: the current object.
    a.script(
        OpKind::Get,
        "lease",
        Calls::Nth(1),
        Fault::StaleGet { back: 9 },
    );
    assert_eq!(
        get(&a).await.unwrap().bytes().await.unwrap().as_ref(),
        b"v3"
    );
    let r = get(&a).await.unwrap();
    assert_eq!(r.meta.e_tag.as_deref(), Some(etag_of(b"v3").as_str()));
    assert_eq!(r.bytes().await.unwrap().as_ref(), b"v3");

    // A deleted key is a 404 even for a stale GET.
    a.delete(&path("lease")).await.unwrap();
    a.script(
        OpKind::Get,
        "lease",
        Calls::Nth(1),
        Fault::StaleGet { back: 1 },
    );
    let e = get(&a).await.expect_err("deleted");
    assert!(matches!(e, object_store::Error::NotFound { .. }), "{e}");
    put(&a, "lease", b"v3").await.unwrap();
    // A HEAD is not stale; the stale GET did not change the stored object.
    a.script(
        OpKind::Head,
        "lease",
        Calls::Nth(1),
        Fault::StaleGet { back: 1 },
    );
    assert_eq!(a.head(&path("lease")).await.unwrap().size, 2);
    assert_eq!(stored(&bucket, "lease").await.as_deref(), Some(&b"v3"[..]));
}
