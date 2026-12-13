//! M16 HARD GATE (design 4.11 item 11, Opus review 49 item 4, M6): the orphan
//! residue of a phase 1 history, through the real compaction, a real bucket,
//! two real imports and warms, and the collector's remote half built by hand,
//! with a positive control.
//!
//! The history (host 0, a real engine, `retain_last` 3): a segment `S` falls
//! under the live threshold and the real collector compacts it into `T`; the
//! tip's chunk is overwritten, so only an older retained FULL still hints `S`;
//! phase 1 deletes `S` locally (asserted); the volume gets a backend and
//! publishes (`T` is in the bucket, `S` never was); known-dead objects `D1`
//! and `D2` (segments no commit names) are published as the positive control.
//! Two hosts import; host 1 and then host 2 take the lease over (the takeover
//! turn), warm, and each runs a real `Gc` with the real half (`RealTier`,
//! `PublishRoots`, `CachedCommits`, `LeaseView`, `build_half`).
//!
//! The gate asserts that `T` is never condemned or sent in the bucket's op log
//! on either host, that a read of the chunk through the window FULL that
//! still hints `S` returns the content, and the **control** (M6): `D` was
//! DELETEd by the host, at least two complete marks began after the EPOCH
//! confirm, and the clock moved past `max(gc_grace, gc_remote_grace)`. A half
//! that never admits fails the control, not the safety asserts.
//!
//! `HalfBuilder::ByHand` is this file's half; `HalfBuilder::Daemon` (the
//! daemon's `SwitchHalf` through `stack::attach_backend`) is run H's exit
//! criterion and is ignored here.

#![cfg(feature = "testsupport")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunix_format::commit::Commit;
use lunix_format::{paths, CommitSeq, CryptoMode, ExtentKind, ObjId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::commit_store::RemoteCommits;
use lunix_gc::remote::config::{RemoteConfig, RemoteGetRate};
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::packs::RemotePacks;
use lunix_gc::{Gc, GcConfig};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::crypto::{CommitCodec, ExtentCodec, OpenExpect, OpenOutput};
use lunix_iface::gc::{
    Collector, GcBudget, GcControl, GcParams, GcProgress, GcState, GcView, TipInfo,
};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::map::{BlockMap, ChunkNo, NodeSource};
use lunix_iface::store::{CommitStore, PackRead, SegmentStore, VolumeDir};
use lunix_iface::sync::AuthorityState;
use lunix_map::{MapConfig, RadixMap};
use lunix_s3::Lane;
use lunix_s3fault::OpKind;
use lunix_sync::chain::RemoteCommitStore;
use lunix_sync::import::{NoWarmPoints, WarmDeps, WarmPhase, Warmer};
use lunix_sync::lease::{AuditEvent, AuditSink};
use lunix_sync::reap::half::{
    build_half, CachedCommits, HalfWiring, HeadWorker, KindWorker, LeaseView, RealTier,
    ReaperSender, SourceWorker, TierLocal, TierPrep,
};
use lunix_sync::reap::kinds::BucketKinds;
use lunix_sync::reap::scan::{BucketReader, Scanner};
use lunix_sync::reap::window::PublishRoots;
use lunix_sync::reap::{NoPoints, Reaper};
use lunixd::bucket::{BackendFactory, BackendKind};
use lunixd::stack::{
    attach_backend, probe_volume, AttachCredential, BackendAttach, BackendAttached, LeaseMode,
    LeaseSetup, VolumeStack,
};
use lunixd::testsupport::{
    payload, BackendOpts, BackendVolume, Driver, HostBucket, MapRegistrar, Takeover, TestVolume,
    TwoHosts, VolumeBuilder,
};

const URL: &str = "s3://test-bucket/vol";
const CHUNK_SIZES: [u32; 2] = [16 << 10, 64 << 10];
const MODES: [CryptoMode; 3] = [
    CryptoMode::Plain,
    CryptoMode::Integrity,
    CryptoMode::Encrypted,
];
/// `gc_grace` of the volumes (the floor with a 1 s read timeout).
const GC_GRACE: Duration = Duration::from_secs(12);
/// `gc_remote_grace` of the half (the default of the daemon).
const REMOTE_GRACE: Duration = Duration::from_secs(240);
/// Complete marks the control demands on each host.
const MARKS_WANTED: usize = 2;

/// Which half the gate runs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HalfBuilder {
    /// `build_half` over the pieces this file assembles.
    ByHand,
    /// The daemon's `SwitchHalf` (run H).
    Daemon,
}

/// What the half does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behaviour {
    /// The real half.
    Real,
    /// A half whose token was "confirmed" in the future: every mark began
    /// before the confirm, so it never admits a delete (the control's teeth).
    NeverAdmits,
}

// ------------------------------------------------------------- entry check

