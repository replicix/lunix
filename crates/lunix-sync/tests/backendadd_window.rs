//! The add's window floor against the window `PublishRoots` reads and GC's
//! `keep_floor` (R9; Fable m16g deviation 1 and S4). `local_window` is a copy
//! of the window's rule, kept equal here over generated chains: mixed commit
//! kinds (FULLs with arbitrary floors, EPOCH, CONFIG, TRANSFER, DELTA), holes,
//! and a tip that is not a FULL. The two answer alike: both fail, or both give
//! the same tip and floor, and where the view can be built the floor is
//! `lunix_gc::mark::keep_floor` of the FULLs from the newest FULL's floor.
//!
//! One allowed difference: `PublishRoots` also reads the commits below the
//! newest FULL's floor down to the window floor (`[floor, c1)`); the add reads
//! them when it puts them (`put_one`), where a hole or a DELTA is `Corrupt`.

#[path = "../../lunix-engine/tests/async_common/mod.rs"]
mod async_common;
mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_common::{collector, gc_cfg};
use backendadd_common::*;
use chain_common::{Builder, Vol, MODES};
use common::{lock, pattern, Running};
use flip::*;
use lunix_engine::{CommitOutcome, CondemnOnCut};
use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, CryptoMode, Epoch, IdLen, TimeMs, WriteSeq};
use lunix_iface::clock::ManualClock;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{GcParams, GcView, TipInfo};
use lunix_iface::store::{CommitInfo, CommitStore, PinUnion};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, ErrorKind, Result};
use lunix_sync::backendadd::testsupport::local_window;
use lunix_sync::backendadd::{AddError, MemIntentStore};
use lunix_sync::publish::ObjRef;
use lunix_sync::reap::window::PublishRoots;
use lunix_testkit::{FlatMap, MemIds, MemIndex, MemSpace, MemSpaceConfig, MemStore, PlainCodec};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

/// A local commit store over a map; commits can be absent.
#[derive(Default)]
struct MapCommits {
    map: Mutex<BTreeMap<u64, Vec<u8>>>,
}

impl CommitStore for MapCommits {
    fn put(&self, seq: CommitSeq, object: &[u8]) -> Result<()> {
        self.map.lock().expect("map").insert(seq.0, object.to_vec());
        Ok(())
    }

    fn get(&self, seq: CommitSeq) -> Result<Vec<u8>> {
        self.map
            .lock()
            .expect("map")
            .get(&seq.0)
            .cloned()
            .ok_or(Error::NotFound { what: "commit" })
    }

    fn list(&self) -> Result<Vec<CommitInfo>> {
        Ok(self
            .map
            .lock()
            .expect("map")
            .iter()
            .map(|(&s, b)| CommitInfo {
                seq: CommitSeq(s),
                size_bytes: u64::try_from(b.len()).expect("small"),
            })
            .collect())
    }

    fn tip(&self) -> Result<Option<CommitSeq>> {
        Ok(self
            .map
            .lock()
            .expect("map")
            .keys()
            .next_back()
            .map(|&s| CommitSeq(s)))
    }

    fn delete(&self, seq: CommitSeq, _chain_floor: CommitSeq) -> Result<u64> {
        let gone = self.map.lock().expect("map").remove(&seq.0);
        Ok(gone.map_or(0, |b| u64::try_from(b.len()).expect("small")))
    }

    fn set_aside(&self, _seq: CommitSeq) -> Result<()> {
        Err(Error::Refused { why: "test store" })
    }
}

/// The bucket's commit store of a test that has no bucket: nothing is there.
struct Empty;

