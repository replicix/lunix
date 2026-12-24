//! M17 c20: a long `put_large` ends when its caller says so, and starts no new
//! attempt once the call cap has passed.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_s3::{
    is_stopped, is_transient, AsyncBackend, BackendConfig, Created, LargeBody, ObjectKey,
    UploadBound,
};
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Select};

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

const BIG: u64 = 40 << 20;

fn big_body() -> LargeBody {
    LargeBody::Bytes(Bytes::from(vec![3u8; LEN]))
}

async fn put_big(be: &AsyncBackend, key: &ObjectKey) -> lunix_iface::Result<Created> {
    be.put_large(key, big_body(), BIG, UploadBound::Multipart, &|| false)
        .await
}

/// A complete that landed and was answered badly (a lost answer sent again is
/// a 404 `NoSuchUpload`) is found, not sent again.
#[tokio::test(start_paused = true)]
async fn a_complete_whose_answer_is_lost_is_found() {
    for fault in [
        Fault::AppliedThen(404),
        Fault::AppliedThen(500),
        Fault::AppliedThenTimeout,
    ] {
        let f = fx(cfg());
        let key = f.key(&segment_rel(1));
        f.store.script(
            Select::Kind(OpKind::MultipartComplete),
            "",
            Calls::Every,
            fault,
        );
        let got = put_big(&f.be, &key).await.expect("found");
        assert_eq!(got, Created::Exists { size: BIG }, "{fault:?}");
        assert_eq!(f.store.calls(OpKind::MultipartCreate, key.full()), 1);
        assert_eq!(f.store.calls(OpKind::MultipartComplete, key.full()), 1);
    }
}

/// A 404 of a part or of a complete that did not land is a lost upload, and
/// another one is made; a 404 of the create is final.
#[tokio::test(start_paused = true)]
async fn a_lost_upload_is_started_again() {
    for (op, creates) in [
        (OpKind::MultipartPart, 2),
        (OpKind::MultipartComplete, 2),
        (OpKind::MultipartCreate, 1),
    ] {
        let f = fx(cfg());
        let key = f.key(&segment_rel(1));
        f.store
            .script(Select::Kind(op), "", Calls::First(1), Fault::Status(404));
        let got = put_big(&f.be, &key).await;
        if op == OpKind::MultipartCreate {
            let err = got.expect_err("final");
            assert!(matches!(err, lunix_iface::Error::NotFound { .. }), "{err}");
        } else {
            assert_eq!(got.expect("restarted"), Created::Created, "{op:?}");
        }
        assert_eq!(
            f.store.calls(OpKind::MultipartCreate, key.full()),
            creates,
            "{op:?}"
        );
    }
}

/// After a complete that may have landed, no second upload is made when the
/// look at the key fails.
#[tokio::test(start_paused = true)]
async fn no_blind_restart_after_a_complete() {
    for complete in [
        Fault::AppliedThen(404),
        Fault::AppliedThen(500),
        Fault::AppliedThenTimeout,
    ] {
        let f = fx(cfg());
        let key = f.key(&segment_rel(1));
        f.store.script(
            Select::Kind(OpKind::MultipartComplete),
            "",
            Calls::Every,
            complete,
        );
        f.store.script(
            Select::Kind(OpKind::Head),
            "",
            Calls::Every,
            Fault::Status(500),
        );
        let err = put_big(&f.be, &key).await.expect_err("returned");
        assert!(is_transient(&err), "{complete:?}: {err}");
        assert_eq!(
            f.store.calls(OpKind::MultipartCreate, key.full()),
            1,
            "{complete:?}"
        );
    }
}

/// Parts of 16 MiB and two at a time (both of a 20 MiB body), a deadline of
/// 21 s, and a clock that jumps far past it while the first ones are under way:
/// they end well, and nothing more is started.
async fn jump_past_the_deadline(concurrency: usize, len: u64) -> (usize, usize) {
    let f = fx(BackendConfig {
        part_size: 16 << 20,
        part_concurrency: concurrency,
        call_cap: Duration::from_secs(1),
        ..cfg()
    });
    let key = f.key(&segment_rel(1));
    f.store.script(
        Select::Kind(OpKind::MultipartPart),
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_secs(5))),
    );
    let (be, k) = (f.be.clone(), key.clone());
    let task = tokio::spawn(async move {
        let body = Bytes::from(vec![3u8; usize::try_from(len).expect("fits")]);
        be.put_large(
            &k,
            LargeBody::Bytes(body),
            len,
            UploadBound::Multipart,
            &|| false,
        )
        .await
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let parts = f.store.calls(OpKind::MultipartPart, key.full());
    assert_eq!(parts, concurrency, "started");
    tokio::time::advance(Duration::from_secs(60)).await;
    let err = task.await.expect("joins").expect_err("past the deadline");
    assert!(is_transient(&err), "{err}");
    (
        f.store.calls(OpKind::MultipartPart, key.full()),
        f.store.calls(OpKind::MultipartComplete, key.full()),
    )
}

#[tokio::test(start_paused = true)]
async fn nothing_starts_after_the_deadline() {
    // Every part was under way before the jump: only the complete is left.
    assert_eq!(jump_past_the_deadline(2, 20 << 20).await, (2, 0));
    // A part is left. The admission and the deadline are then both ready, and
    // either may be taken first: many rounds.
    for _ in 0..20 {
        assert_eq!(jump_past_the_deadline(1, 20 << 20).await, (1, 0));
    }
}

/// A store may take long to assemble a large object: the complete's time grows
/// with the length, past `request_timeout`.
#[tokio::test(start_paused = true)]
async fn a_slow_complete_of_a_large_object_is_waited_for() {
    let f = fx(cfg());
    let request = f.be.config().request_timeout;
    let slow = request + Duration::from_secs(5);
    f.store.script(
        Select::Kind(OpKind::MultipartComplete),
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(slow)),
    );
    let key = f.key(&segment_rel(1));
    let got = put_big(&f.be, &key).await.expect("waited for");
    assert_eq!(got, Created::Created);
    assert_eq!(f.store.calls(OpKind::MultipartCreate, key.full()), 1);
}

