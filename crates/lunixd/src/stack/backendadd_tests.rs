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
use lunix_gc::CondemnedList;
use lunix_iface::clock::{Clock, ManualClock, SystemClock};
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
    assert_eq!(
        stack.add.switches.pins.add_generation(),
        None,
        "no add executes on a fresh open"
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
    // The roots are rebuilt, the live signal is not: a parked session keeps
    // nothing of the collector's.
    assert_eq!(stack.add.switches.pins.add_generation(), None);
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
    condemned_of(&stack.store)
}

fn condemned_of(store: &lunix_store::LocalVolume) -> BTreeSet<u64> {
    store
        .load_condemned()
        .expect("condemned list")
        .as_ref()
        .and_then(CondemnedList::from_file)
        .map(|l| l.entries.keys().map(|o| o.raw()).collect())
        .unwrap_or_default()
}

/// Runs `f` on this thread while another moves `clock` by `step` every few
/// milliseconds until `f` returned or panicked (everything that sleeps on the
/// manual clock goes on). The step is small: a lease renewer starved for a
/// moment must not see its TTL pass.
fn pumped<R>(clock: &ManualClock, step: Duration, f: impl FnOnce() -> R) -> R {
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                clock.advance(step);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let _guard = Stop(&stop);
        f()
    })
}

/// A volume after a compaction, on a manual clock: the collector condemned the
/// sources, but a retained FULL still hints them (the stale-hint gate keeps
/// them, as it keeps the root of a collection).
struct Compacted {
    _scratch: Scratch,
    clock: Arc<ManualClock>,
    w: World,
    tv: TestVolume,
    stack: Option<VolumeStack>,
    /// Condemned segments of the first FULLs that are still on disk.
    sources: BTreeSet<u64>,
}

/// Builds a [`Compacted`] volume. Nothing is timed: the clock is manual, the
/// engine has no background thread (the test cuts and runs the passes), and a
/// pass runs when the test says so.
fn compacted(name: &str) -> Compacted {
    use lunix_iface::gc::GcControl;
    let scratch = Scratch::new(name);
    let mut b = builder(scratch.path());
    b.json = Some(Box::new(|j| j.retain_last = 2));
    b.engine = Some(Arc::new(|c: &mut EngineConfig| {
        c.background = false;
        c.read_helpers = 2;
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
    let clock = Arc::new(ManualClock::new(lunix_format::TimeMs(1_000_000)));
    let mut w = World::new();
    w.clock = clock.clone();
    let stack = tv
        .open_with(|p: &mut OpenParams| p.clock = Some(w.clock.clone()))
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
    assert!(
        !written.is_empty(),
        "state exists: the writes made segments"
    );
    for _ in 0..3 {
        stack.engine.commit_now(true).expect("an empty FULL");
    }
    let mut c = Compacted {
        _scratch: scratch,
        clock: clock.clone(),
        w,
        tv,
        stack: Some(stack),
        sources: BTreeSet::new(),
    };
    // Explicit passes, the clock moved past the grace before each: until the
    // collector has condemned a source that is still on disk (the retained
    // FULL's hint keeps it). A pass runs again only when the tip moved, so
    // every round cuts an empty FULL.
    let sources = pumped(&clock, Duration::from_millis(500), || {
        let stack = c.stack();
        for n in 0..40 {
            GcControl::run_pass(&*stack.engine, false).unwrap_or_else(|e| panic!("pass {n}: {e}"));
            let here = local_segments(stack);
            let sources: BTreeSet<u64> = condemned_segments(stack)
                .intersection(&here)
                .copied()
                .filter(|s| written.contains(s))
                .collect();
            if !sources.is_empty() {
                return sources;
            }
            stack.engine.commit_now(true).expect("an empty FULL");
        }
        panic!(
            "no compaction source stayed on disk: written {written:?} here {:?} condemned {:?}",
            local_segments(stack),
            condemned_segments(stack)
        );
    });
    c.sources = sources;
    c
}

impl Compacted {
    fn fsck(&self) -> lunix_fsck::Report {
        let creds = Credentials {
            key_file: Some(self.tv.voldir.join("integrity.key")),
            passphrase: None,
        };
        // `--deep` opens every extent, so a hint that names a missing or
        // different object is a finding of its own.
        let opts = BucketOptions {
            credentials: creds,
            now: Some(self.w.clock.now()),
            deep: true,
            ..BucketOptions::default()
        };
        lunix_fsck::check_bucket(&self.w.client(), self.tv.uuid, &opts)
    }

    fn stack(&self) -> &VolumeStack {
        self.stack.as_ref().expect("the stack is open")
    }

    /// Shuts the add down and closes the stack; the lease renewer sleeps on
    /// the manual clock, so the clock moves meanwhile.
    fn close(mut self) {
        let stack = self.stack.take().expect("the stack is open");
        pumped(&self.clock, Duration::from_millis(50), || {
            stack.add.shutdown();
            close(stack).expect("close");
        });
    }
}

impl Drop for Compacted {
    /// A test that failed before `close`: the stack still goes down with the
    /// clock moving (its lease renewer sleeps on it), so the failure shows.
    fn drop(&mut self) {
        if let Some(stack) = self.stack.take() {
            pumped(&self.clock, Duration::from_millis(50), || {
                stack.add.shutdown();
                drop(stack);
            });
        }
    }
}

/// A stack that goes down with the clock moving (its lease renewer sleeps on
/// it) when the test ends or fails.
struct PumpedStack<'a> {
    clock: &'a Arc<ManualClock>,
    stack: Option<VolumeStack>,
}

impl std::ops::Deref for PumpedStack<'_> {
    type Target = VolumeStack;

    fn deref(&self) -> &VolumeStack {
        self.stack.as_ref().expect("the stack is open")
    }
}

impl Drop for PumpedStack<'_> {
    fn drop(&mut self) {
        if let Some(stack) = self.stack.take() {
            pumped(self.clock, Duration::from_millis(50), || {
                stack.add.shutdown();
                drop(stack);
            });
        }
    }
}