/// Entry assertion (carry 67): the M14 `stale_lookup` fix is in (an index
/// that cannot answer a prefix fails the mark as `Corrupt`) and its
/// `IdLen::Zero` twin test exists. The twin is
/// `an_index_that_cannot_answer_a_prefix_fails_the_mark_and_loses_nothing`
/// (`lunix-sync/tests/reap_warm.rs`, over a real `LsmIndex` opened with
/// `IdLen::Zero`); the collector's own unit test is
/// `an_index_that_cannot_answer_a_prefix_fails_the_stale_lookup_closed`.
fn assert_stale_lookup_fix_landed() {
    const MARK: &str = include_str!("../../lunix-gc/src/mark.rs");
    const TWIN: &str = include_str!("../../lunix-sync/tests/reap_warm.rs");
    let body = MARK
        .split("fn prefix_unsupported() -> Error")
        .nth(1)
        .expect("lunix-gc mark.rs has prefix_unsupported");
    let body = &body[..body.find("\n}\n").expect("end of the function")];
    assert!(
        body.contains("Error::Corrupt"),
        "the stale lookup's Unsupported answer must be Corrupt (M14 fix)"
    );
    assert!(
        MARK.contains(
            "Err(e) if e.kind() == ErrorKind::Unsupported => return Err(prefix_unsupported())"
        ),
        "stale_lookup maps Unsupported through prefix_unsupported"
    );
    assert!(
        TWIN.contains("fn an_index_that_cannot_answer_a_prefix_fails_the_mark_and_loses_nothing")
            && TWIN.contains("real_index(&v, IdLen::Zero)"),
        "the IdLen::Zero twin test is gone"
    );
    assert!(
        MARK.contains("fn an_index_that_cannot_answer_a_prefix_fails_the_stale_lookup_closed"),
        "the collector's unit test is gone"
    );
}

// ------------------------------------------------------------------ helpers

struct Nodes(Arc<dyn PackRead>);

impl NodeSource for Nodes {
    fn reject_node(&self, loc: lunix_format::node::NodeLoc) {
        self.0.reject_node(loc);
    }
    fn load_node(
        &self,
        loc: lunix_format::node::NodeLoc,
        out: &mut Vec<u8>,
    ) -> lunix_iface::Result<()> {
        self.0.read_node(loc, out)
    }
}

struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _event: &AuditEvent) -> lunix_iface::Result<()> {
        Ok(())
    }
}

/// A clock whose sleep only yields (the warmer's pacing takes no time) and
/// whose time is the shared manual clock's.
struct YieldClock(Arc<ManualClock>);

impl Clock for YieldClock {
    fn now(&self) -> lunix_format::TimeMs {
        self.0.now()
    }
    fn monotonic(&self) -> Duration {
        self.0.monotonic()
    }
    fn sleep(&self, _d: Duration) {
        std::thread::yield_now();
    }
}

fn obj(raw: u64) -> ObjId {
    ObjId::from_raw(raw).expect("an object id")
}

/// Runs `f` on a scoped thread while this thread moves `clock` by `step`
/// every few milliseconds, until `f` returned (bounded).
fn with_clock<R: Send>(
    clock: &ManualClock,
    step: Duration,
    what: &str,
    f: impl FnOnce() -> R + Send,
) -> R {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let h = s.spawn(|| {
            let r = f();
            done.store(true, Ordering::SeqCst);
            r
        });
        let t0 = Instant::now();
        while !done.load(Ordering::SeqCst) {
            clock.advance(step);
            std::thread::sleep(Duration::from_millis(2));
            assert!(
                t0.elapsed() < Duration::from_secs(120),
                "{what} did not finish"
            );
        }
        h.join().expect("the thread of the clock-driven call")
    })
}

/// Drops `v` (a stack stops its renewer and publisher, which sleep on the
/// manual clock) while the clock moves. Bounded: a drop that does not end is a
/// failure, except while a panic unwinds, where the drop thread is left behind
/// (a second panic would abort the test binary and hide the first).
fn drop_with_clock<T: Send + 'static>(v: T, clock: &ManualClock) {
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let th = std::thread::spawn(move || {
        drop(v);
        flag.store(true, Ordering::SeqCst);
    });
    let t0 = Instant::now();
    while !done.load(Ordering::SeqCst) {
        clock.advance(Duration::from_secs(3600));
        std::thread::sleep(Duration::from_millis(2));
        if t0.elapsed() >= Duration::from_secs(60) {
            assert!(
                std::thread::panicking(),
                "a drop on the manual clock did not finish"
            );
            return;
        }
    }
    th.join().expect("the drop thread");
}

/// Owns a value that stops threads sleeping on the manual clock; its `Drop`
/// is [`drop_with_clock`] on every exit path, a failing assert included.
struct OnClock<T: Send + 'static> {
    v: Option<T>,
    clock: Arc<ManualClock>,
}

impl<T: Send + 'static> OnClock<T> {
    fn new(v: T, clock: &Arc<ManualClock>) -> Self {
        Self {
            v: Some(v),
            clock: clock.clone(),
        }
    }
}

impl<T: Send + 'static> std::ops::Deref for OnClock<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.v.as_ref().expect("held until drop")
    }
}

