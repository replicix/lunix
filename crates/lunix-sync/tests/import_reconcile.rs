//! M13 run E: attach reconcile on a real publisher and lease. E2 is the online
//! path ((a), (b), (c)); the offline steps and the attach driver add their
//! tests in the same file.
//!
//! The local chain of these worlds is `FakeEngine`'s (M7 fixtures): the engine
//! of the real stack implements the same `ControlCommits`, which is all the
//! online path calls. Tests that need a volume directory on disk use the
//! import fixtures instead.

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::CommitKind;
use lunix_format::CommitSeq;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{
    AuthorityState, ControlCommits, ControlHold, ControlKind, FenceState, SealedControl,
};
use lunix_iface::{Error, Result};
use lunix_sync::chain::{discover_and_verify, Verified};
use lunix_sync::lease::Waker;
use lunix_sync::publish::{Drained, PublishState};
use lunix_sync::reconcile::{
    apply_online, decide, Case, Online, ReconcileEngine, ReconcileError, ReconcilePoints,
};

use chain_common::{Builder, FakeEngine, Item, VOLUME_HASH};
use publish_common::*;

/// The fake engine as the online path sees an engine: its control calls and
/// a record of the commits it was asked to adopt.
struct Eng {
    inner: Arc<FakeEngine<'static>>,
    adopted: std::sync::Mutex<Vec<u64>>,
}

impl Eng {
    fn new(inner: Arc<FakeEngine<'static>>) -> Self {
        Self {
            inner,
            adopted: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn adopted(&self) -> Vec<u64> {
        self.adopted.lock().expect("lock").clone()
    }
}

impl ControlCommits for Eng {
    fn hold(&self) -> Result<ControlHold> {
        self.inner.hold()
    }
    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> Result<SealedControl> {
        self.inner.seal(hold, kind)
    }
    fn install(&self, hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq> {
        self.inner.install(hold, sealed)
    }
    fn adopt(&self, hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        let out = self.inner.adopt(hold, seq, bytes)?;
        self.adopted.lock().expect("lock").push(seq.0);
        Ok(out)
    }
}

impl ReconcileEngine for Eng {
    fn admitted_bytes(&self) -> u64 {
        0
    }
    fn journal_charged(&self) -> u64 {
        0
    }
    fn waker(&self) -> Waker {
        Arc::new(|| {})
    }
}

/// A hook that ends the run at the `n`th hit of `name`, and counts every hit.
struct KillAt {
    name: &'static str,
    nth: u64,
    hits: AtomicU64,
}

impl KillAt {
    fn new(name: &'static str, nth: u64) -> Self {
        Self {
            name,
            nth,
            hits: AtomicU64::new(0),
        }
    }
}

impl ReconcilePoints for KillAt {
    fn hit(&self, name: &'static str) -> Result<()> {
        if name == self.name && self.hits.fetch_add(1, Ordering::SeqCst) + 1 == self.nth {
            return Err(Error::Refused { why: "killed" });
        }
        Ok(())
    }
}

/// A lease whose fence is whatever the test says.
struct Fence(FenceState);

impl AuthorityState for Fence {
    fn epoch(&self) -> lunix_format::Epoch {
        lunix_format::Epoch(2)
    }
    fn fence(&self) -> FenceState {
        self.0
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }
    fn published_cut_seq(&self) -> Option<lunix_format::WriteSeq> {
        None
    }
}

fn verified(w: &World) -> Verified {
    discover_and_verify(&w.rig.env.fresh_store(), w.codec(), &VOLUME_HASH)
        .map(|(_, v)| v)
        .expect("the bucket chain verifies")
}

/// The bucket's chain as a builder, to continue it.
fn bucket_chain(w: &World) -> Builder<'static> {
    let codec = w.codec();
    let mut b = Builder {
        codec,
        items: Vec::new(),
    };
    for s in 0..=w.bucket_tip() {
        let bytes = w.rig.env.stored(s).expect("a bucket commit");
        let commit = codec
            .open_commit(CommitSeq(s), &bytes)
            .expect("the commit opens");
        let hash = codec.object_hash(&bytes);
        b.items.push(Item {
            commit,
            bytes,
            hash,
        });
    }
    b
}

fn local(w: &World) -> FeedCommits {
    FeedCommits(w.eng.clone())
}

fn online<'a>(w: &'a World, eng: &'a Eng, hold: &'a ControlHold, pts: &'a dyn ReconcilePoints, local: &'a FeedCommits) -> Online<'a> {
    Online {
        engine: eng,
        hold,
        publisher: w.publisher(),
        local,
        codec: w.codec(),
        auth: w.auth(),
        points: pts,
        drain_bound: Duration::from_secs(3600),
    }
}

