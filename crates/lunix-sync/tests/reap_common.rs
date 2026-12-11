//! Shared fixtures of the M14 reaper tests (run B): a confirmed owner on the
//! fault store whose lease, backend and bucket share one virtual clock, a
//! recording `Prep`, and small helpers. A test binary that uses this file
//! declares `mod chain_common; mod lease_common; mod reap_common;`.
#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use lunix_format::{CommitSeq, CryptoMode, ObjId, TimeMs};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::gc::RemoteKey;
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, Result};
use lunix_s3::{Backend, BackendConfig, Lane};
use lunix_s3fault::{Bucket, OpKind};
use lunix_sync::chain::Claimed;
use lunix_sync::lease::{AcquireMode, Authority};
use lunix_sync::reap::{Prep, ReapPoints, Reaper, ReaperBuilder};
use lunix_testkit::store::MemStore;

use crate::chain_common::{fast_config, shared_rt, volume_uuid, Env, Vol, PREFIX};
use crate::lease_common::{floor, Host, Rig, BASE_WALL};

pub fn seg(n: u64) -> String {
    format!("segments/{:016x}", ObjId::new(1, n).expect("id").raw())
}

pub fn pack(n: u64) -> String {
    format!("map/{:016x}", ObjId::new(1, n).expect("id").raw())
}

pub fn run_key(n: u64) -> String {
    format!("index/{:016x}", ObjId::new(1, n).expect("id").raw())
}

pub fn commit_key(seq: u64) -> String {
    lunix_format::paths::commit(CommitSeq(seq))
}

pub fn rk(rel: &str) -> RemoteKey {
    RemoteKey::new(rel).expect("a valid key")
}

/// One owner: its lease, the confirmed claim, a backend on the shared virtual
/// clock, and the fault-store handle that counts what the owner sent.
pub struct ReapRig {
    pub rig: Rig,
    pub host: Host,
    pub auth: Authority,
    pub claimed: Arc<Claimed>,
    pub backend: Backend,
    pub clock: Arc<dyn Clock>,
    pub manual: Arc<ManualClock>,
    pub bucket: Arc<Bucket>,
    /// The volume directory whose rollback floor the deleter reads. The floor
    /// stands at commit 1000, as a claim leaves it (`floor_at` moves it).
    pub dir: Arc<MemStore>,
}

impl ReapRig {
    pub fn new(mode: CryptoMode) -> Self {
        Self::with(mode, true)
    }

    /// The owner of a volume; `confirm: false` leaves the authority
    /// `Claiming` (the claim exists, the token is not yet heard).
    pub fn with(mode: CryptoMode, confirm: bool) -> Self {
        let manual = Arc::new(ManualClock::new(TimeMs(BASE_WALL)));
        let clock: Arc<dyn Clock> = manual.clone();
        let bucket = Bucket::builder().clock(clock.clone()).build();
        let rig = Rig {
            vol: Vol::new(mode, 21),
            env: Env::with_bucket(bucket.clone()),
            clock: manual.clone(),
        };
        let host = rig.host("owner");
        let auth = rig
            .acquire(&host, floor(1, 0), AcquireMode::Normal)
            .expect("acquire");
        let claimed = Arc::new(if confirm {
            rig.claim_and_confirm(&host, &auth)
        } else {
            rig.claim(&host, &auth)
        });
        let backend = Self::backend_on(&host, &clock);
        let dir = Arc::new(MemStore::new());
        floor_at(&dir, 1000);
        Self {
            dir,
            rig,
            host,
            auth,
            claimed,
            backend,
            clock,
            manual,
            bucket,
        }
    }

    /// A backend over the owner's fault handle on `clock`.
    pub fn backend_on(host: &Host, clock: &Arc<dyn Clock>) -> Backend {
        Backend::from_store(
            "chain",
            PREFIX,
            host.handle.clone(),
            shared_rt().handle().clone(),
            BackendConfig {
                clock: clock.clone(),
                ..fast_config()
            },
        )
        .expect("backend")
        .for_volume(&volume_uuid())
    }

    pub fn builder(&self) -> ReaperBuilder {
        Reaper::builder(
            volume_uuid(),
            self.backend.clone(),
            self.auth.clone(),
            self.claimed.clone(),
            self.dir.clone(),
        )
    }

    /// A builder over another volume directory (a floor of its own).
    pub fn builder_dir(&self, dir: Arc<dyn lunix_iface::store::VolumeDir>) -> ReaperBuilder {
        Reaper::builder(
            volume_uuid(),
            self.backend.clone(),
            self.auth.clone(),
            self.claimed.clone(),
            dir,
        )
    }

    /// A builder over another backend.
    pub fn builder_with_backend(&self, backend: Backend) -> ReaperBuilder {
        Reaper::builder(
            volume_uuid(),
            backend,
            self.auth.clone(),
            self.claimed.clone(),
            self.dir.clone(),
        )
    }

