//! `AsyncBackend` (the async API) and `Backend` (its blocking façade).

use std::future::Future;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use lunix_format::ids::{FamilyId, VolumeUuid};
use lunix_iface::gc::{DeleteFence, RemoteKey};
use lunix_iface::{Error, Result};
use object_store::aws::{AmazonS3, AwsCredential};
use object_store::path::Path;
use object_store::{
    ClientOptions, CredentialProvider, ObjectStore, ObjectStoreExt, PutMode, PutOptions,
    PutPayload, StaticCredentialProvider,
};
use replicix_objcas::cas::{put_conditional_with, CasPut, Verify};
use tokio::runtime::Handle;

use crate::config::BackendConfig;
use crate::error::{io_failure, transient};
use crate::exec::{boxed_all, boxed_range, fetch_all, Call, Core, Fail, LaneStores, Pool, RunErr};
use crate::skew::{ServerTimeError, TimeProbe};
use crate::spec::{BackendSpec, S3Credentials};
use crate::stats::BackendStats;
use crate::types::{
    CasOutcome, Created, DeleteOutcome, Expect, Got, Lane, LargeBody, ListEntry, ListPage,
    ObjectInfo, ObjectKey, ReadClass, Scope, Version,
};

/// Creations of an object that exists in HEAD but vanishes before the HEAD
/// answers (a delete in between) are retried this often.
const CREATE_RACE_TRIES: u32 = 3;

/// The bound of [`UploadBound::Standard`]: the largest object a single PUT
/// sends on either lane (`put_create`, `put_overwrite`, ...), and the largest
/// `put_large` of everything that is not an index run or a map pack (segments,
/// commits, evidence), whatever `multipart_threshold` a config sets. The
/// daemon's remote grace floor is built on the deadline span of an upload of
/// this size (`lunix_s3::call_span(cfg, MAX_PUT_BYTES)`; the daemon uses this
/// very constant). A larger upload exists only under [`UploadBound::Multipart`],
/// and the collector then waits, per object, the span of that object's size.
/// Checked before any request is built.
pub const MAX_PUT_BYTES: u64 = 32 << 20;

/// S3's limit on the parts of one multipart upload.
pub const MAX_MULTIPART_PARTS: u64 = 10_000;

/// Which size bound one `put_large` call has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UploadBound {
    /// At most [`MAX_PUT_BYTES`].
    Standard,
    /// At most what multipart can carry, `part_size x` [`MAX_MULTIPART_PARTS`]:
    /// for index runs and map packs, which have no size bound of their own.
    /// Whoever deletes such an object must wait `call_span(cfg, size)` for the
    /// size of that object (plus the clock allowance), not for this bound.
    Multipart,
}

impl UploadBound {
    /// The largest `len` a `put_large` of this bound accepts under `cfg`.
    #[must_use]
    pub fn max_len(self, cfg: &BackendConfig) -> u64 {
        match self {
            Self::Standard => MAX_PUT_BYTES,
            // Saturates only for a part size no upload could use: every `u64`
            // length then fits in the part limit.
            Self::Multipart => cfg.part_size.saturating_mul(MAX_MULTIPART_PARTS),
        }
    }
}

/// Largest whole-object GET that may be hedged.
const HEDGE_GET_MAX: u64 = 1 << 20;

/// The S3 client of one backend, async. Cheap to clone; clones share the
/// lanes, windows and counters.
#[derive(Clone, Debug)]
pub struct AsyncBackend {
    pub(crate) core: Arc<Core>,
    pub(crate) scope: Arc<Scope>,
    /// What the clock probe signs with: the spec and the credential provider
    /// this backend opened with (`None` for a backend over a given store).
    pub(crate) probe: Option<Arc<TimeProbe>>,
}

fn pool_of(lane: Lane) -> Pool {
    match lane {
        Lane::Flush => Pool::Flush,
        Lane::Bulk => Pool::Bulk,
    }
}

fn len_u64(b: &Bytes) -> u64 {
    u64::try_from(b.len()).unwrap_or(u64::MAX)
}