/// (b): the local chain holds three FULLs the bucket never saw. Reconcile
/// publishes them first, then the EPOCH follows (design: backlog before the
/// claim). The decision, not the test, names the base.
#[test]
fn restart_with_backlog_publishes_then_epoch() {
    for mode in MODES {
        for chunk in CHUNKS {
            let mut w = World::new(mode, chunk);
            let pre = w.bucket_keys();
            for _ in 0..3 {
                w.feed_as(1, Feed::default(), false);
            }
            w.open();
            let v = verified(&w);
            let store = local(&w);
            let d = decide(&store, &v, w.codec(), None, None).expect("decides");
            assert_eq!(d.case(), Case::Backlog, "{mode:?}/{chunk}");
            assert_eq!(d.k(), Some(CommitSeq(3)));
            assert_eq!(
                d.local_above(),
                [CommitSeq(4), CommitSeq(5), CommitSeq(6)],
                "the backlog"
            );
            let eng = Eng::new(w.eng.clone());
            let hold = eng.hold().expect("hold");
            let tip = apply_online(&d, &v, &online(&w, &eng, &hold, &NoPts, &store))
                .expect("the backlog is published");
            assert_eq!(tip.link().seq, CommitSeq(6), "the EPOCH follows the backlog");
            assert_eq!(w.publisher().state(), PublishState::Backlog);
            assert!(w.rig.env.stored(6).is_some() && w.rig.env.stored(7).is_none());
            assert!(eng.adopted().is_empty(), "nothing is adopted in (b)");
            let claimed = w.go_live();
            assert_eq!(claimed.seq(), CommitSeq(7));
            let e7 = w
                .codec()
                .open_commit(CommitSeq(7), &w.rig.env.stored(7).expect("7"))
                .expect("opens");
            assert_eq!(e7.common().kind, CommitKind::Epoch);
            w.assert_chains_equal();
            w.check_order(&pre);
        }
    }
}

struct NoPts;

impl ReconcilePoints for NoPts {
    fn hit(&self, _name: &'static str) -> Result<()> {
        Ok(())
    }
}

/// (b) with a rival at a slot of the backlog: the answer is `Raced`, which
/// the driver sends back to P3. The rival's commit is intact.
#[test]
fn reconcile_backlog_raced_is_reported_for_p3() {
    let mut w2 = World::new(lunix_format::CryptoMode::Integrity, 16_384);
    w2.feed_as(1, Feed::default(), false);
    w2.open();
    let v2 = verified(&w2);
    let store2 = local(&w2);
    let d2 = decide(&store2, &v2, w2.codec(), None, None).expect("decides");
    assert_eq!(d2.case(), Case::Backlog);
    let rival2 = w2.stage_foreign_full(3, 1);
    w2.plant(4, &rival2);
    let eng = Eng::new(w2.eng.clone());
    let hold = eng.hold().expect("hold");
    let err = apply_online(&d2, &v2, &online(&w2, &eng, &hold, &NoPts, &store2))
        .expect_err("the backlog meets the occupant");
    assert!(
        matches!(err, ReconcileError::Raced { slot: 4, epoch: 1 }),
        "{err}"
    );
    assert_eq!(
        w2.rig.env.stored(4).as_deref(),
        Some(rival2.as_slice()),
        "the rival's commit is intact"
    );
}

/// (c): the bucket holds control commits this host lacks. They are adopted in
/// order, nothing else is touched, and the EPOCH follows the bucket's tip.
/// A crash after any adopt leaves a shorter `S` and the same case.
#[test]
fn reconcile_adopt_control_only_keeps_journal() {
    for mode in MODES {
        for chunk in CHUNKS {
            // How many adopts there are: one clean run counts the hits.
            for nth in 0..=3u64 {
                let mut w = World::new(mode, chunk);
                let mut b = bucket_chain(&w);
                for _ in 0..2 {
                    b.epoch(1);
                    let at = b.items.len() as u64 - 1;
                    w.rig.env.put(at, &b.get(at).bytes);
                }
                b.config(1);
                let at = b.items.len() as u64 - 1;
                w.rig.env.put(at, &b.get(at).bytes);
                w.open();
                let v = verified(&w);
                let store = local(&w);
                let d = decide(&store, &v, w.codec(), None, None).expect("decides");
                assert_eq!(d.case(), Case::Adopt, "{mode:?}/{chunk}");
                assert_eq!(d.k(), Some(CommitSeq(3)));
                assert_eq!(d.bucket_above(), [CommitSeq(4), CommitSeq(5), CommitSeq(6)]);
                assert!(!d.is_offline(), "the journal is kept: nothing offline");
                let eng = Eng::new(w.eng.clone());
                let hold = eng.hold().expect("hold");
                let pts = KillAt::new("reconcile.after_adopt", nth);
                let first = apply_online(&d, &v, &online(&w, &eng, &hold, &pts, &store));
                if nth == 0 {
                    // No kill: the run ends with every commit adopted.
                    let tip = first.expect("adopts");
                    assert_eq!(pts.hits.load(Ordering::SeqCst), 3, "one point per adopt");
                    assert_eq!(eng.adopted(), [4, 5, 6]);
                    assert_eq!(tip.link().seq, CommitSeq(6));
                    assert_eq!(
                        w.eng.local_get(6).as_deref(),
                        w.rig.env.stored(6).as_deref(),
                        "the local chain is the bucket's"
                    );
                    w.publisher().begin(&tip, 0).expect("begin at the tip");
                    assert_eq!(w.drain(6).expect("drain"), Drained::Done);
                    let claimed = w.go_live();
                    assert_eq!(claimed.seq(), CommitSeq(7));
                    w.assert_chains_equal();
                    continue;
                }
                let err = first.expect_err(&format!("kill {nth}, hits {}", pts.hits.load(Ordering::SeqCst)));
                assert!(matches!(err, ReconcileError::Point(_)), "{err}");
                // The next attach decides again from the commit stores.
                let adopted = eng.adopted().len();
                assert_eq!(adopted as u64, nth, "{mode:?}/{chunk}: a prefix");
                let v = verified(&w);
                let d = decide(&store, &v, w.codec(), None, None).expect("decides");
                // A kill after the last adopt leaves nothing to adopt: (a).
                let want = if nth == 3 { Case::Same } else { Case::Adopt };
                assert_eq!(d.case(), want, "kill {nth}");
                assert_eq!(d.bucket_above().len() as u64, 3 - nth);
                let hold2 = eng.hold().expect("hold");
                let tip = apply_online(&d, &v, &online(&w, &eng, &hold2, &NoPts, &store))
                    .expect("converges");
                assert_eq!(tip.link().seq, CommitSeq(6));
                assert_eq!(
                    w.eng.local_get(6).as_deref(),
                    w.rig.env.stored(6).as_deref()
                );
            }
        }
    }
}

