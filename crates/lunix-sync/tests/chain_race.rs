//! The F8 scenarios (a zombie's commit before or after the claimant's EPOCH
//! write) and the race gate: `claim_race_8_way_500_rounds`.
//!
//! The model's F8 trace is replayed here as two fixed sequences (the model's
//! actions `Acquire`, `ZombieCommit`, `ClaimEpoch` in the order of its
//! regression trace); M17 does the full conformance.

mod chain_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;

use chain_common::*;
use lunix_format::{CommitSeq, Epoch};
use lunix_iface::sync::ControlCommits;
use lunix_s3::Created;
use lunix_sync::chain::{discover_and_verify, ClaimError, EpochClaim, NoPoints};

const LEASE: u64 = 2;

fn setup(vol: &Vol) -> (Env, Builder<'_>, FakeEngine<'_>) {
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 1);
    let env = Env::new();
    env.seed_all(&b);
    let eng = FakeEngine::with_local(vol.codec(), &b, 3, LEASE);
    (env, b, eng)
}

/// Claims, reconciling by copying the bucket's commits when a FULL is in the way.
fn claim_with_reconcile(
    env: &Env,
    vol: &Vol,
    eng: &FakeEngine<'_>,
) -> Result<lunix_sync::chain::Claimed, ClaimError> {
    let hold = eng.hold().expect("hold");
    let mut c = EpochClaim::new(
        eng,
        &env.backend,
        vol.codec(),
        &NoPoints,
        volume_uuid(),
        Epoch(LEASE),
    );
    loop {
        match c.claim(&hold, &eng.tip()) {
            Err(ClaimError::NeedsReconcile { slot, .. }) => {
                for s in eng.local_tip() + 1..=slot.0 {
                    let bytes = env.stored(s).expect("the bucket's commit");
                    eng.push_local(s, &bytes);
                }
            }
            other => return other,
        }
    }
}

#[test]
fn f8_zombie_commit_before_our_epoch_write() {
    for mode in MODES {
        let vol = Vol::new(mode, 8);
        let (env, mut b, eng) = setup(&vol);
        // B's lease CAS succeeded; A (expired, unaware) publishes a FULL first.
        b.full(1, 0);
        let (_h, zombie) = env.other_backend("zombie");
        Env::put_with(&zombie, 4, &b.get(4).bytes);
        let claimed = claim_with_reconcile(&env, &vol, &eng).expect("claimed");
        assert_eq!(claimed.seq(), CommitSeq(5), "{mode:?}");
        // A then publishes its next commit: 412, and A fences.
        b.full(1, 0);
        let key = zombie.volume_key("commits/0000000000000005").expect("key");
        let out = zombie
            .put_create(
                &key,
                bytes::Bytes::copy_from_slice(&b.get(5).bytes),
                lunix_s3::Lane::Bulk,
            )
            .expect("answered");
        assert!(matches!(out, Created::Exists { .. }), "{out:?}");
        let (t, v) =
            discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH).expect("verifies");
        assert_eq!((t.seq, v.tip_epoch().0), (CommitSeq(5), LEASE));
        assert_eq!(
            epoch_commits_per_epoch(&env, vol.codec(), 5).get(&LEASE),
            Some(&1)
        );
    }
}

#[test]
fn f8_zombie_commit_after_our_epoch_write() {
    for mode in MODES {
        let vol = Vol::new(mode, 8);
        let (env, mut b, eng) = setup(&vol);
        let claimed = claim_with_reconcile(&env, &vol, &eng).expect("claimed");
        assert_eq!(claimed.seq(), CommitSeq(4));
        // A's commit comes after: its PUT gets 412 and A fences.
        b.full(1, 0);
        let (_h, zombie) = env.other_backend("zombie");
        let key = zombie.volume_key("commits/0000000000000004").expect("key");
        let out = zombie
            .put_create(
                &key,
                bytes::Bytes::copy_from_slice(&b.get(4).bytes),
                lunix_s3::Lane::Bulk,
            )
            .expect("answered");
        assert!(matches!(out, Created::Exists { .. }), "{mode:?} {out:?}");
        assert_eq!(env.stored(4), eng.local_get(4), "our EPOCH stands");
        discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH).expect("verifies");
    }
}