impl CommitStore for Empty {
    fn put(&self, _: CommitSeq, _: &[u8]) -> Result<()> {
        Err(Error::Refused { why: "empty" })
    }
    fn get(&self, _: CommitSeq) -> Result<Vec<u8>> {
        Err(Error::NotFound { what: "commit" })
    }
    fn list(&self) -> Result<Vec<CommitInfo>> {
        Ok(Vec::new())
    }
    fn tip(&self) -> Result<Option<CommitSeq>> {
        Ok(None)
    }
    fn delete(&self, _: CommitSeq, _: CommitSeq) -> Result<u64> {
        Err(Error::Refused { why: "empty" })
    }
    fn set_aside(&self, _: CommitSeq) -> Result<()> {
        Err(Error::Refused { why: "empty" })
    }
}

/// The authority of a test: a fixed tip.
struct TipAuth(Option<CommitSeq>);

impl AuthorityState for TipAuth {
    fn epoch(&self) -> Epoch {
        Epoch(1)
    }
    fn fence(&self) -> FenceState {
        FenceState::Live
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        self.0
    }
    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}

#[derive(Clone, Copy, Debug)]
enum K {
    /// A FULL whose `chain_floor` is `back` commits below itself (at least 0).
    Full(u64),
    Epoch,
    Config,
    Transfer,
    Delta,
}

fn kind() -> impl Strategy<Value = K> {
    prop_oneof![
        8 => (0u64..9).prop_map(K::Full),
        1 => Just(K::Epoch),
        1 => Just(K::Config),
        1 => Just(K::Transfer),
        1 => Just(K::Delta),
    ]
}

/// What one generated case is: a chain, which commits are absent, a mode.
#[derive(Clone, Debug)]
struct Case {
    kinds: Vec<K>,
    absent: Vec<bool>,
    mode: usize,
}

fn case() -> impl Strategy<Value = Case> {
    (
        proptest::collection::vec(kind(), 1..14),
        proptest::collection::vec(any::<bool>(), 15),
        any::<bool>(),
        0usize..MODES.len(),
    )
        .prop_map(|(kinds, bits, holes_on, mode)| {
            // Every third bit is a hole of a case that has holes at all: a
            // hole is the rarer case, so equal answers are common.
            let absent = (0..=kinds.len())
                .map(|i| holes_on && bits[i] && i % 3 == 0)
                .collect();
            Case {
                kinds,
                absent,
                mode,
            }
        })
}

/// The chain of `case`: genesis and one commit per kind, all epoch 1.
fn build<'a>(codec: &'a dyn CommitCodec, kinds: &[K]) -> Builder<'a> {
    let mut b = Builder::new(codec);
    for k in kinds {
        let seq = u64::try_from(b.items.len()).expect("small");
        match *k {
            K::Full(back) => b.full(1, seq.saturating_sub(back)),
            K::Epoch => b.epoch(1),
            K::Config => b.config(1),
            K::Transfer => b.transfer(1, "other"),
            K::Delta => b.delta(1),
        };
    }
    b
}

