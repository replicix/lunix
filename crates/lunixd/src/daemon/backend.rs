//! The handlers of `backend add`, `backend ls`, `mode` and `volume import`
//! (M16 run E, design 2.1 and 10.1).
//!
//! `backend add` and `volume import` are long calls (`server::is_long_call`):
//! they run on the call thread (a plain thread: the blocking bucket facade
//! refuses a runtime context), register a progress cell like an attach does
//! (so `status` answers `Adding{step}` / `Importing{step}`). A quiesce cancels
//! an add, which reads the quiesce and exit flags at every step boundary; an
//! import is not cancelled once it started (it is resumable: the next run
//! continues it); a quiesce refuses a new one like any mutating call.
//!
//! * `backend add` runs the library's add on an **attached** local volume (a
//!   live add: the lease and the publisher stay in the stack's `AddState`; a
//!   detach of it answers `LeftToExpire`, the remote half starts at the next
//!   attach) or on a **detached** one (the volume is opened without a device,
//!   which is also how an add interrupted by a restart is resumed; the stack
//!   is closed again at the end of the call, its lease left to expire, and
//!   the next attach needs `--reclaim`). A stuck add whose
//!   outcome is unknown (`Ambiguous`) is retried 3 times with 1, 2 and 4 s of
//!   backoff and then answers `Busy`; the session is kept, so the next call
//!   continues it.
//! * `volume import` is the library's import over the daemon's registry.
//! * `mode` writes `volume.json` (`commit.interval_ms`, `commit.unsynced_max`);
//!   the cadence is read at the next attach.
//! * `backend ls` reads the newest local CONFIG; it makes no bucket call.

use std::sync::Arc;
use std::time::Duration;

use lunix_crypto::keyring::Unlock;
use lunix_format::commit::{BackendRole as FormatRole, BackendState};
use lunix_format::local::RegistryEntry;
use lunix_format::VolumeUuid;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::{
    BackendAdd, BackendAdded, BackendRole, BackendRow, BackendRowState, CtlError, ErrorCode,
    ImportIndex, ModeApplied, ModeKind, ModeRequest, NameParam, Response, VolumeImport,
    VolumeImported, VolumeMode, VolumeState, VolumeStatusBody, VolumeTier,
};
use lunix_iface::store::VolumeDir;
use lunix_iface::sync::AuthorityState;
use lunix_store::StoreOptions;
use lunix_sync::backendadd::url::normalise;
use lunix_sync::backendadd::{AddConfig, AddError, ClosureGap, LeaseDeps, StuckReason};
use lunix_sync::import::{
    import, ImportCredential, ImportError, ImportPorts, ImportRequest, NoImportPoints, Registrar,
    Registration,
};
use lunix_sync::lease::{AcquireError, FsLeaseOwn, Owner};
use lunix_sync::publish::FsLocalObjects;

use super::{err, lease_host, peek, Daemon, Slot};
use crate::audit::LeaseAudit;
use crate::bucket::{BackendKind, FactoryError};
use crate::lock;
use crate::stack::{
    lease_config, lock_volume, newest_local_config, open_volume, probe_volume, AddCtl, AddOpen,
    AddRequest, AddRunError, AddStep, AttachCredential, AttachProgress, ProgressKind, StackLiveSet,
    VolumeStack,
};

/// The volume's slot for a short call: `Busy` ("ask again") instead of a wait
/// when a long call holds it.
fn try_slot<'a>(
    slot: &'a std::sync::Mutex<Slot>,
    name: &str,
) -> Result<std::sync::MutexGuard<'a, Slot>, CtlError> {
    match slot.try_lock() {
        Ok(g) => Ok(g),
        Err(std::sync::TryLockError::Poisoned(x)) => Ok(x.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => Err(err(
            ErrorCode::Busy,
            format!("{name} is busy with another call; ask again"),
        )),
    }
}

/// How often an `Ambiguous` add is retried before it answers `Busy` (design
/// carry 22), and the backoff of the first retry; each next one doubles it.
const AMBIGUOUS_RETRIES: u32 = 3;
const AMBIGUOUS_BACKOFF: Duration = Duration::from_secs(1);
/// How often a backoff looks at the cancel flag.
const BACKOFF_SLICE: Duration = Duration::from_millis(100);

/// The longest the add itself runs on its own bounds: the hold budget (half
/// the volume's full timeout, set in `add_on`) and the backoffs of the
/// ambiguous retries (1 + 2 + 4 s). The control server's reply bound adds its
/// margin to this.
pub(crate) fn add_own_bound(full_timeout: Duration) -> Duration {
    let backoffs = (0..AMBIGUOUS_RETRIES).fold(Duration::ZERO, |sum, i| {
        sum.saturating_add(AMBIGUOUS_BACKOFF.saturating_mul(2u32.saturating_pow(i)))
    });
    (full_timeout / 2).saturating_add(backoffs)
}

impl Daemon {
    // ------------------------------------------------------------ mode