/// (a): nothing to do; the reconciled tip is the common tip.
#[test]
fn reconcile_same_chain_is_the_common_tip() {
    let mut w = World::new(lunix_format::CryptoMode::Plain, 16_384);
    w.open();
    let v = verified(&w);
    let store = local(&w);
    let d = decide(&store, &v, w.codec(), None, None).expect("decides");
    assert_eq!(d.case(), Case::Same);
    let eng = Eng::new(w.eng.clone());
    let hold = eng.hold().expect("hold");
    let tip = apply_online(&d, &v, &online(&w, &eng, &hold, &NoPts, &store)).expect("online");
    assert_eq!(tip.link().seq, CommitSeq(3));
    assert_eq!(tip.link().hash, v.tip.hash);
    assert!(eng.adopted().is_empty());
}

/// No step of the online path runs when the lease is not held, and an
/// offline decision never reaches it.
#[test]
fn reconcile_online_refuses_a_fenced_lease_and_an_offline_decision() {
    let mut w = World::new(lunix_format::CryptoMode::Plain, 16_384);
    let mut b = bucket_chain(&w);
    b.epoch(1);
    w.rig.env.put(4, &b.get(4).bytes);
    w.open();
    let v = verified(&w);
    let store = local(&w);
    let d = decide(&store, &v, w.codec(), None, None).expect("decides");
    assert_eq!(d.case(), Case::Adopt);
    let eng = Eng::new(w.eng.clone());
    let hold = eng.hold().expect("hold");
    for state in [
        FenceState::Fenced,
        FenceState::Fencing {
            since: Duration::from_secs(1),
        },
    ] {
        let fence = Fence(state);
        let mut on = online(&w, &eng, &hold, &NoPts, &store);
        on.auth = &fence;
        let err = apply_online(&d, &v, &on).expect_err("not held");
        assert!(matches!(err, ReconcileError::Fenced(s) if s == state), "{err}");
        assert!(eng.adopted().is_empty(), "nothing was adopted");
    }
    // Claiming is the state of a reconcile in progress: allowed.
    let fence = Fence(FenceState::Claiming);
    let mut on = online(&w, &eng, &hold, &NoPts, &store);
    on.auth = &fence;
    apply_online(&d, &v, &on).expect("claiming may adopt");

    // An offline decision (a FULL above the common commit) is refused.
    let mut b = bucket_chain(&w);
    b.full(1, 0);
    let at = b.items.len() as u64 - 1;
    w.rig.env.put(at, &b.get(at).bytes);
    let v = verified(&w);
    let d = decide(&store, &v, w.codec(), None, None).expect("decides");
    assert!(d.is_offline());
    let err = apply_online(&d, &v, &online(&w, &eng, &hold, &NoPts, &store)).expect_err("offline");
    assert!(matches!(err, ReconcileError::Precondition { .. }), "{err}");
}

// ================================================================ offline (E3)
//
// The destructive path runs on a real volume directory: a bucket on the fault
// store, an import of it (the real `import`), then the bucket moves on or the
// local side diverges, and `apply_offline` runs on the directory. The scenes
// and the probes are in `import_common/reconcile.rs`.

#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/reconcile.rs"]
mod fx;

use lunix_format::local::Tier;
use lunix_format::CryptoMode;
use lunix_iface::index::IndexMode;
use lunix_iface::store::{SegmentStore, VolumeDir};
use lunix_store::RealFs;
use lunix_sync::reconcile::{apply_offline, Offline, OfflineOutcome, POINTS};

use fx::*;

