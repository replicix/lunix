//! A fault-store bucket for the daemon's bucket tests (M16 run B): the shared
//! [`TestBucket`], one [`HostBucket`] per host (own fault script, clock offset
//! and hold gate; it is the daemon's [`BackendFactory`]), and
//! [`VolumeBuilder::with_backend`], which runs the real
//! [`VolumeStack::run_add`](crate::stack::VolumeStack::run_add) over it with
//! the production [`StackLiveSet`].
//!
//! The doctor's verdict is the one approximation: [`AssumeAuthority`] answers
//! `Authority` (the doctor runs against a real S3 in its own tests).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_crypto::MetaSuite;
use lunix_format::{CommitSeq, VolumeUuid};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_s3::doctor::Verdict;
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::{Bucket, BucketImage, ClockOffset, Counters, FaultyStore, OpKind, OpRecord};
use lunix_sync::backendadd::{AddConfig, AuthorityProbe, LeaseDeps, LiveSet, LiveSetSource};
use lunix_sync::import::{
    import, ImportCredential, ImportError, ImportPorts, ImportRequest, Imported, NoImportPoints,
    Registrar, Registration,
};
use lunix_sync::lease::{AuditEvent, AuditSink, LeaseConfig, MemLeaseOwn, Owner};
use lunix_sync::publish::FsLocalObjects;

use super::leak::{Leaky, ListLeak};
use super::threadkind::{Probed, ThreadProbe};
use super::{TestVolume, VolumeBuilder};
use crate::bucket::{backend_config, BackendFactory, BackendKind, FactoryError};
use crate::lock;
use crate::stack::{AddRunError, StackError, StackLiveSet, VolumeStack};

/// A host of a test bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostId(pub u8);

impl HostId {
    /// The lease owner's host name.
    pub fn name(self) -> String {
        format!("host{}", self.0)
    }
}

/// What kind of object a key names, from its place under the volume root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    /// `commits/<seq>`.
    Commits,
    /// `lease`.
    Lease,
    /// `segments/<id>`.
    Segments,
    /// `map/<id>`.
    Packs,
    /// `index/<id>`.
    Runs,
    /// `volume`.
    Volume,
    /// Anything else (`head`, `heat/`, `dicts/`, a listing prefix).
    Other,
}

impl KeyKind {
    /// The kind of `key` (a full key, prefix and volume uuid included).
    pub fn of(key: &str) -> Self {
        let parts: Vec<&str> = key.split('/').collect();
        match parts.as_slice() {
            [.., "lease"] => Self::Lease,
            [.., "volume"] => Self::Volume,
            [.., "commits", _] => Self::Commits,
            [.., "segments", _] => Self::Segments,
            [.., "map", _] => Self::Packs,
            [.., "index", _] => Self::Runs,
            _ => Self::Other,
        }
    }
}

/// One bucket (shared objects, op log, counters) and the runtime its clients
/// run on.
pub struct TestBucket {
    bucket: Arc<Bucket>,
    rt: Arc<tokio::runtime::Runtime>,
    hosts: Mutex<BTreeMap<HostId, HostBucket>>,
}

impl std::fmt::Debug for TestBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestBucket")
            .field("ops", &self.bucket.ops().len())
            .finish_non_exhaustive()
    }
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("the test bucket runtime builds"),
    )
}

impl TestBucket {
    /// An empty bucket.
    pub fn new() -> Self {
        Self::over(Bucket::new())
    }

    fn over(bucket: Arc<Bucket>) -> Self {
        Self {
            bucket,
            rt: runtime(),
            hosts: Mutex::new(BTreeMap::new()),
        }
    }

    /// A bucket holding `image` (a crash and return: no host handle, script
    /// or lease-own record survives).
    ///
    /// # Panics
    /// When the image cannot be loaded into the store.
    pub fn from_image(image: &BucketImage) -> Self {
        let rt = runtime();
        let bucket = rt
            .block_on(Bucket::from_image(image))
            .expect("the image loads");
        Self {
            bucket,
            rt,
            hosts: Mutex::new(BTreeMap::new()),
        }
    }

    /// A snapshot of every object, for [`Self::from_image`].
    ///
    /// # Panics
    /// When the store cannot be read.
    pub fn image(&self) -> BucketImage {
        self.rt
            .block_on(self.bucket.image())
            .expect("the bucket images")
    }

