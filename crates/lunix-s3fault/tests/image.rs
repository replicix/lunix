//! Bucket snapshots: kill-loop restarts in process.

mod common;

use common::*;
use lunix_s3fault::{Bucket, CrashPoint};
use object_store::ObjectStoreExt;

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn image_restore_roundtrip() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    let big: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
    put(&a, "seg/0001", &big).await.unwrap();
    put(&a, "authority/tip", b"tip").await.unwrap();
    put(&a, "empty", b"").await.unwrap();
    put(&a, "gone", b"x").await.unwrap();
    a.delete(&path("gone")).await.unwrap();
    // The daemon dies mid-PUT: the image holds what the kill left.
    a.crash_at(CrashPoint::PutAfterApply, 1);
    put(&a, "landed", b"yes")
        .await
        .expect_err("the daemon died");
    assert!(a.is_dead());

    let image = bucket.image().await.unwrap();
    assert_eq!(image.len(), 4);
    let restored = Bucket::from_image(&image).await.unwrap();
    assert_eq!(stored_keys(&restored).await, stored_keys(&bucket).await);
    for key in ["seg/0001", "authority/tip", "empty", "landed"] {
        assert_eq!(
            stored(&restored, key).await,
            stored(&bucket, key).await,
            "{key}"
        );
    }
    assert!(stored(&restored, "gone").await.is_none());
    assert_eq!(
        restored.image().await.unwrap(),
        image,
        "image of the restore is the image"
    );
    assert!(
        restored.ops().is_empty(),
        "a restored bucket starts a fresh op log"
    );

    // The restarted daemon works on the restored bucket; the old bucket is untouched.
    let b = restored.handle("a-again");
    put(&b, "new", b"1").await.unwrap();
    assert!(stored(&restored, "new").await.is_some());
    assert!(stored(&bucket, "new").await.is_none());
    // The restore is not replayable from its own log (it starts from an image);
    // the original bucket's log is.
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn kill_loop_restarts_keep_every_landed_write() {
    let mut bucket = Bucket::new();
    let mut landed = Vec::new();
    for generation in 0..20 {
        let h = bucket.handle(&format!("daemon-{generation}"));
        h.crash_at(CrashPoint::PutAfterApply, 3);
        for i in 0..5 {
            let key = format!("g{generation}/o{i}");
            let r = put(&h, &key, key.as_bytes()).await;
            if i < 2 {
                r.unwrap();
            }
            if stored(&bucket, &key).await.is_some() {
                landed.push(key);
            }
            if h.is_dead() {
                break;
            }
        }
        assert!(h.is_dead());
        bucket = Bucket::from_image(&bucket.image().await.unwrap())
            .await
            .unwrap();
    }
    assert_eq!(landed.len(), 60, "three landed writes per generation");
    for key in landed {
        assert_eq!(stored(&bucket, &key).await.as_deref(), Some(key.as_bytes()));
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restore_keeps_preset() {
    use lunix_s3fault::Preset;
    let bucket = Bucket::builder().preset(Preset::AwsLike).seed(9).build();
    let a = bucket.handle("a");
    let etag = put(&a, "tip", b"v0").await.unwrap().e_tag.unwrap();
    let restored = Bucket::from_image(&bucket.image().await.unwrap())
        .await
        .unwrap();
    assert_eq!(restored.preset(), Preset::AwsLike);
    // ETags are content hashes: the one held from before the restore still works.
    let hs: Vec<_> = (0..3).map(|i| restored.handle(&format!("h{i}"))).collect();
    let results = futures::future::join_all(hs.iter().enumerate().map(|(i, h)| {
        let etag = etag.clone();
        async move { swap(h, "tip", format!("v{i}").as_bytes(), &etag).await }
    }))
    .await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    for loser in results.iter().filter_map(|r| r.as_ref().err()) {
        assert!(
            chain_text(loser).contains("409"),
            "an overlapping swap is still a 409: {loser}"
        );
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn etags_are_content_md5_and_survive_a_restore() {
    let bucket = Bucket::new();
    let a = bucket.handle("a");
    let e1 = put(&a, "k", b"abc").await.unwrap().e_tag.unwrap();
    assert_eq!(e1, "\"900150983cd24fb0d6963f7d28e17f72\"");
    // The ETag a GET and a LIST report is the same.
    use futures::TryStreamExt;
    use object_store::ObjectStore;
    assert_eq!(
        a.get(&path("k")).await.unwrap().meta.e_tag,
        Some(e1.clone())
    );
    let listed: Vec<_> = a.list(None).try_collect().await.unwrap();
    assert_eq!(listed[0].e_tag, Some(e1.clone()));
    // A -> B -> A: S3 lets the stale If-Match succeed, the counter ETags of a naive fake would not.
    put(&a, "k", b"other").await.unwrap();
    put(&a, "k", b"abc").await.unwrap();
    swap(&a, "k", b"next", &e1)
        .await
        .expect("same content, same ETag");
    // A conditional GET is judged on the same ETag.
    let e2 = a.head(&path("k")).await.unwrap().e_tag.unwrap();
    let opts = object_store::GetOptions {
        if_match: Some(e2.clone()),
        ..Default::default()
    };
    a.get_opts(&path("k"), opts)
        .await
        .expect("If-Match with the current ETag");
    let opts = object_store::GetOptions {
        if_none_match: Some(e2.clone()),
        ..Default::default()
    };
    let e = a.get_opts(&path("k"), opts).await.expect_err("304");
    assert!(matches!(e, object_store::Error::NotModified { .. }), "{e}");
    let opts = object_store::GetOptions {
        if_match: Some(e1),
        ..Default::default()
    };
    assert!(matches!(
        a.get_opts(&path("k"), opts).await.expect_err("412"),
        object_store::Error::Precondition { .. }
    ));
    let restored = Bucket::from_image(&bucket.image().await.unwrap())
        .await
        .unwrap();
    let b = restored.handle("b");
    assert_eq!(b.head(&path("k")).await.unwrap().e_tag, Some(e2.clone()));
    swap(&b, "k", b"after", &e2)
        .await
        .expect("the ETag survived the restore");
    assert!(swap(&b, "k", b"again", &e2).await.is_err());
}