/// Offline points a scene must hit at least once.
fn must_hit(point: &str, s: &Setup) -> bool {
    point != "reconcile.after_aside" || !s.aside.is_empty()
}

#[test]
fn reconcile_diverged_discards_journal_before_aside() {
    for mode in policy::MODES {
        let w = Bucket::new(mode, CHUNK);
        let s = setup(&w, w.dir.path(), Scene::DivergedFull);
        seed_state(&w, &s.dir);
        assert_seeded(&s.dir);
        let v = window(&w);
        let d = redecide(&w, &s.dir, &v, &s.below);
        assert_eq!((d.case(), d.k()), (Case::Diverged, Some(CommitSeq(3))), "{mode:?}");
        assert!(d.is_offline() && d.bucket_has_full());
        assert_eq!(d.aside(), [CommitSeq(5), CommitSeq(4)]);

        let probe = Watch::new(&s.dir, None);
        let out = run_offline(&w, &s.dir, &v, &s.below, &probe).expect("offline");
        let OfflineOutcome::Done { audit, .. } = out else {
            panic!("{mode:?}: the six steps ran")
        };

        // The order of the points, and what the directory looked like at each.
        let log = probe.log();
        let order: Vec<&str> = log.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            order,
            [
                "reconcile.after_journal",
                "reconcile.after_cache_wipe",
                "reconcile.after_index",
                "reconcile.after_segments",
                "reconcile.after_aside",
                "reconcile.after_aside",
                "reconcile.after_window",
            ],
            "{mode:?}"
        );
        let at = |i: usize| &log[i].1;
        // 1: the journal, the checkpoint and the flags are gone, the cache is
        // still there and nothing is set aside yet.
        assert_eq!((at(0).journal, at(0).condemned, at(0).checkpoint_live), (0, false, false));
        assert!(at(0).cache >= 3 && at(0).asides.is_empty(), "{:?}", at(0));
        assert_eq!(at(0).commits, [0, 1, 2, 3, 4, 5], "the old commits are still there");
        // 2: the cache is empty.
        assert_eq!((at(1).cache, at(1).asides.len()), (0, 0));
        // 5: the journal went before the first aside, the commits go tip first.
        assert_eq!((at(4).journal, at(4).asides.len()), (0, 1), "{:?}", at(4));
        assert_eq!(at(4).commits, [0, 1, 2, 3, 4]);
        assert_eq!((at(5).journal, at(5).asides.len()), (0, 2));
        assert_eq!(at(5).commits, [0, 1, 2, 3]);
        // 6: the window is back, once.
        assert_eq!(at(6).commits, [0, 1, 2, 3, 4, 5]);

        // What it kept, discarded and said.
        let f = finals(&w, &s.dir);
        assert_eq!(f.snap.asides, ["0000000000000004.aside", "0000000000000005.aside"]);
        assert_eq!(f.index, (IndexMode::Lazy, build::run_ids()));
        assert_eq!(audit.journal.files, 3);
        assert_eq!(audit.aside.iter().map(|a| a.seq.0).collect::<Vec<_>>(), [5, 4]);
        let lines = audit.lines();
        assert!(
            lines.iter().any(|l| l.contains("cannot be replayed") && l.contains("above the commit")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("journal") && l.contains("lost")), "{lines:?}");
        // The bucket's commits are what is local now, byte for byte.
        let vol = build::open_volume(&w, &s.dir);
        for (seq, bytes) in &v.window {
            assert_eq!(CommitStore::get(&vol, *seq).expect("local"), *bytes);
        }
    }
}