    pub fn reaper(&self) -> Reaper {
        self.builder().build().expect("reaper")
    }

    /// Puts a small object at the volume-relative `rel`.
    pub fn put(&self, rel: &str) {
        let key = self.backend.volume_key(rel).expect("key");
        self.backend
            .put_plain(&key, Bytes::from_static(b"object"), Lane::Bulk)
            .expect("put");
    }

    pub fn exists(&self, rel: &str) -> bool {
        let key = self.backend.volume_key(rel).expect("key");
        match self.backend.head(&key) {
            Ok(_) => true,
            Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => false,
            Err(e) => panic!("head {rel}: {e}"),
        }
    }

    /// DELETE requests the owner's handle has made.
    pub fn deletes(&self) -> usize {
        self.host.handle.calls(OpKind::Delete, "") + self.host.handle.calls(OpKind::DeleteBatch, "")
    }

    /// The monotonic time the lease is valid until.
    pub fn valid_until(&self) -> Duration {
        self.auth.valid_until().expect("a live owner")
    }
}

type KeyHook = Arc<dyn Fn(&RemoteKey) + Send + Sync>;
type PointHook = Box<dyn Fn(&'static str) + Send>;

/// A `Prep` that records what it is asked, can fail one key and can run a
/// hook inside `prepare` (a long prep: the clock moves, the lease changes).
#[derive(Default)]
pub struct RecPrep {
    pub log: Mutex<Vec<String>>,
    pub fail: Mutex<HashSet<String>>,
    /// Keys whose `sending` answers false (the tier's mark is gone).
    pub refuse_sending: Mutex<HashSet<String>>,
    pub hook: Mutex<Option<KeyHook>>,
}

impl RecPrep {
    pub fn events(&self) -> Vec<String> {
        self.log.lock().expect("log").clone()
    }

    pub fn count(&self, what: &str) -> usize {
        self.events().iter().filter(|e| e.starts_with(what)).count()
    }

    pub fn fail_key(&self, rel: &str) {
        self.fail.lock().expect("fail").insert(rel.to_owned());
    }

    pub fn on_prepare(&self, f: impl Fn(&RemoteKey) + Send + Sync + 'static) {
        *self.hook.lock().expect("hook") = Some(Arc::new(f));
    }
}

impl Prep for RecPrep {
    fn prepare(&self, key: &RemoteKey) -> Result<()> {
        self.log
            .lock()
            .expect("log")
            .push(format!("prepare:{}", key.as_str()));
        // Cloned out: a hook that blocks must not hold the lock.
        let hook = self.hook.lock().expect("hook").clone();
        if let Some(hook) = hook {
            hook(key);
        }
        if self.fail.lock().expect("fail").contains(key.as_str()) {
            return Err(Error::Refused { why: "prep failed" });
        }
        Ok(())
    }

    fn sending(&self, key: &RemoteKey) -> bool {
        self.log
            .lock()
            .expect("log")
            .push(format!("sending:{}", key.as_str()));
        !self
            .refuse_sending
            .lock()
            .expect("refuse")
            .contains(key.as_str())
    }

    fn cancel(&self, key: &RemoteKey) {
        self.log
            .lock()
            .expect("log")
            .push(format!("cancel:{}", key.as_str()));
    }
}

/// Fails (a crash) at one named point, once, and counts every hit.
pub struct CrashAt {
    pub name: &'static str,
    pub fired: AtomicBool,
    pub hits: Mutex<Vec<&'static str>>,
    pub hook: Mutex<Option<PointHook>>,
}

impl CrashAt {
    pub fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            fired: AtomicBool::new(false),
            hits: Mutex::new(Vec::new()),
            hook: Mutex::new(None),
        })
    }

    /// A hook that never fails: it records the hits and runs `f` at each.
    pub fn watching(f: impl Fn(&'static str) + Send + 'static) -> Arc<Self> {
        let at = Self::new("");
        *at.hook.lock().expect("hook") = Some(Box::new(f));
        at
    }

    pub fn hit_names(&self) -> Vec<&'static str> {
        self.hits.lock().expect("hits").clone()
    }
}

impl ReapPoints for CrashAt {
    fn hit(&self, name: &'static str) -> Result<()> {
        self.hits.lock().expect("hits").push(name);
        if let Some(hook) = self.hook.lock().expect("hook").as_ref() {
            hook(name);
        }
        if name == self.name && !self.fired.swap(true, Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        Ok(())
    }
}

/// Records a rollback floor at commit `seq` in `dir` (raise-only).
pub fn floor_at(dir: &MemStore, seq: u64) {
    use lunix_format::local::RollbackFloor;
    use lunix_iface::store::VolumeDir;
    dir.raise_rollback_floor(&RollbackFloor {
        max_commit_seq: CommitSeq(seq),
        tip_hash: [1; 32],
    })
    .expect("floor");
}
