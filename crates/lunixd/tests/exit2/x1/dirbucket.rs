//! A fault-store bucket whose objects live in a directory, so that it survives
//! the `SIGKILL` of the process that used it (a crash point kills the whole
//! test process). `TestBucket` keeps its objects in memory; this is the same
//! `Bucket` over `LocalFileSystem`, with a factory shaped like `HostBucket`.
//! The op log, the fault scripts and the ETag cache die with the process, as
//! the daemon's would; the objects and the conditional-write behaviour do not.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lunix_crypto::MetaSuite;
use lunix_format::VolumeUuid;
use lunix_iface::clock::Clock;
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::{Bucket, BucketImage, FaultyStore, OpRecord};
use lunix_sync::backendadd::LeaseDeps;
use lunix_sync::lease::{LeaseConfig, LeaseOwn, Owner};
use lunixd::bucket::{backend_config, BackendFactory, BackendKind, FactoryError};
use lunixd::testsupport::AssumeAuthority;
use object_store::local::LocalFileSystem;
use object_store::path::Path as OsPath;
use object_store::ObjectStoreExt as _;

/// The bucket in `dir`.
pub struct DirBucket {
    bucket: Arc<Bucket>,
    rt: Arc<tokio::runtime::Runtime>,
}

impl DirBucket {
    /// Opens (making it if need be) the bucket in `dir`.
    pub fn open(dir: &Path) -> Self {
        std::fs::create_dir_all(dir).expect("the bucket directory");
        let fs = LocalFileSystem::new_with_prefix(dir).expect("a local object store");
        let bucket = Bucket::builder().inner(Arc::new(fs)).build();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("the bucket runtime builds");
        Self {
            bucket,
            rt: Arc::new(rt),
        }
    }

    /// A host handle named `name` (its own fault script and liveness).
    pub fn host(&self, name: &str) -> DirHost {
        DirHost {
            name: name.to_owned(),
            store: self.bucket.handle(name),
            bucket: Arc::clone(&self.bucket),
            rt: Arc::clone(&self.rt),
        }
    }

    /// Every object, for the invariants.
    pub fn image(&self) -> BucketImage {
        self.rt
            .block_on(self.bucket.image())
            .expect("the bucket images")
    }

    /// Removes `key` behind the bucket's back (a fixture tamper for the
    /// negative controls).
    pub fn tamper_delete(&self, key: &str) {
        let inner = self.bucket.inner();
        self.rt
            .block_on(inner.delete(&OsPath::from(key)))
            .expect("the tamper delete");
    }
}

/// One host's client factory over a [`DirBucket`].
#[derive(Clone)]
pub struct DirHost {
    name: String,
    /// The handle: faults, partitions, crashes of the bucket side.
    pub store: Arc<FaultyStore>,
    bucket: Arc<Bucket>,
    rt: Arc<tokio::runtime::Runtime>,
}

impl std::fmt::Debug for DirHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirHost").field("name", &self.name).finish()
    }
}

impl DirHost {
    /// The finished ops of this host's handles in this process, in the order
    /// they started (the log dies with the process, as the daemon's would).
    pub fn ops(&self) -> Vec<OpRecord> {
        self.bucket
            .ops()
            .into_iter()
            .filter(|r| *r.handle == *self.name)
            .collect()
    }

    /// The host as a lease owner.
    pub fn owner(&self) -> Owner {
        Owner {
            host: self.name.clone(),
            cluster: String::new(),
        }
    }

    /// The lease step's dependencies for backend `id`, scoped to `uuid`.
    ///
    /// # Errors
    /// What the factory reports.
    pub fn lease_deps(
        &self,
        id: &str,
        url: &str,
        uuid: &VolumeUuid,
        codec: Arc<MetaSuite>,
        clock: Arc<dyn Clock>,
        own: Arc<dyn LeaseOwn>,
    ) -> Result<LeaseDeps, FactoryError> {
        let lease = self
            .open(id, url, BackendKind::Lease, clock.clone())?
            .for_volume(uuid);
        let data = self
            .open(id, url, BackendKind::Data, clock.clone())?
            .for_volume(uuid);
        Ok(LeaseDeps {
            lease,
            data,
            codec,
            clock,
            owner: self.owner(),
            config: LeaseConfig::default(),
            own,
            audit: Arc::new(crate::wire_k::NullAudit),
        })
    }
}

impl BackendFactory for DirHost {
    fn configured(&self, id: &str) -> bool {
        id == "main"
    }

    fn sole_id(&self) -> Option<String> {
        Some("main".to_owned())
    }

    fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn Clock>,
    ) -> Result<Backend, FactoryError> {
        if id != "main" {
            return Err(FactoryError::NotConfigured { id: id.to_owned() });
        }
        let (spec, _) =
            lunix_sync::backendadd::url::normalise(url).map_err(|e| FactoryError::Url {
                id: id.to_owned(),
                why: e.to_string(),
            })?;
        let mut cfg: BackendConfig = backend_config(kind, clock);
        // A short call span: a scripted partition ends a call soon.
        cfg.call_cap = Duration::from_secs(1);
        cfg.min_rate = 1 << 40;
        Backend::from_store(
            id,
            &spec.prefix,
            self.store.clone(),
            self.rt.handle().clone(),
            cfg,
        )
        .map_err(|source| FactoryError::Open {
            id: id.to_owned(),
            source,
        })
    }

    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
        Ok(self.rt.handle().clone())
    }

    fn authority_probe(
        &self,
        id: &str,
        _url: &str,
    ) -> Result<Arc<dyn lunix_sync::backendadd::AuthorityProbe>, FactoryError> {
        if id != "main" {
            return Err(FactoryError::NotConfigured { id: id.to_owned() });
        }
        Ok(Arc::new(AssumeAuthority))
    }

    fn server_time_ms(
        &self,
        id: &str,
        _backend: &Backend,
        clock: Arc<dyn Clock>,
    ) -> Result<i64, FactoryError> {
        if id != "main" {
            return Err(FactoryError::NotConfigured { id: id.to_owned() });
        }
        let now =
            i64::try_from(clock.now().0).map_err(|_| FactoryError::Probe { id: id.to_owned() })?;
        Ok(now - now.rem_euclid(1000))
    }
}