/// Every crash point, every hit, every case: the run ends there as if the
/// process died, the next attach decides again from the commit stores (still
/// offline, or done), and the reruns end in the state a clean run leaves.
#[test]
fn reconcile_crash_points_converge() {
    let offline: Vec<&'static str> = POINTS
        .iter()
        .copied()
        .filter(|p| *p != "reconcile.after_adopt")
        .collect();
    assert_eq!(offline.len(), 6, "design 8.4: six offline points");
    let mut kills = 0u64;
    let mut expected_kills = 0u64;
    for mode in policy::MODES {
        for scene in SCENES {
            let w = Bucket::new(mode, CHUNK);
            let s = setup(&w, w.dir.path(), scene);
            let v = window(&w);
            // The reference: a clean run on a copy.
            // One hit per step, one per aside.
            expected_kills += 5 + s.aside.len() as u64;
            let reference = {
                let (_t, dir) = clone_dir(&s.dir);
                seed_state(&w, &dir);
                let d = redecide(&w, &dir, &v, &s.below);
                assert!(d.is_offline(), "{mode:?} {scene:?}: {:?}", d.case());
                assert_eq!(
                    d.aside().iter().map(|c| c.0).collect::<Vec<_>>(),
                    s.aside,
                    "{mode:?} {scene:?}"
                );
                let probe = Watch::new(&dir, None);
                run_offline(&w, &dir, &v, &s.below, &probe).expect("a clean run");
                for p in &offline {
                    if must_hit(p, &s) {
                        assert!(probe.hits(p) >= 1, "{mode:?} {scene:?}: {p} never hit");
                    }
                }
                let f = finals(&w, &dir);
                assert_eq!(f.snap.commits, s.commits, "{mode:?} {scene:?}");
                assert_eq!(f.snap.asides.len(), s.aside.len());
                assert_eq!((f.snap.journal, f.snap.cache), (0, 0));
                f
            };
            for point in &offline {
                for nth in 1u64.. {
                    let (_t, dir) = clone_dir(&s.dir);
                    seed_state(&w, &dir);
                    let tag = format!("{mode:?} {scene:?} kill {point} #{nth}");
                    let probe = Watch::new(&dir, Some((*point, nth)));
                    match run_offline(&w, &dir, &v, &s.below, &probe) {
                        Ok(_) => {
                            assert!(nth > 1 || !must_hit(point, &s), "{tag}: never hit");
                            break;
                        }
                        Err(ReconcileError::Point(_)) => kills += 1,
                        Err(e) => panic!("{tag}: {e}"),
                    }
                    // The next attach decides again, from the commit stores.
                    let d = redecide(&w, &dir, &v, &s.below);
                    let last_aside = *point == "reconcile.after_aside"
                        && nth == s.aside.len() as u64;
                    match (*point == "reconcile.after_window", last_aside) {
                        // The window is whole: nothing is left to do.
                        (true, _) => assert_eq!(d.case(), Case::Same, "{tag}"),
                        // The last aside of a case whose bucket commits are
                        // control commits: (c) adopts what the six steps
                        // prepared.
                        (_, true) if !d.bucket_has_full() && d.k().is_some() => {
                            assert_eq!(d.case(), Case::Adopt, "{tag}")
                        }
                        _ => assert!(d.is_offline(), "{tag}: {:?}", d.case()),
                    }
                    // Rerun until the decision is online, then finish it the
                    // way the online path does (adopt = put, for control
                    // commits).
                    for round in 0..3 {
                        match run_offline(&w, &dir, &v, &s.below, &Watch::new(&dir, None))
                            .unwrap_or_else(|e| panic!("{tag}: rerun {round}: {e}"))
                        {
                            OfflineOutcome::Done { .. } => {}
                            OfflineOutcome::NotNeeded(d) => {
                                if d.case() == Case::Adopt {
                                    let vol = build::open_volume(&w, &dir);
                                    for seq in d.bucket_above() {
                                        CommitStore::put(&vol, *seq, &v.window[seq])
                                            .expect("adopt");
                                    }
                                }
                                break;
                            }
                        }
                    }
                    assert_eq!(finals(&w, &dir), reference, "{tag}: converged");
                }
            }
        }
    }
    assert_eq!(kills, expected_kills, "every hit of every point was killed once");
}

/// A crash in the middle of the window write leaves a prefix of the bucket's
/// chain, with the floor of the bucket's FULL above the local tip + 1 (the
/// commits between are gone from the bucket). Every prefix decides from the
/// commit stores alone, no engine open: one that ends before the newest FULL
/// is offline again, one that includes it is (c).
#[test]
fn reconcile_crash_in_window_put_with_gap_converges() {
    for mode in policy::MODES {
        let w = Bucket::new(mode, CHUNK);
        let s = setup(&w, w.dir.path(), Scene::NoCommon);
        let v = window(&w);
        assert_eq!((v.chain_floor, v.newest_full), (CommitSeq(7), CommitSeq(8)));
        assert_eq!(snap(&s.dir).commits, [0, 1, 2, 3], "local tip + 1 < chain_floor");
        // Steps 1 to 5 done, step 6 not started.
        let (_t, base) = clone_dir(&s.dir);
        seed_state(&w, &base);
        let kill = Watch::new(&base, Some(("reconcile.after_aside", 4)));
        assert!(run_offline(&w, &base, &v, &s.below, &kill).is_err());
        assert_eq!(snap(&base).commits, Vec::<u64>::new(), "{mode:?}: all set aside");
        let (below_seq, below_bytes) = s.below.clone().expect("a CONFIG below the floor");
        let all: Vec<(u64, Vec<u8>)> = std::iter::once((below_seq.0, below_bytes))
            .chain(v.window.iter().map(|(k, b)| (k.0, b.clone())))
            .collect();
        for prefix in 0..=all.len() {
            let (_t, dir) = clone_dir(&base);
            {
                let vol = build::open_volume(&w, &dir);
                for (seq, bytes) in &all[..prefix] {
                    CommitStore::put(&vol, CommitSeq(*seq), bytes).expect("a prefix commit");
                }
            }
            let tag = format!("{mode:?} prefix {:?}", all[..prefix].iter().map(|(s, _)| *s).collect::<Vec<_>>());
            let d = redecide(&w, &dir, &v, &s.below);
            // The prefix that includes the newest FULL (8) opens.
            let includes_full = all[..prefix].iter().any(|(s, _)| *s == 8);
            if includes_full {
                assert!(matches!(d.case(), Case::Adopt | Case::Same), "{tag}: {:?}", d.case());
                assert!(!d.is_offline() && !d.local_unopenable(), "{tag}");
            } else {
                assert!(d.is_offline(), "{tag}: {:?}", d.case());
                assert!(d.bucket_has_full() || d.k().is_none(), "{tag}");
                let out = run_offline(&w, &dir, &v, &s.below, &Watch::new(&dir, None))
                    .unwrap_or_else(|e| panic!("{tag}: {e}"));
                assert!(matches!(out, OfflineOutcome::Done { .. }), "{tag}");
            }
            let again = redecide(&w, &dir, &v, &s.below);
            if includes_full {
                let vol = build::open_volume(&w, &dir);
                for seq in again.bucket_above() {
                    CommitStore::put(&vol, *seq, &v.window[seq]).expect("adopt");
                }
            }
            let end = redecide(&w, &dir, &v, &s.below);
            assert_eq!(end.case(), Case::Same, "{tag}: converged");
            assert_eq!(snap(&dir).commits, s.commits, "{tag}");
        }
    }
}