    /// The handle of `id`: made on the first call, the same host (script,
    /// offset, lease-own record) after it. Backend id `main` is configured.
    pub fn host(&self, id: HostId) -> HostBucket {
        lock(&self.hosts)
            .entry(id)
            .or_insert_with(|| HostBucket {
                id,
                store: self.bucket.handle(&id.name()),
                rt: self.rt.clone(),
                own: Arc::new(MemLeaseOwn::new()),
                ids: Arc::new(vec!["main".to_owned()]),
                offset: Arc::new(Mutex::new(None)),
                built: Arc::new(Mutex::new(Vec::new())),
                tweak: None,
                probe: None,
                leak: None,
            })
            .clone()
    }

    /// The shared bucket, for what the wrapper does not cover.
    pub fn bucket(&self) -> &Arc<Bucket> {
        &self.bucket
    }

    /// Every finished op, in start order.
    pub fn ops(&self) -> Vec<OpRecord> {
        self.bucket.ops()
    }

    /// The ops on keys of `kind`.
    pub fn ops_of(&self, kind: KeyKind) -> Vec<OpRecord> {
        self.bucket
            .ops()
            .into_iter()
            .filter(|r| KeyKind::of(&r.key) == kind)
            .collect()
    }

    /// The keys deleted (single and batch deletes that took effect), in the
    /// order they took effect.
    pub fn deletes(&self) -> Vec<String> {
        applied_deletes(self.bucket.ops())
    }

    /// The request counters.
    pub fn counters(&self) -> Counters {
        self.bucket.counters()
    }
}

/// The keys the deletes of `ops` removed (single and batch deletes that took
/// effect), in the order given.
pub(crate) fn applied_deletes(ops: impl IntoIterator<Item = OpRecord>) -> Vec<String> {
    let mut out = Vec::new();
    for r in ops {
        match r.kind {
            OpKind::Delete if r.applied => out.push(r.key),
            OpKind::DeleteBatch if r.applied => out.extend(r.applied_keys),
            _ => {}
        }
    }
    out
}

impl Default for TestBucket {
    fn default() -> Self {
        Self::new()
    }
}

type Tweak = Arc<dyn Fn(&mut BackendConfig) + Send + Sync>;

/// One host's view of a [`TestBucket`]: its own [`FaultyStore`] handle and the
/// daemon's [`BackendFactory`] over it.
#[derive(Clone)]
pub struct HostBucket {
    id: HostId,
    store: Arc<FaultyStore>,
    rt: Arc<tokio::runtime::Runtime>,
    own: Arc<MemLeaseOwn>,
    ids: Arc<Vec<String>>,
    offset: Arc<Mutex<Option<ClockOffset>>>,
    built: Arc<Mutex<Vec<(BackendKind, Duration)>>>,
    tweak: Option<Tweak>,
    probe: Option<Arc<ThreadProbe>>,
    leak: Option<Arc<ListLeak>>,
}

impl std::fmt::Debug for HostBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostBucket").field("id", &self.id).finish()
    }
}

impl HostBucket {
    /// Which host.
    pub fn id(&self) -> HostId {
        self.id
    }

    /// The host's fault-store handle (script faults, partitions, crashes).
    pub fn store(&self) -> &Arc<FaultyStore> {
        &self.store
    }

    /// Shifts the host's clock against the bucket's; the factory's clock
    /// probe reports the bucket's time accordingly.
    pub fn set_clock_offset(&self, offset: Option<ClockOffset>) {
        *lock(&self.offset) = offset;
        self.store.set_clock_offset(offset);
    }

    /// Parks every request of this host (a stopped process) or lets them go.
    pub fn hold_all(&self, on: bool) {
        self.store.hold_all(on);
    }

    /// The host's `state/lease-own` record.
    pub fn own(&self) -> &Arc<MemLeaseOwn> {
        &self.own
    }

    /// The host as a lease owner.
    pub fn owner(&self) -> Owner {
        Owner {
            host: self.id.name(),
            cluster: String::new(),
        }
    }

    /// The same host with `f` applied to every client config it builds (short
    /// call caps so a scripted outage ends a call soon).
    #[must_use]
    pub fn with_config(mut self, f: impl Fn(&mut BackendConfig) + Send + Sync + 'static) -> Self {
        self.tweak = Some(Arc::new(f));
        self
    }