impl AsyncBackend {
    /// Opens `spec` with real S3 clients: one `object_store` client per lane. `creds` of `None` leaves the credentials to
    /// the AWS chain.
    pub async fn open(
        id: &str,
        spec: &BackendSpec,
        creds: Option<S3Credentials>,
        runtime: Handle,
        cfg: BackendConfig,
    ) -> Result<Self> {
        let provider = creds.map(|c| {
            let provider: Arc<dyn CredentialProvider<Credential = AwsCredential>> =
                Arc::new(StaticCredentialProvider::new(AwsCredential {
                    key_id: c.access_key_id,
                    secret_key: c.secret_access_key,
                    token: c.session_token,
                }));
            provider
        });
        Self::open_with(id, spec, provider, runtime, cfg).await
    }

    /// As [`Self::open`] with the credentials from `provider` (asked again
    /// whenever what it gave expires); `None` leaves them to the AWS chain.
    /// The provider in force, supplied or the chain's, signs the clock probe
    /// ([`Self::server_time_ms`]) too.
    pub async fn open_with(
        id: &str,
        spec: &BackendSpec,
        provider: Option<Arc<dyn CredentialProvider<Credential = AwsCredential>>>,
        runtime: Handle,
        cfg: BackendConfig,
    ) -> Result<Self> {
        cfg.validate()?;
        let supplied = provider.map(|p| (p, "supplied".to_string()));
        let (builder, _resolution) =
            replicix_objcas::amazon_s3_builder_resolved_with(&spec.bucket, supplied)
                .await
                .map_err(|e| match e {
                    replicix_objcas::Error::AwsCredentials(_) => Error::Refused {
                        why: "no usable S3 credentials",
                    },
                    _ => io_failure(
                        "open",
                        &spec.bucket,
                        None,
                        None,
                        "client setup failed",
                        false,
                    ),
                })?;
        let mut builder = replicix_objcas::configure_s3_client(builder)
            .with_virtual_hosted_style_request(!spec.path_style);
        if let Some(region) = &spec.region {
            builder = builder.with_region(region);
        }
        if let Some(endpoint) = &spec.endpoint {
            builder = builder.with_endpoint(endpoint);
        }
        let big = cfg
            .request_timeout
            .saturating_add(Duration::from_secs(cfg.range_max / cfg.min_rate));
        let build_s3 = |conns: usize, timeout: Duration| -> Result<AmazonS3> {
            // `with_client_options` replaces the builder's options, so `allow_http`
            // is set here again.
            let opts = ClientOptions::new()
                .with_allow_http(spec.allow_http)
                .with_pool_max_idle_per_host(conns)
                .with_timeout(timeout);
            let store = builder
                .clone()
                .with_client_options(opts)
                .build()
                .map_err(|_| {
                    io_failure(
                        "open",
                        &spec.bucket,
                        None,
                        None,
                        "client setup failed",
                        false,
                    )
                })?;
            Ok(store)
        };
        let build = |conns: usize, timeout: Duration| -> Result<Arc<dyn ObjectStore>> {
            Ok(Arc::new(build_s3(conns, timeout)?))
        };
        // DELETE goes through a client with no retry layer and a short timeout:
        // the call makes one attempt and drops it at the fence, and a resend
        // inside `object_store` would not look at the fence. What `ClientOptions`
        // cannot switch off (reqwest's redirect following and hyper's resend of
        // an unstarted request on a dead pooled connection) happens inside that
        // one attempt, so the fence drop bounds it too.
        let build_no_retry = |conns: usize| -> Result<Arc<dyn ObjectStore>> {
            let opts = ClientOptions::new()
                .with_allow_http(spec.allow_http)
                .with_pool_max_idle_per_host(conns)
                .with_timeout(cfg.delete_timeout)
                .with_connect_timeout(cfg.delete_timeout);
            let store = builder
                .clone()
                .with_retry(object_store::RetryConfig {
                    max_retries: 0,
                    ..object_store::RetryConfig::default()
                })
                .with_client_options(opts)
                .build()
                .map_err(|_| {
                    io_failure(
                        "open",
                        &spec.bucket,
                        None,
                        None,
                        "client setup failed",
                        false,
                    )
                })?;
            Ok(Arc::new(store))
        };
        // The provider the clients sign with (the chain's adapter when none was
        // supplied): the clock probe signs with the same one.
        let flush = build_s3(cfg.flush_conns, cfg.request_timeout)?;
        let probe = Arc::new(TimeProbe::new(spec.clone(), flush.credentials().clone()));
        let stores = LaneStores {
            flush: Arc::new(flush),
            bulk: build(cfg.window_max, big)?,
            delete: build_no_retry(cfg.window_max)?,
            demand: build(cfg.window_max, big)?,
            prefetch: build(cfg.window_max, big)?,
            gc: build(cfg.window_max, big)?,
        };
        let mut backend = Self::from_stores(id, &spec.prefix, stores, runtime, cfg)?;
        backend.probe = Some(probe);
        Ok(backend)
    }

