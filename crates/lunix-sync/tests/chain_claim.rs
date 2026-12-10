//! The EPOCH write (M5): outcomes, rounds, bytes kept, and the I12 token.

mod chain_common;

use chain_common::*;
use lunix_format::commit::{Commit, CommitKind, EpochCommit};
use lunix_format::{CommitSeq, CryptoMode, Epoch};
use lunix_iface::store::VolumeDir;
use lunix_iface::sync::{ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::chain::{
    discover_and_verify, ClaimError, ClaimPoints, EpochClaim, NoPoints, Occupants, TokenError,
    MAX_CLAIM_ROUNDS,
};
use lunix_testkit::MemStore;

const LEASE: u64 = 2;
const SLOT4: &str = "commits/0000000000000004";

/// genesis + three FULLs at epoch 1: tip 3, seeded on the bucket and local.
fn setup(vol: &Vol) -> (Env, Builder<'_>, FakeEngine<'_>) {
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 1);
    let env = Env::new();
    env.seed_all(&b);
    let eng = FakeEngine::with_local(vol.codec(), &b, 3, LEASE);
    (env, b, eng)
}

fn claimer<'a>(
    eng: &'a FakeEngine<'_>,
    env: &'a Env,
    vol: &'a Vol,
    points: &'a dyn ClaimPoints,
    epoch: u64,
) -> EpochClaim<'a> {
    EpochClaim::new(
        eng,
        &env.backend,
        vol.codec(),
        points,
        volume_uuid(),
        Epoch(epoch),
    )
}

fn zombie_put(env: &Env, seq: u64, bytes: &[u8]) {
    let (_h, be) = env.other_backend("zombie");
    Env::put_with(&be, seq, bytes);
}

#[test]
fn claim_epoch_clean() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, b, eng) = setup(&vol);
        let hold = eng.hold().expect("hold");
        let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
        let claimed = c.claim(&hold, &eng.tip()).expect("claimed");
        assert_eq!(claimed.seq(), CommitSeq(4));
        assert_eq!(c.rounds(), 1);
        // The bucket and the local chain hold the same bytes.
        let stored = env.stored(4).expect("on the bucket");
        assert_eq!(Some(stored.clone()), eng.local_get(4));
        assert_eq!(claimed.hash(), vol.codec().object_hash(&stored));
        let Commit::Epoch(EpochCommit {
            common, authority, ..
        }) = vol
            .codec()
            .open_commit(CommitSeq(4), &stored)
            .expect("open")
        else {
            panic!("an EPOCH commit")
        };
        assert_eq!(
            (common.kind, common.epoch.0, authority),
            (CommitKind::Epoch, LEASE, None)
        );
        assert_eq!(common.parent_hash, b.get(3).hash);
        assert!(common.created_at >= b.get(3).commit.common().created_at);
        // The chain verifies at the new tip.
        let (t, v) =
            discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH).expect("verifies");
        assert_eq!((t.seq, v.tip_epoch().0), (CommitSeq(4), LEASE));
        // The token names the volume and the epoch.
        let tok = claimed.token();
        assert_eq!(tok.slot(), claimed.seq(), "the token names the EPOCH slot");
        let live = FakeAuth {
            epoch: Epoch(LEASE),
            fence: FenceState::Live,
        };
        assert_eq!(tok.check(&volume_uuid(), &live), Ok(()));
        assert_eq!(
            tok.check(&lunix_format::VolumeUuid([1; 16]), &live),
            Err(TokenError::WrongVolume)
        );
        let later = FakeAuth {
            epoch: Epoch(LEASE + 2),
            fence: FenceState::Live,
        };
        assert_eq!(
            tok.check(&volume_uuid(), &later),
            Err(TokenError::EpochMismatch {
                token: LEASE,
                live: LEASE + 2
            })
        );
        let fenced = FakeAuth {
            epoch: Epoch(LEASE),
            fence: FenceState::Fenced,
        };
        assert_eq!(tok.check(&volume_uuid(), &fenced), Err(TokenError::NotLive));
        let claiming = FakeAuth {
            epoch: Epoch(LEASE),
            fence: FenceState::Claiming,
        };
        assert_eq!(
            tok.check(&volume_uuid(), &claiming),
            Err(TokenError::NotConfirmed),
            "a token is not valid before the authority confirmed it"
        );
        // The floor and max_epoch are raised together, only now.
        let dir = MemStore::new();
        assert!(
            dir.local_pins().expect("pins").is_none(),
            "nothing raised before"
        );
        claimed.raise_pins(&dir, &NoPoints).expect("raise");
        let f = dir.rollback_floor().expect("floor").expect("some");
        assert_eq!(
            (f.max_commit_seq, f.tip_hash),
            (CommitSeq(4), claimed.hash())
        );
        assert_eq!(
            dir.local_pins().expect("pins").expect("some").max_epoch,
            LEASE
        );
    }
}

