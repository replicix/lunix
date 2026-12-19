//! The stack of a backend add (M9, commit 12b) on a real volume directory, the
//! fault store as the bucket, and the real engine: one add end to end, and one
//! resume after the process died past the `EpochPut` intent.
//!
//! `cargo test -p lunixd --features testsupport --lib backendadd`

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunix_crypto::MetaSuite;
use lunix_engine::EngineConfig;
use lunix_format::{paths, CommitSeq, CryptoMode};
use lunix_fsck::{BucketOptions, Credentials, Severity};
use lunix_gc::{CondemnedList, GcConfig};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, GcStateStore, PinKind, PinSource, SegmentStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_s3::doctor::Verdict;
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::{Bucket, Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{
    AddConfig, AddError, AddPoints, AuthorityProbe, EvictionSwitch, HeldClass, IntentStore,
    LeaseDeps, OpenPlan, Phase, StoreRole, StuckReason,
};
use lunix_sync::chain::{discover_and_verify, RemoteCommitStore};
use lunix_sync::lease::{LeaseConfig, MemLeaseOwn, Owner};
use lunix_sync::publish::FsLocalObjects;

use super::{AddOpen, AddRequest, AddRunError};
use crate::stack::{OpenParams, StackLiveSet, VolumeStack};
use crate::testsupport::{close, payload, Driver, Scratch, TestVolume, VolumeBuilder};
use lunix_sync::backendadd::LiveSetSource as _;

/// The doctor answers `Authority`.
struct Probe;

impl AuthorityProbe for Probe {
    fn verdict(&self) -> lunix_iface::Result<Verdict> {
        Ok(Verdict::Authority)
    }
}

/// Kills the add (the process dies) at the first hit of one point.
struct KillAt(&'static str, Mutex<bool>);

impl AddPoints for KillAt {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        let mut fired = self.1.lock().unwrap_or_else(|p| p.into_inner());
        if name == self.0 && !*fired {
            *fired = true;
            return Err(lunix_iface::Error::Closed);
        }
        Ok(())
    }
}

/// Blocks the intent store's temp file at the first hit of one point: every
/// store after it fails before it writes anything.
struct BlockIntentsAt(&'static str, std::path::PathBuf, Mutex<bool>);

impl AddPoints for BlockIntentsAt {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        let mut fired = self.2.lock().unwrap_or_else(|p| p.into_inner());
        if name == self.0 && !*fired {
            *fired = true;
            std::fs::create_dir_all(&self.1)?;
        }
        Ok(())
    }
}

/// The seam of step 6, counting its calls.
#[derive(Default)]
struct Seam(Mutex<Vec<StoreRole>>);

impl EvictionSwitch for Seam {
    fn enable(&self, role: StoreRole) -> lunix_iface::Result<()> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(role);
        Ok(())
    }
}

impl Seam {
    fn calls(&self) -> Vec<StoreRole> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// A bucket on the fault store and what two processes share of it.
struct World {
    /// The daemon's own handle: a test scripts faults on it.
    daemon: Arc<lunix_s3fault::FaultyStore>,
    /// The client's per-call cap: short, so a scripted outage ends a call soon.
    call_cap: Duration,
    rt: tokio::runtime::Runtime,
    own: Arc<MemLeaseOwn>,
    /// The one clock of the engine and of the lease (`OpenParams::clock`).
    clock: Arc<dyn Clock>,
}

impl World {
    fn new() -> Self {
        let bucket = Bucket::new();
        Self {
            clock: Arc::new(SystemClock),
            daemon: bucket.handle("daemon"),
            call_cap: Duration::from_secs(5),
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime"),
            own: Arc::new(MemLeaseOwn::new()),
        }
    }

    fn backend(&self, tv: &TestVolume) -> Backend {
        self.client().for_volume(&tv.uuid)
    }

    /// The client of the whole bucket (not scoped to a volume).
    fn client(&self) -> Backend {
        let cfg = BackendConfig {
            call_cap: self.call_cap,
            backoff_base: Duration::from_millis(5),
            backoff_max: Duration::from_millis(20),
            request_timeout: self.call_cap.min(Duration::from_secs(4)),
            ..BackendConfig::default()
        };
        Backend::from_store(
            "stack",
            "stack-test",
            self.daemon.clone(),
            self.rt.handle().clone(),
            cfg,
        )
        .expect("backend")
    }