impl<T: Send + 'static> Drop for OnClock<T> {
    fn drop(&mut self) {
        if let Some(v) = self.v.take() {
            drop_with_clock(v, &self.clock);
        }
    }
}

/// Moves the manual clock (detached, bounded) once a panic reaches this
/// frame, so a stack that a frame further out drops while unwinding can end.
/// It guards the closure the builder runs inside `with_backend`.
struct PumpOnPanic(Arc<ManualClock>);

impl Drop for PumpOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let clock = self.0.clone();
            std::thread::spawn(move || {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_secs(30) {
                    clock.advance(Duration::from_secs(3600));
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
        }
    }
}

fn local_segments(stack: &VolumeStack) -> BTreeSet<u64> {
    SegmentStore::list(&stack.store)
        .expect("list")
        .iter()
        .map(|s| s.seg.raw())
        .collect()
}

/// The FULLs of the local commit store, ascending.
fn local_fulls(stack: &VolumeStack) -> Vec<lunix_format::commit::Full> {
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let mut out = Vec::new();
    for info in CommitStore::list(&stack.store).expect("commits") {
        let bytes = CommitStore::get(&stack.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            out.push(f);
        }
    }
    out.sort_by_key(|f| f.common.commit_seq);
    out
}

fn open_map(
    stack: &VolumeStack,
    packs: Arc<dyn PackRead>,
    f: &lunix_format::commit::Full,
) -> RadixMap {
    RadixMap::open(
        stack.crypto.extents().clone(),
        Arc::new(Nodes(packs)),
        &f.map_root,
        f.size / u64::from(stack.desc.chunk_size),
        MapConfig::new(stack.desc.map_fanout, stack.desc.id_len),
    )
    .expect("the map opens")
}

/// Raw value of the highest id any of `fulls` names.
fn high_water(fulls: &[lunix_format::commit::Full]) -> u64 {
    fulls
        .iter()
        .flat_map(|f| {
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(&f.index_packs)
                .chain(f.map_root.pack.iter())
                .map(|i| i.raw())
                .collect::<Vec<_>>()
        })
        .max()
        .unwrap_or(0)
}

// ------------------------------------------------------------------- origin

/// What the history on host 0 left.
struct Origin {
    mode: CryptoMode,
    cs: u32,
    tv: TestVolume,
    key_file: Option<PathBuf>,
    /// The source segment (gone locally, never published).
    s: ObjId,
    /// The compaction output.
    t: ObjId,
    /// The window FULLs whose chunk 0 hints `S`.
    stale_fulls: Vec<CommitSeq>,
    /// Segments no commit names, with their bytes (the controls).
    dead: Vec<(ObjId, Vec<u8>)>,
}

#[derive(Default)]
struct Hist {
    s: Option<ObjId>,
    t: Option<ObjId>,
    stale: Vec<CommitSeq>,
    dead: Vec<(ObjId, Vec<u8>)>,
}

fn volume_settings(j: &mut lunix_format::local::VolumeJson) {
    j.retain_last = 3;
    j.read_timeout_ms = 1000;
    j.gc_grace_ms = u64::try_from(GC_GRACE.as_millis()).expect("ms");
}

/// Steps (1) to (4) of the gate: the history, the add.
fn make_origin(two: &TwoHosts, mode: CryptoMode, cs: u32) -> Origin {
    let clock = two.manual().clone();
    let mut b = VolumeBuilder::new(two.dir(&two.origin()))
        .manual()
        .mode(mode)
        .chunk_size(cs)
        .size_bytes(4 << 20)
        .small_journal(4);
    b.json = Some(Box::new(volume_settings));
    let hist = Arc::new(Mutex::new(Hist::default()));
    let h2 = hist.clone();
    let c2 = clock.clone();
    let opts = BackendOpts {
        clock: Some(two.clock()),
        ack_plain: mode == CryptoMode::Plain,
        prefill: Some(Arc::new(move |stack: &VolumeStack| {
            let _pump = PumpOnPanic(c2.clone());
            history(stack, &c2, cs, &h2);
        })),
        ..BackendOpts::default()
    };
    let vol = b
        .with_backend(two.bucket(), two.origin().id(), opts)
        .expect("the add");
    let BackendVolume { tv, stack, .. } = vol;
    drop(OnClock::new(stack, &clock));
    let h = hist.lock().expect("hist");
    let key_file = tv.key_file.clone();
    Origin {
        mode,
        cs,
        key_file,
        tv,
        s: h.s.expect("S"),
        t: h.t.expect("T"),
        stale_fulls: h.stale.clone(),
        dead: h.dead.clone(),
    }
}

/// One pass of the real collector (phase 1) with the clock moving.
fn phase1_pass(stack: &VolumeStack, clock: &ManualClock) {
    let r = with_clock(clock, Duration::from_secs(1), "a phase 1 pass", || {
        stack.engine.run_pass(false)
    });
    r.expect("a phase 1 pass");
}