    /// The same host with a [`ThreadProbe`] in front of the store of every
    /// client it builds from now on: the probe keeps the bucket calls made on
    /// a queue thread.
    #[must_use]
    pub fn with_thread_probe(mut self) -> (Self, Arc<ThreadProbe>) {
        let probe = ThreadProbe::new();
        self.probe = Some(Arc::clone(&probe));
        (self, probe)
    }

    /// The same host with a [`ListLeak`] in front of the store of every client
    /// it builds from now on: while the switch is on, a listing fails with a
    /// text that echoes `body`, the way a provider's error body can echo a
    /// credential. The switch starts off.
    #[must_use]
    pub fn with_list_leak(mut self, body: &str) -> (Self, Arc<ListLeak>) {
        let leak = ListLeak::new(body);
        self.leak = Some(Arc::clone(&leak));
        (self, leak)
    }

    /// The `(kind, call_cap)` of every client the factory built, in order
    /// (after `with_config`).
    pub fn built(&self) -> Vec<(BackendKind, Duration)> {
        lock(&self.built).clone()
    }

    /// The lease step's dependencies of backend `id`, scoped to `uuid`.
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
            own: self.own.clone(),
            audit: Arc::new(NullAudit),
        })
    }

    fn check(&self, id: &str) -> Result<(), FactoryError> {
        if self.configured(id) {
            Ok(())
        } else {
            Err(FactoryError::NotConfigured { id: id.to_owned() })
        }
    }
}

impl BackendFactory for HostBucket {
    fn configured(&self, id: &str) -> bool {
        self.ids.iter().any(|i| i == id)
    }

    fn sole_id(&self) -> Option<String> {
        match self.ids.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    }

    fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn Clock>,
    ) -> Result<Backend, FactoryError> {
        self.check(id)?;
        let (spec, _) =
            lunix_sync::backendadd::url::normalise(url).map_err(|e| FactoryError::Url {
                id: id.to_owned(),
                why: e.to_string(),
            })?;
        let mut cfg = backend_config(kind, clock);
        if let Some(f) = &self.tweak {
            f(&mut cfg);
        }
        lock(&self.built).push((kind, cfg.call_cap));
        let store: Arc<dyn object_store::ObjectStore> = match &self.probe {
            Some(p) => Probed::wrap(self.store.clone(), Arc::clone(p)),
            None => self.store.clone(),
        };
        let store = match &self.leak {
            Some(l) => Leaky::wrap(store, Arc::clone(l)),
            None => store,
        };
        Backend::from_store(id, &spec.prefix, store, self.rt.handle().clone(), cfg).map_err(
            |source| FactoryError::Open {
                id: id.to_owned(),
                source,
            },
        )
    }

    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
        Ok(self.rt.handle().clone())
    }

    /// The doctor's approximation over the fault store: it needs a real S3
    /// client, so the test host answers "authority" (see [`AssumeAuthority`]).
    fn authority_probe(
        &self,
        id: &str,
        _url: &str,
    ) -> Result<Arc<dyn lunix_sync::backendadd::AuthorityProbe>, FactoryError> {
        self.check(id)?;
        Ok(Arc::new(AssumeAuthority))
    }

    /// The host's clock (`clock`) less the offset the host was given: a host
    /// ahead of the bucket by `d` reads the bucket `d` behind itself.
    fn server_time_ms(
        &self,
        id: &str,
        _backend: &Backend,
        clock: Arc<dyn Clock>,
    ) -> Result<i64, FactoryError> {
        self.check(id)?;
        let now =
            i64::try_from(clock.now().0).map_err(|_| FactoryError::Probe { id: id.to_owned() })?;
        let shift = match *lock(&self.offset) {
            None => 0,
            Some(ClockOffset::Ahead(d)) => millis(d),
            Some(ClockOffset::Behind(d)) => -millis(d),
        };
        let ms = now.saturating_sub(shift);
        // The real probe has the resolution of an HTTP `Date`.
        Ok(ms - ms.rem_euclid(1000))
    }
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _event: &AuditEvent) -> lunix_iface::Result<()> {
        Ok(())
    }
}

/// The doctor's answer is `Authority` (see the module docs).
#[derive(Debug, Clone, Copy)]
pub struct AssumeAuthority;

impl AuthorityProbe for AssumeAuthority {
    fn verdict(&self) -> lunix_iface::Result<Verdict> {
        Ok(Verdict::Authority)
    }
}

