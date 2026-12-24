//! `put_large`: one PUT up to `multipart_threshold`, multipart above.
//!
//! Parts of one upload run `part_concurrency` at a time, each admitted through
//! the bulk lane like any other upload. A failed part fails the upload (a part
//! index cannot be re-sent through `object_store`'s `MultipartUpload`); the
//! upload is aborted and, when the failure is transient, started again while
//! the call cap since the call's start has not passed. A running attempt may
//! use the whole deadline (`call_span`); no part and no complete starts at or
//! after it. Names are unique by the epoch rule, so a restarted upload that
//! overwrites its own earlier attempt is harmless.
//!
//! A failed complete may still have landed (a lost answer that `object_store`
//! sends again is answered `NoSuchUpload`): the upload is aborted and the key
//! is looked at. No attempt is started here after such a complete without that
//! look; a conflict (409) that outlasted its retries was refused, not lost.
//!
//! The caller's stop check is polled for the life of the call: when it fires,
//! the call returns at once and the unfinished upload is aborted.

use std::time::Duration;

use bytes::Bytes;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use lunix_iface::{Error, Result};
use object_store::{MultipartUpload, PutMode, PutMultipartOptions, PutPayload};
use replicix_objcas::cas::{classify, CasCode};
use tokio::io::AsyncReadExt;
use tokio::runtime::Handle;
use tokio::time::Instant;

use crate::backend::{AsyncBackend, UploadBound, MAX_PUT_BYTES};
use crate::error::{is_transient, map_store_error, stopped, timed_out, transient};
use crate::exec::Pool;
use crate::types::{Created, Lane, LargeBody, ObjectKey};

/// How often a running upload asks its caller whether to stop.
const STOP_POLL: Duration = Duration::from_millis(250);