    /// `mode`: `async` and `local` only; the rest is `Unsupported` with the
    /// phase that adds it.
    pub(super) fn mode(&self, m: &ModeRequest) -> Result<Response, CtlError> {
        use lunix_iface::ctl::unsupported;
        match m.mode {
            ModeKind::Sync => return Err(err(ErrorCode::Unsupported, unsupported::MODE_SYNC)),
            ModeKind::WriteThrough => {
                return Err(err(ErrorCode::Unsupported, unsupported::MODE_WRITE_THROUGH))
            }
            ModeKind::Async | ModeKind::Local => {}
        }
        let e = self.entry(&m.name)?;
        let slot = self.slot(&m.name);
        // `mode` is a short call: behind a long one (an attach that waits, a
        // detach) it would outlive the call timeout and still write
        // `volume.json` after the client gave up (review E S3).
        let mut g = try_slot(&slot, &m.name)?;
        self.settle(&m.name, &mut g);
        let dir = std::path::Path::new(&e.directory);
        let (has_backend, store) = match &*g {
            Slot::Attached(l) => (
                l.stack.remote.is_some() || l.stack.add.is_finished(),
                l.stack.store.clone(),
            ),
            Slot::Detached => {
                let probe = probe_volume(dir, &AttachCredential::default())
                    .map_err(|x| super::stack_error(&x))?;
                let store = lock_volume(dir, &AttachCredential::default())
                    .map_err(|x| super::stack_error(&x))?;
                (probe.backend.is_some(), store)
            }
            Slot::Detaching(_) | Slot::Orphan { .. } => {
                return Err(err(
                    ErrorCode::Busy,
                    format!("{} is not in a state to change its mode", m.name),
                ));
            }
        };
        match m.mode {
            ModeKind::Local if has_backend => Err(err(
                ErrorCode::Unsupported,
                unsupported::MODE_LOCAL_WITH_BACKEND,
            )),
            ModeKind::Local => Ok(Response::Mode {
                mode: ModeKind::Local,
                applied: ModeApplied::Now,
            }),
            ModeKind::Async if !has_backend => Err(err(
                ErrorCode::Invalid,
                "mode async needs a backend: use `lunix backend add` first",
            )),
            ModeKind::Async => {
                let mut json = store
                    .volume_json()
                    .map_err(|x| err(ErrorCode::Io, format!("volume.json: {x}")))?;
                let before = (json.commit.interval_ms, json.commit.unsynced_max);
                if let Some(i) = m.interval_ms {
                    json.commit.interval_ms = i;
                }
                if let Some(b) = m.max_unsynced {
                    json.commit.unsynced_max = b;
                }
                if (json.commit.interval_ms, json.commit.unsynced_max) == before {
                    return Ok(Response::Mode {
                        mode: ModeKind::Async,
                        applied: ModeApplied::Now,
                    });
                }
                json.validate()
                    .map_err(|x| err(ErrorCode::Invalid, format!("mode async: {x}")))?;
                store
                    .store_volume_json(&json)
                    .map_err(|x| err(ErrorCode::Io, format!("volume.json: {x}")))?;
                Ok(Response::Mode {
                    mode: ModeKind::Async,
                    applied: ModeApplied::NextAttach,
                })
            }
            // Refused above, before the volume was looked at.
            ModeKind::Sync | ModeKind::WriteThrough => Err(err(
                ErrorCode::Internal,
                "a mode that is not supported reached the handler",
            )),
        }
    }

    // ------------------------------------------------------------ backend ls

    /// `backend ls`: the backends of the newest local CONFIG (no bucket call).
    pub(super) fn backend_list(&self, p: &NameParam) -> Result<Response, CtlError> {
        let e = self.entry(&p.name)?;
        let slot = self.slot(&p.name);
        // A long call (an attach, an add) holds the slot and `LOCK`: say so
        // instead of queueing behind it.
        let g = try_slot(&slot, &p.name)?;
        let config = match &*g {
            Slot::Attached(l) | Slot::Detaching(l) => {
                let codec: Arc<dyn lunix_iface::crypto::CommitCodec> =
                    l.stack.crypto.meta().clone();
                newest_local_config(&l.stack.store, &*codec).map_err(|x| super::stack_error(&x))?
            }
            Slot::Detached | Slot::Orphan { .. } => {
                probe_volume(
                    std::path::Path::new(&e.directory),
                    &AttachCredential::default(),
                )
                .map_err(|x| super::stack_error(&x))?
                .config
            }
        };
        let backends = config.map_or_else(Vec::new, |c| {
            c.backends
                .iter()
                .map(|b| BackendRow {
                    id: b.id.clone(),
                    url: b.url.clone(),
                    role: match b.role {
                        FormatRole::Authority => BackendRole::Authority,
                        FormatRole::Mirror => BackendRole::Mirror,
                    },
                    state: match b.state {
                        BackendState::Joining => BackendRowState::Joining,
                        BackendState::CatchingUp => BackendRowState::CatchingUp,
                        BackendState::InSync => BackendRowState::InSync,
                        BackendState::Draining => BackendRowState::Draining,
                        BackendState::Removed => BackendRowState::Removed,
                    },
                    authority: b.id == c.authority,
                })
                .collect()
        });
        Ok(Response::BackendList { backends })
    }

    // ------------------------------------------------------------ backend add