fn xorshift(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

fn spin(n: u64) {
    for _ in 0..n {
        std::thread::yield_now();
    }
}

/// One round: the lease holder claims while a late zombie publishes up to
/// three FULLs at the next slots, at random moments.
fn race_round(vols: &[Vol; 3], round: u64) -> usize {
    let vol = &vols[usize::try_from(round % 3).expect("small")];
    let mut seed = round.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let (env, mut b, eng) = setup(vol);
    // The zombie's commits at 4, 5, 6: FULLs (reconcile) or EPOCHs of its own
    // lower epoch (adopted by the claimant).
    for _ in 0..3 {
        if xorshift(&mut seed).is_multiple_of(2) {
            b.full(1, 0);
        } else {
            b.epoch(1);
        }
    }
    let claimant_delay = xorshift(&mut seed) % 300;
    let zombie_delays: Vec<u64> = (0..3).map(|_| xorshift(&mut seed) % 300).collect();
    let (_h, zombie) = env.other_backend("zombie");
    let barrier = Barrier::new(2);
    let mut zombie_landed = 0usize;
    let claimed = std::thread::scope(|s| {
        let z = s.spawn(|| {
            barrier.wait();
            let mut landed = 0usize;
            for (i, delay) in zombie_delays.iter().enumerate() {
                spin(*delay);
                let seq = 4 + u64::try_from(i).expect("small");
                let key = zombie
                    .volume_key(&lunix_format::paths::commit(CommitSeq(seq)))
                    .expect("key");
                let out = zombie
                    .put_create(
                        &key,
                        bytes::Bytes::copy_from_slice(&b.get(seq).bytes),
                        lunix_s3::Lane::Bulk,
                    )
                    .expect("answered");
                match out {
                    Created::Created => landed += 1,
                    Created::Exists { .. } => break, // fenced
                }
            }
            landed
        });
        barrier.wait();
        spin(claimant_delay);
        let claimed = claim_with_reconcile(&env, vol, &eng).expect("the lease holder claims");
        zombie_landed = z.join().expect("zombie thread");
        claimed
    });
    // The chain verifies, ends at our EPOCH, and holds exactly one EPOCH of ours.
    let (t, v) = discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH)
        .unwrap_or_else(|e| panic!("round {round}: {e}"));
    assert_eq!(t.seq, claimed.seq(), "round {round}");
    assert_eq!(v.tip_epoch().0, LEASE);
    assert_eq!(
        claimed.seq().0,
        4 + u64::try_from(zombie_landed).expect("small"),
        "round {round}: our EPOCH follows the zombie's commits"
    );
    let counts = epoch_commits_per_epoch(&env, vol.codec(), claimed.seq().0);
    assert_eq!(counts.get(&LEASE), Some(&1), "round {round}: {counts:?}");
    assert!(
        counts.keys().all(|e| *e == 1 || *e == LEASE),
        "round {round}: {counts:?}"
    );
    assert!(
        counts.get(&1).copied().unwrap_or(0) <= 3,
        "round {round}: {counts:?}"
    );
    for s in 0..=claimed.seq().0 {
        assert_eq!(
            env.stored(s),
            eng.local_get(s),
            "round {round}: local and bucket agree at {s}"
        );
    }
    zombie_landed
}