/// A cache-tier host that cut nothing: its tip's map root is a pack that a
/// foreign tenure deleted, and the bucket's window now starts above the local
/// tip + 1. Reconcile decides from the commit stores and never opens the map,
/// so the missing root cannot stop it.
#[test]
fn reconcile_stale_root_pack_gone_converges() {
    for mode in policy::MODES {
        let w = Bucket::new(mode, CHUNK);
        // Local tip: a FULL whose map root is the pack 0:77, which exists
        // nowhere (not local, not in the bucket).
        let root = lunix_format::commit::MapRoot {
            hash: [3; 32],
            pack: Some(build::obj(0, 77)),
            off: 0,
            len: 100,
        };
        let mut b = w.builder();
        b.epoch(1);
        policy::config(&mut b, 1, false, Some(&w.url));
        let rooted = |b: &mut Builder<'_>, epoch: u64, cf: u64| {
            let common = b.header(CommitKind::Full, epoch);
            let seq = common.commit_seq.0;
            policy::push(
                b,
                lunix_format::commit::Commit::Full(lunix_format::commit::Full {
                    common,
                    cut_seq: lunix_format::WriteSeq(seq),
                    size: 1 << 30,
                    chain_floor: CommitSeq(cf),
                    map_root: root,
                    heat: None,
                    map_packs: vec![build::obj(0, 77)],
                    new_segments: build::seg_ids(),
                    index_packs: build::run_ids(),
                }),
            );
        };
        rooted(&mut b, 1, 0);
        w.put_commits(&b, 0..=3);
        let dir = import_into(&w, w.dir.path());
        assert!(!dir.join("map").read_dir().expect("map dir").any(|_| true), "no pack is local");
        // The bucket moves on; retention and the foreign GC took 4..=6 and
        // the pack.
        for _ in 0..3 {
            b.epoch(2);
        }
        b.epoch(2);
        rooted(&mut b, 2, 7);
        w.put_commits(&b, 7..=8);
        let below = Some((CommitSeq(2), b.get(2).bytes.clone()));
        seed_state(&w, &dir);
        let v = window(&w);
        assert_eq!((v.chain_floor, v.tip.seq), (CommitSeq(7), CommitSeq(8)));
        let ops = w.ops_len();
        let d = redecide(&w, &dir, &v, &below);
        assert!(d.is_offline() && d.k().is_none(), "{mode:?}: {:?}", d.case());
        run_offline(&w, &dir, &v, &below, &Watch::new(&dir, None)).expect("converges");
        assert_eq!(redecide(&w, &dir, &v, &below).case(), Case::Same);
        let f = finals(&w, &dir);
        assert_eq!(f.snap.commits, [2, 7, 8], "{mode:?}");
        assert_eq!(f.snap.asides.len(), 4, "{:?}", f.snap.asides);
        // Nothing was read from the bucket, least of all a map pack.
        assert!(w.ops_since(ops).is_empty(), "reconcile reads the commit stores only");
    }
}