/// Whole passes, a grace and an empty FULL before each, until one of `sources`
/// has left the disk (false after 40): what the collector does once nothing
/// keeps a deletable source. A parked session answers the cut with `Held`.
fn passes_reclaim_a_source(
    clock: &Arc<ManualClock>,
    stack: &VolumeStack,
    sources: &BTreeSet<u64>,
) -> bool {
    use lunix_iface::gc::GcControl;
    assert!(!sources.is_empty(), "state exists: sources to reclaim");
    pumped(clock, Duration::from_millis(50), || {
        for n in 0..40 {
            clock.advance(Duration::from_secs(30));
            stack.engine.commit_now(true).expect("an empty FULL");
            GcControl::run_pass(&*stack.engine, false).unwrap_or_else(|e| panic!("pass {n}: {e}"));
            if !sources.is_subset(&local_segments(stack)) {
                return true;
            }
        }
        false
    })
}

/// M17 c4 / c5 F1: the live set of the add names the compaction sources a
/// retained FULL still hints (the `deps` keys of the mark). The oracle is the
/// live set alone, no bucket: `add_after_compaction_publishes_a_bucket_fsck_accepts`
/// shows the same defect on the bucket.
#[test]
fn live_set_after_compaction_names_the_segments_a_retained_root_hints() {
    let c = compacted("m17-c5-live-set");
    let live = StackLiveSet::new(c.stack())
        .live_set(true)
        .expect("the live set");
    assert!(!c.sources.is_empty(), "state exists: a source stayed");
    for s in &c.sources {
        assert!(
            live.segments.keys().any(|k| k.raw() == *s),
            "the live set lacks segment {s}, hinted by a retained FULL"
        );
    }
    // The mark is at the tip and walked a root: the closure checks read both.
    assert_eq!(Some(live.tip), c.stack().store.tip().expect("tip"));
    assert!(!live.roots.is_empty());
    assert!(
        live.orphans.is_empty() && live.unresolved == 0,
        "{:?}",
        live.orphans
    );
    c.close();
}

/// M17 c4 / c5 F3-F5: the bucket after an add that follows a compaction holds
/// every segment a published root names, stale hints included. The oracle is
/// `fsck --bucket --deep` alone (no assertion on the live set before it), so a
/// mutation of the upload set is shown by fsck.
#[test]
fn add_after_compaction_publishes_a_bucket_fsck_accepts() {
    let c = compacted("m17-c5-fsck");
    let seam = Arc::new(Seam::default());
    pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), None, &seam))
            .expect("the add");
    });
    let report = c.fsck();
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
    c.close();
}

/// Runs `act` at the first hit of each of the named points (the add's own
/// thread), then records the segments on disk.
struct Between {
    points: Vec<&'static str>,
    fired: Mutex<BTreeSet<&'static str>>,
    act: Box<dyn Fn() + Send + Sync>,
}

impl AddPoints for Between {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if self.points.contains(&name)
            && self
                .fired
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(name)
        {
            (self.act)();
        }
        Ok(())
    }
}

/// The FULLs of the local store, newest last.
fn full_seqs(store: &lunix_store::LocalVolume, codec: &dyn CommitCodec) -> Vec<CommitSeq> {
    CommitStore::list(store)
        .expect("list")
        .iter()
        .filter(|i| {
            let bytes = store.get(i.seq).expect("a commit");
            matches!(
                codec.open_commit(i.seq, &bytes).expect("opens"),
                lunix_format::commit::Commit::Full(_)
            )
        })
        .map(|i| i.seq)
        .collect()
}

fn local_fulls(stack: &VolumeStack) -> Vec<CommitSeq> {
    full_seqs(&stack.store, &**stack.crypto.meta())
}

/// The map packs the FULLs `seqs` name.
fn named_packs(
    store: &lunix_store::LocalVolume,
    codec: &dyn CommitCodec,
    seqs: impl IntoIterator<Item = CommitSeq>,
) -> BTreeSet<lunix_format::PackId> {
    let mut out = BTreeSet::new();
    for seq in seqs {
        let bytes = store.get(seq).expect("a commit");
        if let lunix_format::commit::Commit::Full(f) =
            codec.open_commit(seq, &bytes).expect("opens")
        {
            out.extend(f.map_packs.iter().copied());
            out.extend(f.map_root.pack);
        }
    }
    out
}

/// What the passes of `collector_passes_during_the_add...` left: the map packs the
/// local FULLs named before them, the packs on disk after, and the segments
/// on disk after.
type PassesSeen = (
    BTreeSet<lunix_format::PackId>,
    BTreeSet<lunix_format::PackId>,
    BTreeSet<u64>,
);

/// The compacted volume's bucket has a tip and no error under `fsck --bucket --deep`.
fn assert_bucket_clean(c: &Compacted) {
    let report = c.fsck();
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
}

