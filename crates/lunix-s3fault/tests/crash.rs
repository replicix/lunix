//! Named crash points: the handle dies, the bucket survives.

mod common;

use common::*;
use futures::TryStreamExt;
use lunix_s3fault::Bucket;
use lunix_s3fault::{CrashPoint, OpKind, Outcome};
use object_store::ObjectStore;
use object_store::ObjectStoreExt;

fn is_io(e: &object_store::Error) -> bool {
    use std::error::Error as _;
    e.source()
        .is_some_and(|s| s.downcast_ref::<std::io::Error>().is_some())
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn put_before_and_after_apply() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    let b = bucket.handle("b");
    assert_eq!(CrashPoint::PutBeforeApply.name(), "s3.put.before_apply");
    a.crash_at(CrashPoint::PutBeforeApply, 2);
    put(&a, "one", b"1").await.unwrap();
    let e = put(&a, "two", b"2").await.expect_err("the daemon died");
    assert!(is_io(&e), "{e}");
    assert!(a.is_dead());
    assert!(
        stored(&bucket, "two").await.is_none(),
        "before_apply: it never landed"
    );
    // A dead handle fails every later op with Io and leaves no op record.
    let before = bucket.ops().len();
    assert!(is_io(&read(&a, "one").await.unwrap_err()));
    assert!(is_io(&a.delete(&path("one")).await.unwrap_err()));
    assert!(a.list(None).try_collect::<Vec<_>>().await.is_err());
    assert_eq!(bucket.ops().len(), before);
    // The other machine survives.
    put(&b, "three", b"3").await.unwrap();
    assert_eq!(read(&b, "one").await.unwrap().as_ref(), b"1");

    let c = bucket.handle("c");
    c.crash_at(CrashPoint::PutAfterApply, 1);
    let e = put(&c, "four", b"4").await.expect_err("died after landing");
    assert!(is_io(&e), "{e}");
    assert!(
        stored(&bucket, "four").await.is_some(),
        "after_apply: it landed"
    );
    let last = bucket.ops().into_iter().find(|r| r.key == "four").unwrap();
    assert!(last.applied && last.outcome == Outcome::Dead);
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn delete_before_and_after_apply() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    for k in ["x", "y"] {
        put(&a, k, b"v").await.unwrap();
    }
    let d1 = bucket.handle("d1");
    d1.crash_at(CrashPoint::DeleteBeforeApply, 1);
    assert!(is_io(&d1.delete(&path("x")).await.unwrap_err()));
    assert!(stored(&bucket, "x").await.is_some());
    let d2 = bucket.handle("d2");
    d2.crash_at(CrashPoint::DeleteAfterApply, 1);
    assert!(is_io(&d2.delete(&path("y")).await.unwrap_err()));
    assert!(stored(&bucket, "y").await.is_none());
    assert!(bucket
        .ops()
        .iter()
        .any(|r| r.kind == OpKind::Delete && r.applied && r.outcome == Outcome::Dead));
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn list_mid_page_yields_half_then_dies() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    for i in 0..10 {
        put(&a, &format!("p/{i:02}"), b"v").await.unwrap();
    }
    let b = bucket.handle("b");
    b.crash_at(CrashPoint::ListMidPage, 1);
    use futures::StreamExt;
    let mut stream = b.list(Some(&path("p")));
    let mut got = Vec::new();
    let mut err = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(m) => got.push(m.location.to_string()),
            Err(e) => err = Some(e),
        }
    }
    assert_eq!(got.len(), 5, "half the page");
    assert!(is_io(&err.expect("then the daemon dies")));
    assert!(b.is_dead());
    // The listing was cut short, not wrong: what it did yield is a prefix.
    assert_eq!(got, (0..5).map(|i| format!("p/{i:02}")).collect::<Vec<_>>());
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn kill_from_outside_and_nth_counts_from_now() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    put(&a, "k", b"1").await.unwrap();
    put(&a, "k", b"2").await.unwrap();
    // Arrivals so far do not count.
    a.crash_at(CrashPoint::PutBeforeApply, 2);
    put(&a, "k", b"3").await.unwrap();
    assert!(put(&a, "k", b"4").await.is_err());
    assert_eq!(stored(&bucket, "k").await.as_deref(), Some(&b"3"[..]));
    let b = bucket.handle("b");
    b.kill();
    assert!(put(&b, "z", b"1").await.is_err());
}