    /// `backend add`: a long call on the call thread.
    pub(super) fn backend_add(&self, a: BackendAdd) -> Result<Response, CtlError> {
        use lunix_iface::ctl::unsupported;
        if a.role == BackendRole::Mirror {
            return Err(err(
                ErrorCode::Unsupported,
                unsupported::BACKEND_ROLE_MIRROR,
            ));
        }
        let e = self.entry(&a.name)?;
        let (_, normal) = normalise(&a.url).map_err(|x| err(ErrorCode::Invalid, x.to_string()))?;
        if !self.backends.configured(&a.id) {
            return Err(FactoryError::NotConfigured { id: a.id.clone() }.ctl());
        }
        // Registered before the slot is taken, as an attach does: `status`
        // answers from the cell and a quiesce cancels it.
        let (progress, _registered) = self.register_progress_of(&a.name, ProgressKind::Add)?;
        let slot = self.slot(&a.name);
        let mut g = lock(&slot);
        if self.quiescing.load(std::sync::atomic::Ordering::Acquire) {
            return Err(err(ErrorCode::Busy, "a quiesce of every device is running"));
        }
        self.settle(&a.name, &mut g);
        match &*g {
            Slot::Attached(l) => self.add_on(&l.stack, &a, &normal, &progress),
            Slot::Detached => {
                // Opened without a device and closed again, explicitly: the
                // renewer stops, the lease handle goes and nothing releases.
                // The lease is left to expire, and the next attach takes it
                // back only with `--reclaim` (the proof in `state/lease-own`);
                // a plain attach answers `LeaseHeld` for one TTL. Nothing
                // selects `Reclaim` for the operator (design: it is explicit,
                // never `Steal`).
                let stack = self.open_for_add(&e, &a, &normal)?;
                let answer = self.add_on(&stack, &a, &normal, &progress);
                stack.add.shutdown();
                drop(stack);
                answer
            }
            Slot::Detaching(_) | Slot::Orphan { .. } => Err(err(
                ErrorCode::Busy,
                format!("{} is not in a state to take a backend", a.name),
            )),
        }
    }

    /// The lease step's seams for `stack` and `normal`: its own backend
    /// handle (`call_cap` 10 s), the data handle, the engine's clock.
    fn lease_deps(
        &self,
        stack: &VolumeStack,
        id: &str,
        normal: &str,
    ) -> Result<LeaseDeps, CtlError> {
        let clock = Arc::clone(&stack.clock);
        let uuid = stack.desc.volume_uuid;
        let open = |kind| {
            self.backends
                .open(id, normal, kind, Arc::clone(&clock))
                .map(|b| b.for_volume(&uuid))
                .map_err(|x| x.ctl())
        };
        Ok(LeaseDeps {
            lease: open(BackendKind::Lease)?,
            data: open(BackendKind::Data)?,
            codec: Arc::clone(stack.crypto.meta()),
            clock,
            owner: Owner {
                host: lease_host()?,
                cluster: String::new(),
            },
            config: lease_config(&stack.json),
            own: Arc::new(FsLeaseOwn::new(&stack.voldir)),
            audit: Arc::new(LeaseAudit(Arc::clone(&self.audit))),
        })
    }