/// "8-way" is eight worker threads running independent rounds; each round is
/// one claimant against one late zombie (the plan's reading of the gate). The
/// rivals of one epoch are `claim_race_same_epoch_rivals`.
#[test]
fn claim_race_8_way_500_rounds() {
    let vols = [
        Vol::new(lunix_format::CryptoMode::Encrypted, 9),
        Vol::new(lunix_format::CryptoMode::Integrity, 9),
        Vol::new(lunix_format::CryptoMode::Plain, 9),
    ];
    let next = AtomicU64::new(0);
    // How many of the zombie's commits landed before our EPOCH, per round.
    let hist: [AtomicU64; 4] = Default::default();
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| loop {
                let r = next.fetch_add(1, Ordering::SeqCst);
                if r >= 500 {
                    break;
                }
                let landed = race_round(&vols, r);
                hist[landed.min(3)].fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    let hist: Vec<u64> = hist.iter().map(|h| h.load(Ordering::SeqCst)).collect();
    eprintln!(
        "claim_race_8_way_500_rounds: zombie commits landed before the EPOCH (0..3): {hist:?}"
    );
    assert_eq!(hist.iter().sum::<u64>(), 500, "500 of 500 rounds verified");
    assert!(
        hist.iter().filter(|n| **n > 0).count() >= 2,
        "the race is real: both orders occurred: {hist:?}"
    );
}

/// Six claimants of ONE epoch (the lease object was lost and each computed the
/// same epoch), one reconciled tip, one frozen clock, in every crypto mode, a
/// share of their first PUTs landing and answering with a timeout. The claim
/// nonce is what makes the byte-equal read-back safe: exactly one claimant is
/// confirmed, every other one is `Fenced` at its own epoch, and the bucket
/// holds one EPOCH.
#[test]
fn claim_race_same_epoch_rivals() {
    const RIVALS: usize = 6;
    let vols = [
        Vol::new(lunix_format::CryptoMode::Plain, 12),
        Vol::new(lunix_format::CryptoMode::Integrity, 12),
        Vol::new(lunix_format::CryptoMode::Encrypted, 12),
    ];
    let next = AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let r = next.fetch_add(1, Ordering::SeqCst);
                if r >= 150 {
                    break;
                }
                let vol = &vols[usize::try_from(r % 3).expect("small")];
                let (env, _b, eng0) = setup(vol);
                let mut seed = r.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                let engines: Vec<FakeEngine<'_>> = (0..RIVALS)
                    .map(|_| {
                        let e = eng0.restart(LEASE);
                        e.set_now(1_000_000);
                        e
                    })
                    .collect();
                let backends: Vec<_> = (0..RIVALS)
                    .map(|i| {
                        let (h, be) = env.other_backend(&format!("rival{i}"));
                        if xorshift(&mut seed).is_multiple_of(2) {
                            h.script(
                                lunix_s3fault::Select::Kind(lunix_s3fault::OpKind::Put),
                                "commits/0000000000000004",
                                lunix_s3fault::Calls::Nth(1),
                                lunix_s3fault::Fault::AppliedThenTimeout,
                            );
                        }
                        be
                    })
                    .collect();
                let barrier = Barrier::new(RIVALS);
                let results: Vec<Result<lunix_sync::chain::Claimed, ClaimError>> =
                    std::thread::scope(|inner| {
                        let handles: Vec<_> = (0..RIVALS)
                            .map(|i| {
                                let (eng, be, barrier) = (&engines[i], &backends[i], &barrier);
                                inner.spawn(move || {
                                    let hold = eng.hold().expect("hold");
                                    let mut c = EpochClaim::new(
                                        eng,
                                        be,
                                        vol.codec(),
                                        &NoPoints,
                                        volume_uuid(),
                                        Epoch(LEASE),
                                    );
                                    barrier.wait();
                                    c.claim(&hold, &eng.tip())
                                })
                            })
                            .collect();
                        handles.into_iter().map(|h| h.join().expect("rival")).collect()
                    });
                let won: Vec<usize> = (0..RIVALS).filter(|i| results[*i].is_ok()).collect();
                assert_eq!(won.len(), 1, "round {r}: exactly one confirmed claimant");
                for (i, res) in results.iter().enumerate() {
                    if !won.contains(&i) {
                        assert!(
                            matches!(res, Err(ClaimError::Fenced { observed_epoch }) if *observed_epoch == Epoch(LEASE)),
                            "round {r}: rival {i}: {:?}",
                            res.as_ref().err()
                        );
                        assert_eq!(engines[i].local_tip(), 3, "round {r}: the loser installed nothing");
                    }
                }
                let counts = epoch_commits_per_epoch(&env, vol.codec(), 4);
                assert_eq!(counts.get(&LEASE), Some(&1), "round {r}: {counts:?}");
                assert_eq!(env.stored(4), engines[won[0]].local_get(4), "round {r}");
            });
        }
    });
    assert!(next.load(Ordering::SeqCst) >= 150);
}
