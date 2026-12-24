//! M17 c3 M2/S7: a `Standard` `put_large` is bounded to `MAX_PUT_BYTES` on both
//! branches (single request and multipart) before any request (M17 c19: index
//! runs and map packs use the `Multipart` bound), a multipart upload's
//! whole-upload deadline stays within the span the grace floor is built on,
//! and a file whose length differs from `len` is refused before the upload
//! starts.

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_iface::Error;
use lunix_s3::{
    call_span, BackendConfig, LargeBody, UploadBound, MAX_MULTIPART_PARTS, MAX_PUT_BYTES,
};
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
        match f
            .be
            .put_large(
                &key,
                LargeBody::Bytes(big),
                len,
                UploadBound::Standard,
                &|| false,
            )
            .await
        {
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
            UploadBound::Standard,
            &|| false,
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
        match f
            .be
            .put_large(
                &key,
                LargeBody::File(path),
                declared,
                UploadBound::Standard,
                &|| false,
            )
            .await
        {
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
            UploadBound::Standard,
            &|| false,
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

/// Index runs and map packs have no size bound of their own: under
/// `UploadBound::Multipart` a body above `MAX_PUT_BYTES` goes up in parts,
/// also when the threshold is raised past it (no single PUT above the bound).
#[tokio::test(start_paused = true)]
async fn a_body_above_the_standard_bound_goes_multipart_under_the_multipart_bound() {
    let len = MAX_PUT + (8 << 20);
    for (name, cfg) in [
        ("default threshold", BackendConfig::default()),
        ("raised threshold", raised()),
    ] {
        let f = fx(cfg);
        let body: Vec<u8> = (0..len)
            .map(|i| u8::try_from((i / 4093) % 251).expect("fits"))
            .collect();
        let body = Bytes::from(body);
        let n = u64::try_from(len).expect("fits");
        let key = f.key(&segment_rel(5));
        let r =
            f.be.put_large(
                &key,
                LargeBody::Bytes(body.clone()),
                n,
                UploadBound::Multipart,
                &|| false,
            )
            .await;
        assert_eq!(r.expect(name), lunix_s3::Created::Created, "{name}");
        assert_eq!(f.store.calls(OpKind::Put, ""), 0, "{name}: no single PUT");
        assert_eq!(f.store.calls(OpKind::MultipartComplete, ""), 1, "{name}");
        assert_eq!(f.be.head(&key).await.expect("head").size, n, "{name}");
        let got = f.be.get(&key, n).await.expect("get");
        assert!(got.body == body, "{name}: the bytes differ");
    }
}

/// The multipart bound is the part size times the provider's part limit, and
/// a length above it is refused before any request.
#[tokio::test(start_paused = true)]
async fn a_body_above_the_part_limit_is_refused_before_any_request() {
    let cfg = low();
    let max = cfg.part_size * MAX_MULTIPART_PARTS;
    assert_eq!(MAX_MULTIPART_PARTS, 10_000);
    assert_eq!(UploadBound::Multipart.max_len(&cfg), max);
    assert_eq!(UploadBound::Standard.max_len(&cfg), MAX_PUT_BYTES);
    let f = fx(cfg);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("huge.bin");
    let file = std::fs::File::create(&path).expect("create");
    file.set_len(max + 1).expect("sparse file");
    let key = f.key(&segment_rel(6));
    // A client that did start the upload fails here at once, rather than
    // buffering the whole body.
    f.store.script(
        Select::Kind(OpKind::MultipartCreate),
        "",
        Calls::Every,
        Fault::Status(403),
    );
    match f
        .be
        .put_large(
            &key,
            LargeBody::File(path),
            max + 1,
            UploadBound::Multipart,
            &|| false,
        )
        .await
    {
        Err(Error::Invalid { .. }) => {}
        other => panic!("wanted Invalid, got {other:?}"),
    }
    assert_nothing_sent(&f);
}