#[test]
fn claim_epoch_retried_put_landed() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, _b, eng) = setup(&vol);
        // The first PUT lands, its response is a timeout.
        env.handle.script(
            Select::Kind(OpKind::Put),
            SLOT4,
            Calls::Nth(1),
            Fault::AppliedThenTimeout,
        );
        let hold = eng.hold().expect("hold");
        let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
        let claimed = c.claim(&hold, &eng.tip()).expect("claimed");
        assert_eq!(claimed.seq(), CommitSeq(4));
        assert_eq!(
            eng.seals.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{mode:?}: sealed once"
        );
        assert_eq!(env.stored(4), eng.local_get(4), "the landed bytes are ours");
        assert!(env.handle.calls(OpKind::Put, SLOT4) >= 2);
    }
}

#[test]
fn claim_epoch_zombie_commit_in_between() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, mut b, eng) = setup(&vol);
        // The previous tenure (epoch 1) publishes its EPOCH-like control commit
        // between our lease CAS and our EPOCH write.
        b.epoch(1);
        zombie_put(&env, 4, &b.get(4).bytes);
        let hold = eng.hold().expect("hold");
        let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
        let claimed = c.claim(&hold, &eng.tip()).expect("claimed");
        assert_eq!(claimed.seq(), CommitSeq(5), "{mode:?}: the next slot");
        assert_eq!(c.rounds(), 2);
        assert_eq!(eng.local_get(4), Some(b.get(4).bytes.clone()), "adopted");
        assert_eq!(env.stored(5), eng.local_get(5));
        let (t, v) =
            discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH).expect("verifies");
        assert_eq!((t.seq, v.tip_epoch().0), (CommitSeq(5), LEASE));
        let counts = epoch_commits_per_epoch(&env, vol.codec(), 5);
        assert_eq!(counts.get(&LEASE), Some(&1), "{counts:?}");
        assert_eq!(counts.get(&1), Some(&1), "{counts:?}");
    }
}

#[test]
fn claim_epoch_zombie_config_commit_is_adopted() {
    let vol = Vol::new(CryptoMode::Encrypted, 6);
    let (env, mut b, eng) = setup(&vol);
    b.config(1);
    zombie_put(&env, 4, &b.get(4).bytes);
    let hold = eng.hold().expect("hold");
    let claimed = claimer(&eng, &env, &vol, &NoPoints, LEASE)
        .claim(&hold, &eng.tip())
        .expect("claimed");
    assert_eq!(claimed.seq(), CommitSeq(5));
}

#[test]
fn claim_epoch_zombie_full_returns_needs_reconcile() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, mut b, eng) = setup(&vol);
        b.full(1, 0);
        zombie_put(&env, 4, &b.get(4).bytes);
        let hold = eng.hold().expect("hold");
        let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
        let err = c.claim(&hold, &eng.tip()).expect_err("a FULL occupant");
        assert!(
            matches!(err, ClaimError::NeedsReconcile { slot, occupant_epoch } if slot == CommitSeq(4) && occupant_epoch == Epoch(1)),
            "{mode:?} {err:?}"
        );
        assert_eq!(eng.local_tip(), 3, "nothing installed or adopted");
        // Attach reconcile (d) or (e) makes the local chain the bucket's; the
        // claim goes on at the next slot and its budget was not reset.
        eng.push_local(4, &b.get(4).bytes);
        let claimed = c.claim(&hold, &eng.tip()).expect("claimed");
        assert_eq!(claimed.seq(), CommitSeq(5), "{mode:?}");
        assert_eq!(c.rounds(), 2);
    }
}

