//! M17 c20: a long `put_large` ends when its caller says so, and starts no new
//! attempt once the call cap has passed.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_s3::{is_stopped, is_transient, BackendConfig, LargeBody, UploadBound};
use lunix_s3fault::{Calls, Fault, OpKind, Select};

const LEN: usize = 40 << 20;

fn cfg() -> BackendConfig {
    BackendConfig {
        multipart_threshold: 16 << 20,
        call_cap: Duration::from_secs(3),
        ..BackendConfig::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_a_hanging_upload_at_once_and_aborts_it() {
    for op in [OpKind::MultipartPart, OpKind::MultipartComplete] {
        let f = fx(cfg());
        f.store
            .script(Select::Kind(op), "", Calls::Every, Fault::Hold);
        let key = f.key(&segment_rel(1));
        let stop = Arc::new(AtomicBool::new(false));
        let (be, flag) = (f.be.clone(), stop.clone());
        let task = tokio::spawn(async move {
            let body = Bytes::from(vec![1u8; LEN]);
            let len = u64::try_from(LEN).expect("fits");
            be.put_large(
                &key,
                LargeBody::Bytes(body),
                len,
                UploadBound::Multipart,
                &|| flag.load(Ordering::SeqCst),
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(f.bucket.open_uploads().len(), 1, "{op:?}: state exists");
        let t0 = tokio::time::Instant::now();
        stop.store(true, Ordering::SeqCst);
        let err = task.await.expect("joins").expect_err("stopped");
        assert!(t0.elapsed() <= Duration::from_millis(300), "{op:?}");
        assert!(is_stopped(&err), "{op:?}: {err}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            f.bucket.open_uploads().is_empty(),
            "{op:?}: the upload was left open"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_already_holds_sends_nothing() {
    let f = fx(cfg());
    let key = f.key(&segment_rel(2));
    let body = Bytes::from(vec![1u8; LEN]);
    let len = u64::try_from(LEN).expect("fits");
    let err =
        f.be.put_large(
            &key,
            LargeBody::Bytes(body),
            len,
            UploadBound::Multipart,
            &|| true,
        )
        .await
        .expect_err("stopped");
    assert!(is_stopped(&err), "{err}");
    assert_eq!(f.be.stats().total_requests(), 0);
}

/// The deadline of 40 MiB is the call cap plus 40 s; the restarts of a failing
/// upload end with the call cap.
#[tokio::test(start_paused = true)]
async fn no_new_attempt_starts_once_the_call_cap_has_passed() {
    let f = fx(cfg());
    f.store.script(
        Select::Kind(OpKind::MultipartPart),
        "",
        Calls::Every,
        Fault::Status(500),
    );
    let key = f.key(&segment_rel(3));
    let body = Bytes::from(vec![1u8; LEN]);
    let len = u64::try_from(LEN).expect("fits");
    let t0 = tokio::time::Instant::now();
    let err =
        f.be.put_large(
            &key,
            LargeBody::Bytes(body),
            len,
            UploadBound::Multipart,
            &|| false,
        )
        .await
        .expect_err("every part fails");
    let took = t0.elapsed();
    assert!(is_transient(&err), "{err}");
    assert!(
        f.store.calls(OpKind::MultipartCreate, "") > 1,
        "state exists: it was restarted"
    );
    assert!(took <= f.be.config().call_cap, "took {took:?}");
}
