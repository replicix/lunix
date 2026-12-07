//! `chain_verify_never_accepts_a_different_chain` (M5): a generated chain, one
//! random mutation of the bucket, and the verifier either returns commits that
//! are the oracle's own at their heights or fails, never a different chain.
//!
//! A shorter chain (a cut tail, a dropped tip) is the oracle's chain below the
//! cut: the verifier cannot know more, R4's rollback check is what catches
//! it. A tip re-sealed with another epoch is the one change a link cannot pin
//! (no child names the tip's bytes); the mutator can produce it because the
//! harness holds the keys, and the test allows it only at the tip and only
//! when the mutator really re-sealed (in `plain` anyone can; in the keyed
//! modes it stands for the legitimate writer). Raw byte flips, in every mode,
//! must always fail.

mod chain_common;

use chain_common::*;
use lunix_format::commit::Commit;
use lunix_sync::chain::discover_and_verify;
use std::sync::atomic::{AtomicUsize, Ordering};

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

#[derive(Clone, Debug)]
enum Mutation {
    None,
    Flip { seq: usize, pos: usize, bit: u8 },
    Drop { seq: usize },
    Swap { a: usize, b: usize },
    Replay { old: usize, at: usize },
    ReplaceEpoch { seq: usize },
    CutTail { k: usize },
}

fn mutation() -> impl Strategy<Value = Mutation> {
    prop_oneof![
        1 => Just(Mutation::None),
        4 => (0usize..16, 0usize..512, 0u8..8).prop_map(|(seq, pos, bit)| Mutation::Flip { seq, pos, bit }),
        2 => (0usize..16).prop_map(|seq| Mutation::Drop { seq }),
        2 => (0usize..16, 0usize..16).prop_map(|(a, b)| Mutation::Swap { a, b }),
        2 => (0usize..16, 0usize..16).prop_map(|(old, at)| Mutation::Replay { old, at }),
        2 => (0usize..16).prop_map(|seq| Mutation::ReplaceEpoch { seq }),
        2 => (1usize..4).prop_map(|k| Mutation::CutTail { k }),
    ]
}

fn shape() -> impl Strategy<Value = Vec<(u8, bool)>> {
    // Per commit after genesis: kind 0 FULL (floor 0), 1 EPOCH, 2 FULL with its
    // own height as floor; and whether the epoch rises first.
    proptest::collection::vec((0u8..3, any::<bool>()), 3..12)
}

static OK: AtomicUsize = AtomicUsize::new(0);
static REJECTED: AtomicUsize = AtomicUsize::new(0);
static RESEALED_ACCEPTED: AtomicUsize = AtomicUsize::new(0);

fn one_case(mode_ix: usize, shape: Vec<(u8, bool)>, m: Mutation) -> Result<(), TestCaseError> {
    let mode = MODES[mode_ix];
    let vol = Vol::new(mode, 11);
    let mut b = Builder::new(vol.codec());
    let mut epoch = 0u64;
    for (kind, bump) in &shape {
        if *bump {
            epoch += 1;
        }
        let seq = u64::try_from(b.items.len()).expect("small");
        match kind {
            0 => {
                b.full(epoch, 0);
            }
            1 => {
                b.epoch(epoch);
            }
            _ => {
                b.full(epoch, seq);
            }
        }
    }
    let n = b.items.len();
    let mut map: Vec<Option<Vec<u8>>> = b.items.iter().map(|i| Some(i.bytes.clone())).collect();
    let mut resealed_tip = false;
    match m.clone() {
        Mutation::None => {}
        Mutation::Flip { seq, pos, bit } => {
            let s = seq % n;
            if let Some(bytes) = map[s].as_mut() {
                let p = pos % bytes.len();
                bytes[p] ^= 1 << bit;
            }
        }
        Mutation::Drop { seq } => map[seq % n] = None,
        Mutation::Swap { a, b: bb } => map.swap(a % n, bb % n),
        Mutation::Replay { old, at } => map[at % n] = map[old % n].clone(),
        Mutation::ReplaceEpoch { seq } => {
            let s = seq % n;
            let mut c = b.items[s].commit.clone();
            let new_epoch = c.common().epoch.0 + 1;
            match &mut c {
                Commit::Full(f) => f.common.epoch = lunix_format::Epoch(new_epoch),
                Commit::Epoch(e) => e.common.epoch = lunix_format::Epoch(new_epoch),
                _ => unreachable!("only FULL and EPOCH are generated"),
            }
            map[s] = Some(vol.codec().seal_commit(&c).expect("seal").bytes);
            resealed_tip = s == n - 1;
        }
        Mutation::CutTail { k } => {
            for slot in map.iter_mut().skip(n.saturating_sub(k)) {
                *slot = None;
            }
        }
    }
    let env = Env::new();
    for (s, bytes) in map.iter().enumerate() {
        if let Some(bytes) = bytes {
            env.put(u64::try_from(s).expect("small"), bytes);
        }
    }
    let flip_like = matches!(m, Mutation::Flip { .. });
    match discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH) {
        Err(_) => {
            REJECTED.fetch_add(1, Ordering::Relaxed);
        }
        Ok((_, v)) => {
            OK.fetch_add(1, Ordering::Relaxed);
            prop_assert!(!v.window.is_empty());
            for (seq, bytes) in &v.window {
                let oracle = &b.items[usize::try_from(seq.0).expect("small")].bytes;
                let is_tip = *seq == v.tip.seq;
                if bytes != oracle {
                    RESEALED_ACCEPTED.fetch_add(1, Ordering::Relaxed);
                    // The one admitted difference: a tip the mutator re-sealed.
                    prop_assert!(
                        resealed_tip && is_tip && !flip_like,
                        "{mode:?} {m:?}: commit {} differs from the oracle's",
                        seq.0
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn chain_verify_never_accepts_a_different_chain() {
    let mut runner = TestRunner::new(ProptestConfig::with_cases(2000));
    runner
        .run(&(0usize..3, shape(), mutation()), |(mode_ix, shape, m)| {
            one_case(mode_ix, shape, m)
        })
        .expect("no mutation produced a different chain");
    let (ok, rejected) = (OK.load(Ordering::Relaxed), REJECTED.load(Ordering::Relaxed));
    eprintln!(
        "chain_verify_never_accepts_a_different_chain: 2000 cases, {ok} verified to the oracle, {rejected} rejected, {} resealed tips accepted",
        RESEALED_ACCEPTED.load(Ordering::Relaxed)
    );
    assert_eq!(ok + rejected, 2000, "every case reached the verifier");
    assert!(
        ok > 200 && rejected > 200,
        "both outcomes are exercised: {ok} / {rejected}"
    );
}

#[test]
fn an_unmutated_chain_verifies_to_the_oracle() {
    for mode in MODES {
        let vol = Vol::new(mode, 11);
        let mut b = Builder::new(vol.codec());
        b.fulls(3, 0);
        b.epoch(1);
        b.full(1, 4);
        let env = Env::new();
        env.seed_all(&b);
        let (_, v) = discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH).expect("verifies");
        assert_eq!(v.tip.hash, b.tip().hash);
        for (seq, bytes) in &v.window {
            assert_eq!(bytes, &b.get(seq.0).bytes);
        }
        assert_eq!(v.window.len(), 2, "{mode:?}: the window is 4..=5");
    }
}