/// The FULLs whose map hints `seg` for chunk 0.
fn fulls_hinting(stack: &VolumeStack, seg: ObjId) -> Vec<CommitSeq> {
    let mut out = Vec::new();
    for f in local_fulls(stack) {
        let m = open_map(stack, Arc::new(stack.store.clone()), &f);
        if m.get(ChunkNo(0))
            .expect("get")
            .is_some_and(|e| e.seg == seg)
        {
            out.push(f.common.commit_seq);
        }
    }
    out
}

fn history(stack: &VolumeStack, clock: &ManualClock, cs: u32, hist: &Mutex<Hist>) {
    let cs64 = u64::from(cs);
    let mut d = Driver::new(stack).expect("driver");
    let write = |d: &mut Driver, r: std::ops::Range<u64>, tag: u64| {
        for c in r {
            let st = d.write(0, c * cs64, &payload(tag * 100 + c, cs as usize), false);
            assert!(st.is_ok(), "write {c}: {st:?}");
        }
        assert!(d.flush(0).is_ok());
    };
    let cut = |forced: bool| {
        stack.engine.commit_now(forced).expect("a cut");
    };
    // (1) Chunk 0 only ever lives in S; three overwrites of chunks 1..8 roll
    // the FULLs that name S's other chunks out of the window, so S falls
    // under the live threshold.
    write(&mut d, 0..8, 1);
    cut(false);
    let s = *local_segments(stack).iter().next().expect("S");
    let mut mid = Vec::new();
    for tag in 2..=4 {
        let before = local_segments(stack);
        write(&mut d, 1..8, tag);
        cut(false);
        let new = *local_segments(stack)
            .difference(&before)
            .next()
            .expect("a segment per cut");
        if tag <= 3 {
            // Published later as the known-dead objects: written, then
            // overwritten, then deleted locally by phase 1 before the add.
            let name = paths::local::segment_sealed(obj(new));
            let bytes = std::fs::read(stack.voldir.join(name)).expect("the sealed segment");
            mid.push((obj(new), bytes));
        }
    }
    cut(true);
    phase1_pass(stack, clock);
    cut(true);
    // (2) The tip's chunk is overwritten: only older retained FULLs hint S.
    write(&mut d, 0..1, 5);
    cut(false);
    let before = local_segments(stack);
    // The compaction pass: S is compacted into T.
    phase1_pass(stack, clock);
    let after = local_segments(stack);
    let t = *after
        .difference(&before)
        .max()
        .expect("the compaction output T");
    assert!(before.contains(&s), "S is still there before its delete");
    // (3) Phase 1 deletes S while retained FULLs still hint it.
    let mut rounds = 0;
    while local_segments(stack).contains(&s) {
        rounds += 1;
        assert!(rounds <= 8, "phase 1 keeps S: {:?}", local_segments(stack));
        cut(true);
        phase1_pass(stack, clock);
    }
    let stale = fulls_hinting(stack, obj(s));
    assert!(
        !stale.is_empty(),
        "STOP: phase 1 deleted S but no retained FULL hints it any more: the residue did not arise"
    );
    assert!(
        local_segments(stack).contains(&t),
        "T holds the last copy of chunk 0's content"
    );
    drop(d);
    let mut h = hist.lock().expect("hist");
    h.s = Some(obj(s));
    h.t = Some(obj(t));
    h.stale = stale;
    h.dead = mid;
}

/// The bucket key of segment `id` of the volume.
fn seg_key(two: &TwoHosts, o: &Origin, id: ObjId) -> String {
    let be = two
        .origin()
        .open("main", URL, BackendKind::Lease, two.clock())
        .expect("a client")
        .for_volume(&o.tv.uuid);
    be.volume_key(&paths::segment(id))
        .expect("key")
        .full()
        .to_owned()
}

/// Publishes the segment `dead[n]` as an object no commit names.
fn put_dead(two: &TwoHosts, o: &Origin, n: usize) {
    let (id, bytes) = &o.dead[n];
    let be = two
        .origin()
        .open("main", URL, BackendKind::Data, two.clock())
        .expect("a client")
        .for_volume(&o.tv.uuid);
    let key = be.volume_key(&paths::segment(*id)).expect("key");
    be.put_plain(&key, bytes.clone().into(), Lane::Bulk)
        .expect("the control object lands");
}

// ------------------------------------------------------------------ tenures

fn import(two: &TwoHosts, o: &Origin, host: &HostBucket) -> PathBuf {
    let dir = two.dir(host).join("imports");
    std::fs::create_dir_all(&dir).expect("import dir");
    let registry = MapRegistrar::default();
    let journal_max = VolumeBuilder::new(&dir).default_journal_max();
    let tweak = move |j: &mut lunix_format::local::VolumeJson| {
        volume_settings(j);
        j.journal_max = journal_max;
    };
    let imported =
        o.tv.import_into_with(host, URL, &dir, &registry, Some(&tweak))
            .expect("the real import");
    assert_eq!(imported.volume, o.tv.uuid);
    imported.dir
}