/// `keep_floor` over a view whose retained commits are the FULLs from the
/// newest FULL's floor up to the tip, the view the rule of the window is
/// stated over.
fn keep_floor_of(store: &MapCommits, codec: &dyn CommitCodec, tip: CommitSeq) -> Option<CommitSeq> {
    // The newest FULL at or below the tip, from the store.
    let mut newest = None;
    for n in (0..=tip.0).rev() {
        let bytes = store.get(CommitSeq(n)).ok()?;
        if let Commit::Full(f) = codec.open_commit(CommitSeq(n), &bytes).ok()? {
            newest = Some(f);
            break;
        }
    }
    let newest = newest?;
    let mut retained = Vec::new();
    for n in newest.chain_floor.0..=tip.0 {
        let bytes = store.get(CommitSeq(n)).ok()?;
        if let c @ Commit::Full(_) = codec.open_commit(CommitSeq(n), &bytes).ok()? {
            retained.push(c);
        }
    }
    let ext: Arc<dyn ExtentCodec> = Arc::new(PlainCodec::new());
    let mem = MemStore::new();
    let packs: Arc<dyn lunix_iface::store::PackRead> = Arc::new(mem.clone());
    let map = FlatMap::new(ext.clone(), packs, 1, IdLen::Sixteen);
    let index = MemIndex::new(Arc::new(MemIds::new()));
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    let space = MemSpace::new(MemSpaceConfig::new(1 << 30), clock.clone());
    let pins = PinUnion::new(Vec::new());
    let view = GcView {
        retained: &retained,
        tip: TipInfo {
            commit_seq: newest.common.commit_seq,
            map_root: newest.map_root,
            chain_floor: newest.chain_floor,
            high_water_mark: 0,
            newest_config: None,
        },
        pins: &pins,
        map: &map,
        index: &index,
        segments: &mem,
        packs: &mem,
        commits: store,
        commit_codec: codec,
        extents: &*ext,
        state: &mem,
        space: &*space,
        clock: &*clock,
        params: GcParams {
            retain_last: 3,
            grace: Duration::from_secs(30),
            read_timeout: Duration::ZERO,
            rate_bytes_per_s: 1 << 30,
            live_threshold: 0.5,
            chunk_size: 16_384,
            id_len: IdLen::Sixteen,
        },
    };
    Some(lunix_gc::mark::keep_floor(&view))
}

#[derive(Default)]
struct Seen {
    both_ok: AtomicUsize,
    both_ok_lower_than_c1: AtomicUsize,
    both_err: AtomicUsize,
    below_only: AtomicUsize,
}

fn check(case: &Case, seen: &Seen) -> std::result::Result<(), TestCaseError> {
    let vol = Vol::new(MODES[case.mode], 41);
    let codec: Arc<dyn CommitCodec> = vol.crypto.meta().clone();
    let b = build(&*codec, &case.kinds);
    let store = Arc::new(MapCommits::default());
    for (i, item) in b.items.iter().enumerate() {
        if !case.absent[i] {
            store
                .put(CommitSeq(u64::try_from(i).expect("small")), &item.bytes)
                .expect("put");
        }
    }
    let Some(tip) = store.tip().expect("tip") else {
        return Ok(());
    };
    let lw = local_window(&*store, &*codec);
    let roots = PublishRoots::new(
        Arc::new(PinUnion::new(Vec::new())),
        Arc::new(TipAuth(Some(tip))),
        store.clone(),
        Arc::new(Empty),
        codec.clone(),
    );
    let pr = roots.read().map(|r| r.window.expect("a tip was given"));
    match (&lw, &pr) {
        (Err(AddError::Local(e)), Err(_)) => {
            prop_assert!(
                matches!(
                    e.kind(),
                    ErrorKind::Corrupt | ErrorKind::Unsupported | ErrorKind::NotFound
                ),
                "an unexpected kind: {e:?}"
            );
            seen.both_err.fetch_add(1, Ordering::SeqCst);
        }
        (Err(AddError::EmptyLocalChain), Err(_)) => {
            seen.both_err.fetch_add(1, Ordering::SeqCst);
        }
        (Ok((t, floor)), Ok(w)) => {
            prop_assert_eq!(*t, w.tip, "tip");
            prop_assert_eq!(*floor, w.floor, "floor vs PublishRoots: {:?}", case);
            let kf = keep_floor_of(&store, &*codec, *t).expect("a view over a window that reads");
            prop_assert_eq!(*floor, kf, "floor vs keep_floor: {:?}", case);
            seen.both_ok.fetch_add(1, Ordering::SeqCst);
            if *floor < c1_of(&store, &*codec, *t) {
                seen.both_ok_lower_than_c1.fetch_add(1, Ordering::SeqCst);
            }
        }
        (Ok((_, floor)), Err(_)) => {
            // Allowed only for a hole or a DELTA below the newest FULL's
            // floor, which the add meets when it puts the commits.
            let c1 = c1_of(&store, &*codec, tip);
            let below_bad = (floor.0..c1.0).any(|n| match store.get(CommitSeq(n)) {
                Err(_) => true,
                Ok(bytes) => matches!(
                    codec.open_commit(CommitSeq(n), &bytes),
                    Ok(Commit::Delta(_)) | Err(_)
                ),
            });
            prop_assert!(
                below_bad,
                "PublishRoots fails, the add's window does not, and nothing below c1 is bad: {:?}",
                case
            );
            seen.below_only.fetch_add(1, Ordering::SeqCst);
        }
        (Err(e), Ok(w)) => {
            return Err(TestCaseError::fail(format!(
                "the add's window fails ({e}) where PublishRoots reads {w:?}: {case:?}"
            )));
        }
        (Err(e), Err(_)) => {
            return Err(TestCaseError::fail(format!(
                "an error the add's window must not give: {e:?}"
            )));
        }
    }
    Ok(())
}

