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
