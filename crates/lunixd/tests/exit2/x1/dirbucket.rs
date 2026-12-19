//! A fault-store bucket whose objects live in a directory, so that it survives
//! the `SIGKILL` of the process that used it (a crash point kills the whole
//! test process). `TestBucket` keeps its objects in memory; this is the same
//! `Bucket` over `LocalFileSystem`, with a factory shaped like `HostBucket`.
//! The op log, the fault scripts and the ETag cache die with the process, as
//! the daemon's would; the objects and the conditional-write behaviour do not.
//!
//! With `LUNIX_EXIT2_MINIO=1` (X1-B) the same handles are backed by a real
//! MinIO through the bucket gate instead: each iteration's directory names a
//! key prefix of the run, the clients are the daemon's own (`lunix_s3::Backend`
//! over the endpoint, the real doctor), a partition is the gate's, and the op
//! log is the gate's request count.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lunix_crypto::MetaSuite;
use lunix_format::VolumeUuid;
use lunix_iface::clock::Clock;
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::{Bucket, FaultyStore, OpRecord, PartitionMode};
use lunix_sync::backendadd::LeaseDeps;
use lunix_sync::lease::{LeaseConfig, LeaseOwn, Owner};
use lunixd::bucket::{backend_config, BackendFactory, BackendKind, FactoryError};
use lunixd::testsupport::AssumeAuthority;
use object_store::local::LocalFileSystem;
use object_store::path::Path as OsPath;
use object_store::ObjectStoreExt as _;

use crate::minio::{self, Gate, MinioStore};

/// Every object of a bucket: key and bytes, in key order.
pub struct Image(Vec<(String, Vec<u8>)>);

impl Image {
    /// Keys and bytes in key order.
    pub fn objects(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_slice()))
    }
}

enum Backing {
    Dir {
        bucket: Arc<Bucket>,
        rt: Arc<tokio::runtime::Runtime>,
    },
    Minio(Arc<MinioStore>),
}

/// The bucket in `dir`.
pub struct DirBucket {
    backing: Backing,
}

impl DirBucket {
    /// Opens (making it if need be) the bucket in `dir`; on MinIO the key
    /// prefix named by the last three components of `dir`.
    pub fn open(dir: &Path) -> Self {
        if minio::enabled() {
            let comps: Vec<_> = dir.components().rev().take(3).collect();
            let name = comps
                .iter()
                .rev()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("-");
            let env = minio::env();
            return Self {
                backing: Backing::Minio(Arc::new(MinioStore::new(
                    env,
                    minio::iteration_prefix(env, &name),
                ))),
            };
        }
        std::fs::create_dir_all(dir).expect("the bucket directory");
        let fs = LocalFileSystem::new_with_prefix(dir).expect("a local object store");
        let bucket = Bucket::builder().inner(Arc::new(fs)).build();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("the bucket runtime builds");
        Self {
            backing: Backing::Dir {
                bucket,
                rt: Arc::new(rt),
            },
        }
    }

    /// The MinIO bucket of a scenario named `name`: every host of the scenario
    /// (processes included) that opens the same name sees the same objects.
    ///
    /// # Panics
    /// Without MinIO (`LUNIX_EXIT2_MINIO=1`).
    #[allow(
        dead_code,
        reason = "used by the cells that include this module and name their bucket"
    )]
    pub fn named(name: &str) -> Self {
        assert!(minio::enabled(), "a named bucket is a MinIO bucket");
        let env = minio::env();
        Self {
            backing: Backing::Minio(Arc::new(MinioStore::new(
                env,
                minio::iteration_prefix(env, name),
            ))),
        }
    }

    /// A host handle named `name` (its own fault script and liveness).
    pub fn host(&self, name: &str) -> DirHost {
        let inner = match &self.backing {
            Backing::Dir { bucket, rt } => HostInner::Dir {
                store: bucket.handle(name),
                bucket: Arc::clone(bucket),
                rt: Arc::clone(rt),
            },
            Backing::Minio(m) => HostInner::Minio(Arc::clone(m)),
        };
        DirHost {
            name: name.to_owned(),
            inner,
        }
    }

    /// Every object, for the invariants.
    pub fn image(&self) -> Image {
        match &self.backing {
            Backing::Dir { bucket, rt } => Image(
                rt.block_on(bucket.image())
                    .expect("the bucket images")
                    .objects()
                    .map(|(k, v)| (k.to_owned(), v.to_vec()))
                    .collect(),
            ),
            Backing::Minio(m) => Image(m.objects()),
        }
    }

    /// Removes `key` behind the bucket's back (a fixture tamper for the
    /// negative controls).
    pub fn tamper_delete(&self, key: &str) {
        match &self.backing {
            Backing::Dir { bucket, rt } => {
                let inner = bucket.inner();
                rt.block_on(inner.delete(&OsPath::from(key)))
                    .expect("the tamper delete");
            }
            Backing::Minio(m) => m.tamper_delete(key),
        }
    }

    /// The MinIO store, when this bucket is one.
    pub fn minio(&self) -> Option<&Arc<MinioStore>> {
        match &self.backing {
            Backing::Minio(m) => Some(m),
            Backing::Dir { .. } => None,
        }
    }
}