/// The `chain_floor` of the newest FULL at or below `tip` that reads.
fn c1_of(store: &MapCommits, codec: &dyn CommitCodec, tip: CommitSeq) -> CommitSeq {
    for n in (0..=tip.0).rev() {
        if let Ok(bytes) = store.get(CommitSeq(n)) {
            if let Ok(Commit::Full(f)) = codec.open_commit(CommitSeq(n), &bytes) {
                return f.chain_floor;
            }
        }
    }
    CommitSeq(0)
}

/// The add's floor, `PublishRoots`' floor and `keep_floor` agree over generated
/// chains, and they fail together (error parity).
#[test]
fn add_window_floor_matches_the_roots_window_and_keep_floor() {
    let seen = Seen::default();
    let mut runner = TestRunner::new(ProptestConfig::with_cases(1500));
    let r = runner.run(&case(), |c| check(&c, &seen));
    if let Err(e) = r {
        panic!("{e}");
    }
    let (ok, err, below) = (
        seen.both_ok.load(Ordering::SeqCst),
        seen.both_err.load(Ordering::SeqCst),
        seen.below_only.load(Ordering::SeqCst),
    );
    assert!(
        ok >= 50,
        "the generator gives answers: {ok} equal, {err} failed, {below} below"
    );
    assert!(
        err >= 50,
        "the generator gives failures: {ok} equal, {err} failed, {below} below"
    );
    assert!(
        seen.both_ok_lower_than_c1.load(Ordering::SeqCst) >= 10,
        "windows whose floor is below the newest FULL's are generated"
    );
}

/// S4: a hole of the window is `Corrupt` wherever it is: in the walk down from
/// a tip that is not a FULL, and in `[c1, tip]`.
#[test]
fn a_hole_in_the_window_is_corrupt_wherever_it_is() {
    for mode in MODES {
        let vol = Vol::new(mode, 43);
        let codec: Arc<dyn CommitCodec> = vol.crypto.meta().clone();
        // 0 genesis, 1 FULL(0), 2 FULL(1), 3 EPOCH, 4 CONFIG: tip 4 is no FULL.
        let mut b = Builder::new(&*codec);
        b.full(1, 0);
        b.full(1, 1);
        b.epoch(1);
        b.config(1);
        let make = |hole: u64| {
            let store = MapCommits::default();
            for (i, item) in b.items.iter().enumerate() {
                let i = u64::try_from(i).expect("small");
                if i != hole {
                    store.put(CommitSeq(i), &item.bytes).expect("put");
                }
            }
            store
        };
        // No hole: the window is [0, 4].
        let (tip, floor) = local_window(&make(99), &*codec).expect("whole");
        assert_eq!((tip, floor), (CommitSeq(4), CommitSeq(0)), "{mode:?}");
        // The walk from the tip down to the newest FULL (3 is an EPOCH).
        let err = local_window(&make(3), &*codec).expect_err("a hole in the walk");
        assert!(
            matches!(&err, AddError::Local(e) if e.kind() == ErrorKind::Corrupt),
            "{mode:?} walk: {err:?}"
        );
        // Inside [c1, tip]: c1 is 1, commit 1 is the first of the range.
        for hole in [1u64, 2] {
            let err = local_window(&make(hole), &*codec).expect_err("a hole in the range");
            assert!(
                matches!(&err, AddError::Local(e) if e.kind() == ErrorKind::Corrupt),
                "{mode:?} range {hole}: {err:?}"
            );
        }
    }
}