/// The request of [`VolumeBuilder::with_backend`].
#[derive(Clone)]
pub struct BackendOpts {
    /// The backend id (configured on the host as `main`).
    pub id: String,
    /// The bucket URL.
    pub url: String,
    /// Keep the local store as a tier.
    pub keep_store: bool,
    /// The plain-volume warning was acknowledged.
    pub ack_plain: bool,
    /// `commit.unsynced_max` the publisher runs with.
    pub unsynced_max: u64,
    /// The one clock of the engine and the lease (`None`: the system clock).
    pub clock: Option<Arc<dyn Clock>>,
    /// Runs on the open volume before the add (data for the copy to carry).
    pub prefill: Option<Prefill>,
    /// Publish the roots that hint a segment that cannot carry its dependency.
    /// The add refuses them (M17 c5 ruling A; `ClosureGap::OrphanCopy`), so a
    /// bucket that holds such a root is not reachable through it. A test that
    /// needs that bucket (the remote half's safety over the residue) says so
    /// here: it models the exact-set publish path that is a carry of the
    /// milestone, and nothing in production does it.
    pub publish_orphan_roots: bool,
}

/// What [`BackendOpts::prefill`] runs.
pub type Prefill = Arc<dyn Fn(&VolumeStack) + Send + Sync>;

impl Default for BackendOpts {
    fn default() -> Self {
        Self {
            id: "main".to_owned(),
            url: "s3://test-bucket/vol".to_owned(),
            keep_store: false,
            ack_plain: false,
            unsynced_max: 1 << 20,
            clock: None,
            prefill: None,
            publish_orphan_roots: false,
        }
    }
}

/// The live set of the stack with the orphan hints left out: the add does not
/// refuse a root over a deleted source (see
/// [`BackendOpts::publish_orphan_roots`]). The copy uploads the live copies the
/// mark names, as it did before that refusal.
struct WithoutOrphanRefusal(StackLiveSet);

impl LiveSetSource for WithoutOrphanRefusal {
    fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
        let mut set = self.0.live_set(with_pins)?;
        set.orphans.clear();
        Ok(set)
    }
}

/// Why [`VolumeBuilder::with_backend`] failed.
#[derive(Debug, thiserror::Error)]
pub enum BackendSetupError {
    /// The volume could not be created or opened.
    #[error(transparent)]
    Stack(#[from] StackError),
    /// The factory refused.
    #[error(transparent)]
    Factory(#[from] FactoryError),
    /// The add did not finish.
    #[error(transparent)]
    Add(#[from] AddRunError),
}

/// A volume whose add ran: it is open, its lease and publisher alive.
pub struct BackendVolume {
    /// The volume on disk.
    pub tv: TestVolume,
    /// The open volume (declared first: it drops first).
    pub stack: VolumeStack,
    /// The host it runs on.
    pub host: HostBucket,
    /// The clock of the engine and the lease.
    pub clock: Arc<dyn Clock>,
    /// The CONFIG's slot.
    pub slot: CommitSeq,
}

impl std::fmt::Debug for BackendVolume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendVolume")
            .field("host", &self.host)
            .field("slot", &self.slot)
            .finish_non_exhaustive()
    }
}

/// A registry of names and uuids in memory: what an import registers in.
#[derive(Debug, Default)]
pub struct MapRegistrar(Mutex<BTreeMap<String, VolumeUuid>>);

impl MapRegistrar {
    /// The registered names and their uuids.
    pub fn entries(&self) -> BTreeMap<String, VolumeUuid> {
        lock(&self.0).clone()
    }
}

impl Registrar for MapRegistrar {
    fn name_taken(&self, name: &str) -> lunix_iface::Result<bool> {
        Ok(lock(&self.0).contains_key(name))
    }

    fn uuid_registered(&self, volume: &VolumeUuid) -> lunix_iface::Result<bool> {
        Ok(lock(&self.0).values().any(|u| u == volume))
    }

    fn register(&self, entry: &Registration<'_>) -> lunix_iface::Result<()> {
        let mut m = lock(&self.0);
        if m.contains_key(entry.name) || m.values().any(|u| *u == entry.volume) {
            return Err(lunix_iface::Error::AlreadyExists {
                what: "registry entry",
            });
        }
        m.insert(entry.name.to_owned(), entry.volume);
        Ok(())
    }
}

impl TestVolume {
    /// Runs the real import of this volume as `host` into `scratch` (the data
    /// directory `D`): the backend is `url` (`s3://bucket[/prefix]`, the
    /// volume's own prefix is added by the import), the credential is what
    /// the volume was built with, the registry is `registry`. The import
    /// holds no lease; the new volume attaches later like any other.
    ///
    /// # Errors
    /// [`ImportError`], or the factory's error as a store error.
    pub fn import_into(
        &self,
        host: &HostBucket,
        url: &str,
        scratch: &std::path::Path,
        registry: &MapRegistrar,
    ) -> Result<Imported, ImportError> {
        self.import_into_with(host, url, scratch, registry, None)
    }