/// A complete that hangs is cut at the size-based limit of an attempt, and at
/// the deadline when that comes first. The deadline is the call cap plus 40 s.
#[tokio::test(start_paused = true)]
async fn a_hanging_complete_ends_at_the_limit_and_never_past_the_deadline() {
    for (request, cap, ends) in [(5, 30, 45), (30, 3, 43)] {
        let f = fx(BackendConfig {
            request_timeout: Duration::from_secs(request),
            call_cap: Duration::from_secs(cap),
            ..cfg()
        });
        f.store.script(
            Select::Kind(OpKind::MultipartComplete),
            "",
            Calls::Every,
            Fault::Hold,
        );
        let key = f.key(&segment_rel(1));
        let t0 = tokio::time::Instant::now();
        let err = put_big(&f.be, &key).await.expect_err("never completes");
        let took = t0.elapsed();
        let ends = Duration::from_secs(ends);
        assert!(is_transient(&err), "{err}");
        assert!(
            took >= ends && took < ends + Duration::from_millis(100),
            "request_timeout {request} s, call_cap {cap} s: took {took:?}"
        );
        assert_eq!(f.store.calls(OpKind::MultipartCreate, key.full()), 1);
    }
}

/// An upload is completed once at most: after a 409 another one is made.
#[tokio::test(start_paused = true)]
async fn a_conflict_on_the_complete_makes_a_new_upload() {
    let f = fx(cfg());
    f.store.script(
        Select::Kind(OpKind::MultipartComplete),
        "",
        Calls::First(1),
        Fault::Status(409),
    );
    let key = f.key(&segment_rel(1));
    let got = put_big(&f.be, &key).await.expect("the second upload");
    assert_eq!(got, Created::Created);
    assert_eq!(f.store.calls(OpKind::MultipartCreate, key.full()), 2);
    assert_eq!(f.store.calls(OpKind::MultipartComplete, key.full()), 2);
    assert!(f.bucket.open_uploads().is_empty(), "the first was aborted");
}

#[tokio::test(start_paused = true)]
async fn a_lasting_conflict_ends_as_transient_within_the_call_cap() {
    let f = fx(cfg());
    f.store.script(
        Select::Kind(OpKind::MultipartComplete),
        "",
        Calls::Every,
        Fault::Status(409),
    );
    let key = f.key(&segment_rel(1));
    let t0 = tokio::time::Instant::now();
    let err = put_big(&f.be, &key).await.expect_err("always refused");
    let took = t0.elapsed();
    assert!(is_transient(&err), "{err}");
    assert!(took <= f.be.config().call_cap, "took {took:?}");
    let creates = f.store.calls(OpKind::MultipartCreate, key.full());
    assert!(creates > 1, "state exists: it was restarted");
    assert_eq!(
        f.store.calls(OpKind::MultipartComplete, key.full()),
        creates
    );
    assert!(f.bucket.open_uploads().is_empty());
}

/// A stop that arrives while an abort hangs drops that request: the abort is
/// sent again.
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_hanging_abort_sends_the_abort_again() {
    let f = fx(cfg());
    f.store.script(
        Select::Kind(OpKind::MultipartPart),
        "",
        Calls::Every,
        Fault::Status(500),
    );
    f.store.script(
        Select::Kind(OpKind::MultipartAbort),
        "",
        Calls::First(1),
        Fault::Hold,
    );
    let key = f.key(&segment_rel(1));
    let stop = Arc::new(AtomicBool::new(false));
    let (be, k, flag) = (f.be.clone(), key.clone(), stop.clone());
    let task = tokio::spawn(async move {
        be.put_large(&k, big_body(), BIG, UploadBound::Multipart, &|| {
            flag.load(Ordering::SeqCst)
        })
        .await
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(f.store.calls(OpKind::MultipartAbort, key.full()), 1);
    assert_eq!(f.bucket.open_uploads().len(), 1, "state exists: it hangs");
    stop.store(true, Ordering::SeqCst);
    let err = task.await.expect("joins").expect_err("stopped");
    assert!(is_stopped(&err), "{err}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(f.store.calls(OpKind::MultipartAbort, key.full()), 2);
    assert!(
        f.bucket.open_uploads().is_empty(),
        "the upload was left open"
    );
}