/// In `Occupants::Reconcile` mode (the attach driver's: its publisher began at
/// the tip) a lower-epoch EPOCH or CONFIG in the slot is handed back, adopted
/// nowhere, and nothing of ours is written; after the caller adopts it the
/// claim goes on at the next slot.
#[test]
fn claim_epoch_reconcile_mode_hands_back_a_lower_epoch_occupant() {
    for mode in MODES {
        for config in [false, true] {
            let vol = Vol::new(mode, 6);
            let (env, mut b, eng) = setup(&vol);
            if config {
                b.config(1);
            } else {
                b.epoch(1);
            }
            zombie_put(&env, 4, &b.get(4).bytes);
            let hold = eng.hold().expect("hold");
            let mut c =
                claimer(&eng, &env, &vol, &NoPoints, LEASE).with_occupants(Occupants::Reconcile);
            let err = c.claim(&hold, &eng.tip()).expect_err("an occupant");
            assert!(
                matches!(err, ClaimError::NeedsReconcile { slot, occupant_epoch } if slot == CommitSeq(4) && occupant_epoch == Epoch(1)),
                "{mode:?} config={config}: {err:?}"
            );
            assert_eq!(eng.local_tip(), 3, "{mode:?}: nothing installed or adopted");
            assert_eq!(
                env.stored(5),
                None,
                "{mode:?}: nothing of ours written above it"
            );
            let counts = epoch_commits_per_epoch(&env, vol.codec(), 4);
            assert_eq!(
                counts.get(&LEASE),
                None,
                "{mode:?}: our EPOCH was not written"
            );
            // The driver adopts the occupant (reconcile case (c)) and claims again.
            eng.push_local(4, &b.get(4).bytes);
            let claimed = c.claim(&hold, &eng.tip()).expect("claimed");
            assert_eq!(claimed.seq(), CommitSeq(5), "{mode:?}");
        }
    }
}

#[test]
fn claim_epoch_lost_to_equal_epoch() {
    for rival_epoch in [LEASE, LEASE + 1] {
        let vol = Vol::new(CryptoMode::Integrity, 6);
        let (env, mut b, eng) = setup(&vol);
        b.epoch(rival_epoch);
        zombie_put(&env, 4, &b.get(4).bytes);
        let hold = eng.hold().expect("hold");
        let err = claimer(&eng, &env, &vol, &NoPoints, LEASE)
            .claim(&hold, &eng.tip())
            .expect_err("lost");
        assert!(
            matches!(err, ClaimError::Fenced { observed_epoch } if observed_epoch == Epoch(rival_epoch)),
            "{err:?}"
        );
        assert_eq!(eng.local_tip(), 3, "nothing installed");
    }
}

#[test]
fn claim_epoch_transfer_occupant() {
    for mode in MODES {
        for epoch in [1, LEASE + 1] {
            let vol = Vol::new(mode, 6);
            let (env, mut b, eng) = setup(&vol);
            b.transfer(epoch, "elsewhere");
            zombie_put(&env, 4, &b.get(4).bytes);
            let hold = eng.hold().expect("hold");
            let err = claimer(&eng, &env, &vol, &NoPoints, LEASE)
                .claim(&hold, &eng.tip())
                .expect_err("transfer");
            assert!(
                matches!(&err, ClaimError::AuthorityMoved { slot, to } if *slot == CommitSeq(4) && to == "elsewhere"),
                "{mode:?} {err:?}"
            );
        }
    }
}

