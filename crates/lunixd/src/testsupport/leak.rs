//! A store whose listings fail with a provider-style error body (review m16ifix
//! S1): a real S3 error body can echo the access key id, and the client's text
//! must not carry it. The failure is the store's own text; what reaches the
//! daemon's replies, audit and logs is whatever the client lets through.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

/// The switch and the text of the failing listings.
#[derive(Debug)]
pub struct ListLeak {
    on: AtomicBool,
    /// Reads (GET and HEAD) fail the same way.
    gets: AtomicBool,
    /// How many calls the leak failed.
    hits: AtomicU64,
    body: String,
}

impl ListLeak {
    pub(super) fn new(body: &str) -> Arc<Self> {
        Arc::new(Self {
            on: AtomicBool::new(false),
            gets: AtomicBool::new(false),
            hits: AtomicU64::new(0),
            body: body.to_owned(),
        })
    }

    /// Turns the failing listings on or off.
    pub fn set(&self, on: bool) {
        self.on.store(on, Ordering::SeqCst);
    }

    /// Turns the failing reads (GET and HEAD) on or off.
    pub fn set_gets(&self, on: bool) {
        self.gets.store(on, Ordering::SeqCst);
    }

    /// How many calls the leak has failed.
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::SeqCst)
    }

    fn failure(&self) -> Option<object_store::Error> {
        self.fail(&self.on)
    }

    fn get_failure(&self) -> Option<object_store::Error> {
        self.fail(&self.gets)
    }

    fn fail(&self, switch: &AtomicBool) -> Option<object_store::Error> {
        switch
            .load(Ordering::SeqCst)
            .then(|| object_store::Error::Generic {
                store: "S3",
                source: Box::new(std::io::Error::other(format!(
                    "Server returned non-2xx status code: 403 Forbidden: {}",
                    self.body
                ))),
            })
            .inspect(|_| {
                self.hits.fetch_add(1, Ordering::SeqCst);
            })
    }
}

/// The store the leak sits in front of.
pub(super) struct Leaky {
    inner: Arc<dyn ObjectStore>,
    leak: Arc<ListLeak>,
}

impl Leaky {
    pub(super) fn wrap(inner: Arc<dyn ObjectStore>, leak: Arc<ListLeak>) -> Arc<dyn ObjectStore> {
        Arc::new(Self { inner, leak })
    }
}

impl fmt::Debug for Leaky {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Leaky")
    }
}

impl fmt::Display for Leaky {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Leaky")
    }
}

#[async_trait]
impl ObjectStore for Leaky {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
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
        if let Some(e) = self.leak.get_failure() {
            return Err(e);
        }
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        match self.leak.failure() {
            Some(e) => Box::pin(stream::once(async move { Err(e) })),
            None => self.inner.list(prefix),
        }
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        match self.leak.failure() {
            Some(e) => Err(e),
            None => self.inner.list_with_delimiter(prefix).await,
        }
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
