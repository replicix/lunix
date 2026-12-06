//! Shared helpers of the integration tests. Each test crate uses a subset.
#![allow(dead_code)] // every test crate compiles this module and uses only part of it

use std::collections::BTreeSet;

use bytes::Bytes;
use futures::TryStreamExt;
use lunix_s3fault::{Bucket, FaultyStore, OpKind, Outcome};
use object_store::path::Path;
use object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, PutResult, UpdateVersion,
};

pub fn path(key: &str) -> Path {
    Path::from(key)
}

pub fn payload(body: &[u8]) -> PutPayload {
    PutPayload::from(Bytes::copy_from_slice(body))
}

pub async fn put(store: &FaultyStore, key: &str, body: &[u8]) -> object_store::Result<PutResult> {
    store.put(&path(key), payload(body)).await
}

pub async fn create(
    store: &FaultyStore,
    key: &str,
    body: &[u8],
) -> object_store::Result<PutResult> {
    let opts = PutOptions {
        mode: PutMode::Create,
        ..PutOptions::default()
    };
    store.put_opts(&path(key), payload(body), opts).await
}

pub async fn swap(
    store: &FaultyStore,
    key: &str,
    body: &[u8],
    etag: &str,
) -> object_store::Result<PutResult> {
    let opts = PutOptions {
        mode: PutMode::Update(UpdateVersion {
            e_tag: Some(etag.to_string()),
            version: None,
        }),
        ..PutOptions::default()
    };
    store.put_opts(&path(key), payload(body), opts).await
}

pub async fn read(store: &FaultyStore, key: &str) -> object_store::Result<Bytes> {
    store.get(&path(key)).await?.bytes().await
}

/// What the bucket really holds, bypassing every fault.
pub async fn stored(bucket: &Bucket, key: &str) -> Option<Bytes> {
    match bucket.inner().get(&path(key)).await {
        Ok(r) => Some(r.bytes().await.expect("read the stored object")),
        Err(object_store::Error::NotFound { .. }) => None,
        Err(e) => panic!("reading {key} from the inner store: {e}"),
    }
}

pub async fn stored_keys(bucket: &Bucket) -> BTreeSet<String> {
    bucket
        .inner()
        .list(None)
        .map_ok(|m| m.location.to_string())
        .try_collect()
        .await
        .expect("list the inner store")
}

/// The text of an error and every error it wraps.
pub fn chain_text(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut next = e.source();
    while let Some(s) = next {
        out.push_str(" | ");
        out.push_str(&s.to_string());
        next = s.source();
    }
    out
}

/// The op log of `bucket` is one total order: `n` is 0..len with no gap,
/// the applied ops carry 0..k with no gap, the mutations replayed by
/// `applied_seq` leave exactly the objects the bucket holds, the counters add
/// up, and (with no clock offsets) start times never go back.
pub async fn assert_total_order(bucket: &Bucket) {
    let ops = bucket.ops();
    for (i, r) in ops.iter().enumerate() {
        assert_eq!(r.n, u64::try_from(i).unwrap(), "op numbers have a gap");
        assert_eq!(r.applied, r.applied_seq.is_some());
        assert!(r.t_start <= r.t_end, "an op ended before it began: {r}");
        if i > 0 {
            assert!(
                ops[i - 1].t_start <= r.t_start,
                "start times went back: {r}"
            );
        }
        if matches!(r.outcome, Outcome::Dropped) {
            assert!(!r.applied);
        }
    }
    let mut applied: Vec<_> = ops.iter().filter(|r| r.applied).collect();
    applied.sort_by_key(|r| r.applied_seq);
    for (i, r) in applied.iter().enumerate() {
        assert_eq!(
            r.applied_seq,
            Some(u64::try_from(i).unwrap()),
            "applied sequence has a gap"
        );
        assert!(r.kind.is_mutation(), "a read applied: {r}");
    }
    let mut present = BTreeSet::new();
    for r in &applied {
        match r.kind {
            OpKind::Delete => {
                present.remove(&r.key);
            }
            _ => {
                present.insert(r.key.clone());
            }
        }
    }
    assert_eq!(
        present,
        stored_keys(bucket).await,
        "replaying the applied ops does not give the bucket"
    );
    let counters = bucket.counters();
    for kind in [
        OpKind::Put,
        OpKind::Get,
        OpKind::GetRange,
        OpKind::Head,
        OpKind::List,
        OpKind::Delete,
        OpKind::Copy,
        OpKind::MultipartCreate,
        OpKind::MultipartPart,
        OpKind::MultipartComplete,
        OpKind::MultipartAbort,
    ] {
        let logged = ops.iter().filter(|r| r.kind == kind).count();
        assert_eq!(
            counters.count(kind),
            u64::try_from(logged).unwrap(),
            "{kind:?}"
        );
    }
}
