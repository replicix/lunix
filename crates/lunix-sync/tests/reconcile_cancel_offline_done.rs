//! Fable m16ifix S2: the attach driver tells the host of every finished offline
//! run (`AttachHost::offline_done`) at once, once per run, before the next step
//! of the attach, so a host can write the audit line of what the run discarded
//! even when a later step fails. Over the real driver and a disk host; the
//! engine is the control-commit part of the real one (approximation, stated).

mod chain_common;
mod lease_common;
mod publish_common;

#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/reconcile.rs"]
mod fx;
#[path = "import_common/attach.rs"]
mod host;
#[path = "import_common/policy.rs"]
mod policy;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::CryptoMode;
use lunix_store::RealFs;
use lunix_sync::chain::NoPoints as NoClaimPoints;
use lunix_sync::lease::{AttachFloor, Authority};
use lunix_sync::reconcile::{
    attach, AttachDeps, AttachHost, Attached, Audit, Opened, ReconcileError, ReconcilePoints,
};

use fx::*;
use host::*;

const CHUNK: u32 = 16_384;

struct NoPts;

impl ReconcilePoints for NoPts {
    fn hit(&self, _name: &'static str) -> lunix_iface::Result<()> {
        Ok(())
    }
}

/// A disk host that notes `offline_done` among the driver's other calls, and
/// can fail the open of the engine (a later step of the attach).
struct Noting<'w> {
    inner: DiskHost<'w>,
    /// The calls in order: "quiesce", "offline_done:<journal bytes>", "open".
    calls: Arc<Mutex<Vec<String>>>,
    fail_open: bool,
    auth: Option<Authority>,
}

impl<'w> Noting<'w> {
    fn new(inner: DiskHost<'w>, fail_open: bool) -> Self {
        Self {
            inner,
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_open,
            auth: None,
        }
    }

    fn note(&self, what: String) {
        self.calls.lock().expect("calls").push(what);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }
}

impl AttachHost for Noting<'_> {
    fn unsynced_max(&self) -> u64 {
        self.inner.unsynced_max()
    }
    fn shares_one_clock(&self) -> bool {
        self.inner.shares_one_clock()
    }
    fn lease_call_cap(&self) -> Duration {
        self.inner.lease_call_cap()
    }
    fn acquire(&mut self, floor: AttachFloor) -> Result<Authority, ReconcileError> {
        let a = self.inner.acquire(floor)?;
        self.auth = Some(a.clone());
        Ok(a)
    }
    fn quiesce(&mut self) -> Result<(), ReconcileError> {
        self.note("quiesce".to_owned());
        self.inner.quiesce()
    }
    fn open(&mut self, auth: &Authority) -> Result<Opened, ReconcileError> {
        self.note("open".to_owned());
        if self.fail_open {
            return Err(ReconcileError::Precondition {
                why: "the test fails the open",
            });
        }
        self.inner.open(auth)
    }
    fn offline_done(&mut self, audit: &Audit) {
        self.note(format!("offline_done:{}", audit.aside.len()));
    }
    fn offline_failed(&mut self, discarded: &Audit) {
        self.note(format!("offline_failed:{}", discarded.aside.len()));
    }
    fn abandon(&mut self, opened: Opened) {
        self.inner.abandon(opened);
    }
}

/// Ends the run with an error at the `n`-th hit of one named point.
struct KillAt {
    name: &'static str,
    hits: std::sync::atomic::AtomicU32,
    n: u32,
}

impl ReconcilePoints for KillAt {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if name == self.name
            && self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == self.n
        {
            return Err(lunix_iface::Error::Refused { why: "killed" });
        }
        Ok(())
    }
}

fn run(host: &mut Noting<'_>) -> Result<Attached, ReconcileError> {
    run_points(host, &NoPts)
}

fn run_points(
    host: &mut Noting<'_>,
    points: &dyn ReconcilePoints,
) -> Result<Attached, ReconcileError> {
    let w = host.inner.w;
    let (_, normal) = lunix_sync::backendadd::url::normalise(&w.url).expect("the bucket url");
    let backend = host.inner.backend.clone();
    let dir = host.inner.dir.clone();
    let out = attach(
        &AttachDeps {
            dir: &dir,
            meta: w.crypto.meta().clone(),
            store: build::store_options(Arc::new(RealFs)),
            codec: w.codec(),
            backend: &backend,
            volume: w.uuid(),
            volume_hash: vol_hash(w),
            normal_url: &normal,
            force: false,
            points,
            claim_points: &NoClaimPoints,
            drain_bound: Duration::from_secs(3600),
        },
        host,
    );
    if let Some(a) = host.auth.take() {
        // The host's duty on an `Err`, and harmless after an `Ok` of a test.
        a.stop_renewer();
        let _ = a.release();
    }
    out
}

/// A stale volume goes offline once: the host hears of the run once, after the
/// quiesce and before the engine opens.
#[test]
fn offline_done_is_called_once_per_finished_run_before_the_open() {
    let w = Bucket::new(CryptoMode::Integrity, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::DivergedFull);
    assert!(
        !s.aside.is_empty(),
        "state exists: the run sets commits aside"
    );
    let mut h = Noting::new(DiskHost::new(&w, &s.dir, "a", new_clock()), false);
    let a = run(&mut h).expect("attach");
    assert_eq!(a.audits.len(), 1, "state exists: one offline run");
    assert_eq!(
        h.calls(),
        [
            "quiesce".to_owned(),
            format!("offline_done:{}", s.aside.len()),
            "open".to_owned()
        ],
    );
}

/// The error path: a run that discarded and then a step that fails still told
/// the host, so the audit line exists.
#[test]
fn offline_done_precedes_a_failing_later_step() {
    let w = Bucket::new(CryptoMode::Integrity, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::DivergedFull);
    let mut h = Noting::new(DiskHost::new(&w, &s.dir, "a", new_clock()), true);
    let err = run(&mut h).expect_err("the open fails");
    assert!(matches!(err, ReconcileError::Precondition { .. }), "{err}");
    assert_eq!(
        h.calls(),
        [
            "quiesce".to_owned(),
            format!("offline_done:{}", s.aside.len()),
            "open".to_owned()
        ],
        "the hook ran before the failing open"
    );
}

/// Kfix SHOULD 6: an offline run that fails after it discarded something tells
/// the host what went, before the error leaves the driver (the host writes the
/// line `then: failed`). The run is ended at its second set-aside step, so the
/// audit holds the first commit only: each step records before the next one
/// runs. The host's own line is checked in lunixd (`attach_tests`).
#[test]
fn a_failing_offline_run_tells_the_host_what_it_discarded() {
    let w = Bucket::new(CryptoMode::Integrity, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::DivergedFull);
    assert!(
        s.aside.len() >= 2,
        "state exists: the run sets at least two commits aside: {}",
        s.aside.len()
    );
    let mut h = Noting::new(DiskHost::new(&w, &s.dir, "a", new_clock()), false);
    let kill = KillAt {
        name: "reconcile.after_aside",
        hits: std::sync::atomic::AtomicU32::new(0),
        n: 1,
    };
    let err = run_points(&mut h, &kill).expect_err("the run is killed after the first aside");
    assert!(matches!(err, ReconcileError::Point(_)), "{err}");
    assert_eq!(
        h.calls(),
        ["quiesce".to_owned(), "offline_failed:1".to_owned()],
        "the host heard of the one commit set aside, and no engine opened"
    );
}
