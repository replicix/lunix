//! M14 run F2: `LeaseView` over a `PublishRoots` that has read a real window
//! (review 47: "today a swap of `tip` and `floor` in `reap/half.rs` is caught
//! by no test"). The commits are real, sealed in each crypto mode, and the
//! window FULLs are in the bucket only (RC22: the local store lacks them).

mod chain_common;
mod lease_common;
mod reap_common;

#[path = "../../lunix-gc/tests/common/mod.rs"]
mod gcvol;

use std::sync::Arc;
use std::time::Duration;

use chain_common::{Builder, Env, Vol, MODES};
use lunix_format::{CommitSeq, Epoch, WriteSeq};
use lunix_gc::remote::ports::{AuthorityRead, WindowFacts};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::reap::half::LeaseView;
use lunix_sync::reap::scan::{BucketReader, Scanner};
use lunix_sync::reap::window::PublishRoots;
use lunix_testkit::MemStore;
use reap_common::*;

/// The authority of a test: the token's epoch, live, and a tip the test moves.
struct TipAuth {
    epoch: Epoch,
    tip: std::sync::Mutex<Option<u64>>,
}

impl AuthorityState for TipAuth {
    fn epoch(&self) -> Epoch {
        self.epoch
    }
    fn fence(&self) -> FenceState {
        FenceState::Live
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        self.tip.lock().expect("tip").map(CommitSeq)
    }
    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}

/// seq 0 genesis (floor 0); 1 FULL (0); 2 FULL (1); 3 FULL (1); 4 EPOCH;
/// 5 FULL (3); 6 CONFIG. The window of tip 6 is `[1, 6]` (floor 1, newest
/// FULL 5); the window of tip 3 reaches down to the genesis (floor 0).
fn two_level_chain(codec: &dyn CommitCodec) -> Builder<'_> {
    let mut b = Builder::new(codec);
    b.full(1, 0);
    b.full(1, 1);
    b.full(1, 1);
    b.epoch(1);
    b.full(1, 3);
    b.config(1);
    b
}

/// Each of the two facts of the window is checked on its own: the tip is the
/// authority tip and the floor is the two-level floor, never one for the
/// other, and a failed read leaves no window behind.
#[test]
fn lease_view_reads_the_window_tip_and_floor_each_on_its_own() {
    for mode in MODES {
        let rig = ReapRig::new(mode);
        let vol = Vol::new(mode, 23);
        let env = Env::new();
        let b = two_level_chain(vol.codec());
        env.seed(&b, 0, 6);
        let auth = Arc::new(TipAuth {
            epoch: rig.claimed.token().epoch(),
            tip: std::sync::Mutex::new(Some(6)),
        });
        let roots = Arc::new(PublishRoots::new(
            Arc::new(MemStore::new()),
            auth.clone(),
            Arc::new(MemStore::new()),
            Arc::new(env.fresh_store()),
            vol.crypto.meta().clone(),
        ));
        let scanner = Arc::new(Scanner::new(
            Arc::new(BucketReader::new(rig.backend.clone())),
            Arc::new(lunix_iface::clock::SystemClock),
        ));
        let lease = LeaseView::new(rig.claimed.clone(), auth.clone(), roots.clone(), scanner);
        assert_eq!(lease.window(), None, "{mode:?}: no roots read yet");
        for (tip, floor) in [(6u64, 1u64), (3, 0)] {
            *auth.tip.lock().expect("tip") = Some(tip);
            // A mark's own read: the window of this tip.
            roots.read().expect("a window that reads from the bucket");
            assert_eq!(
                lease.window(),
                Some(WindowFacts {
                    authority_tip: CommitSeq(tip),
                    floor: CommitSeq(floor),
                }),
                "{mode:?}: tip {tip}, floor {floor}"
            );
        }
        // A failed read leaves no floor behind (S5): the window is gone.
        *auth.tip.lock().expect("tip") = Some(6);
        roots.read().expect("window");
        assert!(lease.window().is_some());
        env.handle.script(
            OpKind::Get,
            "commits/0000000000000003",
            Calls::Every,
            Fault::Status(403),
        );
        // A fresh store reads from the bucket again (commit 3 is not memoized
        // under a store that never read it).
        let cold = PublishRoots::new(
            Arc::new(MemStore::new()),
            auth.clone(),
            Arc::new(MemStore::new()),
            Arc::new(env.fresh_store()),
            vol.crypto.meta().clone(),
        );
        assert!(
            cold.read().is_err(),
            "{mode:?}: a commit that does not read"
        );
        assert!(cold.latest().is_none(), "{mode:?}: and no window of it");
    }
}

