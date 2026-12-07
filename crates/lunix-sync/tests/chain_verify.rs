//! Verification of the chain from the tip down to `chain_floor` (M5), in the
//! three crypto modes.

mod chain_common;

use chain_common::*;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::chain::{discover_and_verify, refresh, verify_tip, ChainError};

fn verify(env: &Env, vol: &Vol) -> Result<lunix_sync::chain::Verified, ChainError> {
    discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH).map(|(_, v)| v)
}

#[test]
fn verify_good_chain_returns_the_window_bytes() {
    for mode in MODES {
        let vol = Vol::new(mode, 4);
        let mut b = Builder::new(vol.codec());
        b.fulls(2, 0);
        b.epoch(1);
        b.full(1, 1);
        b.epoch(2);
        let env = Env::new();
        env.seed_all(&b);
        let v = verify(&env, &vol).expect("verifies");
        assert_eq!(v.tip.seq, CommitSeq(5));
        assert_eq!(v.tip.hash, b.get(5).hash);
        assert_eq!((v.newest_full, v.chain_floor), (CommitSeq(4), CommitSeq(1)));
        assert_eq!(v.tip_epoch().0, 2);
        let got: Vec<u64> = v.window.keys().map(|s| s.0).collect();
        assert_eq!(got, vec![1, 2, 3, 4, 5], "{mode:?}");
        for (seq, bytes) in &v.window {
            assert_eq!(bytes, &b.get(seq.0).bytes);
        }
    }
}