    fn lease(&self, tv: &TestVolume, codec: Arc<MetaSuite>) -> LeaseDeps {
        let backend = self.backend(tv);
        LeaseDeps {
            lease: backend.clone(),
            data: backend,
            codec,
            clock: self.clock.clone(),
            owner: Owner {
                host: "stack-test".to_owned(),
                cluster: String::new(),
            },
            config: LeaseConfig::default(),
            own: self.own.clone(),
            audit: Arc::new(NullAudit),
        }
    }
}

struct NullAudit;

impl lunix_sync::lease::AuditSink for NullAudit {
    fn record(&self, _event: &lunix_sync::lease::AuditEvent) -> lunix_iface::Result<()> {
        Ok(())
    }
}

fn config() -> AddConfig {
    AddConfig::new("s3-main", "s3://bucket/vol", 1 << 20)
}

fn builder(parent: &std::path::Path) -> VolumeBuilder {
    VolumeBuilder::new(parent)
        .mode(CryptoMode::Integrity)
        .chunk_size(16 << 10)
        .size_bytes(4 << 20)
        .small_journal(4)
        .manual()
}

fn request(
    w: &World,
    tv: &TestVolume,
    stack: &VolumeStack,
    points: Option<Arc<dyn AddPoints>>,
    seam: &Arc<Seam>,
) -> AddRequest {
    let live = StackLiveSet::new(stack);
    let mut req = AddRequest::new(
        config(),
        w.lease(tv, stack.crypto.meta().clone()),
        Arc::new(Probe),
        Arc::new(live),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    if let Some(p) = points {
        req.points = p;
    }
    req.eviction = seam.clone();
    req
}

/// The volume opened on the world's clock, the one the add's lease runs on.
fn open_in(w: &World, tv: &TestVolume) -> VolumeStack {
    tv.open_with(|p: &mut OpenParams| p.clock = Some(w.clock.clone()))
        .expect("open")
}

/// Three FULLs of eight chunks.
fn fill(stack: &VolumeStack) {
    let mut d = Driver::new(stack).expect("driver");
    for k in 0..3u64 {
        for c in 0..8u64 {
            let at = (k * 8 + c) * (16 << 10);
            let st = d.write(
                usize::try_from(c % 2).expect("small"),
                at,
                &payload(100 * (k + 1) + c, 16 << 10),
                false,
            );
            assert!(st.is_ok(), "write: {st:?}");
        }
        match stack.engine.commit_now(true).expect("cut") {
            lunix_engine::CommitOutcome::Committed { .. } => {}
            other => panic!("not committed: {other:?}"),
        }
    }
}

fn verify(w: &World, tv: &TestVolume, stack: &VolumeStack) -> (CommitSeq, CommitSeq) {
    let store = RemoteCommitStore::new(w.backend(tv));
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let volume_hash = codec.object_hash(&stack.store.volume_bytes().expect("descriptor"));
    let (found, verified) =
        discover_and_verify(&store, &*codec, &volume_hash).expect("the bucket verifies");
    (found.seq, verified.tip.seq)
}

fn wait_published(stack: &VolumeStack, seq: CommitSeq) {
    let start = Instant::now();
    loop {
        let tip = stack
            .add
            .with_finished(|f| f.publisher.status().authority_tip)
            .expect("the add finished");
        if tip >= Some(seq) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the publisher stopped at {tip:?}, wanted {seq:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One add, end to end, on a volume the stack opened with the wrappers: the
/// bucket is a volume that verifies up to the CONFIG, the lease and the
/// publisher stay alive in the stack, and the first FULL after the add is
/// published.
#[test]
fn stack_runs_one_add_end_to_end() {
    let scratch = Scratch::new("m9-stack-add");
    let tv = builder(scratch.path()).create().expect("volume");
    let w = World::new();
    let stack = open_in(&w, &tv);
    assert_eq!(stack.add.plan, OpenPlan::NoAdd);
    assert_eq!(
        stack.add.switches.holds.window_lo(),
        lunix_sync::backendadd::holds::INERT,
        "no add: the holds are inert"
    );
    fill(&stack);

    let seam = Arc::new(Seam::default());
    let slot = stack
        .run_add(request(&w, &tv, &stack, None, &seam))
        .expect("the add");
    assert_eq!(seam.calls(), vec![StoreRole::Cache], "step 6 ran once");
    let tip = stack.store.tip().expect("tip").expect("a commit");
    assert_eq!(tip, slot, "the CONFIG is the local tip");
    assert_eq!(verify(&w, &tv, &stack), (slot, slot));
    assert!(stack.add.is_finished());
    assert!(
        stack.engine.hold().is_ok(),
        "the control hold is free after the add"
    );
    assert!(
        stack.add.intents.load().expect("load").is_none(),
        "the intent is cleared"
    );
    let live = stack
        .add
        .with_finished(|f| (f.authority.fence(), f.publisher.state()))
        .expect("finished");
    assert_eq!(live.0, FenceState::Live, "the lease is alive");
    assert_eq!(stack.add.switches.authority.fence(), FenceState::Live);
    assert!(matches!(
        stack.run_add(request(&w, &tv, &stack, None, &seam)),
        Err(AddRunError::NotRunnable(_))
    ));

    // The first FULL after the add reaches the bucket.
    {
        let mut d = Driver::new(&stack).expect("driver");
        let st = d.write(0, 40 * (16 << 10), &payload(900, 16 << 10), false);
        assert!(st.is_ok(), "write: {st:?}");
    }
    stack.engine.commit_now(true).expect("cut");
    let next = stack.store.tip().expect("tip").expect("a commit");
    assert!(next > slot, "a FULL follows the CONFIG");
    wait_published(&stack, next);
    stack.add.shutdown();
    close(stack).expect("close");
}

/// Review 27 M-1 and S-1, review 28 M1: an ambiguous PUT of the EPOCH or of the
/// CONFIG stops the add with its hold kept; the next `run_add` in the **same
/// process** continues the kept session (the sealed bytes, the lease, the
/// hold) and finishes, without a restart.
#[test]
fn stack_stuck_add_is_retried_in_the_same_process() {
    for (name, config_slot) in [("epoch", false), ("config", true)] {
        let scratch = Scratch::new(&format!("m9-stack-stuck-{name}"));
        let tv = builder(scratch.path()).create().expect("volume");
        let mut w = World::new();
        w.call_cap = Duration::from_millis(300);
        let stack = open_in(&w, &tv);
        fill(&stack);
        let tip = stack.store.tip().expect("tip").expect("a commit");
        let slot = CommitSeq(tip.0 + if config_slot { 2 } else { 1 });
        w.daemon.script(
            Select::Kind(OpKind::Put),
            &paths::commit(slot),
            Calls::Every,
            Fault::Status(503),
        );
        let seam = Arc::new(Seam::default());
        let err = stack
            .run_add(request(&w, &tv, &stack, None, &seam))
            .expect_err("the PUT is ambiguous");
        assert!(
            matches!(err, AddRunError::Stuck(StuckReason::Ambiguous)),
            "{name}: {err:?}"
        );
        // Parked: held, claiming, no cut.
        assert_eq!(
            stack.engine.commit_now(true).expect("held"),
            lunix_engine::CommitOutcome::Held,
            "{name}"
        );
        assert_eq!(
            stack.add.switches.authority.fence(),
            FenceState::Claiming,
            "{name}"
        );
        assert!(!stack.add.is_finished(), "{name}");
        // The cause is lifted; the same call goes on.
        w.daemon.clear();
        let done = stack
            .run_add(request(&w, &tv, &stack, None, &seam))
            .unwrap_or_else(|e| panic!("{name}: the retry: {e:?}"));
        assert_eq!(verify(&w, &tv, &stack), (done, done), "{name}");
        assert!(stack.add.is_finished(), "{name}");
        assert_eq!(seam.calls(), vec![StoreRole::Cache], "{name}: step 6 once");
        assert!(stack.engine.hold().is_ok(), "{name}: the hold is free");
        assert_eq!(
            stack.add.switches.authority.fence(),
            FenceState::Live,
            "{name}"
        );
        stack.add.shutdown();
        close(stack).expect("close");
    }
}

/// Fable R-1: the `EpochPut` store fails and so does the rewrite to `Copying`
/// (the intent store is blocked from the barrier's mark on): the disk may say
/// `EpochPut`, the hold is kept and the error is the caller's. `run_add` must
/// keep the session (a dropped one leaks the hold while the fence is Live) and
/// the next call must go on to the end once the store works again.
#[test]
fn stack_unsure_epoch_put_intent_keeps_the_session_for_the_next_call() {
    let scratch = Scratch::new("m9-stack-unsure");
    let tv = builder(scratch.path()).create().expect("volume");
    let w = World::new();
    let stack = open_in(&w, &tv);
    fill(&stack);
    let blocker = stack.voldir.join("state").join("backend-add.tmp");
    let points = Arc::new(BlockIntentsAt(
        "backendadd.after_intent_barrier",
        blocker.clone(),
        Mutex::new(false),
    ));
    let seam = Arc::new(Seam::default());
    let err = stack
        .run_add(request(&w, &tv, &stack, Some(points), &seam))
        .expect_err("the intent store is blocked");
    assert!(
        matches!(err, AddRunError::Add(AddError::Intent(_))),
        "{err:?}"
    );
    assert!(blocker.is_dir(), "the hook fired");
    assert!(stack.engine.hold().is_err(), "the hold is kept");
    std::fs::remove_dir(&blocker).expect("unblock");
    let slot = stack
        .run_add(request(&w, &tv, &stack, None, &seam))
        .expect("the kept session goes on");
    assert_eq!(verify(&w, &tv, &stack), (slot, slot));
    assert!(stack.add.is_finished());
    assert!(
        stack.engine.hold().is_ok(),
        "the hold is free after the add"
    );
    stack.add.shutdown();
    close(stack).expect("close");
}

/// Review 27 S-4: "one shared clock" is checked, not a convention. A request
/// whose lease runs on another clock object than the engine is refused typed
/// before anything is written.
#[test]
fn stack_refuses_a_lease_on_another_clock() {
    let scratch = Scratch::new("m9-stack-clock");
    let tv = builder(scratch.path()).create().expect("volume");
    let w = World::new();
    let stack = open_in(&w, &tv);
    fill(&stack);
    let seam = Arc::new(Seam::default());
    let mut req = request(&w, &tv, &stack, None, &seam);
    req.lease.clock = Arc::new(SystemClock);
    let err = stack.run_add(req).expect_err("another clock");
    assert!(matches!(err, AddRunError::ClockMismatch), "{err:?}");
    assert!(
        stack.add.intents.load().expect("load").is_none(),
        "nothing was written"
    );
    let slot = stack
        .run_add(request(&w, &tv, &stack, None, &seam))
        .expect("the same clock runs");
    assert_eq!(verify(&w, &tv, &stack), (slot, slot));
    stack.add.shutdown();
    close(stack).expect("close");
}

/// Review 27 M-2 (c): the process dies in the copy (the intent says
/// `Copying{window_lo}`). The next open is `Unheld` and builds the copy's holds
/// **inert**: nothing runs the add until a caller does, and pins nobody watches
/// would keep the collector from reclaiming. The add then runs from the intent
/// and ends.
#[test]
fn stack_open_before_the_flip_builds_inert_holds() {
    let scratch = Scratch::new("m9-stack-unheld");
    let tv = builder(scratch.path()).create().expect("volume");
    let w = World::new();
    let restart;
    let seam = Arc::new(Seam::default());
    {
        let stack = open_in(&w, &tv);
        fill(&stack);
        let kill: Arc<dyn AddPoints> = Arc::new(KillAt("copy.after_round", Mutex::new(false)));
        let err = stack
            .run_add(request(&w, &tv, &stack, Some(kill), &seam))
            .expect_err("the process dies");
        assert!(
            matches!(err, AddRunError::Add(AddError::Point(_))),
            "{err:?}"
        );
        assert!(matches!(
            stack.add.intents.load().expect("load").map(|i| i.phase()),
            Some(Phase::Copying { .. })
        ));
        restart = tv.copy_as("restart").expect("the directory as it was left");
        drop(stack);
    }
    let stack = restart
        .open_with(|p: &mut OpenParams| p.clock = Some(w.clock.clone()))
        .expect("the open");
    assert!(
        matches!(stack.add.plan, OpenPlan::Unheld { window_lo } if window_lo != lunix_sync::backendadd::holds::INERT),
        "{:?}",
        stack.add.plan
    );
    assert_eq!(
        stack.add.switches.holds.window_lo(),
        lunix_sync::backendadd::holds::INERT,
        "the dead process's window is not carried over"
    );
    let roots = stack.add.switches.pins.roots().expect("pin roots");
    assert!(
        roots.iter().all(|r| r.kind != PinKind::Unpublished),
        "{roots:?}"
    );
    let slot = stack
        .run_add(request(&w, &restart, &stack, None, &seam))
        .expect("the add from the intent");
    assert_eq!(verify(&w, &restart, &stack), (slot, slot));
    stack.add.shutdown();
    close(stack).expect("close");
}

/// The process dies after the own EPOCH is installed (past the `EpochPut`
/// intent): the next open is class B, held, with the lease won before the
/// engine opened; the resume claims its own EPOCH, writes the CONFIG and ends
/// with a live lease and publisher.
#[test]
fn stack_resumes_after_a_crash_past_the_epoch_put() {
    let scratch = Scratch::new("m9-stack-resume");
    let tv = builder(scratch.path()).create().expect("volume");
    let w = World::new();
    let crypto;
    let restart;
    let seam = Arc::new(Seam::default());
    {
        let stack = open_in(&w, &tv);
        crypto = stack.crypto.meta().clone();
        fill(&stack);
        let kill: Arc<dyn AddPoints> =
            Arc::new(KillAt("backendadd.after_epoch", Mutex::new(false)));
        let err = stack
            .run_add(request(&w, &tv, &stack, Some(kill), &seam))
            .expect_err("the process dies");
        assert!(
            matches!(err, AddRunError::Add(AddError::Point(_))),
            "{err:?}"
        );
        // The process ends here. The session's drop past the `EpochPut` intent
        // leaks the control hold, and with it the dead engine and its volume
        // lock (a real process end frees both): the next process starts from
        // a copy of the directory as it is on disk, and the dead one's lease
        // keeps renewing until the new one takes it over, as a zombie's does.
        restart = tv.copy_as("restart").expect("the directory as it was left");
        drop(stack);
    }

    // A lease on another clock than the engine's is refused at open.
    let mut wrong = AddOpen {
        cfg: config(),
        lease: w.lease(&tv, crypto.clone()),
    };
    wrong.lease.clock = Arc::new(SystemClock);
    let err = restart
        .open_with(|p: &mut OpenParams| {
            p.add = Some(wrong);
            p.clock = Some(w.clock.clone());
        })
        .expect_err("another clock");
    assert!(err.to_string().contains("clock"), "{err}");
    let open = AddOpen {
        cfg: config(),
        lease: w.lease(&tv, crypto),
    };
    let stack = restart
        .open_with(|p: &mut OpenParams| {
            p.add = Some(open);
            p.clock = Some(w.clock.clone());
        })
        .expect("the held open");
    assert!(
        matches!(
            stack.add.plan,
            OpenPlan::Held {
                class: HeldClass::B,
                ..
            }
        ),
        "{:?}",
        stack.add.plan
    );
    assert!(matches!(
        stack.add.intents.load().expect("load").map(|i| i.phase()),
        Some(Phase::EpochPut { .. })
    ));
    // The copy's pins exist from the open, before the session: the window of
    // the mark, bounded at the barrier's tip.
    assert!(stack.add.switches.pins.has_holds());
    let roots = stack.add.switches.pins.roots().expect("pin roots");
    assert!(
        roots.iter().any(|r| r.kind == PinKind::Unpublished),
        "{roots:?}"
    );
    // Parked: nothing cuts, the lease is `Claiming`.
    assert_eq!(
        stack.engine.commit_now(true).expect("held"),
        lunix_engine::CommitOutcome::Held
    );
    // A request for another backend is refused, and the hold and the lease
    // the resume would have taken are given back (review 28 M1).
    let mut other = request(&w, &restart, &stack, None, &seam);
    other.cfg = AddConfig::new("s3-other", "s3://bucket/other", 1 << 20);
    let err = stack.run_add(other).expect_err("another operation");
    assert!(
        matches!(&err, AddRunError::Add(AddError::ResumeMismatch { .. })),
        "{err:?}"
    );
    let slot = stack
        .run_add(request(&w, &restart, &stack, None, &seam))
        .expect("the resumed add");
    assert_eq!(
        seam.calls(),
        vec![StoreRole::Cache],
        "step 6 ran once, after the resume"
    );
    assert_eq!(verify(&w, &restart, &stack), (slot, slot));
    assert!(stack.add.is_finished());
    assert!(stack.engine.hold().is_ok(), "the hold is free");
    let fence = stack
        .add
        .with_finished(|f| f.authority.fence())
        .expect("finished");
    assert_eq!(fence, FenceState::Live);
    stack.add.shutdown();
    close(stack).expect("close");
}

/// The segments of the local store.
fn local_segments(stack: &VolumeStack) -> BTreeSet<u64> {
    SegmentStore::list(&stack.store)
        .expect("list")
        .iter()
        .map(|s| s.seg.raw())
        .collect()
}

/// The compaction sources the collector condemned and has not deleted.
fn condemned_segments(stack: &VolumeStack) -> BTreeSet<u64> {
    stack
        .store
        .load_condemned()
        .expect("condemned list")
        .as_ref()
        .and_then(CondemnedList::from_file)
        .map(|l| l.entries.keys().map(|o| o.raw()).collect())
        .unwrap_or_default()
}

/// M17 c4: a segment whose live extents a compaction moved is condemned, but a
/// retained FULL still hints it (the stale-hint gate keeps it, as it keeps a
/// root of the collector). The add publishes that FULL, so the segment must be
/// in the live set and on the bucket: `fsck --bucket` finds every segment a
/// published root names, stale hints included.
#[test]
fn add_after_compaction_uploads_the_segments_a_retained_root_hints() {
    let scratch = Scratch::new("m17-c4-stale-hint");
    let mut b = builder(scratch.path());
    b.json = Some(Box::new(|j| j.retain_last = 2));
    b.engine = Some(Arc::new(|c: &mut EngineConfig| {
        if let Some(p) = &mut c.gc_params {
            p.read_timeout = Duration::ZERO;
            p.grace = Duration::from_secs(10);
        }
        // A step that never runs out: a pass is whole, as on an idle host.
        if let Some(g) = &mut c.gc_budget {
            g.max_duration = Duration::from_secs(3600);
        }
    }));
    let tv = b.create().expect("volume");
    let w = World::new();
    let stack = tv
        .open_with(|p: &mut OpenParams| {
            p.clock = Some(w.clock.clone());
            p.gc = Some(GcConfig {
                pass_interval: Duration::from_secs(1),
                ..GcConfig::default()
            });
        })
        .expect("open");
    let cs = 16usize << 10;
    let chunks = 64u64;
    {
        let mut d = Driver::new(&stack).expect("driver");
        let put = |d: &mut Driver, c: u64, tag: u64| {
            let st = d.write(0, c * cs as u64, &payload(tag, cs), false);
            assert!(st.is_ok(), "write {c}: {st:?}");
        };
        // The first FULL names every chunk; the second rewrites three in four,
        // so the first segments are a quarter live; further FULLs age the
        // first out of the retained set and the collector compacts.
        for c in 0..chunks {
            put(&mut d, c, 1000 + c);
        }
        assert!(d.flush(0).is_ok());
        stack.engine.commit_now(false).expect("FULL A");
        for c in (0..chunks).filter(|c| c % 4 != 0) {
            put(&mut d, c, 9000 + c);
        }
        assert!(d.flush(0).is_ok());
        stack.engine.commit_now(false).expect("FULL B");
    }
    let written = local_segments(&stack);
    for _ in 0..3 {
        stack.engine.commit_now(true).expect("an empty FULL");
    }
    // Ticks until the compaction's output is on disk while a source is still
    // there: a retained FULL hints the source, so the collector keeps it.
    let start = Instant::now();
    let mut cut_at = Duration::from_secs(3);
    let sources = loop {
        let here = local_segments(&stack);
        let output = here.difference(&written).next().is_some();
        let kept: BTreeSet<u64> = written.intersection(&here).copied().collect();
        if output && !kept.is_empty() {
            break kept;
        }
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "no compaction output while a source stayed: written {written:?} here {here:?} \
             condemned {:?} tip {:?}",
            condemned_segments(&stack),
            stack.store.tip()
        );
        stack.engine.tick().expect("tick");
        // A pass runs again only when the tip moved: the compaction wants
        // segments older than the grace, so an idle volume is cut again every
        // few seconds until the output exists.
        if !output && start.elapsed() >= cut_at {
            stack.engine.commit_now(true).expect("an empty FULL");
            cut_at += Duration::from_secs(3);
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let live = StackLiveSet::new(&stack)
        .live_set(true)
        .expect("the live set");
    for s in &sources {
        assert!(
            live.segments.keys().any(|k| k.raw() == *s),
            "the live set lacks segment {s}, hinted by a retained FULL"
        );
    }

    let seam = Arc::new(Seam::default());
    stack
        .run_add(request(&w, &tv, &stack, None, &seam))
        .expect("the add");
    let creds = Credentials {
        key_file: Some(tv.voldir.join("integrity.key")),
        passphrase: None,
    };
    let opts = BucketOptions {
        credentials: creds,
        now: Some(w.clock.now()),
        ..BucketOptions::default()
    };
    let report = lunix_fsck::check_bucket(&w.client(), tv.uuid, &opts);
    let errors: Vec<String> = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .map(|f| format!("{}: {}", f.code, f.object))
        .collect();
    assert!(
        report.tip.is_some() && errors.is_empty(),
        "the bucket after the add has errors: {errors:?}\n{}",
        report.render_text()
    );
    stack.add.shutdown();
    close(stack).expect("close");
}