// ---------------------------------------------------- RC22 on the real stack

/// RC22, S12, review 46: a mark on a host whose local commit store lacks a
/// window FULL. The roots come from the real `PublishRoots` (the window FULL
/// is read from the bucket) and the commit store the mark gets is
/// `RemoteCommits` over the real `CachedCommits`. A commit nobody read yet
/// makes the mark fail closed (`Busy`, never "absent"), nothing is
/// condemned, and once the memo has read it the mark passes and **roots** it:
/// the segment only that FULL names is not condemned, while the dead ones
/// are.
/// 49 M2: the same host, but the bucket answers 404 for the window FULL: the
/// mark fails with `NotFound`, and keeps failing; nothing is condemned and the
/// segment only that FULL names stays.
#[test]
fn a_mark_on_a_host_whose_window_full_is_a_404_fails_closed_for_good() {
    rc22(false);
}

#[test]
fn a_mark_on_a_host_without_a_local_window_full_fails_closed_then_roots_it() {
    rc22(true);
}

fn rc22(window_in_bucket: bool) {
    use gcvol::{Vol as GcVol, GRACE};
    use lunix_format::{Epoch as E, ObjId};
    use lunix_gc::condemned::ObjectRef;
    use lunix_gc::remote::commit_store::{RemoteCommits, ScannedCommits};
    use lunix_gc::Gc;
    use lunix_iface::gc::{Collector, GcBudget, GcState, GcView, TipInfo};
    use lunix_iface::store::{CommitStore, SegmentStore};
    use lunix_sync::chain::RemoteCommitStore;
    use lunix_sync::reap::half::CachedCommits;

    struct NoScan;
    impl ScannedCommits for NoScan {
        fn commits(&self) -> Option<std::collections::BTreeMap<CommitSeq, u64>> {
            None
        }
    }

    let env = Env::new();
    let mut v = GcVol::new(4);
    // One segment per FULL: chunk 0 is overwritten each time, so the segment of
    // FULL `t - 2` is named by that FULL alone.
    for seed in 1..=8 {
        v.write(0, seed);
        v.commit().expect("commit");
    }
    let tip = v.tip.common.commit_seq;
    let window_only = CommitSeq(tip.0 - 2);
    let seg_of = |seq: CommitSeq| -> ObjId {
        let bytes = v.store.get(seq).expect("commit");
        match v.commit_codec.open_commit(seq, &bytes).expect("opens") {
            lunix_format::commit::Commit::Full(f) => *f.new_segments.first().expect("a segment"),
            other => panic!("not a FULL: {other:?}"),
        }
    };
    let named_only_by_window = seg_of(window_only);
    let older = seg_of(CommitSeq(1));
    // Every commit is in the bucket; the host's own store lacks the window
    // FULL (it set it aside long ago).
    for n in 0..=tip.0 {
        if !window_in_bucket && n == tip.0 - 2 {
            continue;
        }
        let bytes = v.store.get(CommitSeq(n)).expect("commit");
        Env::put_with(&env.backend, n, &bytes);
    }
    CommitStore::delete(&v.store, window_only, v.tip.chain_floor).expect("the local copy goes");
    assert!(
        CommitStore::get(&v.store, window_only).is_err(),
        "state exists: it is not local"
    );

    let auth = Arc::new(TipAuth {
        epoch: E(1),
        tip: std::sync::Mutex::new(Some(tip.0)),
    });
    let roots = PublishRoots::new(
        Arc::new(v.store.clone()),
        auth,
        Arc::new(v.store.clone()),
        Arc::new(RemoteCommitStore::new(env.backend.clone())),
        v.commit_codec.clone(),
    );
    let cached = Arc::new(
        CachedCommits::start(RemoteCommitStore::new(env.backend.clone())).expect("thread"),
    );
    let commits = RemoteCommits::new(Arc::new(v.store.clone()), Arc::new(NoScan), cached.clone());
    let high = v
        .retained
        .iter()
        .filter_map(|c| match c {
            lunix_format::commit::Commit::Full(f) => Some(f),
            _ => None,
        })
        .flat_map(|f| {
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(&f.index_packs)
                .chain(f.map_root.pack.iter())
                .map(|id| id.raw())
                .collect::<Vec<_>>()
        })
        .max()
        .unwrap_or(0);
    let mut gc = Gc::new(Arc::new(v.store.clone()), v.cfg);
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    let step = |gc: &mut Gc| {
        let view = GcView {
            retained: &v.retained,
            tip: TipInfo {
                commit_seq: v.tip.common.commit_seq,
                map_root: v.tip.map_root,
                chain_floor: v.tip.chain_floor,
                high_water_mark: high,
                newest_config: None,
            },
            pins: &roots,
            map: &*v.map,
            index: &*v.index,
            segments: &v.store,
            packs: &v.store,
            commits: &commits,
            commit_codec: &*v.commit_codec,
            extents: &*v.codec,
            state: &v.store,
            space: &*v.space,
            clock: &*v.clock,
            params: v.params(),
        };
        gc.step(&view, budget)
    };
    if !window_in_bucket {
        // Cold, the memo asks and the pass fails closed with `Busy`; once the
        // thread has the 404 the mark fails with `NotFound` at every pass, for
        // the tenure.
        let first = step(&mut gc).expect_err("a root nobody read");
        assert!(
            matches!(
                first.kind(),
                lunix_iface::ErrorKind::Busy | lunix_iface::ErrorKind::NotFound
            ),
            "{first}"
        );
        let started = std::time::Instant::now();
        while lunix_gc::remote::commit_store::BucketCommits::lookup(&*cached, window_only)
            != lunix_gc::remote::commit_store::BucketRead::Absent
        {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the 404 never came"
            );
            let _ = step(&mut gc);
            std::thread::yield_now();
        }
        for round in 0..4 {
            for _ in 0..3 {
                // A failed pass waits out the pass interval.
                v.clock.advance(Duration::from_secs(10));
                let err = step(&mut gc).expect_err("a root the bucket does not have");
                assert_eq!(
                    err.kind(),
                    lunix_iface::ErrorKind::NotFound,
                    "round {round}: {err}"
                );
            }
            v.clock.advance(GRACE * 2);
        }
        assert!(gc.condemned().is_empty(), "nothing is condemned");
        assert!(
            SegmentStore::list(&v.store)
                .expect("list")
                .iter()
                .any(|s| s.seg == named_only_by_window),
            "the segment only the window FULL names stays"
        );
        return;
    }
    // The cold memo: the pass fails closed, with `Busy`, and nothing is
    // condemned.
    let first = step(&mut gc);
    let err = first.expect_err("a commit nobody read: the mark must not pass");
    assert_eq!(err.kind(), lunix_iface::ErrorKind::Busy, "{err}");
    assert!(
        gc.condemned().is_empty(),
        "nothing is condemned on a failed mark"
    );
    // The thread reads it.
    let started = std::time::Instant::now();
    loop {
        if matches!(
            lunix_gc::remote::commit_store::BucketCommits::lookup(&*cached, window_only),
            lunix_gc::remote::commit_store::BucketRead::Read(_)
        ) {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the read never came"
        );
        std::thread::yield_now();
    }
    // Now the mark passes; the dead segments are condemned and the segment
    // only the window FULL names is not.
    for _ in 0..6 {
        for _ in 0..10_000 {
            let p = step(&mut gc).expect("a mark with every root read");
            if p.done || p.state == GcState::Idle {
                break;
            }
            v.clock.advance(if p.state == GcState::Grace {
                GRACE
            } else {
                Duration::from_secs(5)
            });
        }
        v.clock.advance(GRACE * 2);
    }
    assert!(
        SegmentStore::list(&v.store)
            .expect("list")
            .iter()
            .any(|s| s.seg == named_only_by_window),
        "the segment only the window FULL names is still there"
    );
    assert!(
        !gc.condemned()
            .contains(&ObjectRef::Segment(named_only_by_window)),
        "and was never condemned"
    );
    assert!(
        !SegmentStore::list(&v.store)
            .expect("list")
            .iter()
            .any(|s| s.seg == older),
        "state exists: the mark ran, and the dead segment of FULL 1 went"
    );
}