/// M17 c6 F3, c7 F2: after the first round more than `retain_last` empty FULLs
/// are cut, so every FULL that is pinned by the add's holds only (not
/// retained) is past the collector's retained set, the clock goes past the
/// grace and whole collector passes run (a pass runs only for a moved tip,
/// hence a FULL before each). The hook runs on the add's own thread, so the
/// order is fixed.
///
/// What the holds keep is what the pinned roots name and hint: the map packs
/// of the FULLs below the retained set, and the compaction sources a held root
/// still hints (the collector keeps them whatever the durability of their
/// copies, so the barrier never meets a root whose hint target is gone). The
/// add then ends at the first call: a retry is a failure.
/// Mutations: `HoldPins::roots` answering nothing (the packs are deleted);
/// the `deps` block of `segment_deletable` dropped (the sources are
/// deleted and the add refuses `OrphanCopy`).
#[test]
fn collector_passes_during_the_add_keep_the_packs_and_sources_a_held_root_names() {
    use lunix_iface::gc::GcControl;
    let c = compacted("m17-c6-gc-mid-add");
    let seam = Arc::new(Seam::default());
    let retain = usize::try_from(c.stack().json.retain_last).expect("small");
    assert_eq!(retain, 2, "the fixture's retain_last");
    let seen: Arc<Mutex<Vec<PassesSeen>>> = Arc::default();
    let hook = {
        let engine = c.stack().engine.clone();
        let clock = c.clock.clone();
        let stack_store = c.stack().store.clone();
        let codec: Arc<dyn CommitCodec> = c.stack().crypto.meta().clone();
        let log = seen.clone();
        let cut_and_pass = move || {
            clock.advance(Duration::from_secs(30));
            engine.commit_now(true).expect("an empty FULL");
            GcControl::run_pass(&*engine, false).expect("a pass during the add");
        };
        move || {
            // The window's FULLs, the ones the add holds: every local FULL.
            // The passes delete the commits below the chain floor, so what they
            // name is read first.
            let names = named_packs(&stack_store, &*codec, full_seqs(&stack_store, &*codec));
            for _ in 0..=retain {
                cut_and_pass();
            }
            let packs: BTreeSet<lunix_format::PackId> =
                lunix_iface::store::PackRead::list_packs(&stack_store)
                    .expect("packs")
                    .iter()
                    .map(|p| p.pack)
                    .collect();
            let segments: BTreeSet<u64> = SegmentStore::list(&stack_store)
                .expect("list")
                .iter()
                .map(|s| s.seg.raw())
                .collect();
            log.lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((names, packs, segments));
        }
    };
    let points = Arc::new(Between {
        points: vec!["copy.after_round"],
        fired: Mutex::new(BTreeSet::new()),
        act: Box::new(hook),
    });
    let result = pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), Some(points), &seam))
    });
    let seen = seen.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(seen.len(), 1, "state exists: the passes ran mid-add");
    let (names, packs, segments) = &seen[0];
    assert!(
        !names.is_empty(),
        "state exists: the local FULLs name packs"
    );
    assert!(
        names.is_subset(packs),
        "a pack of a window FULL was deleted while the add ran: {names:?} on disk {packs:?}"
    );
    assert!(
        !c.sources.is_empty(),
        "state exists: sources were condemned"
    );
    assert!(
        c.sources.is_subset(segments),
        "a source a held root hints was deleted while the add ran: {:?} on disk {segments:?}",
        c.sources
    );
    result.expect("the add ends at the first call, no refusal to retry");
    assert_bucket_clean(&c);
    c.close();
}

/// The first rounds of an add call out to the test thread: every
/// `copy.after_round` of the first `max` hits asks it for work and waits for
/// the answer. The driver is not `Send`, so the test thread does the writes.
struct Rounds {
    hits: std::sync::atomic::AtomicUsize,
    max: usize,
    asked: std::sync::mpsc::Sender<usize>,
    done: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl AddPoints for Rounds {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if name == "copy.after_round" {
            let n = self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < self.max {
                self.asked.send(n).expect("the test thread is listening");
                self.done
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recv_timeout(Duration::from_secs(300))
                    .expect("the busy work ended");
            }
        }
        Ok(())
    }
}

/// The busy volume of `add_on_a_busy_volume_completes_without_an_orphan_copy`:
/// writes and a compaction run during the copy. After the first round the
/// volume rewrites every chunk (FULL C1); after the second it rewrites three in
/// four (FULL C2) and cuts two empty FULLs, so the window the next round pins
/// starts at C2 and C1's copies are garbage no root names. In the fourth round
/// the collector runs with C2 still a held root: the segments of C1 are a
/// quarter live, are compacted, and become deletable (their copies durable,
/// the grace over) while C2 hints them. The copy ends in that round, so the
/// barrier's own mark meets what the passes did. `at_round_3` runs on the test
/// thread once the session's sources are condemned and held, before the add
/// goes on, with the sources' ids. Returns the add's result and those ids.
fn busy_add(
    c: &Compacted,
    at_round_3: &dyn Fn(&VolumeStack, &BTreeSet<u64>),
) -> (Result<CommitSeq, AddRunError>, Option<BTreeSet<u64>>) {
    use lunix_iface::gc::GcControl;
    use std::sync::mpsc;
    let seam = Arc::new(Seam::default());
    // The add runs on its own thread and parks at its first four
    // `copy.after_round` until this thread has done the busy work.
    let (asked_tx, asked_rx) = mpsc::channel::<usize>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let points = Arc::new(Rounds {
        hits: std::sync::atomic::AtomicUsize::new(0),
        max: 4,
        asked: asked_tx,
        done: Mutex::new(done_rx),
    });
    let stack = c.stack();
    pumped(&c.clock, Duration::from_millis(50), || {
        std::thread::scope(|scope| {
            let mut req = request(&c.w, &c.tv, stack, Some(points), &seam);
            // A round that uploads anything is not the last: the copy goes on
            // while the volume is busy and ends on the first idle round.
            req.cfg.barrier_bytes = 1;
            let add = scope.spawn(|| stack.run_add(req));
            let cs = 16usize << 10;
            let mut d = Driver::new(stack).expect("driver");
            let before = local_segments(stack);
            let mut kept = None;
            loop {
                let round = match asked_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(n) => n,
                    Err(mpsc::RecvTimeoutError::Timeout) if !add.is_finished() => continue,
                    Err(_) => break,
                };
                // Round 0: every chunk again, FULL C1. Round 1: three in four
                // again, FULL C2 and two empty FULLs, so that the window the
                // next round pins starts at C2 (C1 is garbage no root names).
                // Round 2: nothing (the data of C2 goes up). Round 3: the
                // collector runs, with C2 still held, and the copy ends
                // there (nothing is left to upload), so the barrier's own
                // mark meets what the passes did.
                if round < 2 {
                    for n in (0..64u64).filter(|n| round == 0 || n % 4 != 0) {
                        let tag = 30_000 * (round as u64 + 1) + n;
                        let st = d.write(0, n * cs as u64, &payload(tag, cs), false);
                        assert!(st.is_ok(), "write {n}: {st:?}");
                    }
                    assert!(d.flush(0).is_ok());
                    stack
                        .engine
                        .commit_now(false)
                        .expect("a FULL of the busy volume");
                }
                if round == 1 {
                    for _ in 0..2 {
                        c.clock.advance(Duration::from_secs(30));
                        stack.engine.commit_now(true).expect("an empty FULL");
                    }
                }
                if round == 3 {
                    let session: BTreeSet<u64> =
                        local_segments(stack).difference(&before).copied().collect();
                    // Until a session source is condemned, then a few passes
                    // more: its copy becomes durable and the grace ends, so
                    // it is deletable unless the held root keeps it.
                    let mut found = BTreeSet::new();
                    let mut more = 6;
                    for _ in 0..60 {
                        c.clock.advance(Duration::from_secs(30));
                        stack.engine.commit_now(true).expect("an empty FULL");
                        GcControl::run_pass(&*stack.engine, false).expect("a pass during the add");
                        let here = local_segments(stack);
                        found = condemned_segments(stack)
                            .intersection(&here)
                            .copied()
                            .filter(|s| session.contains(s))
                            .collect();
                        if !found.is_empty() {
                            more -= 1;
                            if more == 0 {
                                break;
                            }
                        }
                    }
                    at_round_3(stack, &found);
                    kept = Some(found);
                }
                done_tx.send(()).expect("the add is waiting");
            }
            drop(d);
            (add.join().expect("the add thread"), kept)
        })
    })
}

