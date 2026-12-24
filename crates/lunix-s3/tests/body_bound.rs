//! M17 c: a body above the largest single PUT (32 MiB) is refused at the
//! upload entry of every PUT lane before any request is built, even when the
//! config's `multipart_threshold` would let it through.

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_format::ids::CommitSeq;
use lunix_format::paths;
use lunix_iface::Error;
use lunix_s3::{AsyncBackend, BackendConfig, Expect, Lane, LargeBody};
use lunix_s3fault::OpKind;

const MAX_PUT: usize = 32 << 20;

fn fx_raised() -> Fx {
    // A threshold above the bound: only the bound itself can refuse.
    fx(BackendConfig {
        multipart_threshold: 64 << 20,
        call_cap: Duration::from_secs(3),
        ..BackendConfig::default()
    })
}

fn key(be: &AsyncBackend, n: u64) -> lunix_s3::ObjectKey {
    be.volume_key(&paths::commit(CommitSeq(n))).expect("key")
}

fn assert_refused<T: std::fmt::Debug>(r: Result<T, Error>, lane: &str) {
    match r {
        Err(Error::Invalid { .. }) => {}
        other => panic!("{lane}: wanted Invalid, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_body_above_the_bound_is_refused_on_every_lane_before_any_request() {
    let f = fx_raised();
    let big = Bytes::from(vec![0xA5u8; MAX_PUT + 1]);
    assert_refused(
        f.be.put_create(&key(&f.be, 1), big.clone(), Lane::Bulk)
            .await,
        "put_create bulk",
    );
    assert_refused(
        f.be.put_create(&key(&f.be, 2), big.clone(), Lane::Flush)
            .await,
        "put_create flush",
    );
    assert_refused(
        f.be.put_plain(&key(&f.be, 3), big.clone(), Lane::Bulk)
            .await,
        "put_plain bulk",
    );
    assert_refused(
        f.be.put_plain(&key(&f.be, 4), big.clone(), Lane::Flush)
            .await,
        "put_plain flush",
    );
    assert_refused(
        f.be.put_cas(&key(&f.be, 5), big.clone(), Expect::Absent)
            .await,
        "put_cas",
    );
    assert_refused(
        f.be.put_large(
            &key(&f.be, 6),
            LargeBody::Bytes(big.clone()),
            u64::try_from(big.len()).expect("fits"),
            lunix_s3::UploadBound::Standard,
            &|| false,
        )
        .await,
        "put_large below the raised threshold",
    );
    assert_eq!(
        f.be.stats().total_requests(),
        0,
        "no request was built for a refused body"
    );
    assert_eq!(
        f.store.calls(OpKind::Put, ""),
        0,
        "nothing reached the store"
    );
}

#[tokio::test(start_paused = true)]
async fn a_body_at_the_bound_is_accepted() {
    let f = fx_raised();
    let at = Bytes::from(vec![0x5Au8; MAX_PUT]);
    f.be.put_create(&key(&f.be, 1), at.clone(), Lane::Bulk)
        .await
        .expect("a body of exactly the bound");
    assert!(f.be.stats().total_requests() > 0, "the request was sent");
    f.be.put_plain(&key(&f.be, 2), at, Lane::Flush)
        .await
        .expect("a plain PUT of exactly the bound");
}