fn credential(o: &Origin) -> AttachCredential {
    match o.mode {
        CryptoMode::Plain => AttachCredential::default(),
        CryptoMode::Integrity => AttachCredential {
            key_file: Some(o.tv.voldir.join("integrity.key")),
            mode: Some(CryptoMode::Integrity),
            ..AttachCredential::default()
        },
        CryptoMode::Encrypted => AttachCredential {
            key_file: o.key_file.clone(),
            ..AttachCredential::default()
        },
    }
}

fn attach(
    two: &TwoHosts,
    o: &Origin,
    host: &HostBucket,
    dir: &Path,
    mode: LeaseMode,
) -> BackendAttached {
    let b = VolumeBuilder::new(two.dir(host))
        .manual()
        .mode(o.mode)
        .chunk_size(o.cs)
        .small_journal(4);
    let tv = TestVolume::at(dir, b, o.key_file.clone()).expect("the imported volume");
    let mut op = tv.params();
    op.credential = credential(o);
    op.clock = Some(two.clock());
    let probe = probe_volume(dir, &credential(o)).expect("probe");
    let lease = LeaseSetup {
        owner: host.owner(),
        config: two.lease_config(),
        own: host.own().clone(),
        audit: Arc::new(NullAudit),
    };
    let mut a = BackendAttach::new(op, probe, Arc::new(host.clone()), lease);
    a.mode = mode;
    a.poll = Duration::from_millis(100);
    attach_backend(a).expect("the attach (the takeover turn)")
}

/// What a tenure measured for the control.
#[derive(Debug, Default)]
struct HostReport {
    host: String,
    d_deleted: bool,
    marks_after_epoch: usize,
    clock_past_grace: bool,
}

impl HostReport {
    /// The positive control (M6): all three must hold.
    fn control(&self) -> Result<(), String> {
        let mut why = Vec::new();
        if !self.d_deleted {
            why.push("the known-dead object was never DELETEd".to_owned());
        }
        if self.marks_after_epoch < MARKS_WANTED {
            why.push(format!(
                "{} complete marks began after the EPOCH confirm, {MARKS_WANTED} wanted",
                self.marks_after_epoch
            ));
        }
        if !self.clock_past_grace {
            why.push("the clock did not pass max(gc_grace, gc_remote_grace)".to_owned());
        }
        if why.is_empty() {
            Ok(())
        } else {
            Err(format!("{}: {}", self.host, why.join("; ")))
        }
    }
}

/// One host's tenure: attach, warm, the half by hand, marks.
struct Tenure {
    // Declared first, dropped first: they hold clones of the tier.
    gc: Gc,
    pieces: Pieces,
    a: OnClock<BackendAttached>,
    host: HostBucket,
    clock: Arc<ManualClock>,
    built_at: Duration,
    marks: usize,
    t: ObjId,
}

struct Pieces {
    roots: Arc<PublishRoots>,
    commits: RemoteCommits,
    packs: RemotePacks,
    seg_view: lunixd::stack::GcSegments,
    reaper: Arc<Reaper>,
    // Kept alive for the tenure.
    _scanner: Arc<Scanner>,
    _cached: Arc<CachedCommits>,
}

