//! Provider presets.

mod common;

use common::*;
use futures::future::join_all;
use lunix_s3fault::{Bucket, Preset};
use object_store::Error;

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn awslike_409_only_for_overlapping_swaps() {
    let bucket = Bucket::builder().preset(Preset::AwsLike).build();
    let a = bucket.handle("a");
    let b = bucket.handle("b");
    let etag = put(&a, "tip", b"v0").await.unwrap().e_tag.unwrap();
    swap(&a, "tip", b"v1", &etag).await.unwrap();
    // Sequential, stale etag: not a conflict, a plain lost swap.
    let e = swap(&b, "tip", b"v2", &etag).await.expect_err("stale");
    assert!(matches!(e, Error::Precondition { .. }), "{e}");
    assert!(chain_text(&e).contains("412"), "{e}");
    // Create races answer 412 on every provider.
    let results = join_all([&a, &b].map(|h| create(h, "new", b"x"))).await;
    let loser = results
        .iter()
        .find_map(|r| r.as_ref().err())
        .expect("one loser");
    assert!(matches!(loser, Error::AlreadyExists { .. }));
    assert!(chain_text(loser).contains("412"), "{}", chain_text(loser));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn ovhlike_409_says_operation_aborted() {
    let bucket = Bucket::builder().preset(Preset::OvhLike).build();
    let hs = [bucket.handle("a"), bucket.handle("b")];
    let etag = put(&hs[0], "tip", b"v0").await.unwrap().e_tag.unwrap();
    let results = join_all(hs.iter().map(|h| swap(h, "tip", b"x", &etag))).await;
    let loser = results
        .iter()
        .find_map(|r| r.as_ref().err())
        .expect("one loser");
    let text = chain_text(loser);
    assert!(
        text.contains("409") && text.contains("OperationAborted"),
        "{text}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn no_conditional_ignores_if_none_match_and_if_match() {
    let bucket = Bucket::builder().preset(Preset::NoConditional).build();
    let a = bucket.handle("a");
    create(&a, "k", b"first").await.unwrap();
    create(&a, "k", b"second")
        .await
        .expect("If-None-Match is ignored");
    assert_eq!(stored(&bucket, "k").await.as_deref(), Some(&b"second"[..]));
    swap(&a, "k", b"third", "not-the-etag")
        .await
        .expect("If-Match is ignored");
    assert_eq!(stored(&bucket, "k").await.as_deref(), Some(&b"third"[..]));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn versioned_non_atomic_lets_two_overlapping_writers_win() {
    let bucket = Bucket::builder().preset(Preset::VersionedNonAtomic).build();
    let hs: Vec<_> = (0..4).map(|i| bucket.handle(&format!("h{i}"))).collect();
    let results = join_all(hs.iter().enumerate().map(|(i, h)| {
        let body = format!("w{i}");
        async move { create(h, "k", body.as_bytes()).await }
    }))
    .await;
    assert!(results.iter().all(|r| r.is_ok()), "all four creates won");
    // Sequentially it is atomic again.
    let e = create(&hs[0], "k", b"late").await.expect_err("exists");
    assert!(matches!(e, Error::AlreadyExists { .. }));
    let etag = put(&hs[0], "t", b"v0").await.unwrap().e_tag.unwrap();
    let swaps = join_all(hs.iter().map(|h| swap(h, "t", b"x", &etag))).await;
    assert_eq!(swaps.iter().filter(|r| r.is_ok()).count(), 4);
    assert!(
        swap(&hs[1], "t", b"y", &etag).await.is_err(),
        "a stale etag still loses"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn b2like_answers_501_for_if_none_match() {
    let bucket = Bucket::builder().preset(Preset::B2Like).build();
    let a = bucket.handle("a");
    let e = create(&a, "k", b"x").await.expect_err("not implemented");
    assert!(chain_text(&e).contains("501"), "{e}");
    assert!(stored(&bucket, "k").await.is_none());
    put(&a, "k", b"x").await.expect("plain PUT works");
    assert_eq!(bucket.preset(), Preset::B2Like);
}
