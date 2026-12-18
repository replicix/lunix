//! M17 c3 M2/S7: `put_large` is bounded to `MAX_PUT_BYTES` on both branches
//! (single request and multipart) before any request, a multipart upload's
//! whole-upload deadline stays within the span the grace floor is built on,
//! and a file whose length differs from `len` is refused before the upload
//! starts.

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_iface::Error;
use lunix_s3::{call_span, BackendConfig, LargeBody, MAX_PUT_BYTES};
use lunix_s3fault::{Calls, Fault, OpKind, Select};

const MAX_PUT: usize = 32 << 20;

/// A low threshold: a body of the bound goes multipart.
fn low() -> BackendConfig {
    BackendConfig {
        multipart_threshold: 6 << 20,
        part_size: 5 << 20,
        call_cap: Duration::from_secs(3),
        ..BackendConfig::default()
    }
}

/// A raised threshold: only the bound itself can refuse.
fn raised() -> BackendConfig {
    BackendConfig {
        multipart_threshold: 64 << 20,
        call_cap: Duration::from_secs(3),
        ..BackendConfig::default()
    }
}

fn assert_nothing_sent(f: &Fx) {
    assert_eq!(f.be.stats().total_requests(), 0, "no request was built");
    for op in [
        OpKind::Put,
        OpKind::MultipartCreate,
        OpKind::MultipartPart,
        OpKind::MultipartComplete,
    ] {
        assert_eq!(f.store.calls(op, ""), 0, "{op:?} reached the store");
    }
}

#[test]
fn the_bound_is_the_one_the_daemon_builds_its_floor_on() {
    assert_eq!(MAX_PUT_BYTES, 32 << 20);
}

#[tokio::test(start_paused = true)]
async fn put_large_above_the_bound_is_refused_on_both_branches_before_any_request() {
    for (name, cfg) in [("multipart branch", low()), ("single branch", raised())] {
        let f = fx(cfg);
        let big = Bytes::from(vec![0xA5u8; MAX_PUT + 1]);
        let len = u64::try_from(big.len()).expect("fits");
        let key = f.key(&segment_rel(1));
        match f.be.put_large(&key, LargeBody::Bytes(big), len).await {
            Err(Error::Invalid { .. }) => {}
            other => panic!("{name}: wanted Invalid, got {other:?}"),
        }
        assert_nothing_sent(&f);
    }
}

#[tokio::test(start_paused = true)]
async fn a_declared_length_above_the_bound_is_refused_whatever_the_body() {
    let f = fx(low());
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("big.bin");
    let file = std::fs::File::create(&path).expect("create");
    file.set_len(u64::try_from(MAX_PUT + 1).expect("fits"))
        .expect("sparse file");
    let key = f.key(&segment_rel(2));
    match f
        .be
        .put_large(
            &key,
            LargeBody::File(path),
            u64::try_from(MAX_PUT + 1).expect("fits"),
        )
        .await
    {
        Err(Error::Invalid { .. }) => {}
        other => panic!("wanted Invalid, got {other:?}"),
    }
    assert_nothing_sent(&f);
}

/// S7: the file is longer than the declared (in-bound) length: refused before
/// the upload starts, on either branch.
#[tokio::test(start_paused = true)]
async fn a_file_longer_than_its_declared_length_is_refused_before_any_request() {
    for (name, cfg) in [("multipart branch", low()), ("single branch", raised())] {
        let f = fx(cfg);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.bin");
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(u64::try_from(MAX_PUT + 1).expect("fits"))
            .expect("sparse file");
        let key = f.key(&segment_rel(3));
        let declared = u64::try_from(MAX_PUT).expect("fits");
        match f.be.put_large(&key, LargeBody::File(path), declared).await {
            Err(Error::Invalid { .. }) => {}
            other => panic!("{name}: wanted Invalid, got {other:?}"),
        }
        assert_nothing_sent(&f);
    }
}

/// M2: a multipart upload of the bound whose complete never answers is
/// abandoned within `call_span(cfg, MAX_PUT_BYTES)`, the span the grace floor
/// is built on, so no late complete can land after a DELETE's grace.
#[tokio::test(start_paused = true)]
async fn a_multipart_upload_of_the_bound_is_over_within_the_span_of_the_floor() {
    let cfg = low();
    let f = fx(cfg.clone());
    let key = f.key(&segment_rel(4));
    f.store.script(
        Select::Kind(OpKind::MultipartComplete),
        "",
        Calls::Every,
        Fault::Hold,
    );
    let body = Bytes::from(vec![7u8; MAX_PUT]);
    let t0 = tokio::time::Instant::now();
    let r =
        f.be.put_large(
            &key,
            LargeBody::Bytes(body),
            u64::try_from(MAX_PUT).expect("fits"),
        )
        .await;
    let took = t0.elapsed();
    assert!(r.is_err(), "the complete never answered: {r:?}");
    assert!(
        f.store.calls(OpKind::MultipartComplete, "") >= 1,
        "state exists: the upload reached its complete"
    );
    let span = call_span(&cfg, MAX_PUT_BYTES);
    assert!(
        took <= span + Duration::from_millis(10),
        "the upload lived {took:?}, longer than the floor's span {span:?}"
    );
}