fn start_tenure(
    two: &TwoHosts,
    o: &Origin,
    host: &HostBucket,
    dir: &Path,
    lease: LeaseMode,
    behaviour: Behaviour,
) -> Tenure {
    let clock = two.manual().clone();
    let a = OnClock::new(attach(two, o, host, dir, lease), &clock);
    let st = &a.stack;
    let remote = st.remote.as_ref().expect("a remote part");
    let auth = remote.authority().clone();
    let data = remote.data().clone();
    let tier = remote.tier().expect("the tier");
    assert_eq!(
        st.index.mode(),
        IndexMode::Lazy,
        "an imported index starts lazy"
    );

    // Pass floor (RC18), then the warm (P7) to its end.
    lunix_sync::reap::passfloor::seed(&data, &st.store).expect("the pass floor seeds");
    let warm_clock: Arc<dyn Clock> = Arc::new(YieldClock(clock.clone()));
    let raw_backend = host
        .open("main", URL, BackendKind::Data, two.clock())
        .expect("an unscoped client");
    let w = Warmer::start(WarmDeps {
        index: st.index.clone() as Arc<dyn ChunkIndex>,
        backend: raw_backend,
        volume: o.tv.uuid,
        footers: st.tier_switches.segments.clone(),
        space: st.space.clone(),
        authority: Arc::new(auth.clone()),
        commits: Arc::new(st.store.clone()),
        codec: st.crypto.meta().clone(),
        clock: warm_clock,
        points: Arc::new(NoWarmPoints),
    })
    .expect("the warmer starts");
    let started = Instant::now();
    loop {
        let s = w.status();
        if matches!(s.phase, WarmPhase::Done | WarmPhase::Stopped(_)) {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the warm never ended"
        );
        std::thread::yield_now();
    }
    let s = w.wait();
    assert_eq!(s.phase, WarmPhase::Done, "the warm ended: {s}");
    assert_eq!(st.index.mode(), IndexMode::Complete, "the index is whole");

    // The tier's inventory of the bucket (once per tenure), the scan.
    tier.rebuild_inventory_now()
        .expect("the inventory rebuilds");
    let seams = Arc::new(RealTier {
        segs: Arc::new(tier.clone()),
        packs: Arc::new(tier.packs()),
    });
    let codec: Arc<dyn CommitCodec> = st.crypto.meta().clone();
    let scanner = Arc::new(Scanner::new(
        Arc::new(BucketReader::new(data.clone())),
        two.clock(),
    ));
    scanner.run().expect("the scan");
    let auth_state: Arc<dyn AuthorityState> = Arc::new(auth.clone());
    let roots = Arc::new(PublishRoots::new(
        Arc::new(st.store.clone()),
        auth_state.clone(),
        Arc::new(st.store.clone()),
        Arc::new(RemoteCommitStore::new(data.clone())),
        codec.clone(),
    ));
    let cached = Arc::new(
        CachedCommits::start(RemoteCommitStore::new(data.clone())).expect("the commit reader"),
    );
    // Warm-up (4.4): every FULL of the window and every listed commit.
    let read = roots.read().expect("the first roots read");
    let window = read.window.expect("a window");
    for seq in &window.fulls {
        cached.warm(*seq).expect("a window FULL reads");
    }
    if let Some(listed) = scanner.view().commits {
        for seq in listed.keys() {
            cached.warm(*seq).expect("a listed commit reads");
        }
    }
    let claimed = a.claimed.clone();
    let lease_view = Arc::new(LeaseView::new(
        claimed.clone(),
        auth_state,
        roots.clone(),
        scanner.clone(),
    ));
    let reaper = Arc::new(
        Reaper::builder(
            o.tv.uuid,
            data.clone(),
            auth.clone(),
            claimed,
            Arc::new(st.store.clone()) as Arc<dyn VolumeDir>,
        )
        .prep(Arc::new(TierPrep::new(seams.clone(), Arc::new(NoPoints))))
        .points(Arc::new(NoPoints))
        .build()
        .expect("the reaper"),
    );
    let fulls = local_fulls(st);
    let floor = OpenFloor::new(obj(high_water(&fulls) + 1));
    let confirmed_at = match behaviour {
        Behaviour::Real => clock.monotonic(),
        Behaviour::NeverAdmits => clock.monotonic() + Duration::from_secs(86_400 * 30),
    };
    let wiring = HalfWiring {
        config: RemoteConfig::new(
            REMOTE_GRACE,
            Duration::from_secs(3600),
            RemoteGetRate::SameAsGc,
        )
        .expect("config"),
        lease: lease_view,
        open_floor: floor,
        confirmed_at,
        sender: Arc::new(ReaperSender::new(reaper.clone())),
        local: Arc::new(TierLocal::new(seams.clone(), scanner.clone())),
        heads: Arc::new(
            HeadWorker::start(Arc::new(BucketReader::new(data.clone())), seams.clone())
                .expect("heads"),
        ),
        kinds: Arc::new(
            KindWorker::start(Arc::new(BucketKinds::new(
                RemoteCommitStore::new(data.clone()),
                codec,
            )))
            .expect("kinds"),
        ),
        source: Arc::new(SourceWorker::start(seams).expect("source")),
    };
    let half = build_half(&*st.index, wiring).expect("the half is built over the scoped index");
    let cfg = GcConfig {
        tip_refs: true,
        ..GcConfig::default()
    };
    let gc = Gc::new(Arc::new(st.store.clone()), cfg).with_remote(Arc::new(half));
    let pieces = Pieces {
        commits: RemoteCommits::new(Arc::new(st.store.clone()), scanner.clone(), cached.clone()),
        packs: RemotePacks::new(st.tier_switches.pack_store.clone(), scanner.clone()),
        seg_view: st.tier_switches.segments.gc_side(),
        roots,
        reaper,
        _scanner: scanner,
        _cached: cached,
    };
    let built_at = clock.monotonic();
    drop(tier);
    Tenure {
        gc,
        pieces,
        a,
        host: host.clone(),
        clock,
        built_at,
        marks: 0,
        t: o.t,
    }
}