async fn fired(stop: &(dyn Fn() -> bool + Sync)) {
    while !stop() {
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// The failure of a part or a complete. A 404 there is the upload, removed on
/// the server, not the object or the bucket: another upload may succeed.
fn upload_error(key: &str, e: &object_store::Error) -> Error {
    match map_store_error("put_large", key, e) {
        Error::NotFound { .. } => transient("put_large", key, "the upload is gone"),
        e => e,
    }
}

/// Aborts an unfinished upload when dropped, so a cancelled `put_large` does
/// not leave an open multipart upload behind. The abort of a dropped guard is
/// a detached best-effort task (a destructor cannot await); its failure is
/// logged and a lifecycle rule has the final word on orphans.
struct AbortGuard {
    upload: Option<Box<dyn MultipartUpload>>,
    handle: Handle,
    key: String,
    /// Longest an abort may take (`backoff_max`): cleanup must not hang a call.
    abort_limit: Duration,
}

impl AbortGuard {
    fn up(&mut self) -> Result<&mut dyn MultipartUpload> {
        match self.upload.as_deref_mut() {
            Some(u) => Ok(u),
            None => Err(Error::Closed),
        }
    }

    async fn abort_now(&mut self) {
        if let Some(mut u) = self.upload.take() {
            if !matches!(
                tokio::time::timeout(self.abort_limit, u.abort()).await,
                Ok(Ok(()))
            ) {
                tracing::warn!(key = %self.key, "abort of a multipart upload failed or timed out");
            }
        }
    }

    fn finished(&mut self) {
        self.upload = None;
    }
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        if let Some(mut u) = self.upload.take() {
            let key = std::mem::take(&mut self.key);
            let limit = self.abort_limit;
            self.handle.spawn(async move {
                if !matches!(tokio::time::timeout(limit, u.abort()).await, Ok(Ok(()))) {
                    tracing::warn!(%key, "abort of a dropped multipart upload failed");
                }
            });
        }
    }
}

enum CompleteErr {
    /// 412: the key exists.
    Lost,
    /// 409 after every retry.
    Busy,
    /// No answer within the call's time.
    TimedOut,
    Store(object_store::Error),
}

/// A failed attempt.
enum Failed {
    /// Another attempt may start here, when the failure is transient.
    Restart(Error),
    /// The outcome of a complete is unknown and the look at the key failed:
    /// only the caller, after its own look, may send again.
    Return(Error),
}

impl From<Error> for Failed {
    fn from(e: Error) -> Self {
        Failed::Restart(e)
    }
}

enum Source {
    Bytes(Bytes),
    File(tokio::fs::File),
}

impl Source {
    async fn open(body: &LargeBody, len: u64) -> Result<Self> {
        match body {
            LargeBody::Bytes(b) => {
                if u64::try_from(b.len()).ok() != Some(len) {
                    return Err(Error::Invalid {
                        why: "body length differs from len",
                    });
                }
                Ok(Source::Bytes(b.clone()))
            }
            LargeBody::File(p) => {
                let f = tokio::fs::File::open(p).await?;
                if f.metadata().await?.len() != len {
                    return Err(Error::Invalid {
                        why: "file length differs from len",
                    });
                }
                Ok(Source::File(f))
            }
        }
    }

    /// The next `n` bytes at `offset` (files are read in order).
    async fn take(&mut self, offset: u64, n: u64) -> Result<Bytes> {
        let n_usize = usize::try_from(n).map_err(|_| Error::Invalid {
            why: "part does not fit memory",
        })?;
        match self {
            Source::Bytes(b) => {
                let start = usize::try_from(offset).map_err(|_| Error::Invalid {
                    why: "offset does not fit memory",
                })?;
                let end = start.checked_add(n_usize).ok_or(Error::Invalid {
                    why: "part end overflows",
                })?;
                b.get(start..end)
                    .map(|_| b.slice(start..end))
                    .ok_or(Error::Invalid {
                        why: "part outside the body",
                    })
            }
            Source::File(f) => {
                let mut buf = vec![0u8; n_usize];
                f.read_exact(&mut buf).await?;
                Ok(Bytes::from(buf))
            }
        }
    }
}

impl AsyncBackend {
    pub(crate) async fn put_large_impl(
        &self,
        key: &ObjectKey,
        body: LargeBody,
        len: u64,
        bound: UploadBound,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Created> {
        let cfg = &self.core.cfg;
        // Both branches: the grace of an object assumes its upload does not
        // outlive `call_span(cfg, len)` (the whole-upload deadline below), and
        // the floor for everything `Standard` assumes `len <= MAX_PUT_BYTES`.
        // Under `Multipart` the bound also keeps `send_parts` within the
        // provider's part limit: ceil(len / part_size) <= MAX_MULTIPART_PARTS.
        if len > bound.max_len(cfg) {
            return Err(Error::Invalid {
                why: "body above the largest upload of this client",
            });
        }
        if stop() {
            return Err(stopped());
        }
        // Dropping the upload drops its `AbortGuard`, which aborts it.
        tokio::select! {
            biased;
            sent = self.send_object(key, body, len) => sent,
            () = fired(stop) => Err(stopped()),
        }
    }

    async fn send_object(&self, key: &ObjectKey, body: LargeBody, len: u64) -> Result<Created> {
        let cfg = &self.core.cfg;
        // A single PUT never exceeds MAX_PUT_BYTES, whatever the threshold.
        if len <= cfg.multipart_threshold.min(MAX_PUT_BYTES) {
            let mut src = Source::open(&body, len).await?;
            let bytes = src.take(0, len).await?;
            return self.put_create(key, bytes, Lane::Bulk).await;
        }
        let deadline = self.core.deadline(len);
        // Later than this no new attempt starts: the caller looks at the
        // bucket and decides whether to send again.
        let last_start = Instant::now() + cfg.call_cap;
        let mut backoff = cfg.backoff_base;
        loop {
            match self.upload_once(key, &body, len, deadline).await {
                Ok(c) => return Ok(c),
                Err(Failed::Restart(e)) if is_transient(&e) => {
                    if (Instant::now() + backoff) >= last_start {
                        return Err(e);
                    }
                    self.core.stats.add(&self.core.stats.retries, 1);
                    tokio::time::sleep(self.core.jittered(backoff)).await;
                    backoff = backoff.saturating_mul(2).min(cfg.backoff_max);
                }
                Err(Failed::Restart(e) | Failed::Return(e)) => return Err(e),
            }
        }
    }

    async fn upload_once(
        &self,
        key: &ObjectKey,
        body: &LargeBody,
        len: u64,
        deadline: Instant,
    ) -> std::result::Result<Created, Failed> {
        let core = &self.core;
        let cfg = &core.cfg;
        let mut opts = PutMultipartOptions::default();
        if let (true, Some(hook)) = (cfg.conditional_complete, &cfg.multipart_hook) {
            hook(&mut opts);
        }
        // The body is checked against `len` before any request is built.
        let mut src = Source::open(body, len).await?;
        let path = key.path();
        let store = core.store(Pool::Bulk);
        let upload = tokio::time::timeout_at(
            deadline.min(Instant::now() + cfg.request_timeout),
            store.put_multipart_opts(&path, opts),
        )
        .await
        .map_err(|_| timed_out("put_large", key.full()))?
        .map_err(|e| map_store_error("put_large", key.full(), &e))?;
        let mut guard = AbortGuard {
            upload: Some(upload),
            handle: core.handle.clone(),
            key: key.full().to_string(),
            abort_limit: cfg.backoff_max,
        };
        if let Err(e) = self
            .send_parts(&mut guard, &mut src, key, len, deadline)
            .await
        {
            guard.abort_now().await;
            return Err(e.into());
        }
        let failed = match self.complete_with_retries(&mut guard, deadline).await {
            Ok(()) => {
                guard.finished();
                return Ok(Created::Created);
            }
            Err(failed) => failed,
        };
        guard.abort_now().await;
        let error = match failed {
            CompleteErr::Busy => {
                return Err(Failed::Restart(transient(
                    "put_large",
                    key.full(),
                    "conditional complete conflict outlasted its retries",
                )))
            }
            CompleteErr::Lost => transient("put_large", key.full(), "create raced with a delete"),
            CompleteErr::TimedOut => timed_out("put_large", key.full()),
            CompleteErr::Store(e) => upload_error(key.full(), &e),
        };
        match self.head(key).await {
            Ok(info) => Ok(Created::Exists { size: info.size }),
            Err(Error::NotFound { .. }) => Err(Failed::Restart(error)),
            Err(e) => Err(Failed::Return(e)),
        }
    }

    /// `complete()`, repeated while the provider answers 409 (a conditional
    /// complete racing another write of the key).
    async fn complete_with_retries(
        &self,
        guard: &mut AbortGuard,
        deadline: Instant,
    ) -> std::result::Result<(), CompleteErr> {
        let cfg = &self.core.cfg;
        let mut backoff = std::time::Duration::from_millis(50);
        let mut tries = 0u32;
        loop {
            let up = guard.up().map_err(|_| {
                CompleteErr::Store(object_store::Error::Generic {
                    store: "S3",
                    source: "upload already closed".into(),
                })
            })?;
            let limit = cfg
                .request_timeout
                .min(deadline.saturating_duration_since(Instant::now()));
            // A zero limit would still poll, and so send, the request once.
            if limit.is_zero() {
                return Err(CompleteErr::TimedOut);
            }
            let err = match tokio::time::timeout(limit, up.complete()).await {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(e)) => e,
                Err(_) => return Err(CompleteErr::TimedOut),
            };
            match classify(&err, &PutMode::Create) {
                Some(CasCode::Lost) => return Err(CompleteErr::Lost),
                Some(CasCode::Busy) if tries < cfg.busy_retries => {
                    tries += 1;
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(1));
                }
                Some(CasCode::Busy) => return Err(CompleteErr::Busy),
                Some(CasCode::Missing) | None => return Err(CompleteErr::Store(err)),
            }
        }
    }

    async fn send_parts(
        &self,
        guard: &mut AbortGuard,
        src: &mut Source,
        key: &ObjectKey,
        len: u64,
        deadline: Instant,
    ) -> Result<()> {
        let core = &self.core;
        let cfg = &core.cfg;
        let mut inflight = FuturesUnordered::new();
        let mut offset = 0u64;
        while offset < len {
            while inflight.len() >= cfg.part_concurrency {
                match inflight.next().await {
                    Some(r) => r?,
                    None => break,
                }
            }
            let n = cfg.part_size.min(len - offset);
            let chunk = src.take(offset, n).await?;
            // Parts already in flight only progress while this task polls them,
            // and they hold the window and byte budget this part waits for:
            // keep polling them while waiting for admission.
            let admit = {
                let mut adm = std::pin::pin!(core.admit(Pool::Bulk, n));
                loop {
                    tokio::select! {
                        a = &mut adm => break a,
                        Some(r) = inflight.next(), if !inflight.is_empty() => r?,
                        () = tokio::time::sleep_until(deadline) => {
                            return Err(timed_out("put_large", key.full()));
                        }
                    }
                }
            };
            let part = guard.up()?.put_part(PutPayload::from(chunk));
            let attempt = core.attempt_limit(n);
            let name = key.full();
            inflight.push(async move {
                // The first poll is what sends the part, and it may come long
                // after this future was made.
                let t0 = Instant::now();
                let limit = attempt.min(deadline.saturating_duration_since(t0));
                if limit.is_zero() {
                    return Err(timed_out("put_large", name));
                }
                let res = tokio::time::timeout(limit, part).await;
                let took = t0.elapsed();
                let held = admit.held_back;
                let bound = core.window_bound(Pool::Bulk, held);
                drop(admit);
                match res {
                    Ok(Ok(())) => {
                        core.feed(Pool::Bulk, n, took, bound, held);
                        Ok(())
                    }
                    Ok(Err(e)) => {
                        core.congestion(Pool::Bulk);
                        Err(upload_error(name, &e))
                    }
                    Err(_) => {
                        core.congestion(Pool::Bulk);
                        Err(timed_out("put_large", name))
                    }
                }
            });
            offset += n;
        }
        while let Some(r) = inflight.next().await {
            r?;
        }
        Ok(())
    }
}