/// The outcome of each mode of the real mark over a phase 1 that deleted the
/// sources (see `full_add_after_phase_1`).
const PHASE_1_DELETES: [(CryptoMode, bool); 3] = [
    (CryptoMode::Encrypted, true),
    (CryptoMode::Integrity, true),
    (CryptoMode::Plain, true),
];

/// One FULL with the same four chunks rewritten, a grace later, one collector
/// step (phase 1).
fn churn(r: &mut Running, clock: &ManualClock, n: u64) {
    for c in 0..4u64 {
        let d = pattern(1_000 * n + c, CS as usize);
        assert!(r
            .write((c % 2) as usize, c * u64::from(CS), &d, false)
            .is_ok());
    }
    clock.advance(Duration::from_secs(11));
    match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { .. } => {}
        other => panic!("not committed: {other:?}"),
    }
    r.engine.tick().expect("tick");
}

/// The objects the FULLs `seqs` of `store` name.
fn named_objs(
    store: &dyn CommitStore,
    codec: &dyn CommitCodec,
    seqs: impl IntoIterator<Item = CommitSeq>,
) -> BTreeSet<ObjRef> {
    let mut out = BTreeSet::new();
    for seq in seqs {
        let bytes = store.get(seq).expect("a window commit");
        if let Commit::Full(f) = codec.open_commit(seq, &bytes).expect("opens") {
            out.extend(f.new_segments.iter().map(|&s| ObjRef::Segment(s)));
            out.extend(f.map_packs.iter().map(|&p| ObjRef::MapPack(p)));
            out.extend(f.map_root.pack.map(ObjRef::MapPack));
            out.extend(f.index_packs.iter().map(|&r| ObjRef::IndexRun(r)));
        }
    }
    out
}

fn key_of(o: &ObjRef) -> String {
    o.key().expect("key")
}

/// A mark that names no object: what the copy uploads is the window's named
/// set alone. (The real mark names a root's objects too: the collector keeps
/// every FULL from `keep_floor` as a root, so over a real volume the named set
/// adds nothing to the live set and the window's width cannot be seen. This
/// source isolates the named set.)
struct Bare(Arc<dyn lunix_sync::backendadd::LiveSetSource>);

impl lunix_sync::backendadd::LiveSetSource for Bare {
    fn live_set(&self, with_pins: bool) -> lunix_iface::Result<lunix_sync::backendadd::LiveSet> {
        let mut s = self.0.live_set(with_pins)?;
        s.segments.clear();
        s.packs.clear();
        s.runs.clear();
        s.orphans.clear();
        Ok(s)
    }
}