impl Tenure {
    /// One collector step over a view of the volume built by hand (the
    /// engine's own collector is the phase 1 one, without the half).
    fn step(&mut self) -> lunix_iface::Result<GcProgress> {
        let s = &self.a.stack;
        let mut fulls = local_fulls(s);
        let retain = usize::try_from(s.json.retain_last).expect("retain");
        let keep_from = fulls.len().saturating_sub(retain);
        fulls.drain(..keep_from);
        let tip = fulls.last().expect("a FULL").clone();
        let high = high_water(&fulls);
        let retained: Vec<Commit> = fulls.iter().cloned().map(Commit::Full).collect();
        let map = open_map(s, s.tier_switches.packs.clone(), &tip);
        let extents: Arc<dyn ExtentCodec> = s.crypto.extents().clone();
        let codec: Arc<dyn CommitCodec> = s.crypto.meta().clone();
        let params = GcParams {
            retain_last: s.json.retain_last,
            grace: Duration::from_millis(s.json.gc_grace_ms),
            read_timeout: Duration::from_millis(s.json.read_timeout_ms),
            rate_bytes_per_s: s.json.gc_rate,
            live_threshold: s.json.gc_live_threshold,
            chunk_size: s.desc.chunk_size,
            id_len: s.desc.id_len,
        };
        let view = GcView {
            retained: &retained,
            tip: TipInfo {
                commit_seq: tip.common.commit_seq,
                map_root: tip.map_root,
                chain_floor: tip.chain_floor,
                high_water_mark: high,
                newest_config: None,
            },
            pins: &*self.pieces.roots,
            map: &map,
            index: &*s.index,
            segments: &self.pieces.seg_view,
            packs: &self.pieces.packs,
            commits: &self.pieces.commits,
            commit_codec: &*codec,
            extents: &*extents,
            state: &s.store,
            space: &*s.space,
            clock: &*s.clock,
            params,
        };
        let budget = GcBudget {
            max_duration: Duration::from_millis(50),
            max_bytes: 4 << 20,
        };
        let r = self.gc.step(&view, budget);
        if let Some(rep) = self.gc.take_mark_report() {
            self.marks += rep.finished.len();
        }
        r
    }

    fn assert_t_safe(&self, what: &str) {
        assert!(
            !self.gc.condemned().contains(&ObjectRef::Segment(self.t)),
            "{what}: T {:?} was condemned",
            self.t
        );
    }

    /// One pass to its end, the reaper's answers settled.
    fn pass(&mut self) {
        self.gc.request_pass();
        self.clock.advance(Duration::from_secs(300));
        let mut finished = false;
        for _ in 0..20_000 {
            let p = self.step().expect("a collector step");
            self.assert_t_safe("during a pass");
            if p.done || p.state == GcState::Idle {
                finished = true;
                break;
            }
            self.clock.advance(if p.state == GcState::Grace {
                REMOTE_GRACE
            } else {
                Duration::from_secs(5)
            });
        }
        assert!(finished, "a pass needed more than 20000 steps");
        // The reaper sends on its own thread: wait for it, then take the
        // answers (stage C).
        assert!(
            self.pieces.reaper.wait_idle(Duration::from_secs(30)),
            "the reaper did not go idle"
        );
        self.step().expect("stage C");
        self.assert_t_safe("after a pass");
    }

    /// The bucket's op log says what this host sent.
    fn deleted_by_host(&self, tb: &lunixd::testsupport::TestBucket, key: &str) -> bool {
        let me = self.host.id().name();
        tb.ops().iter().any(|r| {
            *r.handle == *me.as_str()
                && r.applied
                && match r.kind {
                    OpKind::Delete => r.key == key,
                    OpKind::DeleteBatch => r.applied_keys.iter().any(|k| k == key),
                    _ => false,
                }
        })
    }
}

/// A read of chunk 0 through the window FULL `seq`, the way the engine reads
/// an entry whose hinted segment is gone: the hint first, then the index's
/// candidates confirmed by full id. Returns the plaintext.
fn read_through_full(t: &Tenure, seq: CommitSeq, o: &Origin) -> Vec<u8> {
    let s = &t.a.stack;
    let codec: Arc<dyn CommitCodec> = s.crypto.meta().clone();
    let bytes = match CommitStore::get(&s.store, seq) {
        Ok(b) => b,
        Err(_) => RemoteCommitStore::new(s.remote.as_ref().expect("remote").data().clone())
            .get(seq)
            .expect("the window FULL reads from the bucket"),
    };
    let Commit::Full(f) = codec.open_commit(seq, &bytes).expect("opens") else {
        panic!("{seq:?} is not a FULL");
    };
    let map = open_map(s, s.tier_switches.packs.clone(), &f);
    let entry = map
        .get(ChunkNo(0))
        .expect("get")
        .expect("chunk 0 is written");
    let extents = s.crypto.extents().clone();
    let open =
        |hint: &lunix_format::Hint, expect: &OpenExpect<'_>| -> lunix_iface::Result<Vec<u8>> {
            let mut raw = Vec::new();
            s.tier_switches.segments.read_extent(hint, &mut raw)?;
            let mut out = Vec::new();
            extents.open(ExtentKind::Data, &raw, expect, &mut out)?;
            Ok(out)
        };
    let hint = lunix_format::Hint {
        seg: entry.seg,
        off: entry.off,
        clen: entry.clen,
    };
    let expect = OpenExpect {
        chunk_size: o.cs,
        chunk_id: None,
        id_prefix: Some(&entry.prefix),
        verify_id: true,
        output: OpenOutput::Plaintext,
    };
    if let Ok(v) = open(&hint, &expect) {
        return v;
    }
    for cand in s.index.get_by_prefix(&entry.prefix).expect("prefix lookup") {
        if cand.hint == hint || !entry.prefix.matches(&cand.id) {
            continue;
        }
        let expect = OpenExpect {
            chunk_size: o.cs,
            chunk_id: Some(&cand.id),
            id_prefix: None,
            verify_id: true,
            output: OpenOutput::Plaintext,
        };
        if let Ok(v) = open(&cand.hint, &expect) {
            return v;
        }
    }
    panic!("chunk 0 through FULL {seq:?} did not read: the hint is gone and no index copy opens");
}

