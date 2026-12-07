//! R4 against the local floor, `pins.max_epoch`, and raising both (M5).

mod chain_common;

use chain_common::*;
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::store::VolumeDir;
use lunix_s3fault::{Calls, Fault as S3Fault, OpKind, Select};
use lunix_sync::chain::{
    attach_checks, check_epoch_pin, check_floor, discover_and_verify, raise_pins, ChainError,
    FloorOutcome, RemoteCommitStore, Verified,
};
use lunix_testkit::faults::Fault as MemFault;
use lunix_testkit::MemStore;

fn floor(seq: u64, hash: [u8; 32]) -> RollbackFloor {
    RollbackFloor {
        max_commit_seq: CommitSeq(seq),
        tip_hash: hash,
    }
}

fn verified(env: &Env, vol: &Vol) -> (RemoteCommitStore, Verified) {
    let store = env.fresh_store();
    let (_, v) = discover_and_verify(&store, vol.codec(), &VOLUME_HASH).expect("verifies");
    (store, v)
}

fn r4(
    store: &RemoteCommitStore,
    vol: &Vol,
    v: &Verified,
    f: Option<&RollbackFloor>,
    pin: u64,
) -> Result<FloorOutcome, ChainError> {
    check_floor(store, vol.codec(), &VOLUME_HASH, v, f, pin)
}

/// 0..=7 FULLs at epoch 1, floors 0.
fn simple(vol: &Vol) -> Builder<'_> {
    let mut b = Builder::new(vol.codec());
    b.fulls(7, 1);
    b
}

#[test]
fn r4_no_floor_is_first_attach() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = simple(&vol);
        let env = Env::new();
        env.seed_all(&b);
        let (store, v) = verified(&env, &vol);
        assert_eq!(
            r4(&store, &vol, &v, None, 0).expect("ok"),
            FloorOutcome::NoFloor
        );
        let c = attach_checks(&store, vol.codec(), &VOLUME_HASH, &v, None, 0).expect("checks");
        assert_eq!(*c.raise.floor(), floor(7, b.get(7).hash));
        assert_eq!(c.raise.max_epoch(), 1);
    }
}

#[test]
fn r4_rollback() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = simple(&vol);
        let env = Env::new();
        env.seed(&b, 0, 5);
        let (store, v) = verified(&env, &vol);
        let err = r4(&store, &vol, &v, Some(&floor(7, [1; 32])), 0).expect_err("rollback");
        assert!(
            matches!(err, ChainError::Rollback { floor, tip } if floor == CommitSeq(7) && tip == CommitSeq(5)),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn r4_fork_at_height() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = simple(&vol);
        let env = Env::new();
        env.seed_all(&b);
        let (store, v) = verified(&env, &vol);
        let err = r4(&store, &vol, &v, Some(&floor(7, [9; 32])), 0).expect_err("fork");
        assert!(
            matches!(err, ChainError::Fork { height } if height == CommitSeq(7)),
            "{err:?}"
        );
        assert_eq!(
            r4(&store, &vol, &v, Some(&floor(7, b.get(7).hash)), 0).expect("same commit"),
            FloorOutcome::Passed
        );
    }
}

#[test]
fn r4_fork_above_floor_walk() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = simple(&vol);
        let env = Env::new();
        env.seed_all(&b);
        let (store, v) = verified(&env, &vol);
        assert_eq!(
            r4(&store, &vol, &v, Some(&floor(3, b.get(3).hash)), 0).expect("descends"),
            FloorOutcome::Passed
        );
        // Another history at height 3.
        let mut other = Builder::new(vol.codec());
        other.fulls(2, 1);
        other.full_salted(1, 0, 3);
        let err = r4(&store, &vol, &v, Some(&floor(3, other.get(3).hash)), 0).expect_err("fork");
        assert!(
            matches!(err, ChainError::Fork { height } if height == CommitSeq(3)),
            "{mode:?} {err:?}"
        );
    }
}

/// 0..=10: a FULL at 8 with `chain_floor` 6; commits below 6 as seeded by the caller.
fn windowed(vol: &Vol, floor_epoch: u64) -> Builder<'_> {
    let mut b = Builder::new(vol.codec());
    b.fulls(5, 1); // 1..=5, epoch 1
    b.full(floor_epoch, 6); // 6: the chain_floor commit
    b.epoch(floor_epoch); // 7
    b.full(floor_epoch, 6); // 8
    b.epoch(floor_epoch); // 9
    b.epoch(floor_epoch); // 10
    b
}