/// M17 c7 F2 (busy volume): the add ends at the first call (no `OrphanCopy`
/// for an orphan the session created), the session's sources survived the
/// passes, and the bucket is clean under `fsck --bucket --deep`.
/// Mutation: the `deps` block of `segment_deletable` dropped (the add refuses
/// `OrphanCopy` over a segment of C1).
#[test]
fn add_on_a_busy_volume_completes_without_an_orphan_copy() {
    let c = compacted("m17-c7-busy");
    let (result, kept) = busy_add(&c, &|_, _| {});
    let kept = kept.expect("state exists: the busy work ran in four rounds");
    result.expect("the add ends without an OrphanCopy for what the session created");
    assert!(
        !kept.is_empty(),
        "state exists: the session's compaction sources were condemned and held"
    );
    assert_bucket_clean(&c);
    c.close();
}

/// M17 c8 F2: the block keeps sources while the volume's space is squeezed, so
/// the ladder is the add's to answer (S-10): the gate leaves `Open` while the
/// sources are held, a collector pass at that moment still keeps them, the add
/// ends typed on space at its next check (`SpaceNotOpen`, its holds and the
/// live signal gone), and the next passes reclaim the sources. The squeeze is a
/// `cache_max` of a fifth above what the volume uses (the gate's soft mark is
/// half the limit), set on the real gate while the sources are held.
/// Mutations: `holds::check_space` always `Ok` (the add does not end typed);
/// the `deps` block dropped (the pass at the squeeze deletes the sources).
#[test]
fn a_busy_add_under_space_pressure_ends_typed_and_the_sources_are_reclaimed() {
    use lunix_iface::gc::GcControl;
    use lunix_iface::space::{SpaceGate, ThrottleState};
    let c = compacted("m17-c8-busy-space");
    let squeezed = Arc::new(Mutex::new(None::<(BTreeSet<u64>, bool)>));
    let (result, kept) = busy_add(&c, &|stack, found| {
        let used = stack.space.snapshot().used();
        let mut settings = stack.json.space.clone();
        settings.cache_max = Some(used + used / 5);
        stack.space.reconfigure(&settings).expect("squeeze");
        let state = stack.space.snapshot().throttle.state;
        // A pass in the squeeze: the held sources stay.
        c.clock.advance(Duration::from_secs(30));
        stack.engine.commit_now(true).expect("an empty FULL");
        GcControl::run_pass(&*stack.engine, false).expect("a pass under pressure");
        let here = local_segments(stack);
        let kept_on_disk = found.is_subset(&here);
        *squeezed.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((found.clone(), kept_on_disk && state != ThrottleState::Open));
    });
    let kept = kept.expect("state exists: the busy work ran in four rounds");
    assert!(!kept.is_empty(), "state exists: sources were held");
    let (sources, held_under_pressure) = squeezed
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .expect("state exists: the squeeze ran");
    assert!(
        held_under_pressure,
        "the gate was open after the squeeze, or the pass under it freed a held source"
    );
    let err = result.expect_err("the add ends on space");
    assert!(
        matches!(err, AddRunError::Add(AddError::SpaceNotOpen { .. })),
        "{err:?}"
    );
    assert_eq!(
        c.stack().add.switches.pins.add_generation(),
        None,
        "the block dropped with the add"
    );
    // Room again, then the passes reclaim the sources the add held.
    let mut settings = c.stack().json.space.clone();
    settings.cache_max = None;
    c.stack().space.reconfigure(&settings).expect("room");
    assert!(
        passes_reclaim_a_source(&c.clock, c.stack(), &sources),
        "no held source was reclaimed after the add ended"
    );
    c.close();
}

/// What a test does at a point.
type Act = Box<dyn Fn() + Send + Sync>;

/// A different action at the first hit of each of several points (the add's
/// own thread).
struct ByPoint {
    acts: Vec<(&'static str, Act)>,
    fired: Mutex<BTreeSet<&'static str>>,
}

impl AddPoints for ByPoint {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        for (point, act) in &self.acts {
            if *point == name
                && self
                    .fired
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(*point)
            {
                act();
            }
        }
        Ok(())
    }
}

