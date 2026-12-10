//! M13 run E1: the case table of attach reconcile (`reconcile::decide`), a pure
//! function of the local commit store and the verified bucket window.
//!
//! The reference of the property test is the table of the design written as
//! set operations over the generated chains; `decide` is the code under test.

mod chain_common;

use chain_common::*;
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::store::CommitStore;
use lunix_sync::chain::{discover_and_verify, Verified};
use lunix_sync::reconcile::{
    decide, repair_local_chain, BelowConfig, Case, Decision, LocalChain, ReconcileError,
};
use lunix_testkit::{MemStore, MemStoreConfig};
use proptest::prelude::*;

fn local_store() -> MemStore {
    MemStore::with_config(MemStoreConfig {
        uuid: volume_uuid(),
        ..MemStoreConfig::default()
    })
}

fn put_all(store: &MemStore, b: &Builder<'_>, seqs: impl IntoIterator<Item = u64>) {
    for s in seqs {
        store.put(CommitSeq(s), &b.get(s).bytes).expect("put");
    }
}

fn verified(env: &Env, vol: &Vol) -> Verified {
    discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH)
        .map(|(_, v)| v)
        .expect("the bucket chain verifies")
}

fn floor_of(v: &Verified) -> RollbackFloor {
    RollbackFloor {
        max_commit_seq: v.tip.seq,
        tip_hash: v.tip.hash,
    }
}

/// What the table says, from the generated shape.
#[derive(Clone, Debug)]
struct Shape {
    /// Per commit after genesis: 0 FULL, 1 EPOCH, 2 CONFIG.
    kinds: Vec<u8>,
    /// The local chain is the bucket's `[0..=common]`.
    common: usize,
    /// Commits above `common` that exist only locally.
    forks: usize,
    /// Whether the fork's first commit is a FULL or an EPOCH of another epoch.
    fork_full: bool,
}

fn shape() -> impl Strategy<Value = Shape> {
    proptest::collection::vec(0u8..3, 1..10).prop_flat_map(|kinds| {
        let n = kinds.len();
        (Just(kinds), 0..=n, 0usize..4, any::<bool>()).prop_map(
            |(kinds, common, forks, fork_full)| Shape {
                kinds,
                common,
                forks,
                fork_full,
            },
        )
    })
}

fn expected(s: &Shape) -> Case {
    let above = &s.kinds[s.common..];
    let s_full = above.contains(&0);
    match (above.is_empty(), s.forks == 0, s_full) {
        (_, true, true) => Case::Stale,
        (_, false, true) => Case::Diverged,
        (true, true, _) => Case::Same,
        (true, false, _) => Case::Backlog,
        (false, true, false) => Case::Adopt,
        (false, false, false) => Case::Diverged,
    }
}