enum HostInner {
    Dir {
        /// The handle: faults, partitions, crashes of the bucket side.
        store: Arc<FaultyStore>,
        bucket: Arc<Bucket>,
        rt: Arc<tokio::runtime::Runtime>,
    },
    Minio(Arc<MinioStore>),
}

impl Clone for HostInner {
    fn clone(&self) -> Self {
        match self {
            Self::Dir { store, bucket, rt } => Self::Dir {
                store: Arc::clone(store),
                bucket: Arc::clone(bucket),
                rt: Arc::clone(rt),
            },
            Self::Minio(m) => Self::Minio(Arc::clone(m)),
        }
    }
}

/// One host's client factory over a [`DirBucket`].
#[derive(Clone)]
pub struct DirHost {
    name: String,
    inner: HostInner,
}

impl std::fmt::Debug for DirHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirHost").field("name", &self.name).finish()
    }
}

impl DirHost {
    /// The finished ops of this host's handles in this process, in the order
    /// they started (the log dies with the process, as the daemon's would).
    /// On MinIO there is no per-call log: use [`Self::op_count`].
    pub fn ops(&self) -> Vec<OpRecord> {
        match &self.inner {
            HostInner::Dir { bucket, .. } => bucket
                .ops()
                .into_iter()
                .filter(|r| *r.handle == *self.name)
                .collect(),
            HostInner::Minio(_) => panic!("a MinIO host has no op log (use op_count)"),
        }
    }

    /// The calls this host's clients have made: the op log's length, or on
    /// MinIO the gate's request total (the cell runs one iteration at a time
    /// there, so the gate's figure is this process's and its children's).
    pub fn op_count(&self) -> usize {
        match &self.inner {
            HostInner::Dir { .. } => self.ops().len(),
            HostInner::Minio(_) => {
                let g =
                    Gate::from_env(minio::env()).expect("the gate is up (LUNIX_EXIT2_GATE_CTL)");
                usize::try_from(g.counts().expect("gate counts").total).expect("count")
            }
        }
    }

    /// Opens the window of an outage: the bucket answers nothing from now on
    /// (the fault store: 60 s of its clock; MinIO: the gate's partition),
    /// until [`Self::heal`].
    pub fn partition(&self) {
        match &self.inner {
            HostInner::Dir { store, .. } => {
                let now = store.now();
                store.partition(now, now + Duration::from_secs(60), PartitionMode::Before);
            }
            HostInner::Minio(_) => Gate::from_env(minio::env())
                .expect("the gate is up (LUNIX_EXIT2_GATE_CTL)")
                .partition(true)
                .expect("the gate partitions"),
        }
    }

    /// Ends the outage.
    pub fn heal(&self) {
        match &self.inner {
            HostInner::Dir { store, .. } => store.heal(),
            HostInner::Minio(_) => Gate::from_env(minio::env())
                .expect("the gate is up (LUNIX_EXIT2_GATE_CTL)")
                .partition(false)
                .expect("the gate heals"),
        }
    }

    /// The fault handle (the fault store only).
    ///
    /// # Panics
    /// On MinIO.
    pub fn fault_store(&self) -> Arc<FaultyStore> {
        match &self.inner {
            HostInner::Dir { store, .. } => Arc::clone(store),
            HostInner::Minio(_) => panic!("a MinIO host has no fault store"),
        }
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
        let (store, bucket_rt) = match &self.inner {
            HostInner::Minio(m) => return m.open(id, url, kind, clock, true),
            HostInner::Dir { store, rt, .. } => (store, rt),
        };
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
            store.clone(),
            bucket_rt.handle().clone(),
            cfg,
        )
        .map_err(|source| FactoryError::Open {
            id: id.to_owned(),
            source,
        })
    }

    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
        Ok(match &self.inner {
            HostInner::Dir { rt, .. } => rt.handle().clone(),
            HostInner::Minio(m) => m.runtime(),
        })
    }

    fn authority_probe(
        &self,
        id: &str,
        url: &str,
    ) -> Result<Arc<dyn lunix_sync::backendadd::AuthorityProbe>, FactoryError> {
        if id != "main" {
            return Err(FactoryError::NotConfigured { id: id.to_owned() });
        }
        if let HostInner::Minio(m) = &self.inner {
            return m.authority_probe(id, url);
        }
        Ok(Arc::new(AssumeAuthority))
    }

    fn server_time_ms(
        &self,
        id: &str,
        backend: &Backend,
        clock: Arc<dyn Clock>,
    ) -> Result<i64, FactoryError> {
        if id != "main" {
            return Err(FactoryError::NotConfigured { id: id.to_owned() });
        }
        if let HostInner::Minio(m) = &self.inner {
            return m.server_time_ms(id, backend);
        }
        let now =
            i64::try_from(clock.now().0).map_err(|_| FactoryError::Probe { id: id.to_owned() })?;
        Ok(now - now.rem_euclid(1000))
    }
}