/// M17 c6 F3, c7 F3/F4, c8 F4: a collector pass runs at `barrier.paused`, under
/// the control hold (the tip moved since the last pass, the clock is past the
/// grace). A held root keeps what it hints while the add executes, so the pass
/// deletes no source a held root hints (the sources are still on disk after
/// it: the state the block acts on) and the add ends at the first call with a
/// bucket that is clean under `fsck --bucket --deep`. Any `NotClosed`, an
/// `OrphanCopy` or a `WindowRootNotMarked` included, is a failure; so is any
/// other end. The deterministic race (a segment vanishes between the mark and
/// the PUT) is `a_segment_that_vanishes_under_the_barrier_is_refused_typed`.
/// Mutation: the `deps` block of `segment_deletable` dropped (the sources are
/// gone after the pass and the add refuses `OrphanCopy`).
#[test]
fn a_collector_pass_under_the_barrier_hold_ends_clean() {
    use lunix_iface::gc::GcControl;
    let c = compacted("m17-c7-barrier-pass");
    let seam = Arc::new(Seam::default());
    let retain = usize::try_from(c.stack().json.retain_last).expect("small");
    let ran: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let cut = {
        let engine = c.stack().engine.clone();
        let clock = c.clock.clone();
        let ran = ran.clone();
        move || {
            for _ in 0..=retain {
                clock.advance(Duration::from_secs(30));
                engine.commit_now(true).expect("an empty FULL");
            }
            ran.lock().unwrap_or_else(|p| p.into_inner()).push("cut");
        }
    };
    let on_disk: Arc<Mutex<Option<BTreeSet<u64>>>> = Arc::default();
    let pass = {
        let engine = c.stack().engine.clone();
        let clock = c.clock.clone();
        let ran = ran.clone();
        let store = c.stack().store.clone();
        let on_disk = on_disk.clone();
        move || {
            clock.advance(Duration::from_secs(30));
            GcControl::run_pass(&*engine, false).expect("a pass under the hold");
            ran.lock().unwrap_or_else(|p| p.into_inner()).push("pass");
            let here: BTreeSet<u64> = SegmentStore::list(&store)
                .expect("list")
                .iter()
                .map(|s| s.seg.raw())
                .collect();
            *on_disk.lock().unwrap_or_else(|p| p.into_inner()) = Some(here);
        }
    };
    let points = Arc::new(ByPoint {
        acts: vec![
            ("copy.after_round", Box::new(cut)),
            ("barrier.paused", Box::new(pass)),
        ],
        fired: Mutex::new(BTreeSet::new()),
    });
    let result = pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), Some(points), &seam))
    });
    assert_eq!(
        *ran.lock().unwrap_or_else(|p| p.into_inner()),
        ["cut", "pass"],
        "state exists: the pass ran at the barrier"
    );
    let here = on_disk
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .expect("state exists: the segments after the pass");
    assert!(
        !c.sources.is_empty() && c.sources.is_subset(&here),
        "a source a held root hints went in the pass at the barrier: {:?} on disk {here:?}",
        c.sources
    );
    result.expect("the add ends at the first call");
    assert_bucket_clean(&c);
    c.close();
}

/// The sealed local files of the add, with a segment taken away at the first
/// `len` of it once armed (the object the last delta is about to upload).
struct Vanishing {
    inner: FsLocalObjects,
    voldir: std::path::PathBuf,
    armed: std::sync::atomic::AtomicBool,
    /// The segments the writes after the last round created.
    targets: Mutex<BTreeSet<u64>>,
    taken: Mutex<Option<Gone>>,
}

impl lunix_sync::publish::LocalObjects for Vanishing {
    fn len(&self, obj: lunix_sync::publish::ObjRef) -> lunix_iface::Result<u64> {
        if let lunix_sync::publish::ObjRef::Segment(id) = obj {
            let mut taken = self.taken.lock().unwrap_or_else(|p| p.into_inner());
            if taken.is_none()
                && self.armed.load(std::sync::atomic::Ordering::SeqCst)
                && self
                    .targets
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&id.raw())
            {
                *taken = Some(Gone::take_at(&self.voldir, id.raw()));
            }
        }
        self.inner.len(obj)
    }

    fn open(
        &self,
        obj: lunix_sync::publish::ObjRef,
    ) -> lunix_iface::Result<lunix_sync::publish::Local> {
        self.inner.open(obj)
    }
}

/// The rounds' call-outs of [`Rounds`], and the arming of the vanishing local
/// files when the barrier pauses the writes.
struct ArmOnPause {
    rounds: Rounds,
    local: Arc<Vanishing>,
}

impl AddPoints for ArmOnPause {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if name == "barrier.paused" {
            self.local
                .armed
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.rounds.hit(name)
    }
}

