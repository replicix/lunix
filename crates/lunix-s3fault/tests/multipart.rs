//! Multipart uploads with the same fault vocabulary.

mod common;

use common::*;
use lunix_s3fault::{Bucket, Calls, CompleteMode, Fault, OpKind, Preset};
use object_store::{Extensions, MultipartUpload, ObjectStore, PutMultipartOptions};

async fn upload(
    h: &lunix_s3fault::FaultyStore,
    key: &str,
    mode: CompleteMode,
    parts: &[&[u8]],
) -> object_store::Result<object_store::PutResult> {
    let mut up = h.begin_multipart(&path(key), mode).await?;
    for p in parts {
        up.put_part(payload(p)).await?;
    }
    up.complete().await
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn create_complete_and_if_none_match() {
    let bucket = Bucket::builder().min_part_size(0).build();
    let a = bucket.handle("a");
    upload(
        &a,
        "big",
        CompleteMode::IfNoneMatch,
        &[b"aaa", b"bbb", b"c"],
    )
    .await
    .unwrap();
    assert_eq!(
        stored(&bucket, "big").await.as_deref(),
        Some(&b"aaabbbc"[..])
    );
    let e = upload(&a, "big", CompleteMode::IfNoneMatch, &[b"zzz"])
        .await
        .expect_err("exists");
    assert!(
        matches!(e, object_store::Error::AlreadyExists { .. }),
        "{e}"
    );
    assert_eq!(
        stored(&bucket, "big").await.as_deref(),
        Some(&b"aaabbbc"[..]),
        "not overwritten"
    );
    upload(&a, "big", CompleteMode::Overwrite, &[b"new"])
        .await
        .unwrap();
    assert_eq!(stored(&bucket, "big").await.as_deref(), Some(&b"new"[..]));
    let c = a.counters();
    assert_eq!(c.count(OpKind::MultipartCreate), 3);
    assert_eq!(c.count(OpKind::MultipartPart), 5);
    assert_eq!(c.count(OpKind::MultipartComplete), 3);
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn through_the_trait_with_the_mode_in_the_extensions() {
    let bucket = Bucket::builder().min_part_size(0).build();
    let a = bucket.handle("a");
    let mut extensions = Extensions::new();
    extensions.insert(CompleteMode::IfNoneMatch);
    let opts = PutMultipartOptions {
        extensions,
        ..PutMultipartOptions::default()
    };
    let store: &dyn ObjectStore = &*a;
    let mut up = store
        .put_multipart_opts(&path("o"), opts.clone())
        .await
        .unwrap();
    up.put_part(payload(b"x")).await.unwrap();
    up.complete().await.unwrap();
    let mut up = store.put_multipart_opts(&path("o"), opts).await.unwrap();
    up.put_part(payload(b"y")).await.unwrap();
    assert!(
        up.complete().await.is_err(),
        "create-only on an existing key"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn faults_on_each_multipart_request() {
    let bucket = Bucket::builder().min_part_size(0).build();
    let a = bucket.handle("a");
    // The complete lands, the caller times out (the ambiguous conditional Complete).
    a.script(
        OpKind::MultipartComplete,
        "m1",
        Calls::Nth(1),
        Fault::AppliedThenTimeout,
    );
    upload(&a, "m1", CompleteMode::IfNoneMatch, &[b"p"])
        .await
        .expect_err("reply lost");
    assert!(stored(&bucket, "m1").await.is_some());
    // A rejected part: no staging, the upload cannot complete.
    a.script(
        OpKind::MultipartPart,
        "m2",
        Calls::Nth(2),
        Fault::Status(500),
    );
    let mut up = a
        .begin_multipart(&path("m2"), CompleteMode::Overwrite)
        .await
        .unwrap();
    up.put_part(payload(b"1")).await.unwrap();
    up.put_part(payload(b"2")).await.expect_err("500");
    up.complete().await.expect_err("a part is missing");
    assert!(stored(&bucket, "m2").await.is_none());
    // A part that lands then fails is staged: retrying completes with it.
    a.script(
        OpKind::MultipartPart,
        "m3",
        Calls::Nth(1),
        Fault::AppliedThen(503),
    );
    let mut up = a
        .begin_multipart(&path("m3"), CompleteMode::Overwrite)
        .await
        .unwrap();
    up.put_part(payload(b"1"))
        .await
        .expect_err("503 after staging");
    up.complete().await.unwrap();
    assert_eq!(stored(&bucket, "m3").await.as_deref(), Some(&b"1"[..]));
    // Create and abort fail like any request.
    a.script(
        OpKind::MultipartCreate,
        "m4",
        Calls::Nth(1),
        Fault::Status(503),
    );
    assert!(a
        .begin_multipart(&path("m4"), CompleteMode::Overwrite)
        .await
        .is_err());
    let mut up = a
        .begin_multipart(&path("m4"), CompleteMode::Overwrite)
        .await
        .unwrap();
    up.put_part(payload(b"1")).await.unwrap();
    a.script(OpKind::MultipartAbort, "m4", Calls::Nth(1), Fault::Timeout);
    up.abort().await.expect_err("abort times out");
    up.abort().await.unwrap();
    assert!(stored(&bucket, "m4").await.is_none());
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn conditional_complete_follows_the_preset() {
    let b2 = Bucket::builder()
        .preset(Preset::B2Like)
        .min_part_size(0)
        .build();
    let a = b2.handle("a");
    let e = upload(&a, "k", CompleteMode::IfNoneMatch, &[b"x"])
        .await
        .expect_err("501");
    assert!(chain_text(&e).contains("501"), "{e}");
    let none = Bucket::builder()
        .preset(Preset::NoConditional)
        .min_part_size(0)
        .build();
    let a = none.handle("a");
    upload(&a, "k", CompleteMode::IfNoneMatch, &[b"x"])
        .await
        .unwrap();
    upload(&a, "k", CompleteMode::IfNoneMatch, &[b"y"])
        .await
        .expect("ignored");
    assert_eq!(stored(&none, "k").await.as_deref(), Some(&b"y"[..]));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn open_uploads_are_visible_and_limits_apply_at_complete() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    assert!(bucket.open_uploads().is_empty());
    let mut up = a
        .begin_multipart(&path("big"), CompleteMode::Overwrite)
        .await
        .unwrap();
    up.put_part(payload(&[1u8; 1024])).await.unwrap();
    up.put_part(payload(&[2u8; 10])).await.unwrap();
    let open = bucket.open_uploads();
    assert_eq!(
        (
            open.len(),
            &*open[0].handle,
            open[0].key.as_str(),
            open[0].parts
        ),
        (1, "a", "big", 2)
    );
    // 1 KiB is under S3's 5 MiB minimum for a part that is not the last.
    let e = up.complete().await.expect_err("EntityTooSmall");
    assert!(chain_text(&e).contains("EntityTooSmall"), "{e}");
    assert!(stored(&bucket, "big").await.is_none());
    assert_eq!(
        bucket.open_uploads().len(),
        1,
        "a refused complete leaves the upload open"
    );
    up.abort().await.unwrap();
    assert!(bucket.open_uploads().is_empty());
    let e = up.complete().await.expect_err("the upload is gone");
    assert!(chain_text(&e).contains("NoSuchUpload"), "{e}");

    // Big enough parts pass, and the ETag is S3's md5-of-md5s with the part count.
    let mut up = a
        .begin_multipart(&path("ok"), CompleteMode::Overwrite)
        .await
        .unwrap();
    up.put_part(payload(&vec![7u8; 5 * 1024 * 1024]))
        .await
        .unwrap();
    up.put_part(payload(b"tail")).await.unwrap();
    let done = up.complete().await.unwrap();
    assert!(done.e_tag.unwrap().ends_with("-2\""));
    assert!(bucket.open_uploads().is_empty());

    // A crashed daemon leaves its orphan upload visible.
    let b = bucket.handle("b");
    let mut orphan = b
        .begin_multipart(&path("orphan"), CompleteMode::Overwrite)
        .await
        .unwrap();
    orphan.put_part(payload(b"x")).await.unwrap();
    b.kill();
    assert_eq!(bucket.open_uploads().len(), 1);
    assert_total_order(&bucket).await;
}
