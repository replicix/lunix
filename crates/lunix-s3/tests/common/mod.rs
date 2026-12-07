//! Shared helpers of the integration tests. Each test crate uses a subset.
#![allow(dead_code)] // every test crate compiles this module and uses only part of it

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use lunix_format::ids::{CommitSeq, FamilyId, ObjId, VolumeUuid};
use lunix_format::paths;
use lunix_s3::{AsyncBackend, BackendConfig, ObjectKey};
use lunix_s3fault::{Bucket, FaultyStore};
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use tokio::runtime::Handle;

pub const PREFIX: &str = "test";

pub fn volume() -> VolumeUuid {
    VolumeUuid([7; 16])
}

pub fn family() -> FamilyId {
    FamilyId([9; 16])
}

pub fn commit_rel(n: u64) -> String {
    paths::commit(CommitSeq(n))
}

pub fn segment_rel(counter: u64) -> String {
    paths::segment(ObjId::new(1, counter).expect("a valid object id"))
}

pub struct Fx {
    pub bucket: Arc<Bucket>,
    pub store: Arc<FaultyStore>,
    pub be: AsyncBackend,
}

impl Fx {
    pub fn key(&self, rel: &str) -> ObjectKey {
        self.be.volume_key(rel).expect("a valid key")
    }

    /// Writes an object around the faults.
    pub async fn seed(&self, rel: &str, body: &[u8]) {
        let key = self.key(rel);
        self.bucket
            .inner()
            .put(
                &Path::from(key.full()),
                PutPayload::from(Bytes::copy_from_slice(body)),
            )
            .await
            .expect("seed put");
    }

    pub async fn stored(&self, rel: &str) -> Option<Bytes> {
        let key = self.key(rel);
        match self.bucket.inner().get(&Path::from(key.full())).await {
            Ok(r) => Some(r.bytes().await.expect("seeded body")),
            Err(object_store::Error::NotFound { .. }) => None,
            Err(e) => panic!("stored: {e}"),
        }
    }
}

pub fn fx_with(bucket: Arc<Bucket>, cfg: BackendConfig) -> Fx {
    let store = bucket.handle("daemon");
    let be = AsyncBackend::from_store("test", PREFIX, store.clone(), Handle::current(), cfg)
        .expect("backend")
        .for_volume(&volume());
    Fx { bucket, store, be }
}

pub fn fx(cfg: BackendConfig) -> Fx {
    fx_with(Bucket::new(), cfg)
}

/// A delegating store whose reads and writes a test can bend.
pub struct Tweak {
    pub inner: Arc<dyn ObjectStore>,
    pub on_get: Option<Box<dyn Fn(GetResult) -> GetResult + Send + Sync>>,
    pub before_put: Option<Box<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>>,
}

impl Tweak {
    pub fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            inner,
            on_get: None,
            before_put: None,
        }
    }
}

impl std::fmt::Debug for Tweak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tweak")
    }
}

impl std::fmt::Display for Tweak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tweak")
    }
}

#[async_trait]
impl ObjectStore for Tweak {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        if let Some(d) = &self.before_put {
            d(u64::try_from(payload.content_length()).unwrap_or(u64::MAX)).await;
        }
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        let r = self.inner.get_opts(location, options).await?;
        Ok(match &self.on_get {
            Some(f) => f(r),
            None => r,
        })
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

pub fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i % 251).expect("fits"))
        .collect()
}

pub fn pct(sorted: &[u128], p: usize) -> u128 {
    sorted[(sorted.len() - 1) * p / 100]
}

pub fn range_len(r: &Range<u64>) -> u64 {
    r.end - r.start
}

/// A monotonic clock that follows tokio's (virtual under `start_paused`).
#[derive(Debug)]
pub struct TokioMono(tokio::time::Instant);

impl TokioMono {
    pub fn new() -> Self {
        Self(tokio::time::Instant::now())
    }
}

impl lunix_iface::clock::Clock for TokioMono {
    fn now(&self) -> lunix_format::TimeMs {
        lunix_format::TimeMs(0)
    }

    fn monotonic(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&self, _d: Duration) {
        panic!("TokioMono::sleep: not a clock a thread can sleep on");
    }
}