/// Fable m16g S5: the window is wider than the newest FULL's floor, and so is
/// the set the add copies. A full add on a volume whose phase 1 collector ran
/// (retain 3, the same four chunks rewritten over and over) leaves in the
/// bucket every commit of `[floor, tip]` and every object a FULL of it names,
/// the ones only a FULL below the newest FULL's floor names included, and a
/// `PublishRoots` over the bucket alone reads the add's window with its roots
/// complete. (Approximates the mark over the bucket: every object a root names
/// is there.) With the real mark and with `bare` (a mark that names nothing,
/// so only the named set uploads). Mutation: the named set from the newest
/// FULL's floor, at the two calls of `named_by_window` in the session and the
/// barrier.
///
/// The phase 1 collector deletes the segments the churn leaves dead while the
/// FULLs of the window still hint them (their live copy is in a durable
/// segment). A root that hints such a segment is refused (M17 c5 ruling A):
/// with the real mark the add stops typed with `OrphanCopy` and puts no commit
/// up, and the function says so (`true`); a mode whose mark has no such root
/// (a lean volume has no stale hint to resolve) goes through. `bare` names no
/// orphan, so the named set is what the add copies.
fn full_add_after_phase_1(mode: CryptoMode, bare: bool, keeps: bool) -> bool {
    let mut l = Local::new(mode, 64, 2);
    l.v.tweak_more = Some(Arc::new(move |c| {
        gc_cfg(c, CondemnOnCut::Off);
        c.retain_last = 3;
        if let Some(p) = c.gc_params.as_mut() {
            p.retain_last = 3;
            if keeps {
                // The churn spans 88 s: no condemned source is ever deleted.
                p.grace = Duration::from_secs(1_000_000);
            }
        }
    }));
    l.retain = 3;
    *lock(&l.v.collector) = Some(Box::new(collector()));
    let codec = l.codec();
    let clock = l.v.clock.clone();
    let mut r = l.open();
    for k in 0..3 {
        write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
    }
    for n in 1..=8 {
        churn(&mut r, &clock, n);
    }
    let (tip, floor) =
        lunix_sync::backendadd::testsupport::local_window(&r.store, &*codec).expect("window");
    let c1 = {
        let bytes = CommitStore::get(&r.store, tip).expect("tip bytes");
        match codec.open_commit(tip, &bytes).expect("opens") {
            Commit::Full(f) => f.chain_floor,
            other => panic!("{mode:?}: a FULL tip: {other:?}"),
        }
    };
    assert!(
        floor < c1,
        "{mode:?}: the window is wider: {floor:?} {c1:?}"
    );
    // The state exists: FULLs of [floor, c1) name objects that no FULL of
    // [c1, tip] names, and phase 1 left them in the store.
    let host = l.rig.host("a");
    let mut deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    let from_c1 = named_objs(&r.store, &*codec, (c1.0..=tip.0).map(CommitSeq));
    let below = named_objs(
        &r.store,
        &*codec,
        (floor.0..c1.0)
            .map(CommitSeq)
            .filter(|s| CommitStore::get(&r.store, *s).is_ok()),
    );
    let only_below: Vec<&ObjRef> = below.difference(&from_c1).collect();
    assert!(
        !only_below.is_empty(),
        "{mode:?}: a FULL below the newest FULL's floor names objects no other window FULL does"
    );
    for o in &only_below {
        assert!(
            deps.local.len(**o).is_ok(),
            "{mode:?}: phase 1 kept {o:?} (named by a window FULL)"
        );
    }
    if bare {
        deps.live = Arc::new(Bare(deps.live.clone()));
    }
    let mut add = open_run(&l, l.add_config(), deps);
    let mut done = false;
    for _ in 0..256 {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(lunix_sync::backendadd::Progress::Done { .. }) => {
                done = true;
                break;
            }
            Ok(lunix_sync::backendadd::Progress::Stuck { reason }) => panic!("stuck: {reason:?}"),
            Ok(_) => {}
            Err(AddError::NotClosed(lunix_sync::backendadd::ClosureGap::OrphanCopy {
                hinted,
                ..
            })) if !bare => {
                // Nothing of the window went up.
                let commits = host.backend.list("commits", None, 1000).expect("list");
                assert!(
                    commits.entries.is_empty(),
                    "{mode:?}: no commit went up over {hinted}"
                );
                drop(add);
                return true;
            }
            Err(e) => panic!("{mode:?} bare {bare}: step: {e:?}"),
        }
    }
    assert!(done, "{mode:?}: the add ended");
    let f = add.finish().expect("the add is done");
    // Before the checks: a failed assertion must not leave threads that sleep
    // on the manual clock for the unwind to wait on.
    stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
    l.pumped(|| f.authority.stop_renewer());

    // Every commit of [floor, tip] and every object they name.
    let on_bucket: BTreeSet<u64> = {
        let page = host.backend.list("commits", None, 1000).expect("list");
        page.entries
            .iter()
            .map(|e| u64::from_str_radix(e.key.rsplit('/').next().expect("name"), 16).expect("n"))
            .collect()
    };
    for n in floor.0..=tip.0 {
        assert!(
            on_bucket.contains(&n),
            "{mode:?}: commit {n} is on the bucket"
        );
    }
    let keys: BTreeSet<String> = data_keys(&host.backend).into_keys().collect();
    let named = named_objs(&r.store, &*codec, (floor.0..=tip.0).map(CommitSeq));
    for o in &named {
        assert!(
            keys.contains(&key_of(o)),
            "{mode:?} bare {bare}: {o:?} named by a window FULL is not on the bucket"
        );
    }
    // The bucket alone gives the window and complete roots.
    let remote = lunix_sync::chain::RemoteCommitStore::new(host.backend.clone());
    let roots = PublishRoots::new(
        Arc::new(PinUnion::new(Vec::new())),
        Arc::new(TipAuth(Some(tip))),
        Arc::new(Empty),
        Arc::new(lunix_sync::chain::RemoteCommitStore::new(
            host.backend.clone(),
        )),
        codec.clone(),
    );
    let window = roots
        .read()
        .expect("the bucket alone gives the window")
        .window
        .expect("a window");
    assert_eq!(window.floor, floor, "{mode:?}");
    let roots_named = named_objs(&remote, &*codec, window.fulls.iter().copied());
    assert_eq!(
        roots_named, named,
        "{mode:?}: the roots name what the add copied"
    );
    for o in &roots_named {
        assert!(
            keys.contains(&key_of(o)),
            "{mode:?}: root object {o:?} is missing"
        );
    }
    false
}