/// M17 c8 F4: the race the barrier's mark meets, made deterministic. After each
/// copy round the volume writes a little and cuts a FULL (the rounds go on
/// until one uploads less than the barrier's bytes), so the last delta has
/// segments to upload; at `barrier.paused` the barrier is armed, and the first
/// of those segments the delta asks the local files about is taken away (a
/// collector or a compaction between the final mark and the PUT). The delta
/// never skips an object a window FULL names: the add ends
/// `LocalObjectMissing`, nothing was committed on the bucket, and the hold is
/// released. The file comes back before the close.
/// Mutation: `copy::one` answering `Done::Gone` for a named object that
/// vanished (the add does not end `LocalObjectMissing`).
#[test]
fn a_segment_that_vanishes_under_the_barrier_is_refused_typed() {
    use std::sync::mpsc;
    let c = compacted("m17-c8-vanish");
    let seam = Arc::new(Seam::default());
    let stack = c.stack();
    let local = Arc::new(Vanishing {
        inner: FsLocalObjects::new(&stack.voldir),
        voldir: stack.voldir.clone(),
        armed: std::sync::atomic::AtomicBool::new(false),
        targets: Mutex::new(BTreeSet::new()),
        taken: Mutex::new(None),
    });
    let (asked_tx, asked_rx) = mpsc::channel::<usize>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let points = Arc::new(ArmOnPause {
        rounds: Rounds {
            hits: std::sync::atomic::AtomicUsize::new(0),
            max: 12,
            asked: asked_tx,
            done: Mutex::new(done_rx),
        },
        local: local.clone(),
    });
    let result = pumped(&c.clock, Duration::from_millis(50), || {
        std::thread::scope(|scope| {
            let mut req = request(&c.w, &c.tv, stack, Some(points), &seam);
            req.local = local.clone();
            let add = scope.spawn(|| stack.run_add(req));
            let cs = 16usize << 10;
            let mut d = Driver::new(stack).expect("driver");
            loop {
                let round = match asked_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(n) => n,
                    Err(mpsc::RecvTimeoutError::Timeout) if !add.is_finished() => continue,
                    Err(_) => break,
                };
                // Four chunks and a FULL after every round: whatever round is
                // the last, its data is the last delta's.
                let before = local_segments(stack);
                for n in 0..4u64 {
                    let tag = 77_000 + 100 * round as u64 + n;
                    let st = d.write(0, n * cs as u64, &payload(tag, cs), false);
                    assert!(st.is_ok(), "write {n}: {st:?}");
                }
                assert!(d.flush(0).is_ok());
                stack
                    .engine
                    .commit_now(false)
                    .expect("a FULL after the round");
                let new: BTreeSet<u64> =
                    local_segments(stack).difference(&before).copied().collect();
                assert!(!new.is_empty(), "state exists: the writes made segments");
                *local.targets.lock().unwrap_or_else(|p| p.into_inner()) = new;
                done_tx.send(()).expect("the add is waiting");
            }
            drop(d);
            add.join().expect("the add thread")
        })
    });
    let gone = local
        .taken
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
        .expect("state exists: the delta asked for a new segment and it was taken");
    let err = result.expect_err("the add refuses");
    assert!(
        matches!(err, AddRunError::Add(AddError::LocalObjectMissing { .. })),
        "{err:?}"
    );
    let commits =
        c.w.backend(&c.tv)
            .list("commits", None, 1000)
            .expect("list commits");
    assert!(commits.entries.is_empty(), "no commit went up");
    assert!(c.stack().engine.hold().is_ok(), "the hold is released");
    gone.put_back();
    c.close();
}

/// Every file below `dir`.
fn walk_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).expect("read dir").flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Records every point the add hits.
struct Recorder(Arc<Mutex<Vec<&'static str>>>);

impl AddPoints for Recorder {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(name);
        Ok(())
    }
}

/// Takes the file of `source` away; the bytes come back with [`Gone::put_back`].
struct Gone {
    path: std::path::PathBuf,
    bytes: Vec<u8>,
}

impl Gone {
    fn take(stack: &VolumeStack, source: u64) -> Self {
        Self::take_at(&stack.voldir, source)
    }

    fn take_at(voldir: &std::path::Path, source: u64) -> Self {
        let name = format!("{source:016x}.seg");
        let path = walk_files(&voldir.join("segments"))
            .into_iter()
            .find(|p| p.file_name().is_some_and(|n| *n == *name))
            .expect("the source's file");
        let bytes = std::fs::read(&path).expect("read the source");
        std::fs::remove_file(&path).expect("the source file is gone");
        Self { path, bytes }
    }

    /// A stack does not close with a retained root's segment missing.
    fn put_back(self) {
        std::fs::write(&self.path, self.bytes).expect("put the source back");
    }
}

/// M17 c6 ruling A: a compaction source whose file is gone while a root still
/// hints it leaves the live copy of its entries without a segment that can
/// carry the dependency: the live set names that hint, whichever FULL names
/// the copy. Mutation: `set.orphans` not assigned in `StackLiveSet`.
#[test]
fn live_set_names_a_hint_that_cannot_carry_its_dependency() {
    let c = compacted("m17-c6-orphan-set");
    let live = StackLiveSet::new(c.stack());
    let control = live.live_set(true).expect("the live set");
    assert!(control.orphans.is_empty(), "{:?}", control.orphans);
    assert_eq!(control.unresolved, 0);
    let source = *c.sources.iter().next().expect("a source");
    let gone = Gone::take(c.stack(), source);
    let orphaned = live.live_set(true).expect("the live set");
    assert!(
        orphaned.orphans.keys().any(|k| k.raw() == source),
        "the hint of the missing source is named: {:?}",
        orphaned.orphans
    );
    assert!(orphaned.orphans.values().all(|copies| !copies.is_empty()));
    gone.put_back();
    // The source holds the volume's store: it lets go before the close.
    drop(live);
    c.close();
}

/// M17 c6 ruling A and F5: an add over a root whose hinted source is gone
/// refuses typed (a structural gap, `invalid` on the wire) after the copy and
/// before the barrier: no hold, no barrier counted, no spin, and not
/// `BarrierNeverConverges`. Nothing in an add cuts a FULL, so on an idle
/// volume it cannot get past this by itself; once the cause is lifted (here
/// the file is back) the same session goes through and the bucket is clean.
/// Mutation: drop `closure::no_orphans` from `copy_round` and `closure::settled`
/// from `last_delta` (the add then publishes the root).
#[test]
fn add_over_an_orphan_hint_refuses_typed_and_goes_through_once_it_is_gone() {
    let c = compacted("m17-c6-orphan-add");
    let seam = Arc::new(Seam::default());
    let source = *c.sources.iter().next().expect("a source");
    let gone = Gone::take(c.stack(), source);
    let hits: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let points = Arc::new(Recorder(hits.clone()));
    let err = pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), Some(points), &seam))
    })
    .expect_err("the add refuses");
    assert!(
        matches!(
            &err,
            AddRunError::Add(AddError::NotClosed(
                lunix_sync::backendadd::ClosureGap::OrphanCopy { .. }
            ))
        ),
        "{err:?}"
    );
    assert!(
        err.to_string()
            .contains("cut FULLs (write and sync) or drop the pin"),
        "{err}"
    );
    let names = hits.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(
        names.contains(&"copy.after_round"),
        "state exists: the copy ran: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.starts_with("barrier.")),
        "no barrier ran: {names:?}"
    );
    assert!(c.stack().engine.hold().is_ok(), "the hold is free");
    gone.put_back();
    pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), None, &seam))
    })
    .expect("the cause is gone: the add goes through");
    let report = c.fsck();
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
    c.close();
}

