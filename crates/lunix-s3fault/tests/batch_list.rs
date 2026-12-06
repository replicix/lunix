//! Batch DELETE as one request, and LIST in pages.

mod common;

use common::*;
use futures::{StreamExt, TryStreamExt};
use lunix_s3fault::{Bucket, Calls, CrashPoint, Fault, OpKind, Outcome};
use object_store::ObjectStore;

fn paths(
    keys: &[&str],
) -> futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>> {
    futures::stream::iter(keys.iter().map(|k| Ok(path(k))).collect::<Vec<_>>()).boxed()
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn batch_delete_is_one_request_with_per_key_results() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    for k in ["b/1", "b/2", "b/3"] {
        put(&a, k, b"x").await.unwrap();
    }
    let out: Vec<_> = a
        .delete_stream(paths(&["b/1", "b/2", "b/9"]))
        .collect()
        .await;
    assert_eq!(out.len(), 3);
    assert!(
        out.iter().all(|r| r.is_ok()),
        "S3 deletes a missing key too"
    );
    assert_eq!(a.counters().count(OpKind::DeleteBatch), 1);
    assert_eq!(a.counters().count(OpKind::Delete), 0);
    // A single key is a plain DELETE.
    a.delete_stream(paths(&["b/3"])).collect::<Vec<_>>().await;
    assert_eq!(a.counters().count(OpKind::Delete), 1);
    assert_eq!(a.counters().count(OpKind::DeleteBatch), 1);
    put(&a, "b/4", b"x").await.unwrap();
    assert_eq!(stored_keys(&bucket).await.len(), 1, "b/4 is left");
    let rec = bucket
        .ops()
        .into_iter()
        .find(|r| r.kind == OpKind::DeleteBatch)
        .unwrap();
    assert_eq!(rec.applied_keys, ["b/1", "b/2", "b/9"]);
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn batch_delete_faults_hold_and_partial() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    for k in ["k/1", "k/2", "k/3", "k/4"] {
        put(&a, k, b"x").await.unwrap();
    }
    a.script(
        OpKind::DeleteBatch,
        "",
        Calls::Nth(1),
        Fault::AppliedPartial(2),
    );
    let out: Vec<_> = a
        .delete_stream(paths(&["k/1", "k/2", "k/3", "k/4"]))
        .collect()
        .await;
    assert!(
        out.iter().all(|r| r.is_err()),
        "the caller saw a timeout for the whole batch"
    );
    assert_eq!(
        stored_keys(&bucket).await.len(),
        2,
        "the first two keys were deleted"
    );
    // A hold parks the whole batch.
    a.script(OpKind::DeleteBatch, "", Calls::Nth(1), Fault::Hold);
    let a2 = a.clone();
    let t = tokio::spawn(async move {
        a2.delete_stream(paths(&["k/3", "k/4"]))
            .collect::<Vec<_>>()
            .await
    });
    bucket.wait_held(1).await;
    assert_eq!(stored_keys(&bucket).await.len(), 2);
    bucket.release_all();
    assert!(t.await.unwrap().iter().all(|r| r.is_ok()));
    assert!(stored_keys(&bucket).await.is_empty());
    // A crash after the batch landed.
    put(&a, "z", b"1").await.unwrap();
    put(&a, "y", b"1").await.unwrap();
    let b = bucket.handle("b");
    b.crash_at(CrashPoint::DeleteAfterApply, 1);
    let out: Vec<_> = b.delete_stream(paths(&["z", "y"])).collect().await;
    assert!(out[0].is_err() && stored_keys(&bucket).await.is_empty());
    assert!(bucket
        .ops()
        .iter()
        .any(|r| r.kind == OpKind::DeleteBatch && r.outcome == Outcome::Dead && r.applied));
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn list_pages_are_requests_and_see_mutations_between_pages() {
    let bucket = Bucket::builder().list_page(10).build();
    let a = bucket.handle("a");
    for i in 0..25 {
        put(&a, &format!("p/{i:02}"), b"x").await.unwrap();
    }
    let all: Vec<_> = a.list(Some(&path("p"))).try_collect().await.unwrap();
    assert_eq!(all.len(), 25);
    assert_eq!(
        a.counters().count(OpKind::List),
        3,
        "25 keys at 10 per page"
    );
    // A key written behind the cursor is missed, one ahead of it is seen.
    let mut stream = a.list(Some(&path("p")));
    let mut seen = Vec::new();
    for _ in 0..10 {
        seen.push(stream.next().await.unwrap().unwrap().location.to_string());
    }
    put(&a, "p/00a", b"behind").await.unwrap();
    put(&a, "p/99", b"ahead").await.unwrap();
    while let Some(m) = stream.next().await {
        seen.push(m.unwrap().location.to_string());
    }
    assert!(!seen.contains(&"p/00a".to_string()));
    assert!(seen.contains(&"p/99".to_string()));
    // list_with_delimiter pages too, and the crash point can hit a later page.
    let r = a.list_with_delimiter(Some(&path("p"))).await.unwrap();
    assert_eq!(r.objects.len(), 27);
    let b = bucket.handle("b");
    b.crash_at(CrashPoint::ListMidPage, 2);
    let mut got = 0;
    let mut died = false;
    let mut s = b.list(Some(&path("p")));
    while let Some(item) = s.next().await {
        match item {
            Ok(_) => got += 1,
            Err(_) => died = true,
        }
    }
    assert!(died);
    assert_eq!(got, 10 + 5, "a whole first page, half of the second");
    assert_total_order(&bucket).await;
}