/// A set-aside commit is kept for good: a second divergence at the same
/// height gets the next name, nothing is overwritten, and the commit listing
/// the collector reads never shows an aside.
#[test]
fn reconcile_aside_is_never_deleted() {
    for mode in policy::MODES {
        let w = Bucket::new(mode, CHUNK);
        let mut b = standard(&w);
        let dir = import_into(&w, w.dir.path());
        let b3 = b.clone();
        let mut f = b3.clone();
        f.epoch(9);
        f.epoch(9);
        put_local(&w, &dir, &f, 4..=5);
        b.epoch(2);
        full(&mut b, 2, 0);
        w.put_commits(&b, 4..=5);
        let v = window(&w);
        let none: Below = None;
        run_offline(&w, &dir, &v, &none, &Watch::new(&dir, None)).expect("first reconcile");
        let first: Vec<(String, Vec<u8>)> = snap(&dir)
            .asides
            .iter()
            .map(|n| (n.clone(), std::fs::read(dir.join("state/commits").join(n)).expect("aside")))
            .collect();
        assert_eq!(first.len(), 2, "{mode:?}");
        assert_eq!(
            first[0].1,
            f.get(4).bytes,
            "the aside holds the local commit's bytes"
        );

        // The bucket rewrites 4 and 5 again (a second divergence): local 4 and
        // 5 are the first bucket's, and are set aside under new names.
        let mut c = b3.clone();
        c.epoch(7);
        full(&mut c, 7, 0);
        for seq in [4u64, 5] {
            w.replace_commit(seq, &c.get(seq).bytes);
        }
        let v2 = window(&w);
        run_offline(&w, &dir, &v2, &none, &Watch::new(&dir, None)).expect("second reconcile");
        let after = snap(&dir);
        assert_eq!(
            after.asides,
            [
                "0000000000000004.aside",
                "0000000000000004.aside.1",
                "0000000000000005.aside",
                "0000000000000005.aside.1",
            ],
            "{mode:?}"
        );
        for (name, bytes) in &first {
            assert_eq!(
                &std::fs::read(dir.join("state/commits").join(name)).expect("still there"),
                bytes,
                "{name} is untouched"
            );
        }
        let vol = build::open_volume(&w, &dir);
        let listed: Vec<u64> = CommitStore::list(&vol).expect("list").iter().map(|c| c.seq.0).collect();
        assert_eq!(listed, [0, 1, 2, 3, 4, 5], "the collector's listing has no aside");
    }
}

/// `KeepStoreStale` is decided before step 1, for (d) and (e): nothing in the
/// directory changes, not a byte.
#[test]
fn reconcile_keep_store_changes_nothing() {
    for scene in [Scene::StaleFull, Scene::DivergedFull, Scene::DivergedControl, Scene::NoCommon] {
        let w = Bucket::new(CryptoMode::Plain, CHUNK);
        let s = setup(&w, w.dir.path(), scene);
        seed_state(&w, &s.dir);
        {
            let vol = build::open_volume(&w, &s.dir);
            let mut json = VolumeDir::volume_json(&vol).expect("volume.json");
            json.tier = Tier::Store;
            VolumeDir::store_volume_json(&vol, &json).expect("tier store");
        }
        let v = window(&w);
        let before = build::tree_digest(&s.dir);
        let d = redecide(&w, &s.dir, &v, &s.below);
        assert!(d.is_offline(), "{scene:?}: {:?}", d.case());
        let probe = Watch::new(&s.dir, None);
        let err = run_offline(&w, &s.dir, &v, &s.below, &probe).expect_err("refused");
        assert!(matches!(err, ReconcileError::KeepStoreStale), "{scene:?}: {err}");
        assert!(probe.log().is_empty(), "no step ran: {scene:?}");
        assert_eq!(build::tree_digest(&s.dir), before, "{scene:?}: nothing changed");
        assert_seeded(&s.dir);
    }
}

/// No step runs while another user holds the volume, or when the lease is not
/// held; and a directory that decides online is left alone.
#[test]
fn reconcile_offline_refuses_a_busy_volume_a_fenced_lease_and_an_online_decision() {
    let w = Bucket::new(CryptoMode::Plain, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::StaleFull);
    seed_state(&w, &s.dir);
    let v = window(&w);
    let before = build::tree_digest(&s.dir);

    {
        // A user of the tier that was not joined: the volume `LOCK` is taken.
        let _user = build::open_volume(&w, &s.dir);
        let err = run_offline(&w, &s.dir, &v, &s.below, &Watch::new(&s.dir, None))
            .expect_err("busy");
        assert!(matches!(err, ReconcileError::Busy(_)), "{err}");
    }
    for state in [FenceState::Fenced, FenceState::Fencing { since: Duration::from_secs(1) }] {
        let err = apply_offline(&Offline {
            dir: &s.dir,
            meta: w.crypto.meta().clone(),
            store: build::store_options(Arc::new(RealFs)),
            codec: w.codec(),
            remote: &v,
            below_config: None,
            auth: &Fence(state),
            points: &NoPts,
        })
        .expect_err("fenced");
        assert!(matches!(err, ReconcileError::Fenced(s) if s == state), "{err}");
    }
    assert_eq!(build::tree_digest(&s.dir), before, "nothing changed");

    // A state that decides online is not touched.
    run_offline(&w, &s.dir, &v, &s.below, &Watch::new(&s.dir, None)).expect("reconcile");
    let done = build::tree_digest(&s.dir);
    match run_offline(&w, &s.dir, &v, &s.below, &Watch::new(&s.dir, None)).expect("again") {
        OfflineOutcome::NotNeeded(d) => assert_eq!(d.case(), Case::Same),
        OfflineOutcome::Done { .. } => panic!("a finished reconcile ran again"),
    }
    assert_eq!(build::tree_digest(&s.dir), done);
}