#[test]
fn claim_epoch_delta_occupant() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, mut b, eng) = setup(&vol);
        b.delta(1);
        zombie_put(&env, 4, &b.get(4).bytes);
        let hold = eng.hold().expect("hold");
        let err = claimer(&eng, &env, &vol, &NoPoints, LEASE)
            .claim(&hold, &eng.tip())
            .expect_err("delta");
        assert!(
            matches!(err, ClaimError::Unsupported { slot } if slot == CommitSeq(4)),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn claim_epoch_starved_after_16() {
    let vol = Vol::new(CryptoMode::Plain, 6);
    let (env, mut b, eng) = setup(&vol);
    // Sixteen lower-epoch commits in a row: slots 4..=19.
    for _ in 0..MAX_CLAIM_ROUNDS {
        b.epoch(1);
    }
    env.seed(&b, 4, 19);
    let hold = eng.hold().expect("hold");
    let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
    let err = c.claim(&hold, &eng.tip()).expect_err("starved");
    assert!(
        matches!(err, ClaimError::ClaimStarved { rounds: 16 }),
        "{err:?}"
    );
    assert_eq!(eng.local_tip(), 19, "all sixteen were adopted");
    // One fewer occupant and the sixteenth round wins.
    let (env, mut b, eng) = setup(&vol);
    for _ in 0..MAX_CLAIM_ROUNDS - 1 {
        b.epoch(1);
    }
    env.seed(&b, 4, 18);
    let hold = eng.hold().expect("hold");
    let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
    let claimed = c.claim(&hold, &eng.tip()).expect("the sixteenth round");
    assert_eq!((claimed.seq(), c.rounds()), (CommitSeq(19), 16));
}

#[test]
fn claim_epoch_epoch_exhausted() {
    let vol = Vol::new(CryptoMode::Plain, 6);
    let max = (1u64 << 24) - 1;
    for epoch in [max, max + 5] {
        let mut b = Builder::new(vol.codec());
        b.fulls(3, 1);
        let env = Env::new();
        env.seed_all(&b);
        let eng = FakeEngine::with_local(vol.codec(), &b, 3, epoch);
        let puts = env.handle.calls(OpKind::Put, "");
        let hold = eng.hold().expect("hold");
        let err = claimer(&eng, &env, &vol, &NoPoints, epoch)
            .claim(&hold, &eng.tip())
            .expect_err("exhausted");
        assert!(matches!(err, ClaimError::EpochExhausted { .. }), "{err:?}");
        assert_eq!(env.handle.calls(OpKind::Put, ""), puts, "no request left");
        assert_eq!(eng.seals.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
    // The epoch below the limit still claims.
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 1);
    let env = Env::new();
    env.seed_all(&b);
    let eng = FakeEngine::with_local(vol.codec(), &b, 3, max - 1);
    let hold = eng.hold().expect("hold");
    let _claimed = claimer(&eng, &env, &vol, &NoPoints, max - 1)
        .claim(&hold, &eng.tip())
        .expect("claims");
}

#[test]
fn claim_epoch_ambiguous_keeps_first_bytes() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, _b, eng) = setup(&vol);
        env.handle.script(
            Select::Kind(OpKind::Put),
            SLOT4,
            Calls::Every,
            Fault::Status(503),
        );
        let hold = eng.hold().expect("hold");
        let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
        let tip = eng.tip();
        let err = c.claim(&hold, &tip).expect_err("ambiguous");
        assert!(
            matches!(err, ClaimError::Ambiguous { .. }),
            "{mode:?} {err:?}"
        );
        assert_eq!(eng.local_tip(), 3, "nothing installed");
        assert!(env.stored(4).is_none());
        // S8 holds by construction: an `EpochClaim` has no `VolumeDir`, so no
        // pin can move before `Claimed::raise_pins`.
        // The store recovers; the same tip retries with the first bytes.
        env.handle.clear();
        let claimed = c.claim(&hold, &tip).expect("retried");
        assert_eq!(claimed.seq(), CommitSeq(4));
        assert_eq!(
            eng.seals.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "never re-sealed"
        );
        assert_eq!(c.rounds(), 2);
        assert_eq!(env.stored(4), eng.local_get(4));
    }
}