    /// The bucket's own clock in Unix milliseconds (second resolution): the
    /// `Date` of one signed HEAD of the bucket, signed with the credentials
    /// this backend opened with, on the backend's clock. One request, no
    /// retry, at most `call_cap` long (an overrun is `Unreachable`); the
    /// caller decides what a failure means.
    ///
    /// # Errors
    /// [`ServerTimeError`]: no probe (a backend over a given store), no
    /// credentials, the bucket does not answer, the answer has no readable
    /// `Date`.
    pub async fn server_time_ms(&self) -> std::result::Result<i64, ServerTimeError> {
        let probe = self.probe.as_ref().ok_or(ServerTimeError::NoProbe)?;
        // One call is one `call_cap` at most, the credential lookup included
        // (a provider that never answers must not hold the attach).
        tokio::time::timeout(
            self.core.cfg.call_cap,
            probe.read(Arc::clone(&self.core.cfg.clock)),
        )
        .await
        .unwrap_or(Err(ServerTimeError::Unreachable))
    }

    /// A backend over one store behind every pool (tests, fault store).
    pub fn from_store(
        id: &str,
        prefix: &str,
        store: Arc<dyn ObjectStore>,
        runtime: Handle,
        cfg: BackendConfig,
    ) -> Result<Self> {
        Self::from_stores(id, prefix, LaneStores::single(store), runtime, cfg)
    }

    /// A backend with a store per pool.
    pub fn from_stores(
        id: &str,
        prefix: &str,
        stores: LaneStores,
        runtime: Handle,
        cfg: BackendConfig,
    ) -> Result<Self> {
        Ok(Self {
            core: Core::new(id, runtime, stores, cfg)?,
            scope: Arc::new(Scope::new(prefix)),
            probe: None,
        })
    }

    /// The volume this backend is scoped to; `None` for an unscoped backend.
    /// A caller that deletes relative keys checks it against the volume it
    /// means (M14 review 45 S6).
    pub fn volume(&self) -> Option<VolumeUuid> {
        self.scope.volume.as_ref().map(|(uuid, _)| *uuid)
    }

    /// The same backend (lanes, windows, counters) scoped to one volume.
    pub fn for_volume(&self, uuid: &VolumeUuid) -> Self {
        Self {
            core: self.core.clone(),
            scope: Arc::new(self.scope.with_volume(uuid)),
            probe: self.probe.clone(),
        }
    }

    /// Key `rel` (built by `lunix_format::paths`) under the volume root.
    pub fn volume_key(&self, rel: &str) -> Result<ObjectKey> {
        self.scope.volume_key(rel)
    }

    /// The key of a family keyring.
    pub fn keyring_key(&self, family: &FamilyId) -> Result<ObjectKey> {
        self.scope.keyring_key(family)
    }

    /// The counters.
    pub fn stats(&self) -> BackendStats {
        self.core.stats()
    }

    /// The configuration in force.
    pub fn config(&self) -> &BackendConfig {
        &self.core.cfg
    }

    /// The backend id.
    pub fn id(&self) -> &str {
        &self.core.id
    }

    /// A whole object (`Demand` class, hedged), at most `max_len` bytes.
    pub async fn get(&self, key: &ObjectKey, max_len: u64) -> Result<Got> {
        self.get_with(key, ReadClass::Demand, max_len).await
    }

