//! Plan 02 M8 item 3 and the tip model: the chain tip is separate from the
//! newest FULL, `chain_floor` counts FULL commits only, and an engine opens at
//! a chain whose newest commit is an EPOCH or CONFIG commit.

mod common;

use std::sync::Arc;

use common::*;
use lunix_engine::{CommitOutcome, EngineConfig, OpenError};
use lunix_format::commit::{Commit, CommitKind};
use lunix_format::CommitSeq;
use lunix_iface::chain::expected_chain_floor;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, PlainCodec};
use proptest::prelude::*;

const CS: u32 = 16 << 10;

const KEEP: [fn(&mut EngineConfig); 5] = [
    |c| c.retain_last = 1,
    |c| c.retain_last = 2,
    |c| c.retain_last = 3,
    |c| c.retain_last = 4,
    |c| c.retain_last = 5,
];

fn fresh(retain_last: usize, epoch: u64) -> (Vol, Arc<FakeAuthority>) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    v.tweak = KEEP[retain_last - 1];
    let a = Arc::new(FakeAuthority::new(epoch));
    v.authority = a.clone();
    (v, a)
}

/// Every commit of the durable chain, ascending, read from a live store.
fn chain(store: &MemStore) -> Vec<Commit> {
    let codec = PlainCodec::new();
    let tip = CommitStore::tip(store).expect("tip").expect("a commit");
    (0..=tip.0)
        .map(|s| {
            let bytes = CommitStore::get(store, CommitSeq(s)).expect("commit bytes");
            codec.open_commit(CommitSeq(s), &bytes).expect("open")
        })
        .collect()
}

/// The checks of one step, over the commits as they are now.
fn check_chain(commits: &[Commit], n: u32, ctx: &str) -> (CommitSeq, CommitSeq, CommitSeq) {
    let fulls: Vec<CommitSeq> = commits
        .iter()
        .filter(|c| c.kind() == CommitKind::Full)
        .map(|c| c.common().commit_seq)
        .collect();
    assert!(!fulls.is_empty(), "{ctx}: no FULL in the chain");
    let mut prev_floor = CommitSeq(0);
    for c in commits {
        let Commit::Full(f) = c else { continue };
        // The N-th newest FULL up to this one, counted by hand.
        let upto: Vec<CommitSeq> = fulls
            .iter()
            .copied()
            .filter(|s| *s <= f.common.commit_seq)
            .collect();
        let by_hand = if upto.len() >= n as usize {
            upto[upto.len() - n as usize]
        } else {
            upto[0]
        };
        assert_eq!(
            f.chain_floor, by_hand,
            "{ctx}: FULL {} stores floor {} but the {n}-th newest FULL is {}",
            f.common.commit_seq, f.chain_floor, by_hand
        );
        let kinds = commits
            .iter()
            .filter(|k| k.common().commit_seq <= f.common.commit_seq)
            .rev()
            .map(|k| (k.common().commit_seq, k.kind()));
        assert_eq!(
            expected_chain_floor(kinds, n),
            Some(f.chain_floor),
            "{ctx}: the shared rule disagrees at FULL {}",
            f.common.commit_seq
        );
        assert!(f.chain_floor >= prev_floor, "{ctx}: the floor decreased");
        prev_floor = f.chain_floor;
        let in_window = fulls
            .iter()
            .filter(|s| **s >= f.chain_floor && **s <= f.common.commit_seq)
            .count();
        assert!(
            in_window >= upto.len().min(n as usize),
            "{ctx}: the window holds {in_window} FULLs"
        );
    }
    let tip = commits.last().expect("chain").common().commit_seq;
    (*fulls.last().expect("a FULL"), tip, prev_floor)
}