    /// As [`import_into`](Self::import_into), with `json` applied to the new
    /// `volume.json` (the settings the importing host runs the volume with).
    ///
    /// # Errors
    /// [`ImportError`], or the factory's error as a store error.
    pub fn import_into_with(
        &self,
        host: &HostBucket,
        url: &str,
        scratch: &std::path::Path,
        registry: &MapRegistrar,
        json: Option<&dyn Fn(&mut lunix_format::local::VolumeJson)>,
    ) -> Result<Imported, ImportError> {
        use lunix_crypto::keyring::Unlock;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let backend = host
            .open("main", url, BackendKind::Data, clock)
            .map_err(|e| ImportError::Store {
                op: "open the backend",
                source: lunix_iface::Error::Io(std::io::Error::other(e.to_string())),
            })?;
        let cred = self.credential();
        let own_key = self
            .voldir
            .join(lunix_format::paths::local::integrity_key());
        let key_path = cred.key_file.clone();
        let supplied = match (&cred.passphrase, &key_path) {
            (Some(pw), _) => Some(Unlock::Passphrase(pw.expose())),
            (None, Some(p)) => Some(Unlock::KeyFilePath(p)),
            (None, None) => None,
        };
        let integrity = self.builder.mode == lunix_format::CryptoMode::Integrity;
        let credential = match supplied {
            Some(u) if integrity => Some(ImportCredential::Integrity(u)),
            Some(u) => Some(ImportCredential::Key(u)),
            None if integrity && own_key.exists() => {
                Some(ImportCredential::Integrity(Unlock::KeyFilePath(&own_key)))
            }
            None => None,
        };
        let req = ImportRequest {
            name: "imported",
            dir: scratch,
            backend_url: url,
            volume: self.uuid,
            credential,
            fingerprint: None,
            pin: None,
            keyring_seq_seen: 0,
            force: false,
            at_commit: None,
            json,
        };
        let ports = ImportPorts {
            backend: &backend,
            points: &NoImportPoints,
            registrar: registry,
            store: lunix_store::StoreOptions::default(),
        };
        import(&req, &ports)
    }
}

impl VolumeBuilder {
    /// Creates the volume, opens it on a clock shared with the lease, and
    /// runs the real [`run_add`](VolumeStack::run_add) against `bucket` as
    /// `host`, with the production [`StackLiveSet`].
    ///
    /// # Errors
    /// [`BackendSetupError`].
    pub fn with_backend(
        self,
        bucket: &TestBucket,
        host: HostId,
        opts: BackendOpts,
    ) -> Result<BackendVolume, BackendSetupError> {
        let tv = self.create()?;
        let clock: Arc<dyn Clock> = opts.clock.clone().unwrap_or_else(|| Arc::new(SystemClock));
        let stack = tv.open_with(|p| p.clock = Some(clock.clone()))?;
        if let Some(f) = &opts.prefill {
            f(&stack);
        }
        let host = bucket.host(host);
        let lease = host.lease_deps(
            &opts.id,
            &opts.url,
            &tv.uuid,
            stack.crypto.meta().clone(),
            clock.clone(),
        )?;
        let mut cfg = AddConfig::new(&opts.id, &opts.url, opts.unsynced_max);
        cfg.keep_store = opts.keep_store;
        cfg.ack_plain = opts.ack_plain;
        let live: Arc<dyn LiveSetSource> = if opts.publish_orphan_roots {
            Arc::new(WithoutOrphanRefusal(StackLiveSet::new(&stack)))
        } else {
            Arc::new(StackLiveSet::new(&stack))
        };
        let req = crate::stack::AddRequest::new(
            cfg,
            lease,
            Arc::new(AssumeAuthority),
            live,
            Arc::new(FsLocalObjects::new(&stack.voldir)),
        );
        let slot = stack.run_add(req)?;
        Ok(BackendVolume {
            tv,
            stack,
            host,
            clock,
            slot,
        })
    }
}

#[cfg(test)]
#[path = "bucket_tests.rs"]
mod tests;