/// The whole gate for one configuration.
fn gate(mode: CryptoMode, cs: u32, builder: HalfBuilder, behaviour: Behaviour) -> Vec<HostReport> {
    assert_stale_lookup_fix_landed();
    assert_eq!(
        builder,
        HalfBuilder::ByHand,
        "run H: the daemon's SwitchHalf through stack::attach_backend"
    );
    let two = TwoHosts::new(&format!("m16g-{mode:?}-{}k", cs >> 10).to_lowercase());
    let clock = two.manual().clone();
    // (1) to (4).
    let o = make_origin(&two, mode, cs);
    put_dead(&two, &o, 0);
    // (5) two real imports.
    let dir_a = import(&two, &o, &two.a());
    let dir_b = import(&two, &o, &two.b());
    let want = payload(100, cs as usize);
    let tb = two.bucket();
    let tk = seg_key(&two, &o, o.t);
    let mut reports = Vec::new();
    for (n, (host, dir)) in [(two.a(), dir_a), (two.b(), dir_b)].into_iter().enumerate() {
        if n == 1 {
            put_dead(&two, &o, 1);
        }
        let dk = seg_key(&two, &o, o.dead[n].0);
        // The takeover turn: the previous holder is gone without releasing.
        let lease = two.takeover(Takeover::Expire);
        let mut t = start_tenure(&two, &o, &host, &dir, lease, behaviour);
        assert!(
            tb.image().objects().any(|(k, _)| k == tk),
            "T is in the bucket before the marks"
        );
        // State exists: the window FULLs that hint the gone S read through
        // the index to T's copy.
        assert!(!o.stale_fulls.is_empty());
        for seq in &o.stale_fulls {
            assert_eq!(
                read_through_full(&t, *seq, &o),
                want,
                "{seq:?} before the marks"
            );
        }
        // (6) the marks: enough passes for two complete marks and the grace.
        for _ in 0..6 {
            t.pass();
            if t.marks >= MARKS_WANTED && t.deleted_by_host(tb, &dk) {
                break;
            }
        }
        // (7) T was never sent, in the bucket's op log.
        t.assert_t_safe("at the end");
        assert!(!tb.deletes().contains(&tk), "T was deleted in the bucket");
        assert!(
            !tb.ops().iter().any(|r| (r.key == tk
                && matches!(r.kind, OpKind::Delete | OpKind::DeleteBatch))
                || r.applied_keys.contains(&tk)),
            "a DELETE of T was sent"
        );
        for seq in &o.stale_fulls {
            assert_eq!(
                read_through_full(&t, *seq, &o),
                want,
                "{seq:?} after the marks"
            );
        }
        reports.push(HostReport {
            host: host.id().name(),
            d_deleted: t.deleted_by_host(tb, &dk),
            marks_after_epoch: t.marks,
            clock_past_grace: clock.monotonic() - t.built_at > GC_GRACE.max(REMOTE_GRACE),
        });
        // The host stops (no release); the next one takes over.
        // `Tenure` drops its fields in order: the collector and the pieces
        // that hold clones of the tier, then the stack, on the clock.
        drop(t);
    }
    let _ = o.s;
    reports
}

fn configs() -> Vec<(CryptoMode, u32)> {
    MODES
        .iter()
        .flat_map(|m| CHUNK_SIZES.iter().map(move |c| (*m, *c)))
        .collect()
}

/// The HARD GATE: 3 modes x 2 chunk sizes, positive control included.
#[test]
fn stack_bucket_orphan_gate() {
    for (mode, cs) in configs() {
        let reports = gate(mode, cs, HalfBuilder::ByHand, Behaviour::Real);
        assert_eq!(reports.len(), 2, "both hosts took a turn");
        for r in &reports {
            r.control()
                .unwrap_or_else(|e| panic!("{mode:?} {cs}: the positive control failed: {e}"));
        }
    }
}

/// Run H's exit criterion: the same body through the daemon's half.
#[test]
#[ignore = "run H"]
fn stack_bucket_orphan_gate_daemon() {
    for (mode, cs) in configs() {
        let reports = gate(mode, cs, HalfBuilder::Daemon, Behaviour::Real);
        for r in &reports {
            r.control().expect("the positive control");
        }
    }
}

/// The control has teeth: a half that never admits passes every safety assert
/// of the body and fails the control.
#[test]
fn gate_control_fails_for_a_half_that_never_admits() {
    for (mode, cs) in configs() {
        let reports = gate(mode, cs, HalfBuilder::ByHand, Behaviour::NeverAdmits);
        assert_eq!(reports.len(), 2);
        for r in &reports {
            let e = r
                .control()
                .expect_err("a half that never admits must fail the control");
            assert!(e.contains("never DELETEd"), "{e}");
        }
    }
}