#[test]
fn claim_epoch_install_failure_keeps_bytes() {
    // Review S5: ReadOnly from install after the PUT: typed error, no token;
    // the retry meets its own commit, byte-equal.
    let vol = Vol::new(CryptoMode::Integrity, 6);
    let (env, _b, eng) = setup(&vol);
    eng.fail_install
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let hold = eng.hold().expect("hold");
    let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
    let tip = eng.tip();
    let err = c.claim(&hold, &tip).expect_err("read only");
    assert!(
        matches!(&err, ClaimError::Local { source, .. } if source.kind() == ErrorKind::ReadOnly),
        "{err:?}"
    );
    assert!(env.stored(4).is_some(), "the bucket has it");
    assert_eq!(eng.local_tip(), 3);
    eng.fail_install
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let claimed = c.claim(&hold, &tip).expect("retry");
    assert_eq!(claimed.seq(), CommitSeq(4));
    assert_eq!(eng.seals.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn claim_epoch_occupant_not_a_child_or_not_authentic() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, b, eng) = setup(&vol);
        let mut h = b.header(CommitKind::Epoch, 1);
        h.parent_hash = [0xee; 32];
        let forged = vol
            .codec()
            .seal_commit(&Commit::Epoch(EpochCommit {
                common: h,
                claim_nonce: [1; 16],
                authority: None,
            }))
            .expect("seal");
        zombie_put(&env, 4, &forged.bytes);
        let hold = eng.hold().expect("hold");
        let err = claimer(&eng, &env, &vol, &NoPoints, LEASE)
            .claim(&hold, &eng.tip())
            .expect_err("not a child");
        assert!(
            matches!(err, ClaimError::OccupantNotChild { slot } if slot == CommitSeq(4)),
            "{mode:?} {err:?}"
        );

        let (env, _b, eng) = setup(&vol);
        zombie_put(&env, 4, b"junk that is no commit");
        let hold = eng.hold().expect("hold");
        let err = claimer(&eng, &env, &vol, &NoPoints, LEASE)
            .claim(&hold, &eng.tip())
            .expect_err("junk");
        assert!(
            matches!(err, ClaimError::OccupantUnauthenticated { .. }),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn claim_epoch_transient_read_after_412_is_ambiguous() {
    // Review M3: a transient GET after the 412 is not "unauthenticated".
    let vol = Vol::new(CryptoMode::Plain, 6);
    let (env, mut b, eng) = setup(&vol);
    b.epoch(1);
    zombie_put(&env, 4, &b.get(4).bytes);
    env.handle.script(
        Select::Kind(OpKind::Get),
        SLOT4,
        Calls::Every,
        Fault::Status(503),
    );
    let hold = eng.hold().expect("hold");
    let err = claimer(&eng, &env, &vol, &NoPoints, LEASE)
        .claim(&hold, &eng.tip())
        .expect_err("transient");
    assert!(matches!(err, ClaimError::Ambiguous { .. }), "{err:?}");
}

#[test]
fn claim_epoch_forbidden_put_is_a_store_error() {
    let vol = Vol::new(CryptoMode::Plain, 6);
    let (env, _b, eng) = setup(&vol);
    env.handle.script(
        Select::Kind(OpKind::Put),
        SLOT4,
        Calls::Every,
        Fault::Status(403),
    );
    let hold = eng.hold().expect("hold");
    let err = claimer(&eng, &env, &vol, &NoPoints, LEASE)
        .claim(&hold, &eng.tip())
        .expect_err("403");
    assert!(matches!(err, ClaimError::Store { .. }), "{err:?}");
}

#[test]
fn two_seals_of_one_slot_differ_in_every_mode() {
    // M1 (FREEZE signed off 2026-12-07): the claim nonce makes two claimants'
    // bytes differ even where the form 0 seal is deterministic.
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (_env, b, _eng) = setup(&vol);
        let a = FakeEngine::with_local(vol.codec(), &b, 3, LEASE);
        let c = FakeEngine::with_local(vol.codec(), &b, 3, LEASE);
        let kind = lunix_iface::sync::ControlKind::Epoch {
            slot: CommitSeq(4),
            epoch: Epoch(LEASE),
            authority: None,
        };
        let ha = a.hold().expect("hold");
        let hc = c.hold().expect("hold");
        let sa = a.seal(&ha, kind.clone()).expect("seal");
        let sc = c.seal(&hc, kind).expect("seal");
        assert_ne!(sa.bytes(), sc.bytes(), "{mode:?}");
    }
}

/// Review M1: two claimants that computed one epoch (a lost lease object) with
/// the same reconciled tip and one millisecond. Their EPOCH bodies carry
/// different claim nonces, so the second one meets a same-epoch occupant with
/// other bytes: `Fenced`, nothing installed, no token.
#[test]
fn claim_epoch_same_epoch_rival_identical_bytes() {
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, b, a) = setup(&vol);
        let rival = FakeEngine::with_local(vol.codec(), &b, 3, LEASE);
        a.set_now(1_000_000);
        rival.set_now(1_000_000);
        let ha = a.hold().expect("hold");
        let hr = rival.hold().expect("hold");
        let _first = claimer(&a, &env, &vol, &NoPoints, LEASE)
            .claim(&ha, &a.tip())
            .expect("first");
        let err = claimer(&rival, &env, &vol, &NoPoints, LEASE)
            .claim(&hr, &rival.tip())
            .expect_err("the second claimant of the same epoch");
        assert!(
            matches!(err, ClaimError::Fenced { observed_epoch } if observed_epoch == Epoch(LEASE)),
            "{mode:?} {err:?}"
        );
        assert_eq!(rival.local_tip(), 3, "{mode:?}: nothing installed");
    }
}