/// M17 c6 ruling C: the window the add publishes holds more FULLs than
/// `retain_last` (the mark also walks every FULL down to the collector's
/// `keep_floor`), and a real mark, not a double, covers all of them: the add
/// succeeds and the bucket is clean under `fsck --bucket --deep`.
/// Mutation: `retained` of `StackLiveSet` cut to the last `retain_last` FULLs
/// without the `keep_floor` walk (the barrier then refuses
/// `WindowRootNotMarked`).
#[test]
fn add_over_a_window_wider_than_retain_last_succeeds_on_a_real_mark() {
    let c = compacted("m17-c6-wide-window");
    // The mark's roots are every FULL from the collector's `keep_floor`; the
    // barrier refuses a window FULL that is not among them.
    let live = StackLiveSet::new(c.stack())
        .live_set(true)
        .expect("the live set");
    let retain = usize::try_from(c.stack().json.retain_last).expect("small");
    assert!(
        live.roots.len() > retain && local_fulls(c.stack()).len() > retain,
        "the mark walks {} roots, retain_last is {retain}",
        live.roots.len()
    );
    let seam = Arc::new(Seam::default());
    pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), None, &seam))
    })
    .expect("the add");
    let report = c.fsck();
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
    c.close();
}

/// M17 c6 F6: a structural refusal that is never retried leaves the bucket
/// with the copy's uploads and no commit. The residue is not a volume and not
/// corruption: the lease is not held (released, or expired once the renewer is
/// gone), `fsck --bucket` finds no tip and no error beyond "no volume",
/// an attach finds no commit, and a fresh add to the same URL (a new session
/// from the intent) meets the same refusal typed while the cause lasts, then
/// goes through over the residue (every object is proved by content) and
/// leaves a clean bucket.
#[test]
fn an_abandoned_orphan_refusal_leaves_residue_that_is_not_a_volume() {
    let c = compacted("m17-c7-residue");
    let seam = Arc::new(Seam::default());
    let source = *c.sources.iter().next().expect("a source");
    let gone = Gone::take(c.stack(), source);
    let refused = |c: &Compacted| {
        pumped(&c.clock, Duration::from_millis(50), || {
            c.stack()
                .run_add(request(&c.w, &c.tv, c.stack(), None, &seam))
        })
        .expect_err("the add refuses")
    };
    let err = refused(&c);
    assert!(
        matches!(
            &err,
            AddRunError::Add(AddError::NotClosed(
                lunix_sync::backendadd::ClosureGap::OrphanCopy { .. }
            ))
        ),
        "{err:?}"
    );
    // Abandoned: the session goes (its renewer stops) and time passes.
    pumped(&c.clock, Duration::from_millis(50), || {
        c.stack().add.shutdown()
    });
    c.clock.advance(Duration::from_secs(3600));
    // The residue: uploaded objects, no commit.
    let backend = c.w.backend(&c.tv);
    let uploaded = backend
        .list("segments", None, 1000)
        .expect("list segments")
        .entries;
    assert!(!uploaded.is_empty(), "state exists: the copy uploaded");
    let commits = backend.list("commits", None, 1000).expect("list commits");
    assert!(commits.entries.is_empty(), "no commit went up");
    // The lease is not held.
    let key = backend.volume_key("lease").expect("lease key");
    match backend.get(&key, 1024) {
        Ok(g) => {
            let lease = c
                .stack()
                .crypto
                .meta()
                .open_lease(&g.body)
                .expect("the lease opens");
            assert!(
                lease.released || lease.deadline.0 <= c.w.clock.now().0,
                "the abandoned add's lease is still live: {lease:?}"
            );
        }
        Err(lunix_iface::Error::NotFound { .. }) => {}
        Err(e) => panic!("reading the lease: {e}"),
    }
    // fsck: not a volume, no tip, and nothing it calls corruption.
    let report = c.fsck();
    assert!(report.tip.is_none(), "{}", report.render_text());
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.code == lunix_fsck::code::NO_COMMIT),
        "state exists: fsck says there is no commit"
    );
    assert!(
        report
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .all(|f| f.code == lunix_fsck::code::NO_COMMIT),
        "{}",
        report.render_text()
    );
    // An attach finds no commit.
    let store = RemoteCommitStore::new(backend.clone());
    let codec: Arc<dyn CommitCodec> = c.stack().crypto.meta().clone();
    let volume_hash = codec.object_hash(&c.stack().store.volume_bytes().expect("descriptor"));
    let attach = discover_and_verify(&store, &*codec, &volume_hash);
    assert!(
        matches!(attach, Err(lunix_sync::chain::ChainError::NoCommits)),
        "{attach:?}"
    );
    // A fresh add while the cause lasts: the same typed refusal.
    let err = refused(&c);
    assert!(
        matches!(
            &err,
            AddRunError::Add(AddError::NotClosed(
                lunix_sync::backendadd::ClosureGap::OrphanCopy { .. }
            ))
        ),
        "{err:?}"
    );
    // The cause lifted: the add goes through over the residue.
    gone.put_back();
    pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), None, &seam))
    })
    .expect("the cause is gone: the add goes through over the residue");
    assert_bucket_clean(&c);
    c.close();
}

/// M17 c8 F1: the block lives and dies with the add. After a structural
/// refusal (the add ended, its session gone) no add executes, and the passes
/// reclaim a source the collector kept while the add ran. The file of a source
/// is gone during the add, so the add refuses `OrphanCopy`; it is back
/// afterwards. Mutation: `run_add` leaking its guard (the holds' own signal
/// stays on and the first assertion fails).
#[test]
fn after_a_refusal_no_add_executes_and_a_pass_reclaims_a_source() {
    let c = compacted("m17-c8-refused");
    let seam = Arc::new(Seam::default());
    let source = *c.sources.iter().next().expect("a source");
    let gone = Gone::take(c.stack(), source);
    let err = pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), None, &seam))
    })
    .expect_err("the add refuses");
    assert!(
        matches!(
            &err,
            AddRunError::Add(AddError::NotClosed(
                lunix_sync::backendadd::ClosureGap::OrphanCopy { .. }
            ))
        ),
        "{err:?}"
    );
    gone.put_back();
    // The guard's own flag (the session's drop lets go of the holds, which
    // would answer `None` through the switch whatever the flag says).
    assert_eq!(c.stack().add.switches.holds.add_generation(), None);
    assert_eq!(c.stack().add.switches.pins.add_generation(), None);
    assert!(
        passes_reclaim_a_source(&c.clock, c.stack(), &c.sources),
        "the refused add left a block: no source was reclaimed"
    );
    c.close();
}