    /// [`Self::get`] with an explicit class.
    pub async fn get_with(&self, key: &ObjectKey, class: ReadClass, max_len: u64) -> Result<Got> {
        let path = key.path();
        let call = Call {
            op: "get",
            key: key.full(),
            pool: Pool::Read(class),
            bytes: max_len,
            fence: None,
            deadline: self.core.deadline(max_len),
        };
        let (body, version) = self
            .core
            .run(call, |store| {
                let (core, path) = (&self.core, &path);
                Box::pin(async move {
                    let mk = || boxed_all(store, path, max_len);
                    // Whole objects are hedged only when small (control objects
                    // such as commits and the lease): a duplicate of a large
                    // download cannot win and its size is unknown here.
                    let hedge_class = if max_len <= HEDGE_GET_MAX {
                        class
                    } else {
                        ReadClass::Prefetch
                    };
                    let got = core.hedged(hedge_class, 0, &mk).await?;
                    let moved = len_u64(&got.0);
                    Ok::<_, Fail>((got, moved))
                })
            })
            .await
            .map_err(|e| e.into_error("get", key.full()))?;
        Ok(Got { body, version })
    }

    /// Exactly the bytes of `range` (a ranged GET). The caller's range is the
    /// cap: a response with other bytes is `Corrupt`; a range beyond the end
    /// of the object is `Corrupt` too (the map said it was there).
    pub async fn get_range(
        &self,
        key: &ObjectKey,
        range: Range<u64>,
        class: ReadClass,
    ) -> Result<Bytes> {
        if range.end < range.start {
            return Err(Error::Invalid {
                why: "reversed byte range",
            });
        }
        if range.end == range.start {
            return Ok(Bytes::new());
        }
        let len = range.end - range.start;
        if len > self.core.cfg.range_max {
            return Err(Error::Invalid {
                why: "ranged GET longer than range_max",
            });
        }
        let path = key.path();
        let call = Call {
            op: "get_range",
            key: key.full(),
            pool: Pool::Read(class),
            bytes: len,
            fence: None,
            deadline: self.core.deadline(len),
        };
        self.core
            .run(call, |store| {
                let (core, path, range) = (&self.core, &path, range.clone());
                Box::pin(async move {
                    let mk = || boxed_range(store, path, range.clone());
                    let body = core.hedged(class, len, &mk).await?;
                    Ok::<_, Fail>((body, len))
                })
            })
            .await
            .map_err(|e| e.into_error("get_range", key.full()))
    }

    /// Size and version of an object (never hedged).
    pub async fn head(&self, key: &ObjectKey) -> Result<ObjectInfo> {
        self.head_until(key, self.core.deadline(0)).await
    }

    async fn head_until(
        &self,
        key: &ObjectKey,
        deadline: tokio::time::Instant,
    ) -> Result<ObjectInfo> {
        let path = key.path();
        let call = Call {
            op: "head",
            key: key.full(),
            pool: Pool::Read(ReadClass::Demand),
            bytes: 0,
            fence: None,
            deadline,
        };
        self.core
            .run(call, |store| {
                let path = &path;
                Box::pin(async move {
                    let meta = store.head(path).await?;
                    Ok::<_, Fail>((
                        ObjectInfo {
                            size: meta.size,
                            version: Version::from_parts(meta.e_tag, meta.version),
                        },
                        0,
                    ))
                })
            })
            .await
            .map_err(|e| e.into_error("head", key.full()))
    }

    fn check_single_put(&self, body: &Bytes) -> Result<()> {
        if len_u64(body) > MAX_PUT_BYTES {
            return Err(Error::Invalid {
                why: "body above the largest single PUT of this client",
            });
        }
        if len_u64(body) > self.core.cfg.multipart_threshold {
            return Err(Error::Invalid {
                why: "body above multipart_threshold: use put_large",
            });
        }
        Ok(())
    }