    /// Opens a detached volume for an add (or the resume of one): no device,
    /// the engine on one clock with the add's lease.
    fn open_for_add(
        &self,
        e: &RegistryEntry,
        a: &BackendAdd,
        normal: &str,
    ) -> Result<VolumeStack, CtlError> {
        let dir = std::path::Path::new(&e.directory);
        let probe =
            probe_volume(dir, &AttachCredential::default()).map_err(|x| super::stack_error(&x))?;
        if probe.backend.is_some() {
            return Err(err(
                ErrorCode::Invalid,
                format!("{} already has a backend", a.name),
            ));
        }
        let queues = super::journal_lanes(dir).unwrap_or_else(|| {
            self.cfg.queues.unwrap_or_else(|| {
                lunix_ublk::UblkConfig::default_queues(
                    std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get),
                )
            })
        });
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let mut op = self.tuned_params(dir, queues);
        op.unlocked = Some(probe.unlocked.clone());
        op.clock = Some(Arc::clone(&clock));
        // A class-B resume (the add's EPOCH is installed, no CONFIG names the
        // backend yet) needs the lease before the engine opens; the request is
        // the one the intent names. Once the CONFIG names the backend the
        // volume is not opened here (`probe.backend` is set): the attach path
        // finishes it (class C).
        let mut cfg = AddConfig::new(&a.id, &a.url, probe.json.commit.unsynced_max);
        cfg.keep_store = a.keep_store;
        cfg.ack_plain = a.ack_plain;
        cfg.accept_warnings = a.accept_warnings;
        let uuid = probe.desc.volume_uuid;
        let open = |kind| {
            self.backends
                .open(&a.id, normal, kind, Arc::clone(&clock))
                .map(|b| b.for_volume(&uuid))
                .map_err(|x| x.ctl())
        };
        op.add = Some(AddOpen {
            cfg,
            lease: LeaseDeps {
                lease: open(BackendKind::Lease)?,
                data: open(BackendKind::Data)?,
                codec: Arc::clone(probe.unlocked.crypto().meta()),
                clock,
                owner: Owner {
                    host: lease_host()?,
                    cluster: String::new(),
                },
                config: lease_config(&probe.json),
                own: Arc::new(FsLeaseOwn::new(dir)),
                audit: Arc::new(LeaseAudit(Arc::clone(&self.audit))),
            },
        });
        open_volume(op).map_err(|x| super::stack_error(&x))
    }

    /// Runs the add on `stack`, with the retry policy and the cancel flag.
    fn add_on(
        &self,
        stack: &VolumeStack,
        a: &BackendAdd,
        normal: &str,
        progress: &Arc<AttachProgress>,
    ) -> Result<Response, CtlError> {
        // An add starts no remote half on a live volume (no `RemoteShared`, no
        // driver, no evictor: `evicting` is false in the answer), so there is
        // no quiesce of a remote half to budget here. The half starts at the
        // next attach, which asks `check_quiesce_budget` before any request.
        if stack.remote.is_some() || stack.add.is_finished() {
            return Err(err(
                ErrorCode::Invalid,
                format!("{} already has a backend", a.name),
            ));
        }
        let mut cfg = AddConfig::new(&a.id, &a.url, stack.json.commit.unsynced_max);
        cfg.keep_store = a.keep_store;
        cfg.ack_plain = a.ack_plain;
        cfg.accept_warnings = a.accept_warnings;
        // Half of the volume's full timeout, as the library's contract says.
        let budget = self.cfg.full_timeout / 2;
        if !budget.is_zero() {
            cfg.hold_budget = budget;
        }
        let lease = self.lease_deps(stack, &a.id, normal)?;
        let probe = self
            .backends
            .authority_probe(&a.id, normal)
            .map_err(|x| x.ctl())?;
        let base = AddRequest::new(
            cfg,
            lease,
            probe,
            Arc::new(StackLiveSet::new(stack)),
            Arc::new(FsLocalObjects::new(&stack.voldir)),
        );
        let (quiescing, exiting) = (Arc::clone(&self.quiescing), Arc::clone(&self.exiting));
        let cancelled = || {
            progress.is_cancelled()
                || quiescing.load(std::sync::atomic::Ordering::Acquire)
                || exiting.load(std::sync::atomic::Ordering::Acquire)
        };
        let step = |s: AddStep| progress.set_step(s.into());
        let ctl = AddCtl {
            cancel: &cancelled,
            step: &step,
        };
        let slot = retry_ambiguous(
            || {
                // The same request each time: a call after a stop past the
                // `EpochPut` intent continues the kept session and ignores it.
                let req = AddRequest {
                    cfg: base.cfg.clone(),
                    lease: base.lease.clone(),
                    probe: Arc::clone(&base.probe),
                    live: Arc::clone(&base.live),
                    local: Arc::clone(&base.local),
                    points: Arc::clone(&base.points),
                    eviction: Arc::clone(&base.eviction),
                };
                stack.run_add_with(req, &ctl)
            },
            &mut |wait| {
                tracing::warn!(volume = %a.name, wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX), "the add's last write has an unknown outcome; retrying");
                sleep_unless(wait, &cancelled)
            },
        )
        .map_err(|e| add_run_error(&e))?;
        tracing::info!(volume = %a.name, backend = %a.id, slot = slot.0, "backend added");
        let epoch = stack
            .add
            .with_finished(|f| AuthorityState::epoch(&f.authority).0)
            .ok_or_else(|| err(ErrorCode::Internal, "the add finished without a lease"))?;
        Ok(Response::BackendAdded(BackendAdded {
            id: a.id.clone(),
            // The durable role and the evictor are the tier run's (F): the
            // answer says what the operator asked for, and no evictor runs.
            tier: if a.keep_store {
                VolumeTier::Store
            } else {
                VolumeTier::Cache
            },
            epoch,
            evicting: false,
        }))
    }

    // ------------------------------------------------------------ volume import

    /// `volume import`: the library's import over the daemon's registry.
    pub(super) fn volume_import(&self, i: VolumeImport) -> Result<Response, CtlError> {
        let (backend_url, uuid) = split_import_url(&i.url)?;
        let id = import_backend_id(i.backend.as_deref(), self.backends.sole_id())?;
        if !self.backends.configured(&id) {
            return Err(FactoryError::NotConfigured { id }.ctl());
        }
        if lock(&self.registry).find(&i.name).is_some() {
            return Err(err(
                ErrorCode::Invalid,
                format!("a volume named {:?} exists", i.name),
            ));
        }
        let (progress, _registered) = self.register_progress_of(&i.name, ProgressKind::Import)?;
        progress.set_step(crate::stack::AttachStep::Import);
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let backend = self
            .backends
            .open(&id, &backend_url, BackendKind::Data, clock)
            .map_err(|x| x.ctl())?;
        let cred = i.credential.as_ref();
        let key_path = cred.and_then(|c| c.key_file.as_deref());
        let unlock = match (cred.and_then(|c| c.passphrase.as_ref()), key_path) {
            (Some(_), Some(_)) => {
                return Err(err(
                    ErrorCode::Invalid,
                    "give a passphrase or a key file, not both",
                ))
            }
            (Some(pw), None) => Some(Unlock::Passphrase(pw.expose())),
            (None, Some(path)) => Some(Unlock::KeyFilePath(std::path::Path::new(path))),
            (None, None) => None,
        };
        let declares_integrity =
            cred.and_then(|c| c.mode) == Some(lunix_iface::ctl::VolumeMode::Integrity);
        let credential = unlock.map(|u| {
            if declares_integrity {
                ImportCredential::Integrity(u)
            } else {
                ImportCredential::Key(u)
            }
        });
        let fingerprint = match cred.and_then(|c| c.fingerprint.as_deref()) {
            None => None,
            Some(hex) => Some(super::parse_fingerprint(hex)?),
        };
        let dir = std::path::Path::new(&i.dir);
        let req = ImportRequest {
            name: &i.name,
            dir,
            backend_url: &backend_url,
            volume: uuid,
            credential,
            fingerprint,
            pin: None,
            keyring_seq_seen: 0,
            force: i.force,
            at_commit: None,
            json: None,
        };
        let registrar = DaemonRegistrar {
            registry: &self.registry,
        };
        let ports = ImportPorts {
            backend: &backend,
            points: &NoImportPoints,
            registrar: &registrar,
            store: StoreOptions::default(),
        };
        let imported = import(&req, &ports).map_err(|x| import_error(&x))?;
        tracing::info!(volume = %i.name, uuid = %imported.volume, resumed = imported.resumed, "volume imported");
        let pk = peek(&imported.dir)?;
        Ok(Response::VolumeImported(VolumeImported {
            uuid: imported.volume.to_string(),
            tip_seq: pk.tip.map_or(0, |t| t.0),
            mode: VolumeMode::from(pk.desc.crypto_mode),
            // An imported volume's local half is a cache of the bucket (L2).
            tier: VolumeTier::Cache,
            index: ImportIndex::Lazy,
        }))
    }

    /// The `status` body of a volume that is being imported: it has no
    /// registry entry yet, so the progress cell is all there is.
    pub(super) fn importing_status(&self, name: &str) -> Option<VolumeStatusBody> {
        let cell = self.attach_progress_of(name)?;
        if cell.kind() != ProgressKind::Import {
            return None;
        }
        let VolumeState::Importing { step } = Self::progress_state(&cell) else {
            return None;
        };
        Some(VolumeStatusBody {
            name: name.to_owned(),
            // Unknown until the import has read the bucket.
            uuid: String::new(),
            state: VolumeState::Importing { step },
            size_bytes: 0,
            chunk_size: 0,
            mode: VolumeMode::Integrity,
            device: None,
            stats: Default::default(),
            space: Default::default(),
            throttle: Default::default(),
            journal_used: 0,
            journal_capacity: 0,
            journal_marks_written: 0,
            journal_marks_skipped: 0,
            write_path: Default::default(),
            locked_bytes: 0,
            last_commit_seq: 0,
            last_commit_ms: None,
            dedup_ratio: None,
            compression_ratio: None,
            rollback_floor: None,
            backend: None,
        })
    }
}