/// The real mark over a phase 1 that deleted the sources: each mode's outcome
/// is pinned (`true`: the add refuses the roots that hint what phase 1 deleted,
/// typed, with no commit up; `false`: the whole window goes up and the bucket
/// checks of the function hold). A mode that changes its outcome is a change
/// of what the mark sees, not noise.
/// Mutation: drop `closure::settled` from `last_delta` and `closure::no_orphans`
/// from `copy_round` (the add then publishes those roots, and the function's
/// bucket checks fail).
#[test]
fn a_full_add_after_phase_1_refuses_the_roots_that_hint_deleted_sources() {
    let outcomes: Vec<(CryptoMode, bool)> = all_modes()
        .into_iter()
        .map(|mode| (mode, full_add_after_phase_1(mode, false, false)))
        .collect();
    assert_eq!(outcomes, PHASE_1_DELETES, "{outcomes:?}");
}

/// The real mark over a phase 1 that kept the sources (its grace never ran
/// out): the success half runs in every mode, so the bucket checks (every
/// commit of `[floor, tip]`, every object they name, complete roots) are never
/// vacuous. (With the real mark the live set already names a root's objects,
/// so the width of the named set is seen by the bare mark below.)
#[test]
fn a_full_add_after_phase_1_puts_every_object_the_window_names() {
    for mode in all_modes() {
        assert!(!full_add_after_phase_1(mode, false, true), "{mode:?}");
    }
}

/// `bare` names no orphan, so the named set is what the add copies, over a
/// phase 1 that deleted the sources. Mutation: the named set from the newest
/// FULL's floor, at the two calls of `named_by_window` in the session and the
/// barrier (`with.chain_floor` for `floor.min(with.chain_floor)`): a segment
/// named only by a FULL below the newest FULL's floor is not on the bucket.
#[test]
fn a_full_add_with_a_bare_mark_puts_the_window_named_set() {
    for mode in all_modes() {
        assert!(!full_add_after_phase_1(mode, true, false), "{mode:?}");
    }
}
