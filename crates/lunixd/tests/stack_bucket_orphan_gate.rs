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
    attach_backend, probe_volume, AttachCredential, BackendAttach, BackendAttached, Graveyard,
    HalfHooks, LeaseMode, LeaseSetup, VolumeStack,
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
    /// The real half, with the daemon's driver parked at its "half" step while
    /// passes run past the grace, then released in the middle of a pass (the
    /// daemon's tenure only; M2 of the two-phase arm).
    ParkedAtHalf,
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
    // An `#[ignore]` on a twin would keep the names and silence the test.
    let at = TWIN
        .find("fn an_index_that_cannot_answer_a_prefix_fails_the_mark_and_loses_nothing")
        .expect("the twin");
    // Bytes, not a `str` slice: 200 bytes back may fall inside a character.
    let before = String::from_utf8_lossy(&TWIN.as_bytes()[at.saturating_sub(200)..at]);
    let line_start = before.rfind("\n}\n").map_or(0, |i| i + 3);
    assert!(
        !before[line_start..].contains("#[ignore"),
        "the IdLen::Zero twin test is ignored"
    );
    let at = MARK
        .find("fn an_index_that_cannot_answer_a_prefix_fails_the_stale_lookup_closed")
        .expect("the unit test");
    // Bytes, not a `str` slice: 200 bytes back may fall inside a character.
    let before = String::from_utf8_lossy(&MARK.as_bytes()[at.saturating_sub(200)..at]);
    let line_start = before.rfind("\n}\n").map_or(0, |i| i + 3);
    assert!(
        !before[line_start..].contains("#[ignore"),
        "the collector's unit test is ignored"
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

/// The step and the total of virtual time a stop may be given: the stop of a
/// stack ends within a few lease polls, so a stop that needs the whole budget
/// is a stop that hangs, and it fails instead of running the origin's lease
/// out while its stack is still stopping (review m16g, NIT).
const STOP_STEP: Duration = Duration::from_secs(2);
const STOP_BUDGET: Duration = Duration::from_secs(1200);

/// Moves `clock` by [`STOP_STEP`] for the threads asleep on it, only while
/// `done` is unset and only after they have slept a stretch of real time
/// (everyone else is idle), at most [`STOP_BUDGET`] in all and 60 s of real
/// time. True when `done` was set, false when a bound ran out.
fn bounded_advance(clock: &ManualClock, done: &AtomicBool) -> bool {
    let t0 = Instant::now();
    let mut spent = Duration::ZERO;
    let mut asleep_since: Option<Instant> = None;
    while !done.load(Ordering::SeqCst) {
        if clock.sleepers() > 0 {
            let since = *asleep_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(5) {
                if spent >= STOP_BUDGET {
                    return false;
                }
                clock.advance(STOP_STEP);
                spent += STOP_STEP;
                asleep_since = None;
            }
        } else {
            asleep_since = None;
        }
        if t0.elapsed() >= Duration::from_secs(60) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// Drops `v` (a stack stops its renewer and publisher, which sleep on the
/// manual clock) while the clock moves by [`bounded_advance`]. A drop that
/// does not end is a failure, except while a panic unwinds, where the drop
/// thread is left behind (a second panic would abort the test binary and hide
/// the first).
fn drop_with_clock<T: Send + 'static>(v: T, clock: &ManualClock) {
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let th = std::thread::spawn(move || {
        drop(v);
        flag.store(true, Ordering::SeqCst);
    });
    if !bounded_advance(clock, &done) {
        assert!(
            std::thread::panicking(),
            "a drop on the manual clock did not finish within its time budget"
        );
        return;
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

/// Moves the manual clock (detached, bounded by [`bounded_advance`]) once a
/// panic reaches this frame, so a stack that a frame further out drops while
/// unwinding can end. It guards the closure the builder runs inside
/// `with_backend`.
struct PumpOnPanic(Arc<ManualClock>);

impl Drop for PumpOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let clock = self.0.clone();
            std::thread::spawn(move || {
                // Never set: the advance ends at its own bounds.
                bounded_advance(&clock, &AtomicBool::new(false));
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
        // The residue is the point of the gate: the add refuses a root over the
        // deleted `S` (M17 c5 ruling A), so the bucket is made the way the
        // exact-set publish path of the carry would leave it.
        publish_orphan_roots: true,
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
    let stack = OnClock::new(stack, &clock);
    assert_dead_is_dead(two, &tv, &hist.lock().expect("hist").dead, &stack);
    drop(stack);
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
    seg_key_of(two, &o.tv.uuid, id)
}

fn seg_key_of(two: &TwoHosts, uuid: &lunix_format::VolumeUuid, id: ObjId) -> String {
    let be = two
        .origin()
        .open("main", URL, BackendKind::Lease, two.clock())
        .expect("a client")
        .for_volume(uuid);
    be.volume_key(&paths::segment(id))
        .expect("key")
        .full()
        .to_owned()
}

/// The window of the FULLs `fulls` (ascending): the newest FULL's floor `c1`,
/// lowered to the least floor any FULL from `c1` up records, the rule of
/// `PublishRoots` (the gate does not call it: it asserts over the bucket).
fn window_of(fulls: &[lunix_format::commit::Full]) -> Vec<&lunix_format::commit::Full> {
    let newest = fulls.last().expect("a FULL");
    let c1 = newest.chain_floor;
    let floor = fulls
        .iter()
        .filter(|f| f.common.commit_seq >= c1)
        .map(|f| f.chain_floor)
        .chain(std::iter::once(c1))
        .min()
        .expect("a floor");
    fulls
        .iter()
        .filter(|f| f.common.commit_seq >= floor)
        .collect()
}

/// M1 (Fable m16g): `D` is dead when it is published, not by arithmetic
/// nobody checks: gone locally, not yet in the bucket, and named by no FULL of
/// the bucket's window `[floor, tip]` (neither listed in `new_segments` or the
/// packs nor mapped by any chunk). Run with the origin's stack still open.
fn assert_dead_is_dead(
    two: &TwoHosts,
    tv: &TestVolume,
    dead: &[(ObjId, Vec<u8>)],
    stack: &VolumeStack,
) {
    let tb = two.bucket();
    // The window, read from the bucket (what a later reader sees).
    let be = two
        .origin()
        .open("main", URL, BackendKind::Data, two.clock())
        .expect("a client")
        .for_volume(&tv.uuid);
    let remote = RemoteCommitStore::new(be);
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let tip = CommitStore::tip(&remote)
        .expect("tip")
        .expect("the bucket has commits");
    let mut fulls = Vec::new();
    for n in 0..=tip.0 {
        let Ok(bytes) = CommitStore::get(&remote, CommitSeq(n)) else {
            continue;
        };
        if let Commit::Full(f) = codec.open_commit(CommitSeq(n), &bytes).expect("opens") {
            fulls.push(f);
        }
    }
    let window = window_of(&fulls);
    assert!(!window.is_empty(), "the bucket has a window");
    for (id, _) in dead {
        let name = paths::local::segment_sealed(*id);
        assert!(
            !stack.voldir.join(&name).exists(),
            "D {id:?} is still a local file: it is not dead yet"
        );
        let key = seg_key_of(two, &tv.uuid, *id);
        assert!(
            !tb.image().objects().any(|(k, _)| k == key),
            "D {id:?} is already in the bucket"
        );
        for f in &window {
            let seq = f.common.commit_seq;
            assert!(
                !f.new_segments.contains(id),
                "D {id:?} is listed by window FULL {seq:?}: it is live"
            );
            let map = open_map(stack, Arc::new(stack.store.clone()), f);
            for c in 0..f.size / u64::from(stack.desc.chunk_size) {
                assert!(
                    map.get(ChunkNo(c))
                        .expect("get")
                        .is_none_or(|e| e.seg != *id),
                    "D {id:?} is mapped by chunk {c} of window FULL {seq:?}: it is live"
                );
            }
        }
    }
}

/// Publishes the segment `dead[n]` as an object no commit names.
fn put_dead(two: &TwoHosts, o: &Origin, n: usize) {
    let (id, bytes) = &o.dead[n];
    assert!(
        !o.tv.voldir.join(paths::local::segment_sealed(*id)).exists(),
        "D {id:?} is a local file at put time"
    );
    let key = seg_key(two, o, *id);
    assert!(
        !two.bucket().image().objects().any(|(k, _)| k == key),
        "D {id:?} is in the bucket before it is put"
    );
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
    hooks: HalfHooks,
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
    let mut a = BackendAttach::with_graveyard(
        op,
        probe,
        Arc::new(host.clone()),
        lease,
        Graveyard::new(Arc::new(|| false)),
    );
    a.mode = mode;
    a.poll = Duration::from_millis(100);
    a.half_hooks = hooks;
    attach_backend(a).expect("the attach (the takeover turn)")
}

/// What a tenure measured for the control.
#[derive(Debug, Default)]
struct HostReport {
    host: String,
    /// Which builder made the half this host ran (the path was taken).
    via: Option<HalfBuilder>,
    /// For the daemon: the steps its driver took, in order.
    steps: Vec<&'static str>,
    d_deleted: bool,
    marks_after_epoch: usize,
    clock_past_grace: bool,
    /// For the daemon: objects the collector un-condemned while the tier's
    /// delete mark stood (`RemoteStats::uncondemned_marked`); `None` for the
    /// by-hand half, whose counters this gate does not read.
    uncondemned_marked: Option<u64>,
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
    /// The monotonic time the half's token counts from (the EPOCH confirm).
    confirmed_at: Duration,
    /// Marks that began at or after `confirmed_at` and finished.
    marks: usize,
    /// When the running mark began (the call that first reported it).
    mark_began: Option<Duration>,
    t: ObjId,
    /// The known-dead object of this tenure and when the collector first
    /// condemned it (the grace runs from there).
    d: ObjId,
    d_condemned_at: Option<Duration>,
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
    d: ObjId,
) -> Tenure {
    let clock = two.manual().clone();
    // The by-hand half: the daemon's driver never starts, so its half stays
    // unarmed and this file's `Gc` is the only one that deletes.
    let by_hand = HalfHooks {
        disabled: true,
        ..HalfHooks::default()
    };
    let a = OnClock::new(attach(two, o, host, dir, lease, by_hand), &clock);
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
    // The attach's own EPOCH confirm instant (review m16g H2), not a later read.
    let real_confirm = a.confirmed_at;
    let confirmed_at = match behaviour {
        Behaviour::Real | Behaviour::ParkedAtHalf => real_confirm,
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
        repair: None,
        repair_floor: Duration::ZERO,
        upload_floor: Arc::new(|_| Duration::ZERO),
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
    drop(tier);
    Tenure {
        gc,
        pieces,
        a,
        host: host.clone(),
        clock,
        confirmed_at,
        marks: 0,
        mark_began: None,
        t: o.t,
        d,
        d_condemned_at: None,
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
        let before = self.clock.monotonic();
        let r = self.gc.step(&view, budget);
        if let Some(rep) = self.gc.take_mark_report() {
            for m in &rep.finished {
                let began = if m.began_in_call {
                    before
                } else {
                    self.mark_began.take().unwrap_or(before)
                };
                // Only a mark that began after the confirm counts (S7).
                if began >= self.confirmed_at {
                    self.marks += 1;
                }
            }
            if !rep.finished.is_empty() {
                self.mark_began = None;
            }
            if rep.started.is_some() && self.mark_began.is_none() {
                self.mark_began = Some(before);
            }
        }
        if self.d_condemned_at.is_none()
            && self.gc.condemned().contains(&ObjectRef::Segment(self.d))
        {
            self.d_condemned_at = Some(self.clock.monotonic());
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
fn read_through_full(a: &BackendAttached, seq: CommitSeq, o: &Origin) -> Vec<u8> {
    read_chunk_through_full(a, seq, 0, o).expect("chunk 0 is written in every window FULL")
}

/// [`read_through_full`] of chunk `chunk`; `None` when the FULL's map has no
/// entry for it.
fn read_chunk_through_full(
    a: &BackendAttached,
    seq: CommitSeq,
    chunk: u64,
    o: &Origin,
) -> Option<Vec<u8>> {
    let s = &a.stack;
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
    let entry = map.get(ChunkNo(chunk)).expect("get")?;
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
        return Some(v);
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
            return Some(v);
        }
    }
    panic!(
        "chunk {chunk} through FULL {seq:?} did not read: the hint is gone and no index copy opens"
    );
}

/// The asserts every tenure makes after its marks, whoever built the half:
/// `T` was never sent and is in the bucket, every written chunk reads through
/// every FULL of the window the bucket keeps (M1), the FULLs that hint the gone
/// `S` still read `T`'s content.
fn assert_after_marks(
    a: &BackendAttached,
    tb: &lunixd::testsupport::TestBucket,
    o: &Origin,
    tk: &str,
    window: &[CommitSeq],
    want: &[u8],
) {
    assert!(
        !tb.deletes().contains(&tk.to_owned()),
        "T was deleted in the bucket"
    );
    assert!(!delete_attempted(&tb.ops(), tk), "a DELETE of T was sent");
    // The reaper deletes with one single-key DELETE per object (the backend
    // has no batch call), and a single DELETE logs its key whether or not it
    // took effect: the check above sees an unapplied attempt. The log records
    // the keys of a batch only when it was applied, so an unapplied batch could
    // have carried T unseen: there must be none (it cannot happen today,
    // `unapplied_batch_is_seen` keeps the check honest).
    assert!(
        !unapplied_batch(&tb.ops()),
        "a DeleteBatch that was not applied: its keys are not in the log"
    );
    assert!(
        tb.image().objects().any(|(k, _)| k == tk),
        "T is gone from the bucket after the tenure"
    );
    let chunks = 8;
    let mut reads = 0;
    for seq in window {
        for c in 0..chunks {
            if read_chunk_through_full(a, *seq, c, o).is_some() {
                reads += 1;
            }
        }
    }
    assert!(
        reads >= chunks,
        "chunks were read through the window FULLs: {reads}"
    );
    for seq in &o.stale_fulls {
        assert_eq!(
            read_through_full(a, *seq, o),
            want,
            "{seq:?} after the marks"
        );
    }
}

/// The FULLs of the window the bucket keeps, read from the bucket alone.
fn bucket_window(two: &TwoHosts, o: &Origin, a: &BackendAttached) -> Vec<CommitSeq> {
    let s = &a.stack;
    let be = two
        .origin()
        .open("main", URL, BackendKind::Data, two.clock())
        .expect("a client")
        .for_volume(&o.tv.uuid);
    let remote = RemoteCommitStore::new(be);
    let codec: Arc<dyn CommitCodec> = s.crypto.meta().clone();
    let tip = CommitStore::tip(&remote)
        .expect("tip")
        .expect("the bucket has commits");
    let mut fulls = Vec::new();
    for n in 0..=tip.0 {
        let Ok(bytes) = CommitStore::get(&remote, CommitSeq(n)) else {
            continue;
        };
        if let Commit::Full(f) = codec.open_commit(CommitSeq(n), &bytes).expect("opens") {
            fulls.push(f);
        }
    }
    let window: Vec<CommitSeq> = window_of(&fulls)
        .iter()
        .map(|f| f.common.commit_seq)
        .collect();
    assert!(!window.is_empty(), "the bucket has a window");
    window
}

/// One host's turn with the half built by hand.
fn by_hand_tenure(
    two: &TwoHosts,
    o: &Origin,
    host: &HostBucket,
    dir: &Path,
    behaviour: Behaviour,
    dead: ObjId,
    want: &[u8],
) -> HostReport {
    let clock = two.manual().clone();
    let tb = two.bucket();
    let tk = seg_key(two, o, o.t);
    let dk = seg_key(two, o, dead);
    // The takeover turn: the previous holder is gone without releasing.
    let lease = two.takeover(Takeover::Expire);
    let mut t = start_tenure(two, o, host, dir, lease, behaviour, dead);
    assert!(
        tb.image().objects().any(|(k, _)| k == tk),
        "T is in the bucket before the marks"
    );
    // State exists: the window FULLs that hint the gone S read through the
    // index to T's copy.
    assert!(!o.stale_fulls.is_empty());
    for seq in &o.stale_fulls {
        assert_eq!(
            read_through_full(&t.a, *seq, o),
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
    let window = t
        .pieces
        .roots
        .read()
        .expect("the window reads")
        .window
        .expect("a window")
        .fulls;
    assert_after_marks(&t.a, tb, o, &tk, &window, want);
    let report = HostReport {
        host: host.id().name(),
        via: Some(HalfBuilder::ByHand),
        steps: Vec::new(),
        d_deleted: t.deleted_by_host(tb, &dk),
        marks_after_epoch: t.marks,
        clock_past_grace: t
            .d_condemned_at
            .is_some_and(|c| clock.monotonic() - c >= GC_GRACE.max(REMOTE_GRACE)),
        uncondemned_marked: None,
    };
    // The host stops (no release); the next one takes over. `Tenure` drops its
    // fields in order: the collector and the pieces that hold clones of the
    // tier, then the stack, on the clock.
    drop(t);
    report
}

/// The steps of a tenure the daemon takes, in order, with whether the half was
/// armed when the step ran: only the last may see it armed.
const DAEMON_STEPS: [&str; 7] = [
    "passfloor",
    "warm",
    "inventory",
    "scan",
    "warmup",
    "half",
    "arm",
];

/// Runs `f` on a scoped thread while this thread moves `clock` by `step` and
/// calls `watch` every few milliseconds, until `f` returned (bounded).
fn with_clock_watch<R: Send>(
    clock: &ManualClock,
    step: Duration,
    what: &str,
    f: impl FnOnce() -> R + Send,
    mut watch: impl FnMut(),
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
            watch();
            std::thread::sleep(Duration::from_millis(2));
            assert!(
                t0.elapsed() < Duration::from_secs(120),
                "{what} did not finish"
            );
        }
        h.join().expect("the thread of the clock-driven call")
    })
}

/// The condemned list of the volume, as the collector last stored it.
fn condemned_of(a: &BackendAttached) -> BTreeSet<ObjectRef> {
    use lunix_iface::store::GcStateStore;
    match GcStateStore::load_condemned(&a.stack.store).expect("the list reads") {
        None => BTreeSet::new(),
        Some(file) => lunix_gc::CondemnedList::from_file(&file)
            .expect("the list decodes")
            .entries
            .keys()
            .copied()
            .collect(),
    }
}

/// The driver's hold at the "half" step.
#[derive(Default)]
struct Park {
    reached: AtomicBool,
    release: AtomicBool,
}

impl Drop for Park {
    fn drop(&mut self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

/// M2 of the two-phase arm, through the daemon's own driver: the driver waits
/// at its "half" step (the half unarmed), passes run past `gc_remote_grace`
/// with nothing sent or condemned, then the driver is let go in the middle of
/// a pass, so the half is stored while a collector call that began without it
/// is running. Safety asserts only: T is never condemned and nothing of the
/// bucket is deleted before the collector adopted the half.
///
/// What this does not prove: that `confirmed_at` is sampled at the adoption and
/// not at the arm. Moving the sample to the arm leaves this case green, because
/// the difference shows only for a mark that began after the arm and before the
/// adoption, which needs the arm to fall between two steps of one collector call
/// (a mark begun after the call's own adoption). Timing the release from this
/// thread cannot hit that window; the unit test
/// `mark_spanning_arm_never_vouches_or_admits` (lunix-sync, reap_switch) is red
/// for that mutant. A gate-level proof needs a test hook in the collector's
/// call (after its adoption, before a mark begins) that releases the park.
#[allow(clippy::too_many_arguments, reason = "a test step of the gate")]
fn parked_passes(
    a: &BackendAttached,
    clock: &ManualClock,
    park: &Park,
    tb: &lunixd::testsupport::TestBucket,
    host: &HostBucket,
    tk: &str,
    dk: &str,
    dead: ObjId,
    o: &Origin,
) -> Option<Duration> {
    let half = a
        .stack
        .remote
        .as_ref()
        .expect("a remote part")
        .shared()
        .half();
    let me = host.id().name();
    let condemned_at = std::cell::Cell::new(None);
    let deleted = |key: &str| {
        tb.ops().iter().any(|r| {
            *r.handle == *me.as_str()
                && r.applied
                && match r.kind {
                    OpKind::Delete => r.key == key,
                    OpKind::DeleteBatch => r.applied_keys.iter().any(|k| k == key),
                    _ => false,
                }
        })
    };
    let check = || {
        let list = condemned_of(a);
        assert!(
            !list.contains(&ObjectRef::Segment(o.t)),
            "T {:?} was condemned",
            o.t
        );
        if condemned_at.get().is_none() && list.contains(&ObjectRef::Segment(dead)) {
            condemned_at.set(Some(clock.monotonic()));
        }
        assert!(!deleted(tk), "T was sent a DELETE");
        if deleted(dk) {
            assert!(
                half.is_adopted(),
                "D was deleted before the half was adopted"
            );
        }
    };
    with_clock(clock, Duration::from_secs(1), "the park", || {
        let t0 = Instant::now();
        while !park.reached.load(Ordering::SeqCst) {
            assert!(
                t0.elapsed() < Duration::from_secs(100),
                "the driver never reached its half step"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    assert!(
        !half.is_armed(),
        "state exists: the driver is parked, unarmed"
    );
    // Passes without a half, until the clock is past the grace.
    let start = clock.monotonic();
    let mut n = 0;
    while clock.monotonic() - start < REMOTE_GRACE.max(GC_GRACE) * 2 {
        n += 1;
        assert!(n < 400, "the clock never passed the grace");
        with_clock_watch(
            clock,
            Duration::from_secs(1),
            "a pass without the half",
            || a.stack.engine.run_pass(false),
            check,
        )
        .expect("a pass without the half");
        check();
    }
    assert!(
        !half.is_armed(),
        "state exists: still unarmed after the grace"
    );
    assert!(!deleted(dk), "state exists: nothing deleted without a half");
    // One more pass, and the driver is let go inside it.
    let began = clock.monotonic();
    let mut released = false;
    with_clock_watch(
        clock,
        Duration::from_secs(1),
        "a pass the arm falls into",
        || a.stack.engine.run_pass(false),
        || {
            if !released && clock.monotonic() > began {
                park.release.store(true, Ordering::SeqCst);
                released = true;
            }
            check();
        },
    )
    .expect("a pass the arm falls into");
    park.release.store(true, Ordering::SeqCst);
    check();
    condemned_at.get()
}

/// One host's turn with the daemon's own half: `attach_backend` starts the
/// remote driver, which arms the `SwitchHalf` of the engine's collector; the
/// gate builds no `Reaper`, `LeaseView` or `Gc`, and drives passes through the
/// engine's `run_pass`.
fn daemon_tenure(
    two: &TwoHosts,
    o: &Origin,
    host: &HostBucket,
    dir: &Path,
    behaviour: Behaviour,
    dead: ObjId,
    want: &[u8],
) -> HostReport {
    let clock = two.manual().clone();
    let tb = two.bucket();
    let tk = seg_key(two, o, o.t);
    let dk = seg_key(two, o, dead);
    let lease = two.takeover(Takeover::Expire);
    let trace: Arc<Mutex<Vec<(&'static str, bool)>>> = Arc::default();
    let tr = trace.clone();
    let parked = behaviour == Behaviour::ParkedAtHalf;
    let park = Arc::new(Park::default());
    let park_gate = Arc::clone(&park);
    let hooks = HalfHooks {
        // The control's teeth: a token "confirmed" in the far future, so every
        // mark began before it (safe direction only).
        confirm_delay: match behaviour {
            Behaviour::Real | Behaviour::ParkedAtHalf => Duration::ZERO,
            Behaviour::NeverAdmits => Duration::from_secs(86_400 * 3650),
        },
        trace: Some(Arc::new(move |step, armed| {
            tr.lock().expect("trace").push((step, armed));
            if parked && step == "half" {
                // The driver thread waits here (bounded) until the test lets it
                // go on to arm the half.
                park_gate.reached.store(true, Ordering::SeqCst);
                let t0 = Instant::now();
                while !park_gate.release.load(Ordering::SeqCst)
                    && t0.elapsed() < Duration::from_secs(100)
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        })),
        ..HalfHooks::default()
    };
    let a = OnClock::new(attach(two, o, host, dir, lease, hooks), &clock);
    let half = a
        .stack
        .remote
        .as_ref()
        .expect("a remote part")
        .shared()
        .half();
    assert_eq!(
        a.stack.index.mode(),
        IndexMode::Lazy,
        "an imported index starts lazy"
    );
    // The driver brings the tenure up on its own thread; its warm-up paces on
    // the manual clock, which this thread moves.
    let warm_wait = || {
        let t0 = Instant::now();
        // The driver traces "arm" before it calls `arm`: wait for the call in
        // both behaviours (a half that never admits is armed all the same).
        while !half.is_armed() {
            assert!(
                t0.elapsed() < Duration::from_secs(100),
                "the half was never armed: {:?}",
                trace.lock().expect("trace")
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        while trace.lock().expect("trace").len() < DAEMON_STEPS.len() {
            assert!(
                t0.elapsed() < Duration::from_secs(100),
                "the driver never reached its last step: {:?}",
                trace.lock().expect("trace")
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    // The first time D is on the condemned list (the grace runs from there).
    let mut d_condemned_at: Option<Duration> = None;
    if parked {
        d_condemned_at = parked_passes(&a, &clock, &park, tb, host, &tk, &dk, dead, o);
    }
    with_clock(
        &clock,
        Duration::from_secs(1),
        "the half's arming",
        warm_wait,
    );
    // (H1) The path was taken: the daemon's steps ran in the by-hand order and
    // the half was unarmed at every step before the last.
    let steps = trace.lock().expect("trace").clone();
    assert_eq!(
        steps.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        DAEMON_STEPS.to_vec(),
        "the daemon's tenure order"
    );
    assert!(
        steps.iter().all(|(_, armed)| !armed),
        "the half was armed before the tenure completed: {steps:?}"
    );
    assert!(half.is_armed(), "the daemon's half is armed");
    assert_eq!(
        a.stack.index.mode(),
        IndexMode::Complete,
        "the warm ended with the index whole before the half armed"
    );
    assert!(
        tb.image().objects().any(|(k, _)| k == tk),
        "T is in the bucket before the marks"
    );
    assert!(!o.stale_fulls.is_empty());
    for seq in &o.stale_fulls {
        assert_eq!(
            read_through_full(&a, *seq, o),
            want,
            "{seq:?} before the marks"
        );
    }
    // (6) the marks, driven through the engine's own collector.
    let mut passes = 0;
    for _ in 0..12 {
        passes += 1;
        let mut watch = || {
            let list = condemned_of(&a);
            assert!(
                !list.contains(&ObjectRef::Segment(o.t)),
                "T {:?} was condemned",
                o.t
            );
            if d_condemned_at.is_none() && list.contains(&ObjectRef::Segment(dead)) {
                d_condemned_at = Some(clock.monotonic());
            }
        };
        with_clock_watch(
            &clock,
            Duration::from_secs(1),
            "a pass through the engine",
            || a.stack.engine.run_pass(false),
            &mut watch,
        )
        .expect("a pass through the engine");
        watch();
        // The reaper sends on its own thread.
        let t0 = Instant::now();
        let dead_sent = |tb: &lunixd::testsupport::TestBucket| {
            let me = host.id().name();
            tb.ops().iter().any(|r| {
                *r.handle == *me.as_str() && r.applied && r.kind == OpKind::Delete && r.key == dk
            })
        };
        while !dead_sent(tb)
            && half.marks_after() >= MARKS_WANTED as u64
            && t0.elapsed() < Duration::from_millis(300)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        if half.marks_after() >= MARKS_WANTED as u64 && dead_sent(tb) {
            break;
        }
        if behaviour == Behaviour::NeverAdmits && passes >= 6 {
            break;
        }
    }
    // (7)
    assert!(
        !condemned_of(&a).contains(&ObjectRef::Segment(o.t)),
        "T was condemned"
    );
    let window = bucket_window(two, o, &a);
    assert_after_marks(&a, tb, o, &tk, &window, want);
    let me = host.id().name();
    let d_deleted = tb.ops().iter().any(|r| {
        *r.handle == *me.as_str()
            && r.applied
            && match r.kind {
                OpKind::Delete => r.key == dk,
                OpKind::DeleteBatch => r.applied_keys.contains(&dk),
                _ => false,
            }
    });
    // M17 A2c (P4): the daemon's collector recorded the backend tenure before
    // the reaper's first DELETE reached the op log (the order itself is
    // pinned in `lunix-gc`'s `remote_repair`: its sender asserts the record at
    // every submit, for every kind of object).
    if d_deleted {
        assert!(
            dir.join("state/gc/tenure").exists(),
            "{me}: the bucket saw a DELETE but no tenure record stands"
        );
    }
    let report = HostReport {
        host: me,
        via: Some(HalfBuilder::Daemon),
        steps: steps.iter().map(|(n, _)| *n).collect(),
        d_deleted,
        marks_after_epoch: usize::try_from(half.marks_after()).expect("marks"),
        clock_past_grace: d_condemned_at
            .is_some_and(|c| clock.monotonic() - c >= GC_GRACE.max(REMOTE_GRACE)),
        uncondemned_marked: Some(
            lunix_gc::remote::ports::RemoteHalf::stats(&*half).uncondemned_marked,
        ),
    };
    drop(a);
    report
}

/// The whole gate for one configuration.
fn gate(mode: CryptoMode, cs: u32, builder: HalfBuilder, behaviour: Behaviour) -> Vec<HostReport> {
    assert!(
        behaviour != Behaviour::ParkedAtHalf || builder == HalfBuilder::Daemon,
        "only the daemon's driver can be parked"
    );
    assert_stale_lookup_fix_landed();
    let two = TwoHosts::new(&format!("m16g-{mode:?}-{}k", cs >> 10).to_lowercase());
    // (1) to (4).
    let o = make_origin(&two, mode, cs);
    put_dead(&two, &o, 0);
    // (5) two real imports.
    let dir_a = import(&two, &o, &two.a());
    let dir_b = import(&two, &o, &two.b());
    let want = payload(100, cs as usize);
    let mut reports = Vec::new();
    for (n, (host, dir)) in [(two.a(), dir_a), (two.b(), dir_b)].into_iter().enumerate() {
        if n == 1 {
            put_dead(&two, &o, 1);
        }
        let dead = o.dead[n].0;
        reports.push(match builder {
            HalfBuilder::ByHand => by_hand_tenure(&two, &o, &host, &dir, behaviour, dead, &want),
            HalfBuilder::Daemon => daemon_tenure(&two, &o, &host, &dir, behaviour, dead, &want),
        });
    }
    let _ = o.s;
    reports
}

/// A DELETE of `key` is in the log, applied or not: a single DELETE records its
/// key whatever its outcome, a batch only the keys it applied.
fn delete_attempted(ops: &[lunix_s3fault::OpRecord], key: &str) -> bool {
    ops.iter().any(|r| {
        (r.key == key && matches!(r.kind, OpKind::Delete | OpKind::DeleteBatch))
            || r.applied_keys.iter().any(|k| k == key)
    })
}

/// A batch DELETE that did not take effect: its keys are not in the log.
fn unapplied_batch(ops: &[lunix_s3fault::OpRecord]) -> bool {
    ops.iter()
        .any(|r| r.kind == OpKind::DeleteBatch && !r.applied)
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

/// Run H's exit criterion: the same body through the daemon's half, started by
/// `stack::attach_backend` (its `SwitchHalf`, the daemon's view).
#[test]
fn stack_bucket_orphan_gate_daemon() {
    for (mode, cs) in configs() {
        let reports = gate(mode, cs, HalfBuilder::Daemon, Behaviour::Real);
        assert_eq!(reports.len(), 2, "both hosts took a turn");
        for r in &reports {
            // The path: the daemon's driver brought the half up through
            // `attach_backend`, in the by-hand order.
            assert_eq!(r.via, Some(HalfBuilder::Daemon), "{mode:?} {cs}: the path");
            assert_eq!(r.steps, DAEMON_STEPS.to_vec(), "{mode:?} {cs}: the steps");
            r.control()
                .unwrap_or_else(|e| panic!("{mode:?} {cs}: the positive control failed: {e}"));
        }
        // R1: the tenure-record check in `daemon_tenure` runs only when the
        // bucket saw the known-dead object's DELETE; at least one host did,
        // or that check is vacuous.
        assert!(
            reports.iter().any(|r| r.d_deleted),
            "{mode:?} {cs}: no host deleted the dead object: the tenure-record check never ran"
        );
    }
}

/// M2 through the daemon: its driver is parked at the "half" step while passes
/// run past the grace, then armed inside a pass. Nothing is deleted before the
/// collector adopts the half, T is never condemned, and the half then deletes
/// D after its own marks.
///
/// This is a positive control of the parked arming (the half works when armed
/// late), not an M2 witness: no object here is condemned before the arming and
/// live only by the window, so a `confirmed_at` sampled at the arm instead of
/// at the adoption would pass it too. The unit test
/// `a_half_armed_in_the_middle_of_a_call_is_adopted_by_the_next_call` (gcviews)
/// is the witness: it replays the first call's mark in the second and kills
/// that mutant.
#[test]
fn stack_bucket_orphan_gate_daemon_armed_after_the_grace() {
    let (mode, cs) = configs()[0];
    let reports = gate(mode, cs, HalfBuilder::Daemon, Behaviour::ParkedAtHalf);
    assert_eq!(reports.len(), 2, "both hosts took a turn");
    for r in &reports {
        assert_eq!(r.via, Some(HalfBuilder::Daemon), "the path");
        assert_eq!(r.steps, DAEMON_STEPS.to_vec(), "the steps");
        r.control()
            .unwrap_or_else(|e| panic!("the positive control failed: {e}"));
        // m16hfix SHOULD 6: a seeded or sent tier mark is never cancelled, so
        // an object condemned before the arming (by the local roots) and then
        // found live keeps its mark for the tenure. T is never condemned here
        // and D is deleted, so nothing is un-condemned with a mark standing.
        assert_eq!(
            r.uncondemned_marked,
            Some(0),
            "{}: an un-condemned object kept the tier's mark",
            r.host
        );
    }
}

/// The daemon's never-admits twin: a half whose token counts as confirmed in
/// the far future passes every safety assert and fails the control.
#[test]
fn gate_control_fails_for_a_daemon_half_that_never_admits() {
    for (mode, cs) in configs() {
        let reports = gate(mode, cs, HalfBuilder::Daemon, Behaviour::NeverAdmits);
        assert_eq!(reports.len(), 2);
        for r in &reports {
            assert_eq!(r.via, Some(HalfBuilder::Daemon), "{mode:?} {cs}: the path");
            let e = r
                .control()
                .expect_err("a half that never admits must fail the control");
            assert!(e.contains("never DELETEd"), "{e}");
            assert!(e.contains("0 complete marks"), "{e}");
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
            // Every mark began before the (future) confirm: none counts.
            assert!(e.contains("0 complete marks"), "{e}");
        }
    }
}

/// Review m16g S7c: the half deletes with single-key DELETEs, so the gate's
/// "T was never sent" check must see a DELETE that did not take effect. Sends
/// one the way the reaper does (`Backend::delete`), refused before it applied,
/// and checks the log shows the attempt; the batch check is shown on records
/// of a batch that was not applied (the backend never sends one).
#[test]
fn the_op_log_check_sees_a_delete_that_was_not_applied() {
    use lunix_s3fault::{Calls, Fault, OpRecord};
    let two = TwoHosts::new("m16g-s7c");
    let host = two.origin();
    let be = host
        .open("main", URL, BackendKind::Data, two.clock())
        .expect("a client")
        .for_volume(&lunix_format::VolumeUuid([7; 16]));
    let key = be.volume_key(&paths::segment(obj(42))).expect("key");
    be.put_plain(&key, vec![1u8; 64].into(), Lane::Bulk)
        .expect("the object lands");
    assert!(
        !delete_attempted(&two.bucket().ops(), key.full()),
        "state exists: nothing was sent yet"
    );
    host.store().script(
        OpKind::Delete,
        "segments/",
        Calls::Every,
        Fault::Status(403),
    );
    let fence = lunix_iface::gc::DeleteFence {
        epoch: lunix_format::Epoch(1),
        valid_until: Duration::from_secs(86_400),
    };
    let sent = be.delete(&key, &fence);
    assert!(
        !matches!(sent, Ok(lunix_s3::DeleteOutcome::Deleted)),
        "the fault stopped the DELETE: {sent:?}"
    );
    let ops = two.bucket().ops();
    let rec: &OpRecord = ops
        .iter()
        .find(|r| r.kind == OpKind::Delete && r.key == key.full())
        .expect("the DELETE is in the log");
    assert!(!rec.applied, "the DELETE did not take effect");
    assert!(
        delete_attempted(&ops, key.full()),
        "an unapplied single DELETE of the key is not seen"
    );
    assert!(
        two.bucket().image().objects().any(|(k, _)| k == key.full()),
        "the object is still there"
    );

    // A batch that did not apply hides its keys; the check names it.
    let mut batch = rec.clone();
    batch.kind = OpKind::DeleteBatch;
    batch.key = String::new();
    batch.applied_keys = Vec::new();
    assert!(unapplied_batch(&[batch.clone()]));
    batch.applied = true;
    assert!(!unapplied_batch(&[batch]));
}

// ------------------------------------------------- hfix2 D1: lost results

/// Fable m16h D1: a DELETE applies, the stop comes before the collector
/// drained its result, and the next tenure settles the entry. The stop loses
/// the result by design (`stop_reaper`: nothing steps the collector between
/// the stop and the release); the entry and the tier's mark stay, which is the
/// safe state. This module proves the next tenure ends it, for the three kinds
/// of object the half deletes.
mod lost_results {
    use super::*;
    use lunix_format::{CommitSeq, Epoch, SegId};
    use lunix_gc::remote::config::RemoteConfig;
    use lunix_gc::remote::epoch::{HighWaterMark, OrphanRule};
    use lunix_gc::remote::gate::{Authority as GateAuth, Inputs};
    use lunix_gc::remote::ports::{
        Admit, Drained, Gone, KindAnswer, RemoteHalf, RemoteStats, SourceReads, WindowFacts,
    };
    use lunix_gc::remote::vouch::MarkStart;

    /// The daemon's half, except that the collector is never told a result:
    /// the reaper sends and settles, nobody drains.
    struct HideDrain {
        inner: Arc<dyn RemoteHalf>,
        /// Set: the results flow to the collector.
        open: Arc<AtomicBool>,
    }

    impl RemoteHalf for HideDrain {
        fn config(&self) -> RemoteConfig {
            self.inner.config()
        }
        fn source_reads(&self) -> Arc<dyn SourceReads> {
            self.inner.source_reads()
        }
        fn verify_source_ids(&self) -> bool {
            self.inner.verify_source_ids()
        }
        fn authority(&self) -> GateAuth {
            self.inner.authority()
        }
        fn orphan_rule(&self, m: HighWaterMark) -> Option<OrphanRule> {
            self.inner.orphan_rule(m)
        }
        fn admit(&self, o: ObjectRef, i: &Inputs) -> Admit {
            self.inner.admit(o, i)
        }
        fn token_epoch(&self) -> Epoch {
            self.inner.token_epoch()
        }
        fn mark_start(&self, s: Duration) -> MarkStart {
            self.inner.mark_start(s)
        }
        fn window(&self) -> Option<WindowFacts> {
            self.inner.window()
        }
        fn commits_listed(&self) -> bool {
            self.inner.commits_listed()
        }
        fn kinds_closed(&self) -> bool {
            self.inner.kinds_closed()
        }
        fn commit_kind(&self, s: CommitSeq) -> KindAnswer {
            self.inner.commit_kind(s)
        }
        fn forget_commit(&self, s: CommitSeq) {
            self.inner.forget_commit(s);
        }
        fn cancel(&self, o: ObjectRef) {
            self.inner.cancel(o);
        }
        fn settled_elsewhere(&self, o: ObjectRef) {
            self.inner.settled_elsewhere(o);
        }
        fn drain(&self) -> Vec<Drained> {
            if self.open.load(Ordering::SeqCst) {
                self.inner.drain()
            } else {
                Vec::new()
            }
        }
        fn finish_segment(&self, s: SegId) -> lunix_iface::Result<u64> {
            self.inner.finish_segment(s)
        }
        fn clear_mark(&self, o: ObjectRef) -> bool {
            self.inner.clear_mark(o)
        }
        fn confirm_gone(&self, s: SegId) -> Gone {
            self.inner.confirm_gone(s)
        }
        fn forget_scanned(&self, o: ObjectRef) {
            self.inner.forget_scanned(o);
        }
        fn repair(
            &self,
            obj: lunix_gc::ObjectRef,
            gen: lunix_gc::remote::ports::Gen,
            not_before: std::time::Duration,
        ) -> lunix_gc::remote::ports::RepairAnswer {
            self.inner.repair(obj, gen, not_before)
        }
        fn head_object(
            &self,
            obj: lunix_gc::ObjectRef,
            not_before: std::time::Duration,
        ) -> lunix_gc::remote::ports::ObjHead {
            self.inner.head_object(obj, not_before)
        }
        fn repair_floor(&self) -> std::time::Duration {
            self.inner.repair_floor()
        }
        fn upload_floor(&self, bytes: u64) -> std::time::Duration {
            self.inner.upload_floor(bytes)
        }
        fn stats(&self) -> RemoteStats {
            self.inner.stats()
        }
    }

    /// One condemned object of the test.
    struct Victim {
        obj: ObjectRef,
        /// The bucket key.
        key: String,
        /// The local file the object has before the stop, if any.
        local: Option<PathBuf>,
    }

    fn seg_ref(id: ObjId) -> SegId {
        SegId::from_raw(id.raw()).expect("a segment id")
    }

    fn applied_delete(tb: &lunixd::testsupport::TestBucket, host: &HostBucket, key: &str) -> bool {
        let me = host.id().name();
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

    /// Runs passes of the engine's collector until `done` holds (bounded).
    fn passes_until(
        a: &BackendAttached,
        clock: &ManualClock,
        what: &str,
        mut done: impl FnMut() -> bool,
        why: impl Fn() -> String,
    ) {
        for n in 0..40 {
            if done() {
                return;
            }
            with_clock(clock, Duration::from_secs(1), what, || {
                a.stack.engine.run_pass(false)
            })
            .unwrap_or_else(|e| panic!("{what}: pass {n}: {e}"));
            // The reaper sends on its own thread.
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(done(), "{what}: not done after 40 passes: {}", why());
    }

    pub(super) fn wait_armed_on_clock(a: &BackendAttached, clock: &ManualClock) {
        let half = a
            .stack
            .remote
            .as_ref()
            .expect("a remote part")
            .shared()
            .half();
        with_clock(clock, Duration::from_secs(1), "the half's arming", || {
            let t0 = Instant::now();
            while !half.is_armed() {
                assert!(
                    t0.elapsed() < Duration::from_secs(100),
                    "the half was never armed"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        });
    }

    /// How the first tenure of `lose_the_results` ends.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Ending {
        /// A drop with no stop: nobody drained the results.
        Dropped,
        /// The stop drains the results into the collector.
        DrainAtStop,
        /// Writes since the last cut (review m16i S3, the common case of a
        /// detach: the final cut comes after this step). The in-memory map
        /// moves at a cut, not at a write, so the map is still at the tip and
        /// the drain runs all the same.
        DirtyMapAtStop,
    }

    #[test]
    fn a_result_lost_at_the_stop_is_settled_by_the_next_tenure() {
        lose_the_results(Ending::Dropped);
    }

    /// Review m16i S3 (F4): a stop with writes since the last cut is idle and
    /// drains: the reviewer's premise (a dirty map, so `Busy`) does not hold,
    /// because the map moves at a cut. Only a stop during a cut finds the map
    /// ahead of the tip, and that case loses nothing (the entries stay listed).
    #[test]
    fn a_stop_with_writes_since_the_last_cut_is_idle_and_drains() {
        lose_the_results(Ending::DirtyMapAtStop);
    }

    /// Run Ic (design 3.5 step 4): the same applied DELETEs, but the stop
    /// drains the reaper's results into the collector before the half goes, so
    /// the entries leave the list in the same tenure and no next tenure has to
    /// settle them.
    #[test]
    fn a_result_applied_before_the_stop_is_drained_at_the_stop() {
        lose_the_results(Ending::DrainAtStop);
    }

    fn lose_the_results(ending: Ending) {
        let two = TwoHosts::new("m16h-d1");
        let o = make_origin(&two, CryptoMode::Plain, 16 << 10);
        let (clock, tb) = (two.manual().clone(), two.bucket());
        let host = two.a();
        let dir = import(&two, &o, &host);
        let uuid = o.tv.uuid;
        let be = host
            .open("main", URL, BackendKind::Data, two.clock())
            .expect("a client")
            .for_volume(&uuid);
        let put = |path: String, body: Vec<u8>| {
            let key = be.volume_key(&path).expect("a key");
            be.put_plain(&key, body.into(), Lane::Bulk)
                .expect("the object lands");
            key.full().to_owned()
        };
        let local = |rel: String, body: &[u8]| {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().expect("a directory")).expect("the directory");
            std::fs::write(&p, body).expect("the local file");
            p
        };
        // Five distinct ids (a settle by aliasing would otherwise pass):
        // `confirm_gone` takes a `SegId` only, so a pack or run that shares a
        // segment's number could be closed through that segment's 404. The
        // two segments are the known-dead ones (counters 4 and 7 of epoch 0).
        // The pack and run ids are counters of the same epoch that no object
        // of the history holds (5 and 8 are gaps of the allocator's sequence;
        // 1000 is above everything the history allocated, so the orphan rule
        // releases it). Most small counters name a live pack or run: writing
        // junk over one of those corrupts the volume, so a number is taken
        // only after the test proved it free.
        let (seg_l, seg_b) = (o.dead[0].clone(), o.dead[1].clone());
        let fresh = |n: u64| ObjId::new(0, n).expect("an id");
        let (pack_l, pack_b, run_l) = (fresh(5), fresh(1000), fresh(8));
        let ids = [seg_l.0, seg_b.0, pack_l, pack_b, run_l];
        assert_eq!(
            ids.iter().collect::<std::collections::BTreeSet<_>>().len(),
            ids.len(),
            "the five objects have five distinct ids: {ids:?}"
        );
        // 5 and 8 are gaps of the allocator's sequence (review m16i NIT): the
        // volume holds nothing under them, in the bucket or here.
        for (what, path, local) in [
            (
                "pack 5",
                paths::map_pack(pack_l),
                paths::local::map_pack_sealed(pack_l),
            ),
            (
                "run 8",
                paths::index_run(run_l),
                paths::local::index_run(run_l),
            ),
        ] {
            let full = be.volume_key(&path).expect("a key").full().to_owned();
            assert!(
                !tb.image().objects().any(|(k, _)| k == full),
                "{what} is in the bucket: it is not a gap"
            );
            assert!(
                !dir.join(&local).exists(),
                "{what} has a local file: it is not a gap"
            );
        }
        let junk = vec![0x5a_u8; 4096];
        let seg_path = |id| paths::segment(id);
        let victims = vec![
            // Segment with a local copy (the real sealed bytes) and a bucket copy.
            Victim {
                obj: ObjectRef::Segment(seg_ref(seg_l.0)),
                key: put(seg_path(seg_l.0), seg_l.1.clone()),
                local: Some(local(paths::local::segment_sealed(seg_l.0), &seg_l.1)),
            },
            // Segment only the bucket holds.
            Victim {
                obj: ObjectRef::Segment(seg_ref(seg_b.0)),
                key: put(seg_path(seg_b.0), seg_b.1.clone()),
                local: None,
            },
            Victim {
                obj: ObjectRef::Pack(pack_l),
                key: put(paths::map_pack(pack_l), junk.clone()),
                local: Some(local(paths::local::map_pack_sealed(pack_l), &junk)),
            },
            Victim {
                obj: ObjectRef::Pack(pack_b),
                key: put(paths::map_pack(pack_b), junk.clone()),
                local: None,
            },
            // A run is swept from the local index's files only (a bucket-only
            // run is not listed by anything), so it has a local file.
            Victim {
                obj: ObjectRef::Run(run_l),
                key: put(paths::index_run(run_l), junk.clone()),
                local: Some(local(paths::local::index_run(run_l), &junk)),
            },
        ];
        let tk = seg_key(&two, &o, o.t);
        for v in &victims {
            assert!(
                tb.image().objects().any(|(k, _)| k == v.key),
                "state exists: {:?} is in the bucket",
                v.obj
            );
            if let Some(p) = &v.local {
                assert!(p.exists(), "state exists: {p:?}");
            }
        }

        // Tenure 1: the DELETEs apply, no result reaches the collector, the
        // stop comes.
        let open = Arc::new(AtomicBool::new(false));
        let gate = open.clone();
        let hooks = HalfHooks {
            wrap: Some(Arc::new(move |inner| {
                Arc::new(HideDrain {
                    inner,
                    open: gate.clone(),
                })
            })),
            ..HalfHooks::default()
        };
        let lease = two.takeover(Takeover::Expire);
        let a = OnClock::new(attach(&two, &o, &host, &dir, lease, hooks), &clock);
        wait_armed_on_clock(&a, &clock);
        passes_until(
            &a,
            &clock,
            "tenure 1",
            || victims.iter().all(|v| applied_delete(tb, &host, &v.key)),
            || {
                let list = condemned_of(&a);
                victims
                    .iter()
                    .map(|v| {
                        format!(
                            "{:?}: sent {} listed {}",
                            v.obj,
                            applied_delete(tb, &host, &v.key),
                            list.contains(&v.obj)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            },
        );
        for v in &victims {
            assert!(
                !tb.image().objects().any(|(k, _)| k == v.key),
                "{:?} is gone from the bucket",
                v.obj
            );
            assert!(
                condemned_of(&a).contains(&v.obj),
                "{:?} is still on the list: nobody drained its result",
                v.obj
            );
            // Stage C never ran: the local file stays until the next tenure
            // settles the entry (the end state below is not vacuous).
            if let Some(p) = &v.local {
                assert!(
                    p.exists(),
                    "the local file of {:?} went early: {p:?}",
                    v.obj
                );
            }
        }
        if ending != Ending::Dropped {
            let deletes = || {
                tb.ops()
                    .iter()
                    .filter(|r| matches!(r.kind, OpKind::Delete | OpKind::DeleteBatch))
                    .count()
            };
            let before = deletes();
            assert!(before > 0, "state exists: the DELETEs were recorded");
            let sh = a.stack.remote.as_ref().expect("remote").shared();
            if ending == Ending::DirtyMapAtStop {
                // A write since the last cut: the in-memory map moves at a cut,
                // so it is still at the tip and the drain runs.
                let mut d = Driver::new(&a.stack).expect("driver");
                let st = d.write(0, 0, &payload(9_001, 16 << 10), false);
                assert!(st.is_ok(), "the write: {st:?}");
            }
            // What the drain must not touch: no pass, no mark.
            let passes = || a.stack.engine.gc_status_handle().get().stats.passes;
            let (passes_before, marks_before) = (passes(), sh.half().marks_after());
            open.store(true, Ordering::SeqCst);
            // The bound runs on the manual clock, which `with_clock` moves a
            // second per 2 ms of real time: an hour of it is seconds of real
            // time, so a slow step cannot use the bound up.
            let idle = with_clock(&clock, Duration::from_secs(1), "the stop", || {
                sh.pre_release(Duration::from_secs(3600))
            });
            assert!(idle, "the stop ended idle");
            let now = condemned_of(&a);
            for v in &victims {
                assert!(
                    !now.contains(&v.obj),
                    "{:?} left the list at the stop, in the same tenure",
                    v.obj
                );
                if let Some(p) = &v.local {
                    assert!(!p.exists(), "the local file of {:?} is gone: {p:?}", v.obj);
                }
            }
            assert_eq!(deletes(), before, "the drain sent no DELETE");
            assert_eq!(
                passes(),
                passes_before,
                "the drain finished or began a pass"
            );
            assert_eq!(
                sh.half().marks_after(),
                marks_before,
                "the drain began a mark"
            );
            assert!(!delete_attempted(&tb.ops(), &tk), "a DELETE of T was sent");
            drop(a);
            return;
        }
        drop(a);

        // Tenure 2: the entries, the local files and the marks are settled.
        let lease = two.takeover(Takeover::Expire);
        let a = OnClock::new(
            attach(&two, &o, &host, &dir, lease, HalfHooks::default()),
            &clock,
        );
        let tier = a
            .stack
            .remote
            .as_ref()
            .expect("remote")
            .tier()
            .expect("tier");
        let listed = condemned_of(&a);
        for v in &victims {
            assert!(
                listed.contains(&v.obj),
                "state exists: {:?} survives the restart on the list",
                v.obj
            );
            if let ObjectRef::Segment(s) = v.obj {
                assert!(tier.delete_sent(s), "the mark of {s:?} is seeded as Sent");
            }
        }
        wait_armed_on_clock(&a, &clock);
        passes_until(
            &a,
            &clock,
            "tenure 2",
            || {
                let now = condemned_of(&a);
                victims.iter().all(|v| !now.contains(&v.obj))
            },
            || format!("{:?}", condemned_of(&a)),
        );
        for v in &victims {
            assert!(
                !tb.image().objects().any(|(k, _)| k == v.key),
                "{:?} is not in the bucket",
                v.obj
            );
            if let Some(p) = &v.local {
                assert!(!p.exists(), "the local file of {:?} is gone", v.obj);
            }
            if let ObjectRef::Segment(s) = v.obj {
                assert!(!tier.delete_sent(s), "the mark of {s:?} was cleared");
            }
        }
        assert!(
            tb.image().objects().any(|(k, _)| k == tk),
            "T is still in the bucket"
        );
        assert!(!delete_attempted(&tb.ops(), &tk), "a DELETE of T was sent");
        drop(tier);
        drop(a);
    }
}

// ------------------------------------------ hfix2 S3: the warmer's own start

/// Fable m16h S3: the index warmer does not wait for the pass-floor seed. An
/// imported volume starts lazy; with `/gc` refusing its LIST the seed fails,
/// and the warmer must still run the index to `Complete` (and the half stays
/// unarmed, with no step past the seed traced). When `/gc` answers the tenure
/// goes on in the by-hand order.
mod warmer_start {
    use super::*;
    use lunix_iface::ctl::IndexState;
    use lunix_s3fault::{Calls, Fault};

    #[test]
    fn the_index_warms_while_the_pass_floor_is_refused() {
        let two = TwoHosts::new("m16h-warm");
        let o = make_origin(&two, CryptoMode::Plain, 16 << 10);
        let (clock, host) = (two.manual().clone(), two.a());
        let dir = import(&two, &o, &host);
        host.store()
            .script(OpKind::List, "/gc", Calls::Every, Fault::Status(403));
        let trace: Arc<Mutex<Vec<(&'static str, bool)>>> = Arc::default();
        let tr = trace.clone();
        let hooks = HalfHooks {
            trace: Some(Arc::new(move |step, armed| {
                tr.lock().expect("trace").push((step, armed));
            })),
            ..HalfHooks::default()
        };
        let lease = two.takeover(Takeover::Expire);
        let a = OnClock::new(attach(&two, &o, &host, &dir, lease, hooks), &clock);
        assert_eq!(
            a.stack.index.mode(),
            IndexMode::Lazy,
            "state exists: an imported index starts lazy"
        );
        let half = a
            .stack
            .remote
            .as_ref()
            .expect("a remote part")
            .shared()
            .half();
        // Review m16i M2: the driver is parked before arming on a lazy index,
        // and `status` says so (never `Complete`), with no figure for what it
        // cannot know and no count of orphan runs (a lazy index would count
        // every run it has not fetched).
        let s = lunixd::stack::backend_status(&a.stack).expect("a backend status");
        assert!(
            matches!(s.index_state, IndexState::Lazy { .. }),
            "a lazy index reads {:?} before the half arms",
            s.index_state
        );
        assert!(!s.remote_gc.armed, "state exists: parked before arming");
        assert_eq!(s.requests.errors, None, "figures with no source are absent");
        assert!(
            s.rpo_age_ms.is_some(),
            "the RPO age is sourced: 0 or the age of an unpublished commit"
        );
        assert_eq!(s.remote_gc.runs_without_local_file, None);
        with_clock(&clock, Duration::from_secs(1), "the warm", || {
            let t0 = Instant::now();
            while a.stack.index.mode() != IndexMode::Complete {
                assert!(
                    t0.elapsed() < Duration::from_secs(100),
                    "the warmer never ran: the index is lazy while the seed fails"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        assert!(!half.is_armed(), "armed over a pass-floor seed that failed");
        // The driver's tick publishes the whole index while it is parked.
        let t0 = Instant::now();
        loop {
            let s = lunixd::stack::backend_status(&a.stack).expect("a backend status");
            if s.index_state == IndexState::Complete {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the whole index still reads {:?}",
                s.index_state
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            trace.lock().expect("trace").is_empty(),
            "a step ran past the failed seed: {:?}",
            trace.lock().expect("trace")
        );
        host.store().clear();
        super::lost_results::wait_armed_on_clock(&a, &clock);
        let steps: Vec<&str> = trace
            .lock()
            .expect("trace")
            .iter()
            .map(|(n, _)| *n)
            .collect();
        assert_eq!(steps, DAEMON_STEPS.to_vec(), "the by-hand order, once");
        // The warm-up is over and the scan counted: the figure was `None`
        // while the index was lazy and is a number now (Fable kfix SHOULD 7).
        let t0 = Instant::now();
        loop {
            let s = lunixd::stack::backend_status(&a.stack).expect("a backend status");
            if s.remote_gc.runs_without_local_file.is_some() {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "the runs with no local file were never counted after the warm-up"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