/// The volume registry as the import sees it.
struct DaemonRegistrar<'a> {
    registry: &'a std::sync::Mutex<crate::registry::Registry>,
}

impl Registrar for DaemonRegistrar<'_> {
    fn name_taken(&self, name: &str) -> Result<bool, lunix_iface::Error> {
        Ok(lock(self.registry).find(name).is_some())
    }

    fn uuid_registered(&self, volume: &VolumeUuid) -> Result<bool, lunix_iface::Error> {
        let uuid = volume.to_string();
        Ok(lock(self.registry).entries().iter().any(|e| e.uuid == uuid))
    }

    fn register(&self, entry: &Registration<'_>) -> Result<(), lunix_iface::Error> {
        let mut reg = lock(self.registry);
        let uuid = entry.volume.to_string();
        if reg.find(entry.name).is_some() || reg.entries().iter().any(|e| e.uuid == uuid) {
            return Err(lunix_iface::Error::AlreadyExists {
                what: "volume registry entry",
            });
        }
        reg.insert(RegistryEntry {
            name: entry.name.to_owned(),
            uuid,
            directory: entry.dir.to_string_lossy().into_owned(),
        })
        .map_err(|e| lunix_iface::Error::Io(std::io::Error::other(e.to_string())))?;
        reg.save()
            .map_err(|e| lunix_iface::Error::Io(std::io::Error::other(e.to_string())))
    }
}

/// The backend id of an import: the one asked for, else the only configured
/// one (design Q4); with several configured, or none, it is required.
fn import_backend_id(asked: Option<&str>, sole: Option<String>) -> Result<String, CtlError> {
    match (asked, sole) {
        (Some(id), _) => Ok(id.to_owned()),
        (None, Some(only)) => Ok(only),
        (None, None) => Err(err(
            ErrorCode::Invalid,
            "give the backend id (--backend ID): the host does not configure exactly one",
        )),
    }
}

