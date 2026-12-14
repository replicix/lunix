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
    /// What the driver handed to `offline_failed`, in order.
    failed: Vec<Audit>,
}

impl<'w> Noting<'w> {
    fn new(inner: DiskHost<'w>, fail_open: bool) -> Self {
        Self {
            inner,
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_open,
            auth: None,
            failed: Vec::new(),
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
        self.failed.push(discarded.clone());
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
    run_with(host, points, Arc::new(RealFs))
}

/// The real file system, except that one operation fails on one directory
/// (nothing is changed by the failing call itself: a `sync` after a rename
/// fails with the rename done, an `unlink` fails with the file in place).
#[derive(Debug)]
struct FailFs {
    sync_dir: Option<&'static str>,
    unlink_in: Option<&'static str>,
}

fn dir_is(path: &std::path::Path, name: &str) -> bool {
    path.file_name().is_some_and(|n| n == name)
}

impl lunix_store::FsOps for FailFs {
    fn fdatasync(&self, file: &std::fs::File) -> std::io::Result<()> {
        RealFs.fdatasync(file)
    }
    fn rename(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
        noreplace: bool,
    ) -> std::io::Result<()> {
        RealFs.rename(from, to, noreplace)
    }
    fn fsync_dir(&self, dir: &std::path::Path) -> std::io::Result<()> {
        if self.sync_dir.is_some_and(|n| dir_is(dir, n)) {
            return Err(std::io::Error::other("the test fails this sync"));
        }
        RealFs.fsync_dir(dir)
    }
    fn unlink(&self, path: &std::path::Path) -> std::io::Result<()> {
        if self
            .unlink_in
            .is_some_and(|n| path.parent().is_some_and(|p| dir_is(p, n)))
        {
            return Err(std::io::Error::other("the test fails this unlink"));
        }
        RealFs.unlink(path)
    }
}

fn run_with(
    host: &mut Noting<'_>,
    points: &dyn ReconcilePoints,
    fs: Arc<dyn lunix_store::FsOps>,
) -> Result<Attached, ReconcileError> {
    let w = host.inner.w;
    let (_, normal) = lunix_sync::backendadd::url::normalise(&w.url).expect("the bucket url");
    let backend = host.inner.backend.clone();
    let dir = host.inner.dir.clone();
    let out = attach(
        &AttachDeps {
            dir: &dir,
            meta: w.crypto.meta().clone(),
            store: build::store_options(fs),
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
/// line `then: failed`). The run is ended after its first set-aside step, so the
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

/// Kfix2 SHOULD 5: each destructive step records before it destroys. The
/// journal removal fails at the directory sync, after the files are gone:
/// the failed line still carries the journal bytes (a mutant that records the
/// scan after the removal reports none).
#[test]
fn a_failing_journal_removal_still_reports_the_journal_it_scanned() {
    let w = Bucket::new(CryptoMode::Integrity, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::DivergedFull);
    seed_state(&w, &s.dir);
    let mut h = Noting::new(DiskHost::new(&w, &s.dir, "a", new_clock()), false);
    let fs = FailFs {
        sync_dir: Some("journal"),
        unlink_in: None,
    };
    let err = run_with(&mut h, &NoPts, Arc::new(fs)).expect_err("the journal sync fails");
    assert!(matches!(err, ReconcileError::Local { .. }), "{err}");
    assert_eq!(h.failed.len(), 1, "the host heard of the failed run once");
    let j = h.failed[0].journal;
    assert_eq!(j.files, 3, "state exists: the scan saw the ring files");
    assert_eq!(j.bytes, 4096 + 4096 + 512);
}

/// A set-aside that fails at the directory sync after the rename is in the
/// failed line (recorded before the move).
#[test]
fn a_set_aside_that_fails_after_the_rename_is_reported() {
    let w = Bucket::new(CryptoMode::Integrity, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::DivergedFull);
    let mut h = Noting::new(DiskHost::new(&w, &s.dir, "a", new_clock()), false);
    let fs = FailFs {
        sync_dir: Some("commits"),
        unlink_in: None,
    };
    let err = run_with(&mut h, &NoPts, Arc::new(fs)).expect_err("the commit directory sync fails");
    assert!(matches!(err, ReconcileError::Local { .. }), "{err}");
    assert_eq!(h.failed.len(), 1);
    assert_eq!(
        h.failed[0].aside.len(),
        1,
        "the commit that was moved before the failed sync is reported"
    );
    // The rename did happen: the commit is at the aside name, not at its own.
    let name = format!("{:016x}", h.failed[0].aside[0].seq.0);
    let commits = s.dir.join("state").join("commits");
    assert!(
        commits.join(format!("{name}.aside")).exists(),
        "the commit is at the aside location"
    );
    assert!(
        !commits.join(&name).exists(),
        "nothing is left at the commit's own name"
    );
}

/// A segment delete that fails is in the failed line (recorded before the
/// delete: an upper bound).
#[test]
fn a_segment_delete_that_fails_is_reported() {
    let w = Bucket::new(CryptoMode::Integrity, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::DivergedFull);
    // A local segment no FULL names: the run deletes it.
    let stray = {
        use lunix_format::{ChunkId, Codec, ExtentKind, Level};
        use lunix_iface::crypto::EncodingDesc;
        use lunix_iface::store::SegmentStore;
        let vol = build::open_volume(&w, &s.dir);
        let mut sw = vol.open_segment().expect("open a segment");
        let id = ChunkId([3; 32]);
        let mut ext = Vec::new();
        w.crypto
            .extents()
            .seal(
                ExtentKind::Data,
                &id,
                &EncodingDesc {
                    codec: Codec::Raw,
                    level: Level(0),
                    ulen: 64,
                    dict_id: None,
                },
                &[3u8; 64],
                &mut ext,
            )
            .expect("seal an extent");
        sw.append_extent(&id, None, &ext).expect("append");
        sw.seal(None).expect("seal").seg
    };
    let mut h = Noting::new(DiskHost::new(&w, &s.dir, "a", new_clock()), false);
    let fs = FailFs {
        sync_dir: None,
        unlink_in: Some("segments"),
    };
    let err = run_with(&mut h, &NoPts, Arc::new(fs)).expect_err("a segment unlink fails");
    assert!(matches!(err, ReconcileError::Local { .. }), "{err}");
    assert_eq!(h.failed.len(), 1);
    assert_eq!(
        h.failed[0].segments_deleted,
        [stray],
        "the segment whose delete failed is reported"
    );
}