#[test]
fn r4_walks_below_chain_floor_through_the_bucket() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = windowed(&vol, 1);
        let env = Env::new();
        env.seed_all(&b);
        let (store, v) = verified(&env, &vol);
        assert_eq!(v.chain_floor, CommitSeq(6));
        assert_eq!(
            r4(&store, &vol, &v, Some(&floor(2, b.get(2).hash)), 9).expect("walked"),
            FloorOutcome::Passed
        );
        let err = r4(&store, &vol, &v, Some(&floor(2, [7; 32])), 9).expect_err("fork");
        assert!(matches!(err, ChainError::Fork { .. }), "{err:?}");
        // A link below chain_floor that is present but does not link: Fork.
        let mut forged = Builder::new(vol.codec());
        forged.fulls(3, 1);
        forged.full_salted(1, 0, 4); // another commit 4
        let env2 = Env::new();
        env2.seed(&b, 0, 3);
        env2.put(4, &forged.get(4).bytes);
        env2.seed(&b, 5, 10);
        let (store2, v2) = verified(&env2, &vol);
        let err = r4(&store2, &vol, &v2, Some(&floor(2, b.get(2).hash)), 9).expect_err("fork");
        assert!(matches!(err, ChainError::Fork { .. }), "{mode:?} {err:?}");
    }
}

#[test]
fn r4_forkunverifiable_when_link_deleted() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = windowed(&vol, 1);
        let env = Env::new();
        // Commits 3..=5 were deleted by another tenure's GC.
        env.seed(&b, 0, 2);
        env.seed(&b, 6, 10);
        let (store, v) = verified(&env, &vol);
        // The commit at chain_floor has epoch 1, not above the pin: unverifiable.
        let err =
            r4(&store, &vol, &v, Some(&floor(2, b.get(2).hash)), 1).expect_err("unverifiable");
        assert!(
            matches!(err, ChainError::ForkUnverifiable { floor, tip } if floor == CommitSeq(2) && tip == CommitSeq(10)),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn r4_floor_below_chain_floor_epoch_condition() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        // The commit at chain_floor carries epoch 3.
        let b = windowed(&vol, 3);
        let env = Env::new();
        env.seed(&b, 0, 2);
        env.seed(&b, 6, 10);
        let (store, v) = verified(&env, &vol);
        let f = floor(2, b.get(2).hash);
        let dir = MemStore::new();

        // Epoch above the pin: the notice, attach goes on, both raised together.
        let c = attach_checks(&store, vol.codec(), &VOLUME_HASH, &v, Some(&f), 2).expect("notice");
        assert_eq!(
            c.outcome,
            FloorOutcome::FloorBelowRetained {
                floor: CommitSeq(2),
                chain_floor: CommitSeq(6)
            }
        );
        assert_eq!(*c.raise.floor(), floor(10, b.get(10).hash));
        assert_eq!(c.raise.max_epoch(), 3);
        dir.raise_rollback_floor(&f).expect("old floor");
        raise_pins(&dir, &c.raise).expect("raise");
        assert_eq!(dir.rollback_floor().expect("floor"), Some(*c.raise.floor()));
        assert_eq!(dir.local_pins().expect("pins").expect("some").max_epoch, 3);

        // Epoch not above the pin: ForkUnverifiable, nothing to raise.
        let dir2 = MemStore::new();
        dir2.raise_rollback_floor(&f).expect("old floor");
        let err = attach_checks(&store, vol.codec(), &VOLUME_HASH, &v, Some(&f), 3)
            .expect_err("not above the pin");
        assert!(
            matches!(err, ChainError::ForkUnverifiable { .. }),
            "{mode:?} {err:?}"
        );
        assert_eq!(
            dir2.rollback_floor().expect("floor"),
            Some(f),
            "nothing raised"
        );
    }
}

#[test]
fn r4_floor_slot_that_survives_with_another_hash_is_fork() {
    // Review S3: the walk is incomplete (commit 4 gone) and the epoch condition
    // holds, but the commit at the floor's own height still exists and is not
    // the recorded one.
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = windowed(&vol, 3);
        let env = Env::new();
        env.seed(&b, 0, 3);
        env.seed(&b, 6, 10);
        let (store, v) = verified(&env, &vol);
        let err = r4(&store, &vol, &v, Some(&floor(3, [0x66; 32])), 0).expect_err("fork");
        assert!(
            matches!(err, ChainError::Fork { height } if height == CommitSeq(3)),
            "{mode:?} {err:?}"
        );
        let ok = r4(&store, &vol, &v, Some(&floor(3, b.get(3).hash)), 0).expect("notice");
        assert!(
            matches!(ok, FloorOutcome::FloorBelowRetained { .. }),
            "{ok:?}"
        );
    }
}

#[test]
fn r4_refused_get_is_store_not_fork() {
    // Review M3: credentials rotate mid-attach; the link below chain_floor
    // answers 403. That says nothing about the history.
    let vol = Vol::new(CryptoMode::Integrity, 5);
    let b = windowed(&vol, 1);
    let env = Env::new();
    env.seed_all(&b);
    let (store, v) = verified(&env, &vol);
    env.handle.script(
        Select::Kind(OpKind::Get),
        "commits/0000000000000004",
        Calls::Every,
        S3Fault::Status(403),
    );
    let err = r4(&store, &vol, &v, Some(&floor(2, b.get(2).hash)), 0).expect_err("403");
    assert!(matches!(err, ChainError::Store { .. }), "{err:?}");
}