/// `s3://bucket/prefix/<uuid>` is the backend `s3://bucket/prefix` and the
/// volume `<uuid>`. The backend URL is the normalised form, as a `backend add`
/// URL is.
fn split_import_url(url: &str) -> Result<(String, VolumeUuid), CtlError> {
    let bad = |why: &str| err(ErrorCode::Invalid, format!("import url: {why}"));
    // Refuses userinfo, query and fragment before the text is looked at.
    let (_, normal) = normalise(url).map_err(|x| err(ErrorCode::Invalid, x.to_string()))?;
    let (head, last) = normal
        .rsplit_once('/')
        .ok_or_else(|| bad("expected s3://bucket[/prefix]/<volume uuid>"))?;
    let uuid: VolumeUuid = last
        .parse()
        .map_err(|_| bad("the last path segment is not a volume uuid"))?;
    // The bucket is what is left of the scheme: `s3://<uuid>` names no bucket.
    if head.strip_prefix("s3://").is_none() {
        return Err(bad("expected s3://bucket[/prefix]/<volume uuid>"));
    }
    Ok((head.to_owned(), uuid))
}

/// Runs `run` again while it stops with an unknown outcome (`Ambiguous`), at
/// most [`AMBIGUOUS_RETRIES`] times, after a backoff of 1, 2 and 4 seconds
/// (design carry 22). `wait` sleeps and answers false when the wait was
/// cancelled, which ends the add as [`AddRunError::Cancelled`]. Every other
/// answer, and the fourth `Ambiguous`, is returned as it is: the session is
/// kept, and the next call continues it.
fn retry_ambiguous<T>(
    mut run: impl FnMut() -> Result<T, AddRunError>,
    wait: &mut dyn FnMut(Duration) -> bool,
) -> Result<T, AddRunError> {
    let mut retries = 0u32;
    loop {
        match run() {
            Err(AddRunError::Stuck(StuckReason::Ambiguous)) if retries < AMBIGUOUS_RETRIES => {
                let backoff = AMBIGUOUS_BACKOFF * 2u32.pow(retries);
                retries += 1;
                if !wait(backoff) {
                    return Err(AddRunError::Cancelled);
                }
            }
            other => return other,
        }
    }
}

/// A wait that ends early when `cancelled`; false when it did.
fn sleep_unless(total: Duration, cancelled: &dyn Fn() -> bool) -> bool {
    let end = std::time::Instant::now() + total;
    loop {
        if cancelled() {
            return false;
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(BACKOFF_SLICE));
    }
}

/// The control error of an add that stopped (design 2.2, carries 23 and 30).
pub(crate) fn add_run_error(e: &AddRunError) -> CtlError {
    let (code, text) = match e {
        AddRunError::Add(AddError::Lease(AcquireError::LeaseStale { lease_epoch, floor })) => (
            ErrorCode::LeaseStale,
            crate::stack::lease_stale_text(lease_epoch.0, floor.0),
        ),
        AddRunError::Add(a) => (add_error_code(a), e.to_string()),
        AddRunError::Stuck(reason) => (
            match reason {
                StuckReason::Ambiguous | StuckReason::ClaimStarved | StuckReason::LeaseUnfit => {
                    ErrorCode::Busy
                }
                StuckReason::Fenced => ErrorCode::LeaseHeld,
                StuckReason::NeedsReconcile
                | StuckReason::AuthorityMoved
                | StuckReason::OccupantNotChild
                | StuckReason::ConfigSlotOccupied => ErrorCode::Invalid,
            },
            format!("{e}; run backend add again once the cause is gone (the session is kept)"),
        ),
        AddRunError::NoProgress => (ErrorCode::Internal, e.to_string()),
        AddRunError::NotRunnable(_) => (ErrorCode::Busy, e.to_string()),
        AddRunError::ClockMismatch => (ErrorCode::Internal, e.to_string()),
        AddRunError::Cancelled => (ErrorCode::Busy, "shutting down".to_owned()),
    };
    err(code, text)
}

fn add_error_code(e: &AddError) -> ErrorCode {
    match e {
        // The mark's roots disagree with the window the add publishes: a
        // defect of the daemon, not a request the client got wrong.
        AddError::NotClosed(ClosureGap::WindowRootNotMarked { .. }) => ErrorCode::Internal,
        // A gap that waiting does not lift (the same mark gives the same
        // answer until a pin is dropped or a root ages out) must not read as
        // "ask again".
        AddError::NotClosed(g) if g.is_structural() => ErrorCode::Invalid,
        AddError::Url(_)
        | AddError::NotLocalOnly { .. }
        | AddError::EmptyLocalChain
        | AddError::UnsyncedMaxZero
        | AddError::PlainNeedsAck
        | AddError::LeanKeyedVolume { .. }
        | AddError::DoctorRefused { .. }
        | AddError::DoctorWarnings
        | AddError::BucketNotEmpty { .. }
        | AddError::CommitSlotDiffers { .. }
        | AddError::KeyringConflict
        | AddError::ForeignObject { .. }
        | AddError::SizeMismatch { .. }
        | AddError::PastTheFlip
        | AddError::ResumeMismatch { .. }
        | AddError::Intent(_) => ErrorCode::Invalid,
        AddError::OtherAddInProgress { .. }
        | AddError::SpaceNotOpen { .. }
        | AddError::ReacquireExhausted { .. }
        | AddError::BarrierNeverConverges { .. }
        | AddError::NotClosed(_)
        | AddError::Hold(_)
        | AddError::Aborted => ErrorCode::Busy,
        AddError::Lease(a) => match a {
            AcquireError::LeaseHeld { .. } => ErrorCode::LeaseHeld,
            AcquireError::LeaseStale { .. } => ErrorCode::LeaseStale,
            AcquireError::EpochExhausted { .. } | AcquireError::Config(_) => ErrorCode::Invalid,
            AcquireError::Ambiguous { .. } | AcquireError::Starved { .. } => ErrorCode::Busy,
            AcquireError::Store(s) if lunix_s3::is_transient(s) => ErrorCode::BucketUnreachable,
            AcquireError::Store(_)
            | AcquireError::Own(_)
            | AcquireError::Audit(_)
            | AcquireError::Unauthenticated(_) => ErrorCode::Io,
        },
        AddError::Store(s) | AddError::DoctorFailed(s) if lunix_s3::is_transient(s) => {
            ErrorCode::BucketUnreachable
        }
        AddError::Store(_)
        | AddError::DoctorFailed(_)
        | AddError::Local(_)
        | AddError::LocalObjectMissing { .. }
        | AddError::Eviction(_) => ErrorCode::Io,
        AddError::ReacquireAfterArming
        | AddError::AbortRefused
        | AddError::AbandonRefused { .. }
        | AddError::NotLeased
        | AddError::OutOfOrder { .. }
        | AddError::NotWired { .. }
        | AddError::Invariant { .. }
        | AddError::NotClaiming { .. }
        | AddError::Claim(_)
        | AddError::Control { .. }
        | AddError::Confirm(_)
        | AddError::Arm(_)
        | AddError::Publish(_)
        | AddError::PublisherStopped { .. }
        | AddError::Point(_) => ErrorCode::Internal,
    }
}

