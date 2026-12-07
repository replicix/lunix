//! `Instrumented`: an `ObjectStore` wrapper that counts every request that
//! leaves the crate, per lane and kind, with its status class and its
//! latency. It sits below `objcas` helpers (read-backs, 409 retries), so the
//! counts are the requests the bucket really saw (internal HTTP retries of
//! the S3 client excepted).

use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMode, PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
};
use tokio::time::Instant;

use crate::error::status_of;
use crate::stats::{LaneKind, ReqKind, StatsCore};

pub(crate) struct Instrumented {
    inner: Arc<dyn ObjectStore>,
    lane: LaneKind,
    stats: Arc<StatsCore>,
}

impl Instrumented {
    pub(crate) fn wrap(
        inner: Arc<dyn ObjectStore>,
        lane: LaneKind,
        stats: Arc<StatsCore>,
    ) -> Arc<dyn ObjectStore> {
        Arc::new(Self { inner, lane, stats })
    }
}

impl fmt::Debug for Instrumented {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Instrumented({})", self.lane.name())
    }
}

impl fmt::Display for Instrumented {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Instrumented({})", self.lane.name())
    }
}

/// Keeps `in_flight` right when a request future is dropped.
struct InFlight<'a>(&'a StatsCore);

impl<'a> InFlight<'a> {
    fn enter(stats: &'a StatsCore) -> Self {
        stats.in_flight.fetch_add(1, Ordering::Relaxed);
        Self(stats)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Instrumented {
    fn note_error(&self, err: &object_store::Error, mode: Option<&PutMode>) {
        use replicix_objcas::cas::{classify, CasCode};
        if let Some(mode) = mode {
            match classify(err, mode) {
                Some(CasCode::Busy) => return self.stats.add(&self.stats.s409, 1),
                Some(CasCode::Lost) => return self.stats.add(&self.stats.s412, 1),
                Some(CasCode::Missing) | None => {}
            }
        }
        match status_of(err) {
            Some(409) => self.stats.add(&self.stats.s409, 1),
            Some(412) => self.stats.add(&self.stats.s412, 1),
            Some(s) if (500..600).contains(&s) => self.stats.add(&self.stats.s5xx, 1),
            _ => {}
        }
    }

    fn finish<T>(
        &self,
        r: object_store::Result<T>,
        started: Instant,
        mode: Option<&PutMode>,
    ) -> object_store::Result<T> {
        match &r {
            Ok(_) => self.stats.success(self.lane, started.elapsed()),
            Err(e) => self.note_error(e, mode),
        }
        r
    }
}

#[async_trait]
impl ObjectStore for Instrumented {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        let _g = InFlight::enter(&self.stats);
        self.stats.request(self.lane, ReqKind::Put);
        self.stats.add(
            &self.stats.bytes_up,
            u64::try_from(payload.content_length()).unwrap_or(u64::MAX),
        );
        let mode = opts.mode.clone();
        let started = Instant::now();
        let r = self.inner.put_opts(location, payload, opts).await;
        self.finish(r, started, Some(&mode))
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        let _g = InFlight::enter(&self.stats);
        self.stats.request(self.lane, ReqKind::MpCreate);
        let started = Instant::now();
        let r = self.inner.put_multipart_opts(location, opts).await;
        let up = self.finish(r, started, None)?;
        Ok(Box::new(CountedUpload {
            inner: up,
            lane: self.lane,
            stats: self.stats.clone(),
        }))
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        let _g = InFlight::enter(&self.stats);
        let kind = if options.head {
            ReqKind::Head
        } else if options.range.is_some() {
            ReqKind::GetRange
        } else {
            ReqKind::Get
        };
        self.stats.request(self.lane, kind);
        let head = options.head;
        let started = Instant::now();
        let r = self.inner.get_opts(location, options).await;
        if let Ok(res) = &r {
            if !head {
                let n = res.range.end.saturating_sub(res.range.start);
                self.stats.add(&self.stats.bytes_down, n);
            }
        }
        self.finish(r, started, None)
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let stats = self.stats.clone();
        let lane = self.lane;
        self.inner
            .delete_stream(locations)
            .inspect(move |_| stats.request(lane, ReqKind::Delete))
            .boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.stats.request(self.lane, ReqKind::List);
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.stats.request(self.lane, ReqKind::List);
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.stats.request(self.lane, ReqKind::List);
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        let _g = InFlight::enter(&self.stats);
        self.stats.request(self.lane, ReqKind::Copy);
        let started = Instant::now();
        let r = self.inner.copy_opts(from, to, options).await;
        self.finish(r, started, None)
    }
}

#[derive(Debug)]
struct CountedUpload {
    inner: Box<dyn MultipartUpload>,
    lane: LaneKind,
    stats: Arc<StatsCore>,
}

#[async_trait]
impl MultipartUpload for CountedUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        self.stats.request(self.lane, ReqKind::MpPart);
        self.stats.add(
            &self.stats.bytes_up,
            u64::try_from(data.content_length()).unwrap_or(u64::MAX),
        );
        self.inner.put_part(data)
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        self.stats.request(self.lane, ReqKind::MpComplete);
        let r = self.inner.complete().await;
        if let Err(e) = &r {
            if matches!(e, object_store::Error::AlreadyExists { .. }) {
                self.stats.add(&self.stats.s412, 1);
            } else if let Some(s) = status_of(e) {
                if (500..600).contains(&s) {
                    self.stats.add(&self.stats.s5xx, 1);
                }
            }
        }
        r
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        self.stats.request(self.lane, ReqKind::MpAbort);
        self.inner.abort().await
    }
}