/// One step of the model: a FULL cut, or a control commit put by "the attach"
/// that just ended. Every step ends with a restart under the next epoch.
fn run_steps(n: usize, steps: &[u8]) {
    let (mut v, authority) = fresh(n, 1);
    let mut epoch = 1u64;
    let mut r = v.open().map_err(|e| e.0).expect("first open");
    let mut cuts = 0u64;
    for (i, s) in steps.iter().enumerate() {
        let ctx = format!("n {n} step {i} ({s})");
        let control = match s % 4 {
            0 | 1 => {
                cuts += 1;
                let d = pattern(cuts, CS as usize);
                let off = (cuts % 8) * u64::from(CS);
                assert!(r.write((cuts % 2) as usize, off, &d, false).is_ok());
                let out = r.engine.commit_now(true).expect("cut");
                assert!(matches!(out, CommitOutcome::Committed { .. }), "{ctx}");
                None
            }
            2 => Some(false),
            _ => Some(true),
        };
        let live = chain(&r.store);
        let (newest_full, tip, floor) = check_chain(&live, n as u32, &ctx);
        v.absorb(r.stop(), i as u64);
        if let Some(config) = control {
            v.put_control(config, epoch);
        }
        epoch += 1;
        authority.set_epoch(epoch);
        r = v
            .open()
            .map_err(|e| e.0)
            .unwrap_or_else(|e| panic!("{ctx}: reopen: {e}"));
        let rep = r.engine.recovery_report().clone();
        let tip_now = if control.is_some() { tip.0 + 1 } else { tip.0 };
        assert_eq!(rep.chain_tip.0, tip_now, "{ctx}: chain tip");
        assert_eq!(rep.tip, newest_full, "{ctx}: newest FULL");
        assert_eq!(rep.chain_floor, floor, "{ctx}: floor");
    }
    let all = chain(&r.store);
    check_chain(&all, n as u32, "end");
    assert!(v.violations().is_empty(), "{:?}", v.violations());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn chain_floor_with_epoch_and_config_commits(
        n in 1usize..=5,
        steps in proptest::collection::vec(0u8..4, 1..28),
    ) {
        run_steps(n, &steps);
    }
}

/// The regression the tip model fixes: a chain whose newest commit is an EPOCH
/// opened `TipNotFull` before.
#[test]
fn an_epoch_tip_above_a_full_opens_and_the_next_cut_links_to_it() {
    let (mut v, authority) = fresh(2, 1);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let d = pattern(1, CS as usize);
    assert!(r.write(0, 0, &d, false).is_ok());
    let full_seq = match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { commit_seq, .. } => commit_seq,
        other => panic!("not committed: {other:?}"),
    };
    v.absorb(r.stop(), 1);
    let epoch_seq = v.put_control(false, 1);
    authority.set_epoch(2);
    let mut r = v.open().map_err(|e| e.0).expect("open at an EPOCH tip");
    assert_eq!(r.engine.recovery_report().chain_tip, epoch_seq);
    assert_eq!(r.engine.recovery_report().tip, full_seq);
    assert_eq!(r.read(0, 0, CS).1, d, "the map comes from the newest FULL");
    let d2 = pattern(2, CS as usize);
    assert!(r.write(1, u64::from(CS), &d2, false).is_ok());
    match r.engine.commit_now(true).expect("cut above the EPOCH") {
        CommitOutcome::Committed { commit_seq, .. } => {
            // The attach's own EPOCH (installed after the open) sits between
            // the old EPOCH and this FULL, which links to it.
            assert_eq!(commit_seq, CommitSeq(epoch_seq.0 + 2));
        }
        other => panic!("a forced cut is not {other:?}"),
    }
    v.absorb(r.stop(), 2);
    authority.set_epoch(3);
    let r = v.open().map_err(|e| e.0).expect("reopen over the new FULL");
    assert_eq!(r.engine.recovery_report().tip, CommitSeq(epoch_seq.0 + 2));
    assert!(v.violations().is_empty(), "{:?}", v.violations());
}

#[test]
fn the_authority_epoch_must_be_above_the_chain_tips() {
    let (mut v, authority) = fresh(2, 3);
    let mut r = v.open().map_err(|e| e.0).expect("open at 3");
    let d = pattern(1, CS as usize);
    assert!(r.write(0, 0, &d, false).is_ok());
    r.engine.commit_now(true).expect("cut at epoch 3");
    v.absorb(r.stop(), 1);
    for (epoch, ok) in [(3, false), (2, false), (0, false), (4, true)] {
        authority.set_epoch(epoch);
        match v.open() {
            Err((OpenError::StaleEpoch { .. }, _)) => assert!(!ok, "epoch {epoch} refused"),
            Err((e, _)) => panic!("epoch {epoch}: wrong refusal {e}"),
            Ok(r) => {
                assert!(ok, "epoch {epoch} opened");
                v.absorb(r.stop(), 2);
            }
        }
    }
    // A volume with no backend (epoch 0 everywhere) is not affected.
    let mut local = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let mut r = local.open().map_err(|e| e.0).expect("local open");
    assert!(r.write(0, 0, &d, false).is_ok());
    r.engine.commit_now(true).expect("local cut");
    local.absorb(r.stop(), 1);
    assert!(local.open().is_ok(), "epoch 0 on epoch 0 reopens");
}