/// The control error of an import that stopped.
pub(crate) fn import_error(e: &ImportError) -> CtlError {
    use lunix_iface::ctl::unsupported;
    let code = match e {
        ImportError::Unsupported { .. } => {
            return err(ErrorCode::Unsupported, unsupported::IMPORT_AT_COMMIT)
        }
        ImportError::Url(_)
        | ImportError::WrongVolume { .. }
        | ImportError::Descriptor(_)
        | ImportError::LocalKeyringRejected(_)
        | ImportError::KeyringFork
        | ImportError::LeanKeyed { .. }
        | ImportError::NoConfig
        | ImportError::Detached
        | ImportError::AuthorityUrlMismatch { .. }
        | ImportError::AuthorityUnknown { .. }
        | ImportError::VolumeExists { .. }
        | ImportError::ScratchNotDirectory
        | ImportError::RegisteredMeanwhile { .. } => ErrorCode::Invalid,
        ImportError::NoVolume(_) => ErrorCode::NotFound,
        ImportError::Attach(a) => super::attach_error_code(a),
        ImportError::Chain(c) => return crate::stack::chain_ctl(c),
        ImportError::Store { source, .. } if lunix_s3::is_transient(source) => {
            ErrorCode::BucketUnreachable
        }
        ImportError::ConfigUnstable { .. } => ErrorCode::BucketUnreachable,
        ImportError::Store { .. } | ImportError::Io { .. } | ImportError::Register(_) => {
            ErrorCode::Io
        }
        ImportError::Busy { .. } => ErrorCode::Busy,
        ImportError::Point(_) => ErrorCode::Internal,
    };
    err(code, e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "11111111-2222-4333-8444-555555555555";

    #[test]
    fn the_import_url_splits_into_the_backend_and_the_volume() {
        let (b, u) = split_import_url(&format!("s3://bkt/pre/fix/{UUID}")).expect("splits");
        assert_eq!(b, "s3://bkt/pre/fix");
        assert_eq!(u.to_string(), UUID);
        let (b, _) = split_import_url(&format!("s3://bkt/{UUID}/")).expect("trailing slash");
        assert_eq!(b, "s3://bkt");
        // The backend URL is the normalised form (review E NIT): a stray
        // slash in front of the prefix does not reach the CONFIG compare.
        let (b, u) = split_import_url(&format!("s3://bkt//pre/{UUID}")).expect("stray slash");
        assert_eq!(b, "s3://bkt/pre");
        assert_eq!(u.to_string(), UUID);
        for bad in [
            "s3://bkt/pre".to_owned(),
            format!("s3://{UUID}"),
            format!("s3://u:p@bkt/{UUID}"),
            format!("s3://bkt/{UUID}?x=1"),
            "s3://bkt/not-a-uuid".to_owned(),
        ] {
            let e = split_import_url(&bad).expect_err(&bad);
            assert_eq!(e.code, ErrorCode::Invalid, "{bad}");
        }
    }

    fn ambiguous() -> Result<u32, AddRunError> {
        Err(AddRunError::Stuck(StuckReason::Ambiguous))
    }

    /// Carry 22: an unknown outcome is retried 3 times with 1, 2 and 4
    /// seconds of backoff; the fourth is the caller's (`Busy`), and anything
    /// else is never retried.
    #[test]
    fn add_ambiguous_put_retries() {
        let (mut runs, mut waits) = (0u32, Vec::new());
        let r = retry_ambiguous(
            || {
                runs += 1;
                if runs == 3 {
                    Ok(runs)
                } else {
                    ambiguous()
                }
            },
            &mut |w| {
                waits.push(w);
                true
            },
        );
        assert_eq!(r.expect("the third run went through"), 3);
        assert_eq!(waits, [Duration::from_secs(1), Duration::from_secs(2)]);

        let (mut runs, mut waits) = (0u32, Vec::new());
        let r = retry_ambiguous(
            || {
                runs += 1;
                ambiguous()
            },
            &mut |w| {
                waits.push(w);
                true
            },
        );
        assert_eq!(runs, 4, "the first run and three retries");
        assert_eq!(
            waits,
            [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4)
            ]
        );
        let e = add_run_error(&r.expect_err("still stuck"));
        assert_eq!(e.code, ErrorCode::Busy);

        // A typed refusal is not retried, and a cancelled backoff ends the add.
        let mut runs = 0u32;
        let r = retry_ambiguous(
            || {
                runs += 1;
                Err::<u32, _>(AddRunError::Stuck(StuckReason::Fenced))
            },
            &mut |_| true,
        );
        assert_eq!((runs, r.is_err()), (1, true));
        let r = retry_ambiguous(ambiguous, &mut |_| false);
        assert!(matches!(r, Err(AddRunError::Cancelled)), "{r:?}");
    }

    /// Carries 23 and 30: every stop of an add has a code, and an unknown
    /// outcome never reads as a refusal.
    #[test]
    fn add_stop_reasons_and_errors_are_typed() {
        let stuck = |r| add_run_error(&AddRunError::Stuck(r)).code;
        assert_eq!(stuck(StuckReason::Ambiguous), ErrorCode::Busy);
        assert_eq!(stuck(StuckReason::ClaimStarved), ErrorCode::Busy);
        assert_eq!(stuck(StuckReason::LeaseUnfit), ErrorCode::Busy);
        assert_eq!(stuck(StuckReason::Fenced), ErrorCode::LeaseHeld);
        assert_eq!(stuck(StuckReason::NeedsReconcile), ErrorCode::Invalid);
        assert_eq!(stuck(StuckReason::AuthorityMoved), ErrorCode::Invalid);
        assert_eq!(stuck(StuckReason::OccupantNotChild), ErrorCode::Invalid);
        assert_eq!(stuck(StuckReason::ConfigSlotOccupied), ErrorCode::Invalid);
        let add = |e| add_run_error(&AddRunError::Add(e)).code;
        assert_eq!(add(AddError::PlainNeedsAck), ErrorCode::Invalid);
        assert_eq!(add(AddError::UnsyncedMaxZero), ErrorCode::Invalid);
        assert_eq!(
            add(AddError::OtherAddInProgress {
                backend_id: "b".into()
            }),
            ErrorCode::Busy
        );
        assert_eq!(
            add(AddError::BucketNotEmpty { what: "k".into() }),
            ErrorCode::Invalid
        );
        // Of the closure refusals of the barrier, the transient ones are
        // "ask again"; the structural ones are not.
        assert_eq!(
            add(AddError::NotClosed(ClosureGap::MarkAtOtherTip {
                mark: 3,
                tip: 4
            })),
            ErrorCode::Busy
        );
        assert_eq!(
            add(AddError::NotClosed(ClosureGap::Unresolved { entries: 1 })),
            ErrorCode::Busy
        );
        assert_eq!(
            add(AddError::NotClosed(ClosureGap::WindowRootNotMarked {
                seq: 3
            })),
            ErrorCode::Internal
        );
        assert_eq!(
            add(AddError::NotClosed(ClosureGap::OrphanCopy {
                hinted: "segments/a".into(),
                copy: "segments/b".into()
            })),
            ErrorCode::Invalid
        );
        assert_eq!(add_run_error(&AddRunError::Cancelled).code, ErrorCode::Busy);
        assert_eq!(
            add_run_error(&AddRunError::NotRunnable("x")).code,
            ErrorCode::Busy
        );
        // A stuck add tells the operator it can run again.
        assert!(add_run_error(&AddRunError::Stuck(StuckReason::Ambiguous))
            .message
            .contains("run backend add again"));
    }

    /// Design Q4 (review E NIT): the import's backend id is the one asked for,
    /// else the only configured one, else required (never a silent `main`).
    #[test]
    fn the_import_backend_id_is_the_only_configured_one_else_required() {
        assert_eq!(
            import_backend_id(Some("x"), Some("y".into())).expect("asked"),
            "x"
        );
        assert_eq!(
            import_backend_id(None, Some("only".into())).expect("the only one"),
            "only"
        );
        let e = import_backend_id(None, None).expect_err("several or none: required");
        assert_eq!(e.code, ErrorCode::Invalid);
        assert!(e.message.contains("--backend"), "{}", e.message);
    }

    /// Review E NIT (design 2.2): a stale lease met by `backend add` names the
    /// by-hand recovery, as the attach's answer does.
    #[test]
    fn a_stale_lease_in_an_add_names_the_recovery() {
        use lunix_format::Epoch;
        let e = add_run_error(&AddRunError::Add(AddError::Lease(
            AcquireError::LeaseStale {
                lease_epoch: Epoch(1),
                floor: Epoch(5),
            },
        )));
        assert_eq!(e.code, ErrorCode::LeaseStale);
        assert!(
            e.message.contains("delete the stale `lease` object"),
            "{}",
            e.message
        );
    }
}