#[test]
fn verify_broken_parent_hash() {
    for mode in MODES {
        let vol = Vol::new(mode, 4);
        let mut b = Builder::new(vol.codec());
        b.fulls(5, 0);
        // A well-sealed commit 3 whose parent_hash is not commit 2's hash.
        let lunix_format::commit::Commit::Full(mut f) = b.get(3).commit.clone() else {
            panic!("a FULL")
        };
        f.common.parent_hash = [0xaa; 32];
        let sealed = vol
            .codec()
            .seal_commit(&lunix_format::commit::Commit::Full(f))
            .expect("seal");
        let env = Env::new();
        env.seed(&b, 0, 2);
        env.put(3, &sealed.bytes);
        env.seed(&b, 4, 5);
        let err = verify(&env, &vol).expect_err("broken");
        // Commit 4 names the real commit 3: the substitute does not match it.
        assert!(
            matches!(err, ChainError::ChainBroken { seq, .. } if seq == CommitSeq(3)),
            "{mode:?} {err:?}"
        );
        // The forged one links to nothing below either.
        let env = Env::new();
        env.seed(&b, 0, 2);
        env.put(3, &sealed.bytes);
        let err = verify_tip(&env.fresh_store(), vol.codec(), &VOLUME_HASH, CommitSeq(3))
            .expect_err("broken");
        assert!(
            matches!(err, ChainError::ChainBroken { .. }),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn verify_decreasing_epoch() {
    for mode in MODES {
        let vol = Vol::new(mode, 4);
        let mut b = Builder::new(vol.codec());
        b.fulls(2, 0);
        b.full(2, 0);
        b.full(1, 0); // well sealed, correct parent_hash, epoch goes down
        let env = Env::new();
        env.seed_all(&b);
        let err = verify(&env, &vol).expect_err("epoch decreased");
        assert!(
            matches!(err, ChainError::ChainBroken { seq, .. } if seq == CommitSeq(3)),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn verify_forged_mac_integrity() {
    let vol = Vol::new(CryptoMode::Integrity, 4);
    let mut b = Builder::new(vol.codec());
    b.fulls(4, 0);
    for pos in [0usize, 20, b.get(2).bytes.len() - 1] {
        let mut bad = b.get(2).bytes.clone();
        bad[pos] ^= 0x01;
        let env = Env::new();
        env.seed(&b, 0, 1);
        env.put(2, &bad);
        env.seed(&b, 3, 4);
        let err = verify(&env, &vol).expect_err("forged");
        assert!(
            matches!(err, ChainError::Unauthenticated { seq, .. } if seq == CommitSeq(2)),
            "pos {pos}: {err:?}"
        );
    }
    // A different volume's key cannot MAC for this one.
    let other = Vol::new(CryptoMode::Integrity, 9);
    let mut o = Builder::new(other.codec());
    o.fulls(4, 0);
    let env = Env::new();
    env.seed_all(&o);
    let err = verify(&env, &vol).expect_err("foreign key");
    assert!(matches!(err, ChainError::Unauthenticated { .. }), "{err:?}");
}

#[test]
fn verify_encrypted_flip_and_tail_are_unauthenticated() {
    let vol = Vol::new(CryptoMode::Encrypted, 4);
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 0);
    for pos in [0usize, 13, 40, b.get(3).bytes.len() - 1] {
        let mut bad = b.get(3).bytes.clone();
        bad[pos] ^= 0x80;
        let env = Env::new();
        env.seed(&b, 0, 2);
        env.put(3, &bad);
        let err = verify(&env, &vol).expect_err("flip");
        assert!(
            matches!(err, ChainError::Unauthenticated { seq, .. } if seq == CommitSeq(3)),
            "pos {pos}: {err:?}"
        );
    }
}

#[test]
fn verify_plain_checksum_only_detects_corruption() {
    let vol = Vol::new(CryptoMode::Plain, 4);
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 0);
    // Corruption is detected.
    let mut bad = b.get(3).bytes.clone();
    bad[30] ^= 0x01;
    let env = Env::new();
    env.seed(&b, 0, 2);
    env.put(3, &bad);
    let err = verify(&env, &vol).expect_err("corrupt");
    assert!(matches!(err, ChainError::Unauthenticated { .. }), "{err:?}");
    // But the checksum is keyless: anyone can seal a different tip (here a
    // salted FULL with the same parent) and the chain verifies. Plain gives no
    // authenticity, only corruption detection, and the tip is the only commit
    // whose bytes no child pins.
    let mut alt = Builder::new(vol.codec());
    alt.fulls(2, 0);
    alt.full_salted(0, 0, 7);
    let env = Env::new();
    env.seed(&b, 0, 2);
    env.put(3, &alt.get(3).bytes);
    let v = verify(&env, &vol).expect("a resealed tip verifies in plain mode");
    assert_ne!(v.tip.hash, b.get(3).hash);
    assert_eq!(v.tip.hash, alt.get(3).hash);
    // Below the tip the child's parent_hash pins the bytes.
    let env = Env::new();
    env.seed(&b, 0, 1);
    env.put(2, &alt.get(2).bytes); // same commit: identical bytes, fine
    env.put(3, &b.get(3).bytes);
    verify(&env, &vol).expect("identical bytes verify");
    let mut alt2 = Builder::new(vol.codec());
    alt2.full(0, 0);
    alt2.full_salted(0, 0, 9);
    alt2.full(0, 0);
    let env = Env::new();
    env.seed(&b, 0, 1);
    env.put(2, &alt2.get(2).bytes);
    env.put(3, &b.get(3).bytes);
    let err = verify(&env, &vol).expect_err("a swapped link is pinned by the child");
    assert!(matches!(err, ChainError::ChainBroken { .. }), "{err:?}");
}

#[test]
fn verify_spliced_chains() {
    for mode in MODES {
        let vol = Vol::new(mode, 4);
        // Two valid chains over one genesis, diverging at 2.
        let mut a = Builder::new(vol.codec());
        a.fulls(1, 0);
        a.full_salted(0, 0, 0);
        a.fulls(3, 0);
        let mut bb = Builder::new(vol.codec());
        bb.fulls(1, 0);
        bb.full_salted(0, 0, 5);
        bb.fulls(3, 0);
        assert_ne!(a.get(3).bytes, bb.get(3).bytes);
        // Each chain verifies alone.
        for chain in [&a, &bb] {
            let env = Env::new();
            env.seed_all(chain);
            verify(&env, &vol).expect("a whole chain verifies");
        }
        // A commit of one chain at a slot of the other is caught by parent_hash.
        let env = Env::new();
        env.seed(&a, 0, 2);
        env.put(3, &bb.get(3).bytes);
        env.seed(&a, 4, 4);
        let err = verify(&env, &vol).expect_err("spliced");
        assert!(
            matches!(err, ChainError::ChainBroken { seq, .. } if seq == CommitSeq(3)),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn verify_transfer_and_delta_refused() {
    for mode in MODES {
        let vol = Vol::new(mode, 4);
        let mut b = Builder::new(vol.codec());
        b.fulls(1, 0);
        b.transfer(0, "other");
        b.epoch(1);
        let env = Env::new();
        env.seed_all(&b);
        let err = verify(&env, &vol).expect_err("transfer");
        assert!(
            matches!(&err, ChainError::AuthorityMoved { seq, to } if *seq == CommitSeq(2) && to == "other"),
            "{mode:?} {err:?}"
        );
        let mut b = Builder::new(vol.codec());
        b.fulls(1, 0);
        b.delta(0);
        b.epoch(1);
        let env = Env::new();
        env.seed_all(&b);
        let err = verify(&env, &vol).expect_err("delta");
        assert!(
            matches!(err, ChainError::Unsupported { seq, .. } if seq == CommitSeq(2)),
            "{mode:?} {err:?}"
        );
        // Below the FULL but inside the window: refused too.
        let mut b = Builder::new(vol.codec());
        b.fulls(1, 0);
        b.transfer(0, "x");
        b.full(0, 0);
        let env = Env::new();
        env.seed_all(&b);
        let err = verify(&env, &vol).expect_err("transfer in the window");
        assert!(
            matches!(err, ChainError::AuthorityMoved { .. }),
            "{mode:?} {err:?}"
        );
        // Below chain_floor it is never read.
        let mut b = Builder::new(vol.codec());
        b.fulls(1, 0);
        b.transfer(0, "x");
        b.full(0, 3);
        let env = Env::new();
        env.seed(&b, 3, 3);
        verify(&env, &vol).expect("not read below the floor");
    }
}

#[test]
fn verify_tip_vanished_is_rediscovered_once() {
    let vol = Vol::new(CryptoMode::Plain, 4);
    let mut b = Builder::new(vol.codec());
    b.fulls(4, 0);
    let env = Env::new();
    env.seed_all(&b);
    let err = verify_tip(&env.fresh_store(), vol.codec(), &VOLUME_HASH, CommitSeq(9))
        .expect_err("absent");
    assert!(
        matches!(err, ChainError::TipVanished { seq } if seq == CommitSeq(9)),
        "{err:?}"
    );
    // The first GET of the tip answers 404 once (a lagging replica); the second try works.
    env.handle.script(
        Select::Kind(OpKind::Get),
        "commits/0000000000000004",
        Calls::Nth(1),
        Fault::Status(404),
    );
    let (t, v) = discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH).expect("again");
    assert_eq!((t.seq, v.tip.seq), (CommitSeq(4), CommitSeq(4)));
}

#[test]
fn verify_refused_get_is_store_not_evidence() {
    // Review M3: a 403 is a reader failure, never a broken chain or a fork.
    let vol = Vol::new(CryptoMode::Integrity, 4);
    let mut b = Builder::new(vol.codec());
    b.fulls(5, 0);
    let env = Env::new();
    env.seed_all(&b);
    env.handle.script(
        Select::Kind(OpKind::Get),
        "commits/0000000000000002",
        Calls::Every,
        Fault::Status(403),
    );
    let err = verify(&env, &vol).expect_err("403");
    assert!(matches!(err, ChainError::Store { .. }), "{err:?}");
}

#[test]
fn refresh_follows_a_grown_chain_and_refuses_a_replaced_tip() {
    for mode in MODES {
        let vol = Vol::new(mode, 4);
        let mut b = Builder::new(vol.codec());
        b.fulls(3, 0);
        let env = Env::new();
        env.seed_all(&b);
        let store = env.fresh_store();
        let (_, old) = discover_and_verify(&store, vol.codec(), &VOLUME_HASH).expect("verifies");
        // Nothing new: the same chain.
        assert_eq!(
            refresh(&store, vol.codec(), &VOLUME_HASH, &old).expect("same"),
            old
        );
        // A zombie FULL lands above: the new tip, the old one still in the window.
        b.full(0, 0);
        env.put(4, &b.get(4).bytes);
        let grown = refresh(&store, vol.codec(), &VOLUME_HASH, &old).expect("grown");
        assert_eq!(grown.tip.seq, CommitSeq(4), "{mode:?}");
        assert!(grown.window.contains_key(&old.tip.seq));
    }
}

#[test]
fn refresh_refuses_a_chain_that_no_longer_passes_through_the_old_tip() {
    let vol = Vol::new(CryptoMode::Plain, 4);
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 0);
    let env = Env::new();
    env.seed_all(&b);
    let store = env.fresh_store();
    let (_, old) = discover_and_verify(&store, vol.codec(), &VOLUME_HASH).expect("verifies");
    // Another history from commit 3 on: its commit 4 names another commit 3.
    let mut other = Builder::new(vol.codec());
    other.fulls(2, 0);
    other.full_salted(0, 0, 9);
    other.full(0, 0);
    env.put(4, &other.get(4).bytes);
    let err = refresh(&store, vol.codec(), &VOLUME_HASH, &old).expect_err("replaced");
    assert!(matches!(err, ChainError::ChainBroken { .. }), "{err:?}");
}

#[test]
fn refresh_with_the_old_tip_below_the_new_chain_floor_leaves_r4_to_the_caller() {
    let vol = Vol::new(CryptoMode::Integrity, 4);
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 0);
    let env = Env::new();
    env.seed_all(&b);
    let store = env.fresh_store();
    let (_, old) = discover_and_verify(&store, vol.codec(), &VOLUME_HASH).expect("verifies");
    // Retention moved on: a FULL at 4 whose chain_floor is 4.
    b.full(0, 4);
    env.put(4, &b.get(4).bytes);
    let v = refresh(&store, vol.codec(), &VOLUME_HASH, &old).expect("verifies");
    assert_eq!((v.tip.seq, v.chain_floor), (CommitSeq(4), CommitSeq(4)));
    assert!(
        !v.window.contains_key(&old.tip.seq),
        "nothing to compare here"
    );
}