/// M17 c8 F1: a panic at a hook point (the add's own thread) unwinds through
/// `run_add`: the guard's drop ends the signal, so the passes reclaim a
/// source. Mutation: `ExecGuard::drop` not clearing the signal (the first
/// assertion fails).
#[test]
fn a_panic_at_a_hook_point_ends_the_block() {
    let c = compacted("m17-c8-panic");
    let seam = Arc::new(Seam::default());
    let points = Arc::new(Between {
        points: vec!["copy.after_round"],
        fired: Mutex::new(BTreeSet::new()),
        act: Box::new(|| panic!("a hook point panics")),
    });
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pumped(&c.clock, Duration::from_millis(50), || {
            c.stack()
                .run_add(request(&c.w, &c.tv, c.stack(), Some(points), &seam))
        })
    }));
    assert!(unwound.is_err(), "state exists: the hook panicked");
    // The guard's own flag, not through the switch (the session's drop lets
    // go of the holds, which would answer `None` whatever the flag says).
    assert_eq!(
        c.stack().add.switches.holds.add_generation(),
        None,
        "the panic ended the signal"
    );
    assert_eq!(c.stack().add.switches.pins.add_generation(), None);
    assert!(
        passes_reclaim_a_source(&c.clock, c.stack(), &c.sources),
        "the panicked add left a block: no source was reclaimed"
    );
    pumped(&c.clock, Duration::from_millis(50), || {
        c.stack().add.shutdown()
    });
    c.close();
}

/// What the holds and the switch say about the add at one point: their own
/// signal and the one the collector reads.
type Signals = (Option<u64>, Option<u64>);

/// M17 c8 F1: a restart with the intent present. The process dies after the
/// own EPOCH is installed; the next open is held, its holds rebuilt from the
/// intent and pinning the window, parked in `Claiming` (the collector's passes
/// do not run there), and no run of the add has begun: no add executes. The
/// resume that finishes the flip does not set the signal either (the copy and
/// the barrier are long over; the old `AddHold` derivation kept every hinted
/// source for as long as the rebuilt holds lived). Mutations: `HoldPins::add_generation` answering `Some` whenever
/// the window is not inert (the parked assertion fails); the guard taken for a
/// held open as well (the resume assertion fails).
#[test]
fn a_parked_and_a_resumed_session_after_a_restart_do_not_execute() {
    let mut c = compacted("m17-c8-restart");
    let seam = Arc::new(Seam::default());
    let crypto = c.stack().crypto.meta().clone();
    let kill: Arc<dyn AddPoints> = Arc::new(KillAt("backendadd.after_epoch", Mutex::new(false)));
    let err = pumped(&c.clock, Duration::from_millis(50), || {
        c.stack()
            .run_add(request(&c.w, &c.tv, c.stack(), Some(kill), &seam))
    })
    .expect_err("the process dies");
    assert!(
        matches!(err, AddRunError::Add(AddError::Point(_))),
        "{err:?}"
    );
    // The directory as the dead process left it; the dead engine goes away
    // (its lease keeps renewing until the new process takes it over).
    let restart =
        c.tv.copy_as("restart")
            .expect("the directory as it was left");
    let dead = c.stack.take().expect("the stack");
    let open = AddOpen {
        cfg: config(),
        lease: c.w.lease(&c.tv, crypto),
    };
    let stack = PumpedStack {
        clock: &c.clock,
        stack: Some(pumped(&c.clock, Duration::from_millis(50), || {
            drop(dead);
            restart
                .open_with(|p: &mut OpenParams| {
                    p.add = Some(open);
                    p.clock = Some(c.w.clock.clone());
                })
                .expect("the held open")
        })),
    };
    assert!(
        matches!(stack.add.plan, OpenPlan::Held { .. }),
        "{:?}",
        stack.add.plan
    );
    assert!(stack.add.switches.pins.has_holds(), "state exists: holds");
    let roots = stack.add.switches.pins.roots().expect("pin roots");
    assert!(
        roots.iter().any(|r| r.kind == PinKind::Unpublished),
        "state exists: the rebuilt holds pin the window: {roots:?}"
    );
    assert_eq!(
        stack.add.switches.holds.add_generation(),
        None,
        "a parked session does not execute"
    );
    assert_eq!(stack.add.switches.pins.add_generation(), None);
    // The resume: the signal stays off at every point of the flip's end.
    let seen: Arc<Mutex<Vec<Signals>>> = Arc::default();
    let probe = {
        let (holds, pins) = (
            stack.add.switches.holds.clone(),
            stack.add.switches.pins.clone(),
        );
        let seen = seen.clone();
        move || {
            seen.lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((holds.add_generation(), pins.add_generation()));
        }
    };
    let points = Arc::new(Between {
        points: vec!["backendadd.after_config_put", "backendadd.after_confirm"],
        fired: Mutex::new(BTreeSet::new()),
        act: Box::new(probe),
    });
    pumped(&c.clock, Duration::from_millis(50), || {
        stack.run_add(request(&c.w, &restart, &stack, Some(points), &seam))
    })
    .expect("the resume ends the add");
    let seen = seen.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(seen.len(), 2, "state exists: both points were hit");
    assert!(
        seen.iter().all(|s| *s == (None, None)),
        "the resume executes: {seen:?}"
    );
}