/// D7: the offline wipe leaves no `Evicted` record: the inventory goes first,
/// so a kill in the middle leaves none for a file that is gone, and a
/// finished wipe leaves an empty `cache/`.
#[test]
fn reconcile_cache_wipe_leaves_no_evicted_record() {
    use lunix_cache::inventory::{Inventory, State};
    use lunix_cache::slab::io::OsIo;
    let w = Bucket::new(CryptoMode::Plain, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::StaleFull);
    let v = window(&w);
    let evicted = [build::obj(0, 21), build::obj(0, 22), build::obj(0, 23)];
    {
        let inv = Inventory::open(Arc::new(OsIo), &s.dir).expect("inventory");
        inv.mark_evicted_many(&evicted.iter().map(|o| (*o, 4096)).collect::<Vec<_>>())
            .expect("mark");
        assert_eq!(
            inv.entries().iter().filter(|(_, e)| e.state == State::Evicted).count(),
            3
        );
    }
    std::fs::create_dir_all(s.dir.join("cache/foot")).expect("mkdir");
    std::fs::write(s.dir.join("cache/foot/0000000000000015"), b"x").expect("sidecar");

    // Killed right after the wipe: the cache is empty, and the inventory a
    // restart opens has no record at all.
    let (_t, dir) = clone_dir(&s.dir);
    let probe = Watch::new(&dir, Some(("reconcile.after_cache_wipe", 1)));
    assert!(run_offline(&w, &dir, &v, &s.below, &probe).is_err());
    assert_eq!(snap(&dir).cache, 0, "the cache is empty");
    let inv = Inventory::open(Arc::new(OsIo), &dir).expect("reopens");
    assert!(inv.entries().is_empty(), "no Evicted record survives the wipe");
    assert!(inv.needs_rebuild(), "the next start lists the bucket again");
    drop(inv);

    // A finished run: the same.
    run_offline(&w, &s.dir, &v, &s.below, &Watch::new(&s.dir, None)).expect("reconcile");
    let inv = Inventory::open(Arc::new(OsIo), &s.dir).expect("reopens");
    assert!(inv.entries().is_empty());
}

/// Step 4: a local segment stays only if a window FULL names it and its
/// footer opens with its own id; map packs are left alone (GC's).
#[test]
fn reconcile_segments_kept_only_when_named_and_sound() {
    use lunix_format::segment::ContainerKind;
    use lunix_format::{ChunkId, Codec, ExtentKind, Level};
    use lunix_iface::crypto::EncodingDesc;
    for mode in policy::MODES {
        let w = Bucket::new(mode, CHUNK);
        let mut b = standard(&w);
        let dir = import_into(&w, w.dir.path());
        // Three local segments: named and sound, named with a damaged footer,
        // and not named by any FULL.
        let make = |tag: u8| {
            let vol = build::open_volume(&w, &dir);
            let mut sw = vol.open_segment().expect("open a segment");
            let id = ChunkId([tag; 32]);
            let mut ext = Vec::new();
            w.crypto
                .extents()
                .seal(
                    ExtentKind::Data,
                    &id,
                    &EncodingDesc { codec: Codec::Raw, level: Level(0), ulen: 64, dict_id: None },
                    &[tag; 64],
                    &mut ext,
                )
                .expect("seal an extent");
            sw.append_extent(&id, None, &ext).expect("append");
            sw.seal(None).expect("seal").seg
        };
        let (sound, damaged, stray) = (make(1), make(2), make(3));
        let path = |seg: lunix_format::ObjId| {
            dir.join(lunix_format::paths::local::segment_sealed(seg))
        };
        {
            // Flip a byte inside the footer envelope (before the 64-byte trailer).
            let p = path(damaged);
            let mut bytes = std::fs::read(&p).expect("segment file");
            let at = bytes.len() - 64 - 20;
            bytes[at] ^= 0xff;
            std::fs::write(&p, bytes).expect("damage");
        }
        let pack = dir.join(lunix_format::paths::local::map_pack_sealed(build::obj(0, 90)));
        std::fs::create_dir_all(pack.parent().expect("parent")).expect("mkdir");
        std::fs::write(&pack, b"a map pack").expect("pack");
        let _ = ContainerKind::Segment;
        // The newest FULL names `sound` and `damaged`.
        b.epoch(2);
        build::full_naming(&mut b, 2, 0, &[sound, damaged], &build::run_ids());
        w.put_commits(&b, 4..=5);
        let v = window(&w);
        let out = run_offline(&w, &dir, &v, &None, &Watch::new(&dir, None)).expect("reconcile");
        let OfflineOutcome::Done { audit, .. } = out else {
            panic!("{mode:?}: offline")
        };
        assert_eq!(audit.segments_kept, [sound], "{mode:?}");
        assert_eq!(audit.segments_deleted.len(), 2, "{mode:?}");
        assert!(audit.segments_deleted.contains(&damaged) && audit.segments_deleted.contains(&stray));
        assert!(path(sound).exists() && !path(damaged).exists() && !path(stray).exists());
        assert!(pack.exists(), "map packs are left to GC");
        let (mode_, pending) = index_of(&w, &dir);
        assert_eq!(mode_, IndexMode::Lazy);
        assert_eq!(pending.len(), 2);
    }
}