    async fn size_of(
        &self,
        key: &ObjectKey,
        deadline: tokio::time::Instant,
    ) -> Result<Option<u64>> {
        match self.head_until(key, deadline).await {
            Ok(info) => Ok(Some(info.size)),
            Err(Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `If-None-Match: *`. A 412 means the object is already there, and the
    /// answer carries its size; no read-back (segments, packs and runs have
    /// unique names, the caller compares sizes).
    pub async fn put_create(&self, key: &ObjectKey, body: Bytes, lane: Lane) -> Result<Created> {
        self.check_single_put(&body)?;
        let path = key.path();
        let len = len_u64(&body);
        let busy = self.core.cfg.busy_retries;
        let deadline = self.core.deadline(len);
        for _ in 0..CREATE_RACE_TRIES {
            let call = Call {
                op: "put_create",
                key: key.full(),
                pool: pool_of(lane),
                bytes: len,
                fence: None,
                deadline,
            };
            let r = self
                .core
                .run(call, |store| {
                    let (path, body) = (&path, body.clone());
                    Box::pin(async move {
                        put_conditional_with(
                            store.as_ref(),
                            path,
                            body,
                            PutMode::Create,
                            Verify::Caller,
                            busy,
                        )
                        .await
                        .map(|out| (out, len))
                        .map_err(|e| Core::busy_or_store(e, &PutMode::Create))
                    })
                })
                .await;
            match r {
                Ok(CasPut::Won(_)) => return Ok(Created::Created),
                Ok(CasPut::Lost | CasPut::Missing) => {
                    if let Some(size) = self.size_of(key, deadline).await? {
                        return Ok(Created::Exists { size });
                    }
                }
                Err(RunErr::Busy) => {
                    return match self.size_of(key, deadline).await? {
                        Some(size) => Ok(Created::Exists { size }),
                        None => Err(transient(
                            "put_create",
                            key.full(),
                            "conditional write conflict outlasted its retries",
                        )),
                    };
                }
                Err(e) => return Err(e.into_error("put_create", key.full())),
            }
        }
        Err(transient(
            "put_create",
            key.full(),
            "create raced with a delete",
        ))
    }

    /// A conditional PUT on the flush lane with the read-back of rule 11: an
    /// ambiguous outcome is settled by reading the object and comparing the
    /// bytes with `body`.
    pub async fn put_cas(
        &self,
        key: &ObjectKey,
        body: Bytes,
        expect: Expect,
    ) -> Result<CasOutcome> {
        self.check_single_put(&body)?;
        let path = key.path();
        let len = len_u64(&body);
        let busy = self.core.cfg.busy_retries;
        let deadline = self.core.deadline(len);
        let mode = match &expect {
            Expect::Absent => PutMode::Create,
            Expect::Version(v) => PutMode::Update(v.to_update()),
        };
        let call = Call {
            op: "put_cas",
            key: key.full(),
            pool: Pool::Flush,
            bytes: len,
            fence: None,
            deadline,
        };
        let r = self
            .core
            .run(call, |store| {
                let (path, body, mode) = (&path, body.clone(), mode.clone());
                Box::pin(async move {
                    put_conditional_with(
                        store.as_ref(),
                        path,
                        body,
                        mode.clone(),
                        Verify::Body,
                        busy,
                    )
                    .await
                    .map(|out| (out, len))
                    .map_err(|e| Core::busy_or_store(e, &mode))
                })
            })
            .await;
        match r {
            Ok(CasPut::Won(v)) => Ok(CasOutcome::Won(v.into())),
            Ok(CasPut::Lost) => Ok(CasOutcome::Lost),
            Ok(CasPut::Missing) => Ok(CasOutcome::Missing),
            Err(RunErr::Busy) => self.settle_after_busy(key, &body, &expect, deadline).await,
            Err(e) => Err(e.into_error("put_cas", key.full())),
        }
    }

    /// A 409 that outlasted its retries: the write may have landed. Read the
    /// object back.
    async fn settle_after_busy(
        &self,
        key: &ObjectKey,
        body: &Bytes,
        expect: &Expect,
        deadline: tokio::time::Instant,
    ) -> Result<CasOutcome> {
        let path = key.path();
        let cap = self.core.cfg.range_max;
        let call = Call {
            op: "put_cas.read_back",
            key: key.full(),
            pool: Pool::Flush,
            bytes: cap,
            fence: None,
            deadline,
        };
        let read = self
            .core
            .run(call, |store| {
                let path = &path;
                Box::pin(async move {
                    let got = fetch_all(store, path, cap).await?;
                    let moved = len_u64(&got.0);
                    Ok::<_, Fail>((got, moved))
                })
            })
            .await;
        let still_busy = || {
            transient(
                "put_cas",
                key.full(),
                "conditional write conflict outlasted its retries",
            )
        };
        match (read, expect) {
            (Ok((current, version)), expect_now)
                if current == *body
                    && !matches!(expect_now, Expect::Version(v) if v.e_tag == version.e_tag && v.version_id == version.version_id) =>
            {
                Ok(CasOutcome::Won(version))
            }
            (Ok(_), Expect::Absent) => Ok(CasOutcome::Lost),
            (Ok((_, version)), Expect::Version(v)) => {
                if version.e_tag == v.e_tag && version.version_id == v.version_id {
                    Err(still_busy())
                } else {
                    Ok(CasOutcome::Lost)
                }
            }
            (Err(RunErr::Failed(Error::NotFound { .. })), Expect::Absent) => Err(still_busy()),
            (Err(RunErr::Failed(Error::NotFound { .. })), Expect::Version(_)) => {
                Ok(CasOutcome::Missing)
            }
            (Err(e), _) => Err(e.into_error("put_cas", key.full())),
        }
    }

    /// An unconditional PUT (`head`); overwrites.
    pub async fn put_plain(&self, key: &ObjectKey, body: Bytes, lane: Lane) -> Result<Version> {
        self.check_single_put(&body)?;
        let path = key.path();
        let len = len_u64(&body);
        let call = Call {
            op: "put_plain",
            key: key.full(),
            pool: pool_of(lane),
            bytes: len,
            fence: None,
            deadline: self.core.deadline(len),
        };
        self.core
            .run(call, |store| {
                let (path, body) = (&path, body.clone());
                Box::pin(async move {
                    let r = store
                        .put_opts(path, PutPayload::from(body), PutOptions::default())
                        .await?;
                    Ok::<_, Fail>((Version::from_parts(r.e_tag, r.version), len))
                })
            })
            .await
            .map_err(|e| e.into_error("put_plain", key.full()))
    }

    /// One page of keys under `prefix` (relative to the volume root, for
    /// example `commits/`), strictly after `start_after`, at most `limit`
    /// entries. Keys are returned in the store's order; list flat
    /// directories.
    pub async fn list(
        &self,
        prefix: &str,
        start_after: Option<&str>,
        limit: usize,
    ) -> Result<ListPage> {
        if limit == 0 || limit > self.core.cfg.list_max {
            return Err(Error::Invalid {
                why: "list limit is zero or above list_max",
            });
        }
        let root = self.scope.volume_root()?.to_string();
        RemoteKey::new(prefix.trim_end_matches('/'))?;
        if let Some(s) = start_after {
            RemoteKey::new(s)?;
        }
        let prefix_path = Path::from(format!("{root}{prefix}"));
        let offset = start_after.map(|s| Path::from(format!("{root}{s}")));
        let full = format!("{root}{prefix}");
        let call = Call {
            op: "list",
            key: &full,
            pool: Pool::Read(ReadClass::Demand),
            bytes: 0,
            fence: None,
            deadline: self.core.deadline(0),
        };
        let (entries, more) = self
            .core
            .run(call, |store| {
                let (prefix_path, offset, root) = (&prefix_path, &offset, &root);
                Box::pin(async move {
                    let mut stream = match offset {
                        Some(o) => store.list_with_offset(Some(prefix_path), o),
                        None => store.list(Some(prefix_path)),
                    };
                    let mut entries: Vec<ListEntry> = Vec::new();
                    let mut more = false;
                    while let Some(meta) = stream.next().await {
                        let meta = meta?;
                        if entries.len() == limit {
                            more = true;
                            break;
                        }
                        let Some(rel) = meta.location.as_ref().strip_prefix(root.as_str()) else {
                            return Err(Fail::Final(Error::Corrupt {
                                what: "listing",
                                detail: "listed key outside the prefix",
                            }));
                        };
                        entries.push(ListEntry {
                            key: rel.to_string(),
                            size: meta.size,
                        });
                    }
                    Ok::<_, Fail>(((entries, more), 0))
                })
            })
            .await
            .map_err(|e| e.into_error("list", &full))?;
        let next = if more {
            entries.last().map(|e| e.key.clone())
        } else {
            None
        };
        Ok(ListPage { entries, next })
    }

    /// DELETE with the owner's time fence, checked immediately before the
    /// request and again before every retry. The fence is depth only (M14).
    pub async fn delete(&self, key: &ObjectKey, fence: &DeleteFence) -> Result<DeleteOutcome> {
        let path = key.path();
        let call = Call {
            op: "delete",
            key: key.full(),
            pool: Pool::Delete,
            bytes: 0,
            fence: Some(fence),
            deadline: self.core.deadline(0),
        };
        let r = self
            .core
            .run(call, |store| {
                let path = &path;
                Box::pin(async move {
                    store.delete(path).await?;
                    Ok::<_, Fail>(((), 0))
                })
            })
            .await;
        match r {
            Ok(()) => Ok(DeleteOutcome::Deleted),
            Err(RunErr::Fenced { sent: false }) => Ok(DeleteOutcome::Fenced),
            Err(RunErr::Fenced { sent: true } | RunErr::Busy) => Ok(DeleteOutcome::Ambiguous),
            Err(RunErr::Failed(Error::NotFound { .. })) => Ok(DeleteOutcome::AlreadyGone),
            // Sent, and no definite answer before the call cap: possibly deleted.
            Err(RunErr::Failed(e)) if crate::error::is_transient(&e) => {
                Ok(DeleteOutcome::Ambiguous)
            }
            Err(RunErr::Failed(e)) => Err(e),
        }
    }

    /// Uploads `len` bytes (at most `bound` allows; more is `Invalid` before
    /// any request): one PUT up to `multipart_threshold` (and never above
    /// [`MAX_PUT_BYTES`]), multipart above. See `multipart.rs`.
    ///
    /// `stop` is polled while the upload runs and must not block on anything
    /// held across a request. Once it is true the unfinished upload is aborted
    /// and the answer is an error that [`is_stopped`](crate::is_stopped) knows.
    pub async fn put_large(
        &self,
        key: &ObjectKey,
        body: LargeBody,
        len: u64,
        bound: UploadBound,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Created> {
        self.put_large_impl(key, body, len, bound, stop).await
    }
}

/// The blocking façade for worker, read-helper and background threads.
///
/// Every call enters the backend's runtime with `Handle::block_on` from a
/// thread that is not inside a runtime, and returns `Error::Refused` when
/// called from inside one (it would deadlock a single-threaded runtime and
/// starve a worker of a multi-threaded one). Queue threads never call it.
#[derive(Clone, Debug)]
pub struct Backend {
    inner: AsyncBackend,
}

impl Backend {
    /// `Handle::block_on` from another thread does not drive the IO and timer
    /// drivers of a current-thread runtime, so a real client would hang there.
    fn check_runtime(runtime: &Handle) -> Result<()> {
        if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
            return Err(Error::Refused {
                why: "the blocking facade needs a multi-thread runtime",
            });
        }
        Ok(())
    }

    fn block<T>(&self, fut: impl Future<Output = Result<T>>) -> Result<T> {
        if Handle::try_current().is_ok() {
            return Err(Error::Refused {
                why: "blocking call on a runtime thread",
            });
        }
        self.inner.core.handle.block_on(fut)
    }

    /// Opens `spec`; blocking.
    pub fn open(
        id: &str,
        spec: &BackendSpec,
        creds: Option<S3Credentials>,
        runtime: Handle,
        cfg: BackendConfig,
    ) -> Result<Self> {
        if Handle::try_current().is_ok() {
            return Err(Error::Refused {
                why: "blocking call on a runtime thread",
            });
        }
        Self::check_runtime(&runtime)?;
        let inner = runtime.block_on(AsyncBackend::open(id, spec, creds, runtime.clone(), cfg))?;
        Ok(Self { inner })
    }

    /// A backend over one store behind every pool (tests).
    pub fn from_store(
        id: &str,
        prefix: &str,
        store: Arc<dyn ObjectStore>,
        runtime: Handle,
        cfg: BackendConfig,
    ) -> Result<Self> {
        Self::check_runtime(&runtime)?;
        Ok(Self {
            inner: AsyncBackend::from_store(id, prefix, store, runtime, cfg)?,
        })
    }

    /// See [`AsyncBackend::server_time_ms`]; blocking.
    ///
    /// # Errors
    /// As the async twin, and [`ServerTimeError::OnRuntimeThread`].
    pub fn server_time_ms(&self) -> std::result::Result<i64, ServerTimeError> {
        if Handle::try_current().is_ok() {
            return Err(ServerTimeError::OnRuntimeThread);
        }
        self.inner.core.handle.block_on(self.inner.server_time_ms())
    }

    /// The async twin, for `lunix-sync`'s own tasks.
    pub fn asynch(&self) -> &AsyncBackend {
        &self.inner
    }

    /// See [`AsyncBackend::volume`].
    pub fn volume(&self) -> Option<VolumeUuid> {
        self.inner.volume()
    }

    /// The same backend scoped to one volume.
    pub fn for_volume(&self, uuid: &VolumeUuid) -> Self {
        Self {
            inner: self.inner.for_volume(uuid),
        }
    }

    /// See [`AsyncBackend::volume_key`].
    pub fn volume_key(&self, rel: &str) -> Result<ObjectKey> {
        self.inner.volume_key(rel)
    }

    /// See [`AsyncBackend::keyring_key`].
    pub fn keyring_key(&self, family: &FamilyId) -> Result<ObjectKey> {
        self.inner.keyring_key(family)
    }

    /// The counters.
    pub fn stats(&self) -> BackendStats {
        self.inner.stats()
    }

    /// See [`AsyncBackend::get`].
    pub fn get(&self, key: &ObjectKey, max_len: u64) -> Result<Got> {
        self.block(self.inner.get(key, max_len))
    }

    /// See [`AsyncBackend::get_with`].
    pub fn get_with(&self, key: &ObjectKey, class: ReadClass, max_len: u64) -> Result<Got> {
        self.block(self.inner.get_with(key, class, max_len))
    }

    /// See [`AsyncBackend::get_range`].
    pub fn get_range(&self, key: &ObjectKey, range: Range<u64>, class: ReadClass) -> Result<Bytes> {
        self.block(self.inner.get_range(key, range, class))
    }

    /// See [`AsyncBackend::head`].
    pub fn head(&self, key: &ObjectKey) -> Result<ObjectInfo> {
        self.block(self.inner.head(key))
    }

    /// See [`AsyncBackend::put_create`].
    pub fn put_create(&self, key: &ObjectKey, body: Bytes, lane: Lane) -> Result<Created> {
        self.block(self.inner.put_create(key, body, lane))
    }

    /// See [`AsyncBackend::put_cas`].
    pub fn put_cas(&self, key: &ObjectKey, body: Bytes, expect: Expect) -> Result<CasOutcome> {
        self.block(self.inner.put_cas(key, body, expect))
    }

    /// See [`AsyncBackend::put_plain`].
    pub fn put_plain(&self, key: &ObjectKey, body: Bytes, lane: Lane) -> Result<Version> {
        self.block(self.inner.put_plain(key, body, lane))
    }

    /// See [`AsyncBackend::list`].
    pub fn list(&self, prefix: &str, start_after: Option<&str>, limit: usize) -> Result<ListPage> {
        self.block(self.inner.list(prefix, start_after, limit))
    }

    /// See [`AsyncBackend::delete`].
    pub fn delete(&self, key: &ObjectKey, fence: &DeleteFence) -> Result<DeleteOutcome> {
        self.block(self.inner.delete(key, fence))
    }

    /// See [`AsyncBackend::put_large`].
    pub fn put_large(
        &self,
        key: &ObjectKey,
        body: LargeBody,
        len: u64,
        bound: UploadBound,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Created> {
        self.block(self.inner.put_large(key, body, len, bound, stop))
    }
}