#[test]
fn claim_epoch_is_single_use() {
    // Review (Opus M2): after a success a second `claim` must not write a
    // second EPOCH of the same epoch (a retry wrapper after a failed
    // `raise_pins` would otherwise do exactly that).
    for mode in MODES {
        let vol = Vol::new(mode, 6);
        let (env, _b, eng) = setup(&vol);
        let hold = eng.hold().expect("hold");
        let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
        let claimed = c.claim(&hold, &eng.tip()).expect("claimed");
        let (puts, seals, rounds) = (
            env.handle.calls(OpKind::Put, ""),
            eng.seals.load(std::sync::atomic::Ordering::SeqCst),
            c.rounds(),
        );
        let err = c.claim(&hold, &eng.tip()).expect_err("single use");
        assert!(
            matches!(err, ClaimError::AlreadyClaimed { seq } if seq == claimed.seq()),
            "{mode:?} {err:?}"
        );
        assert_eq!(env.handle.calls(OpKind::Put, ""), puts, "no request left");
        assert_eq!(eng.seals.load(std::sync::atomic::Ordering::SeqCst), seals);
        assert_eq!(c.rounds(), rounds);
        assert_eq!(eng.local_tip(), 4, "no second EPOCH");
    }
}

#[test]
fn claim_epoch_ambiguous_then_zombie_full_then_reconcile() {
    // Review (Fable S1): an Ambiguous PUT that did not land, a zombie FULL that
    // takes the slot, the retry meets it (NeedsReconcile), the caller reconciles
    // and claims at the next slot: a legal sequence, no debug assert.
    let vol = Vol::new(CryptoMode::Integrity, 6);
    let (env, mut b, eng) = setup(&vol);
    env.handle.script(
        Select::Kind(OpKind::Put),
        SLOT4,
        Calls::Every,
        Fault::Timeout,
    );
    let hold = eng.hold().expect("hold");
    let mut c = claimer(&eng, &env, &vol, &NoPoints, LEASE);
    let tip = eng.tip();
    let err = c.claim(&hold, &tip).expect_err("ambiguous");
    assert!(matches!(err, ClaimError::Ambiguous { .. }), "{err:?}");
    env.handle.clear();
    b.full(1, 0);
    zombie_put(&env, 4, &b.get(4).bytes);
    let err = c.claim(&hold, &tip).expect_err("a FULL took the slot");
    assert!(matches!(err, ClaimError::NeedsReconcile { .. }), "{err:?}");
    eng.push_local(4, &b.get(4).bytes);
    let claimed = c.claim(&hold, &eng.tip()).expect("claims at the next slot");
    assert_eq!(claimed.seq(), CommitSeq(5));
}