#[test]
fn pins_max_epoch_above_chain() {
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = simple(&vol); // epoch 1
        let env = Env::new();
        env.seed_all(&b);
        let (store, v) = verified(&env, &vol);
        assert!(check_epoch_pin(&v, 1).is_ok());
        let err = check_epoch_pin(&v, 2).expect_err("below the pin");
        assert!(
            matches!(err, ChainError::EpochBelowPin { pin: 2, .. }),
            "{err:?}"
        );
        let err = attach_checks(&store, vol.codec(), &VOLUME_HASH, &v, None, 5).expect_err("pin");
        assert!(
            matches!(err, ChainError::EpochBelowPin { pin: 5, .. }),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn pins_crash_between_floor_and_epoch() {
    // Review S2: one durable write; a crash leaves both raised or neither.
    let f1 = floor(4, [1; 32]);
    // The only way to a `PinRaise` is a verified chain: tip 9 at epoch 6.
    let vol = Vol::new(CryptoMode::Plain, 5);
    let mut chain = Builder::new(vol.codec());
    chain.fulls(9, 6);
    let env = Env::new();
    env.seed_all(&chain);
    let (_store, v) = verified(&env, &vol);
    let f2 = floor(9, chain.get(9).hash);
    let raise = lunix_sync::chain::PinRaise::for_chain(&v);
    assert_eq!((*raise.floor(), raise.max_epoch()), (f2, 6));
    for point in ["pins.floor_epoch.before", "pins.floor_epoch.after"] {
        let dir = MemStore::new();
        dir.raise_floor_and_epoch(&f1, 2).expect("first");
        dir.faults().arm(point, 1, MemFault::Crash);
        assert!(raise_pins(&dir, &raise).is_err(), "{point}");
        let image = dir.crash(1);
        let after = MemStore::from_image(&image);
        let fl = after.rollback_floor().expect("floor").expect("some");
        let ep = after.local_pins().expect("pins").expect("some").max_epoch;
        match (fl == f2, ep == 6) {
            (true, true) | (false, false) => {}
            other => panic!("{point}: floor and max_epoch disagree: {other:?}"),
        }
        assert_eq!(fl == f2, point.ends_with("after"), "{point}");
        // The retry after the restart converges.
        raise_pins(&after, &raise).expect("retry");
        assert_eq!(after.rollback_floor().expect("floor"), Some(f2));
        assert_eq!(
            after.local_pins().expect("pins").expect("some").max_epoch,
            6
        );
    }
}

#[test]
fn r4_oversize_get_below_chain_floor_is_store_not_fork() {
    // Review (Fable M1): the remote reader's `Corrupt` for an object over the
    // GET cap describes the response, not authenticated bytes.
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = windowed(&vol, 1);
        let env = Env::new();
        env.seed(&b, 0, 3);
        env.put(4, &vec![7u8; (4 << 20) + 1000]);
        env.seed(&b, 5, 10);
        let (store, v) = verified(&env, &vol);
        let err = r4(&store, &vol, &v, Some(&floor(2, b.get(2).hash)), 9).expect_err("oversize");
        assert!(matches!(err, ChainError::Store { .. }), "{mode:?} {err:?}");
    }
}

#[test]
fn r4_floor_slot_that_is_present_and_not_authentic_is_fork() {
    // Review (Opus S5): the same evidence as on the walk gives the same verdict.
    for mode in MODES {
        let vol = Vol::new(mode, 5);
        let b = windowed(&vol, 3);
        let env = Env::new();
        env.seed(&b, 0, 2);
        env.put(3, b"junk that is no commit");
        env.seed(&b, 6, 10);
        let (store, v) = verified(&env, &vol);
        let err = r4(&store, &vol, &v, Some(&floor(3, [1; 32])), 0).expect_err("fork");
        assert!(
            matches!(err, ChainError::Fork { height } if height == CommitSeq(3)),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn a_damaged_read_is_not_cached() {
    // Review (Opus S1): one damaged GET must not poison later reads of the slot.
    let vol = Vol::new(CryptoMode::Integrity, 5);
    let b = simple(&vol);
    let env = Env::new();
    env.seed_all(&b);
    env.handle.script(
        Select::Kind(OpKind::Get),
        "commits/0000000000000003",
        Calls::Nth(1),
        S3Fault::Corrupt {
            offset: 30,
            mask: 1,
        },
    );
    let store = env.fresh_store();
    let first = discover_and_verify(&store, vol.codec(), &VOLUME_HASH);
    assert!(
        matches!(first, Err(ChainError::Unauthenticated { .. })),
        "{first:?}"
    );
    let second = discover_and_verify(&store, vol.codec(), &VOLUME_HASH);
    assert!(second.is_ok(), "{second:?}");
}
