//! The request and byte budget of one doctor run, and the `ObjectStore`
//! wrapper that counts against it. A request over the budget is refused
//! before it is sent, so a run can never spend more than it was given.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
};

/// What a run may spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// Requests, the cleanup's included.
    pub requests: u64,
    /// Bytes transferred in both directions.
    pub bytes: u64,
}

/// Counts requests and bytes against a [`Budget`].
#[derive(Debug)]
pub(crate) struct Meter {
    budget: Budget,
    /// Requests held back for the cleanup until it begins.
    reserve: AtomicU64,
    requests: AtomicU64,
    up: AtomicU64,
    down: AtomicU64,
    refused: AtomicBool,
}

fn budget_error() -> object_store::Error {
    object_store::Error::Generic {
        store: "doctor",
        source: "the request or byte budget of this run is spent".into(),
    }
}

impl Meter {
    pub(crate) fn new(budget: Budget, reserve: u64) -> Arc<Self> {
        Arc::new(Self {
            budget,
            reserve: AtomicU64::new(reserve),
            requests: AtomicU64::new(0),
            up: AtomicU64::new(0),
            down: AtomicU64::new(0),
            refused: AtomicBool::new(false),
        })
    }

    /// The cleanup may use the requests that were held back.
    pub(crate) fn begin_cleanup(&self) {
        self.reserve.store(0, Ordering::SeqCst);
    }

    pub(crate) fn requests(&self) -> u64 {
        self.requests.load(Ordering::SeqCst)
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.up
            .load(Ordering::SeqCst)
            .saturating_add(self.down.load(Ordering::SeqCst))
    }

    /// A request was refused: the run's answer is incomplete.
    pub(crate) fn refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }

    /// Whether `requests` more requests and `bytes` more bytes fit now (what a
    /// phase asks before it starts a block it cannot take back).
    pub(crate) fn has_room(&self, requests: u64, bytes: u64) -> bool {
        let reserve = self.reserve.load(Ordering::SeqCst);
        let r = self
            .requests()
            .saturating_add(requests)
            .saturating_add(reserve);
        r <= self.budget.requests && self.bytes().saturating_add(bytes) <= self.budget.bytes
    }

    /// Takes one request and `up` bytes of upload, or refuses.
    pub(crate) fn admit(&self, up: u64) -> object_store::Result<()> {
        let n = self
            .requests
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let reserve = self.reserve.load(Ordering::SeqCst);
        let bytes = self.bytes().saturating_add(up);
        if n.saturating_add(reserve) > self.budget.requests || bytes > self.budget.bytes {
            self.requests.fetch_sub(1, Ordering::SeqCst);
            self.refused.store(true, Ordering::SeqCst);
            return Err(budget_error());
        }
        self.up.fetch_add(up, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn add_down(&self, bytes: u64) {
        self.down.fetch_add(bytes, Ordering::SeqCst);
    }

    /// Requests and bytes a hand-signed call made outside the store.
    pub(crate) fn add_raw(&self, requests: u64, up: u64) {
        self.requests.fetch_add(requests, Ordering::SeqCst);
        self.up.fetch_add(up, Ordering::SeqCst);
    }
}

fn len_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// A store whose every request is admitted by a [`Meter`].
pub(crate) struct Metered {
    inner: Arc<dyn ObjectStore>,
    meter: Arc<Meter>,
}

impl Metered {
    pub(crate) fn wrap(inner: Arc<dyn ObjectStore>, meter: Arc<Meter>) -> Arc<dyn ObjectStore> {
        Arc::new(Self { inner, meter })
    }

    fn refuse_stream(
        err: object_store::Error,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        futures::stream::once(async move { Err(err) }).boxed()
    }
}

impl fmt::Debug for Metered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Metered")
    }
}

impl fmt::Display for Metered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Metered")
    }
}

#[async_trait]
impl ObjectStore for Metered {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.meter.admit(len_u64(payload.content_length()))?;
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.meter.admit(0)?;
        let inner = self.inner.put_multipart_opts(location, opts).await?;
        Ok(Box::new(MeteredUpload {
            inner,
            meter: self.meter.clone(),
        }))
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.meter.admit(0)?;
        let head = options.head;
        let r = self.inner.get_opts(location, options).await?;
        if !head {
            self.meter
                .add_down(r.range.end.saturating_sub(r.range.start));
        }
        Ok(r)
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let meter = self.meter.clone();
        let admitted = locations
            .map(move |p| {
                let p = p?;
                meter.admit(0)?;
                Ok(p)
            })
            .boxed();
        self.inner.delete_stream(admitted)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        match self.meter.admit(0) {
            Ok(()) => self.inner.list(prefix),
            Err(e) => Self::refuse_stream(e),
        }
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        match self.meter.admit(0) {
            Ok(()) => self.inner.list_with_offset(prefix, offset),
            Err(e) => Self::refuse_stream(e),
        }
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.meter.admit(0)?;
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.meter.admit(0)?;
        self.inner.copy_opts(from, to, options).await
    }
}

#[derive(Debug)]
struct MeteredUpload {
    inner: Box<dyn MultipartUpload>,
    meter: Arc<Meter>,
}

#[async_trait]
impl MultipartUpload for MeteredUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        match self.meter.admit(len_u64(data.content_length())) {
            Ok(()) => self.inner.put_part(data),
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        self.meter.admit(0)?;
        self.inner.complete().await
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        // Never refused: an open upload must be closed even when the budget is spent.
        self.meter.add_raw(1, 0);
        self.inner.abort().await
    }
}