fn one_case(mode: CryptoMode, s: &Shape, floor_above: bool) -> Result<(), TestCaseError> {
    let vol = Vol::new(mode, 7);
    let mut b = Builder::new(vol.codec());
    for k in &s.kinds {
        match k {
            0 => {
                b.full(1, 0);
            }
            1 => {
                b.epoch(1);
            }
            _ => {
                b.config(1);
            }
        }
    }
    let env = Env::new();
    env.seed_all(&b);
    let v = verified(&env, &vol);

    // The local chain: the bucket's up to `common`, then commits the bucket
    // does not have (sealed on a copy of the chain, so they link).
    let store = local_store();
    put_all(&store, &b, 0..=s.common as u64);
    if s.forks > 0 {
        let mut f = Builder::new(vol.codec());
        for item in b.items.iter().take(s.common + 1).skip(1) {
            f.items.push(item.clone());
        }
        for i in 0..s.forks {
            if i == 0 && s.fork_full {
                f.full_salted(1, 0, 77);
            } else {
                f.epoch(9);
            }
            let at = f.items.len() - 1;
            store
                .put(CommitSeq(at as u64), &f.items[at].bytes)
                .expect("put");
        }
    }
    // The floor is a check only: wherever it is, the answer is the same.
    let floors = [
        None,
        Some(floor_of(&v)),
        Some(RollbackFloor {
            max_commit_seq: CommitSeq(v.tip.seq.0 + 40),
            tip_hash: [0xee; 32],
        }),
    ];
    let mut decisions: Vec<Decision> = Vec::new();
    for f in floors.iter().take(if floor_above { 3 } else { 2 }) {
        decisions.push(decide(&store, &v, vol.codec(), f.as_ref(), None).expect("decides"));
    }
    let first = &decisions[0];
    let want = expected(s);
    let want_k = CommitSeq(s.common as u64);
    prop_assert_eq!(first.k(), Some(want_k), "{:?} {:?}", mode, s);
    let (floorless, rest) = (first, &decisions[1..]);
    // With a common commit the floor never changes the case.
    prop_assert_eq!(floorless.case(), want, "{:?} {:?}", mode, s);
    for d in rest {
        prop_assert_eq!(d, floorless, "the floor changed the decision {:?}", s);
    }
    prop_assert_eq!(
        floorless.is_offline(),
        matches!(want, Case::Diverged | Case::Stale)
    );
    prop_assert_eq!(floorless.local_above().len(), s.forks);
    prop_assert_eq!(floorless.bucket_above().len(), s.kinds.len() - s.common);
    // An offline decision names every local commit above `k`, tip first.
    let aside = floorless.aside();
    if floorless.is_offline() {
        let want_aside: Vec<CommitSeq> = (s.common as u64 + 1..=(s.common + s.forks) as u64)
            .rev()
            .map(CommitSeq)
            .collect();
        prop_assert_eq!(aside, want_aside);
    } else {
        prop_assert!(aside.is_empty());
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    /// (a) to (e) over generated chains: the local chain is a prefix of the
    /// bucket's plus commits only it has. Three crypto modes.
    #[test]
    fn reconcile_case_table(s in shape(), floor_above in any::<bool>()) {
        for mode in MODES {
            one_case(mode, &s, floor_above)?;
        }
    }
}

/// M1: the floor is the bucket's tip (P1 raised it) while the local chain is
/// behind: `k` is where the bytes agree, so the volume is never "the same".
#[test]
fn reconcile_floor_ahead_of_local_is_adopt_or_stale() {
    for mode in MODES {
        let vol = Vol::new(mode, 7);
        // Control commits only above the local tip: adopt.
        let mut b = Builder::new(vol.codec());
        b.fulls(2, 1);
        b.epoch(1);
        b.epoch(1);
        let env = Env::new();
        env.seed_all(&b);
        let v = verified(&env, &vol);
        let store = local_store();
        put_all(&store, &b, 0..=2);
        let floor = floor_of(&v);
        assert!(floor.max_commit_seq > CommitSeq(2), "the floor is ahead");
        let d = decide(&store, &v, vol.codec(), Some(&floor), None).expect("decides");
        assert_eq!(d.k(), Some(CommitSeq(2)), "{mode:?}");
        assert_eq!(d.case(), Case::Adopt, "{mode:?}");
        assert_eq!(d.bucket_above(), [CommitSeq(3), CommitSeq(4)]);
        assert!(!d.is_offline());

        // A FULL above the local tip: stale, offline, nothing to set aside.
        b.full(1, 0);
        env.put(5, &b.get(5).bytes);
        let v = verified(&env, &vol);
        let floor = floor_of(&v);
        let d = decide(&store, &v, vol.codec(), Some(&floor), None).expect("decides");
        assert_eq!(d.case(), Case::Stale, "{mode:?}");
        assert!(d.is_offline() && d.bucket_has_full() && d.aside().is_empty());
        for case in [Case::Same, Case::Backlog] {
            assert_ne!(d.case(), case);
        }
    }
}

/// The local store is empty: there is no common commit, the whole window is
/// `S`, and the case is offline.
#[test]
fn reconcile_empty_local_store_decides_offline() {
    for mode in MODES {
        let vol = Vol::new(mode, 7);
        let mut b = Builder::new(vol.codec());
        b.fulls(2, 1);
        let env = Env::new();
        env.seed_all(&b);
        let v = verified(&env, &vol);
        let store = local_store();
        for floor in [None, Some(floor_of(&v))] {
            let d = decide(&store, &v, vol.codec(), floor.as_ref(), None).expect("decides");
            assert_eq!(d.k(), None);
            assert_eq!(d.case(), Case::Stale, "nothing local to set aside");
            assert!(d.is_offline());
            assert_eq!(d.bucket_above().len(), 3, "the whole window");
            assert!(d.aside().is_empty() && d.local_tip().is_none());
        }
    }
}

/// A chain whose newest FULL has `chain_floor` 5 and a CONFIG below it at 1:
/// holes at 0 and 2 to 4 (legal below the floor).
struct Windowed {
    vol: Vol,
    b_commits: Vec<(u64, Vec<u8>)>,
    /// The chain as built (with the commits below the window the bucket lacks),
    /// to continue it.
    items: Vec<chain_common::Item>,
}

fn windowed(mode: CryptoMode) -> (Windowed, Verified) {
    let vol = Vol::new(mode, 7);
    let mut b = Builder::new(vol.codec());
    b.config(1); // 1
    b.epoch(1); // 2
    b.epoch(1); // 3
    b.epoch(1); // 4
    b.epoch(1); // 5
    b.full(1, 5); // 6
    b.epoch(1); // 7
    let env = Env::new();
    env.put(1, &b.get(1).bytes);
    env.seed(&b, 5, 7);
    let v = verified(&env, &vol);
    assert_eq!((v.chain_floor, v.tip.seq), (CommitSeq(5), CommitSeq(7)));
    let b_commits = (0..=7).map(|s| (s, b.get(s).bytes.clone())).collect();
    let items = b.items.clone();
    (
        Windowed {
            vol,
            b_commits,
            items,
        },
        v,
    )
}

fn bytes(w: &Windowed, seq: u64) -> &[u8] {
    &w.b_commits[usize::try_from(seq).expect("small")].1
}

/// R2: no common commit. Every local commit is set aside, tip first, except
/// the one that is byte-equal to the bucket's CONFIG below the floor and the
/// lowest. There is no floor in the rule, so the answer is the same with the
/// floor at the bucket's tip (P1 raised it) and with none.
#[test]
fn reconcile_no_common_commit_sets_aside_all_but_the_config() {
    for mode in MODES {
        let (w, v) = windowed(mode);
        let mut other = Builder::new(w.vol.codec());
        for _ in 0..10 {
            other.epoch(8);
        }
        // 1 the bucket's CONFIG (kept), 2 a foreign commit below the floor,
        // 6 and 7 inside the window, with other bytes.
        let store = local_store();
        store.put(CommitSeq(1), bytes(&w, 1)).expect("put");
        store.put(CommitSeq(2), &other.get(2).bytes).expect("put");
        store.put(CommitSeq(6), &other.get(6).bytes).expect("put");
        store.put(CommitSeq(7), &other.get(7).bytes).expect("put");
        let below = BelowConfig {
            seq: CommitSeq(1),
            bytes: bytes(&w, 1),
        };
        for floor in [None, Some(floor_of(&v))] {
            let d =
                decide(&store, &v, w.vol.codec(), floor.as_ref(), Some(&below)).expect("decides");
            assert_eq!(d.k(), None, "{mode:?}");
            assert!(d.is_offline());
            assert_eq!(
                d.aside(),
                [CommitSeq(7), CommitSeq(6), CommitSeq(2)],
                "{mode:?}: the CONFIG stays, the rest goes tip first"
            );
            assert_eq!(d.bucket_above().len(), 3, "S is the whole window");
            // No floor: plain (e); a floor: the diverged case. Both set aside.
            let want = if floor.is_some() {
                Case::Diverged
            } else {
                Case::Stale
            };
            assert_eq!(d.case(), want, "{mode:?}");
        }

        // The same without the CONFIG argument: everything goes, the CONFIG too.
        let d = decide(&store, &v, w.vol.codec(), None, None).expect("decides");
        assert_eq!(
            d.aside(),
            [CommitSeq(7), CommitSeq(6), CommitSeq(2), CommitSeq(1)]
        );

        // A local commit below the CONFIG keeps it from staying: it could not
        // be set aside around it, tip first.
        let low = local_store();
        low.put(CommitSeq(0), &other.get(0).bytes).expect("put");
        low.put(CommitSeq(1), bytes(&w, 1)).expect("put");
        let d = decide(&low, &v, w.vol.codec(), None, Some(&below)).expect("decides");
        assert_eq!(d.aside(), [CommitSeq(1), CommitSeq(0)], "{mode:?}");

        // A different commit at the CONFIG's height is not kept either.
        let diff = local_store();
        diff.put(CommitSeq(1), &other.get(1).bytes).expect("put");
        let d = decide(&diff, &v, w.vol.codec(), None, Some(&below)).expect("decides");
        assert_eq!(d.aside(), [CommitSeq(1)], "{mode:?}");
    }
}

/// A local chain that cannot open (a FULL whose `chain_floor` commits are not
/// all there) is reported, never a reason to go offline: it is local damage,
/// and the case is the table's.
#[test]
fn reconcile_unopenable_local_chain_is_reported_not_offline() {
    for mode in MODES {
        let (w, v) = windowed(mode);
        // Local: 6 and 7 only. 6 is the FULL whose floor is 5, which is
        // missing. The bucket's tip is 7: the bytes agree up to there.
        let store = local_store();
        store.put(CommitSeq(6), bytes(&w, 6)).expect("put");
        store.put(CommitSeq(7), bytes(&w, 7)).expect("put");
        let d = decide(&store, &v, w.vol.codec(), None, None).expect("decides");
        assert_eq!(d.k(), Some(CommitSeq(7)), "the bytes agree");
        assert_eq!(
            *d.local_chain(),
            LocalChain::Holes(vec![CommitSeq(5)]),
            "{mode:?}"
        );
        assert!(d.local_unopenable());
        assert_eq!(d.case(), Case::Same, "{mode:?}: not offline for a hole");
        // The refill: the bucket's own commit, create-only.
        let d = repair_local_chain(&store, &v, w.vol.codec(), None, None, d).expect("refilled");
        assert_eq!(*d.local_chain(), LocalChain::Sound);
        assert_eq!(d.case(), Case::Same, "{mode:?}");
        assert_eq!(store.get(CommitSeq(5)).expect("refilled"), bytes(&w, 5));
        // No FULL at all: the window's newest FULL is put back, then the rest.
        let ctl = local_store();
        ctl.put(CommitSeq(7), bytes(&w, 7)).expect("put");
        let d = decide(&ctl, &v, w.vol.codec(), None, None).expect("decides");
        assert_eq!(*d.local_chain(), LocalChain::NoFull);
        assert_eq!(d.case(), Case::Same);
        let d = repair_local_chain(&ctl, &v, w.vol.codec(), None, None, d).expect("repaired");
        assert_eq!(*d.local_chain(), LocalChain::Sound, "{mode:?}");
        assert_eq!(
            ctl.list().expect("list").len(),
            3,
            "the FULL and the commit it names"
        );
    }
}

/// A hole above `k`, or one the window cannot supply, is `LocalChainDamaged`
/// with nothing written; a hole when another reason already goes offline is
/// left to the offline steps.
#[test]
fn reconcile_hole_the_window_cannot_fill_is_damaged() {
    for mode in MODES {
        let (w, v) = windowed(mode);
        // Local 6 (FULL, floor 5), 7 and a commit above the bucket's tip:
        // 5 is missing (below k: fillable) -- and 9 sits above 8 with 8
        // missing (above k: not).
        let mut other = Builder::new(w.vol.codec());
        for _ in 0..9 {
            other.epoch(2);
        }
        let store = local_store();
        store.put(CommitSeq(6), bytes(&w, 6)).expect("put");
        store.put(CommitSeq(7), bytes(&w, 7)).expect("put");
        store.put(CommitSeq(9), &other.get(9).bytes).expect("put");
        let d = decide(&store, &v, w.vol.codec(), None, None).expect("decides");
        assert_eq!(d.k(), Some(CommitSeq(7)));
        assert_eq!(d.case(), Case::Backlog, "{mode:?}");
        // The newest local FULL is 6 (floor 5): hole 5 only; 8 is above the
        // FULL's range too, so the chain scan names [5, 8].
        let LocalChain::Holes(h) = d.local_chain().clone() else {
            panic!("holes")
        };
        assert!(
            h.contains(&CommitSeq(5)) && h.contains(&CommitSeq(8)),
            "{h:?}"
        );
        let before = store.list().expect("list").len();
        let err =
            repair_local_chain(&store, &v, w.vol.codec(), None, None, d).expect_err("damaged");
        assert!(
            matches!(err, ReconcileError::LocalChainDamaged { seq, .. } if seq == CommitSeq(8)),
            "{mode:?}: {err}"
        );
        assert_eq!(store.list().expect("list").len(), before, "nothing written");
    }
}

/// S1: every local commit above the bucket's tip and the commit at the tip
/// not local: a backlog whose base is lost. Not "set it all aside".
#[test]
fn reconcile_local_copy_of_the_published_tip_lost_fails_closed() {
    for mode in MODES {
        let (w, v) = windowed(mode);
        let mut other = Builder::new(w.vol.codec());
        for _ in 0..9 {
            other.epoch(2);
        }
        let store = local_store();
        store.put(CommitSeq(8), &other.get(8).bytes).expect("put");
        store.put(CommitSeq(9), &other.get(9).bytes).expect("put");
        let err = decide(&store, &v, w.vol.codec(), None, None).expect_err("fails closed");
        assert!(
            matches!(err, ReconcileError::LocalChainDamaged { seq, .. } if seq == CommitSeq(8)),
            "{mode:?}: {err}"
        );
        // A local commit at or below the tip with nothing common is still the
        // stale case (a copy of an older window).
        let old = local_store();
        old.put(CommitSeq(4), &other.get(4).bytes).expect("put");
        let d = decide(&old, &v, w.vol.codec(), None, None).expect("decides");
        assert_eq!(d.k(), None);
        assert!(d.is_offline());
    }
}

/// Import then stale: the local window ends below the bucket's `chain_floor`.
/// Nothing is common, nothing is local-only data: plain (e), and it names the
/// commits it will set aside (verified copies).
#[test]
fn reconcile_imported_then_stale_has_no_common_commit() {
    for mode in MODES {
        let (w, v) = windowed(mode);
        // The local copy is an older window [1..=4] of the same chain.
        let store = local_store();
        for s in 1..=4 {
            store.put(CommitSeq(s), bytes(&w, s)).expect("put");
        }
        let d = decide(&store, &v, w.vol.codec(), None, None).expect("decides");
        assert_eq!(d.k(), None, "{mode:?}: the local tip is below chain_floor");
        assert_eq!(d.case(), Case::Stale);
        assert!(d.bucket_has_full() && d.is_offline());
    }
}

/// R1: a backlog whose base (the commit at the bucket's tip) is lost locally,
/// with the old CONFIG still below the window. The commit above names the tip,
/// so the decision carries the lost base, and the repair puts the tip (and the
/// newest FULL under it) back from the window: the case becomes (b).
#[test]
fn reconcile_lost_base_of_a_backlog_is_refilled() {
    for mode in MODES {
        let (w, v) = windowed(mode);
        let mut b = Builder {
            codec: w.vol.codec(),
            items: w.items.clone(),
        };
        b.epoch(1); // 8: names the bucket's tip 7 as its parent
        let store = local_store();
        store
            .put(CommitSeq(1), bytes(&w, 1))
            .expect("the old CONFIG");
        store
            .put(CommitSeq(8), &b.get(8).bytes)
            .expect("the backlog");
        let below = BelowConfig {
            seq: CommitSeq(1),
            bytes: bytes(&w, 1),
        };
        let d = decide(&store, &v, w.vol.codec(), None, Some(&below)).expect("decides");
        assert_eq!(d.lost_base(), Some(CommitSeq(7)), "{mode:?}");
        assert!(d.is_offline(), "no common commit yet");
        let d =
            repair_local_chain(&store, &v, w.vol.codec(), None, Some(&below), d).expect("repaired");
        assert_eq!(
            (d.case(), d.k()),
            (Case::Backlog, Some(CommitSeq(7))),
            "{mode:?}"
        );
        assert_eq!(d.local_above(), [CommitSeq(8)]);
        assert_eq!(d.lost_base(), None);
        assert_eq!(
            *d.local_chain(),
            LocalChain::Sound,
            "the FULL and the hole were refilled"
        );
        let seqs: Vec<u64> = store
            .list()
            .expect("list")
            .iter()
            .map(|c| c.seq.0)
            .collect();
        assert_eq!(seqs, [1, 5, 6, 7, 8], "{mode:?}");

        // The commit above the tip does not name it: refused, nothing written.
        let mut other = Builder::new(w.vol.codec());
        for _ in 0..8 {
            other.epoch(2);
        }
        let stray = local_store();
        stray.put(CommitSeq(1), bytes(&w, 1)).expect("put");
        stray.put(CommitSeq(8), &other.get(8).bytes).expect("put");
        let err = decide(&stray, &v, w.vol.codec(), None, Some(&below)).expect_err("refused");
        assert!(
            matches!(err, ReconcileError::LocalChainDamaged { seq, .. } if seq == CommitSeq(8)),
            "{mode:?}: {err}"
        );
        // A gap above the tip is no base either.
        let gap = local_store();
        gap.put(CommitSeq(1), bytes(&w, 1)).expect("put");
        let mut c = Builder {
            codec: w.vol.codec(),
            items: w.items.clone(),
        };
        c.epoch(1);
        c.epoch(1);
        gap.put(CommitSeq(9), &c.get(9).bytes).expect("put");
        assert!(matches!(
            decide(&gap, &v, w.vol.codec(), None, Some(&below)),
            Err(ReconcileError::LocalChainDamaged { .. })
        ));
        assert_eq!(gap.list().expect("list").len(), 2);
    }
}

/// R2: the newest FULL's own file is the one that is missing: it is put back
/// from the window, then the rest is measured.
#[test]
fn reconcile_missing_newest_full_is_refilled() {
    for mode in MODES {
        let (w, v) = windowed(mode);
        let store = local_store();
        store.put(CommitSeq(5), bytes(&w, 5)).expect("put");
        store.put(CommitSeq(7), bytes(&w, 7)).expect("put");
        let d = decide(&store, &v, w.vol.codec(), None, None).expect("decides");
        assert_eq!(*d.local_chain(), LocalChain::NoFull);
        let d = repair_local_chain(&store, &v, w.vol.codec(), None, None, d).expect("repaired");
        assert_eq!(
            (d.case(), d.local_chain().clone()),
            (Case::Same, LocalChain::Sound),
            "{mode:?}"
        );
        assert_eq!(store.get(CommitSeq(6)).expect("the FULL"), bytes(&w, 6));
    }
}
