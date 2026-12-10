//! Tip discovery (M5): the hint, LIST, the forward HEAD probe, and contiguity
//! only inside the window.

mod chain_common;

use chain_common::*;
use lunix_format::CommitSeq;
use lunix_s3fault::{Bucket, Calls, Fault, OpKind, Select};
use lunix_sync::chain::{
    discover_and_verify, find_tip, ChainError, HintUse, RemoteCommitStore, PROBE_MAX,
};

fn stale_list(env: &Env, ops: usize) {
    env.handle.script(
        Select::Kind(OpKind::List),
        "",
        Calls::Every,
        Fault::StaleList { ops },
    );
}

#[test]
fn find_tip_head_absent() {
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(5, 0);
    let env = Env::new();
    env.seed_all(&b);
    let t = find_tip(&env.store).expect("tip");
    assert_eq!(t.seq, CommitSeq(5));
    assert_eq!(t.hint, HintUse::None);
    assert_eq!(t.probes, 1, "one HEAD, the 404 above the listed tip");
}

#[test]
fn find_tip_head_stale_low() {
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(7, 0);
    let env = Env::new();
    env.seed_all(&b);
    env.write_head(b"0000000000000002\n");
    let t = find_tip(&env.store).expect("tip");
    assert_eq!((t.seq, t.hint), (CommitSeq(7), HintUse::Used));
}

#[test]
fn find_tip_head_above_real_tip() {
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(5, 0);
    let env = Env::new();
    env.seed_all(&b);
    env.write_head(b"0000000000000014\n");
    let t = find_tip(&env.store).expect("tip");
    assert_eq!((t.seq, t.hint), (CommitSeq(5), HintUse::Above));
    // An unparsable body is no hint.
    env.write_head(b"not a number");
    let t = find_tip(&env.fresh_store()).expect("tip");
    assert_eq!((t.seq, t.hint), (CommitSeq(5), HintUse::None));
}

#[test]
fn find_tip_stale_list_probe_forward() {
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(6, 0);
    let env = Env::new();
    env.seed(&b, 0, 3);
    env.seed(&b, 4, 6);
    // The listing shows the bucket as it was before commits 4 to 6 landed.
    stale_list(&env, 3);
    let t = find_tip(&env.store).expect("tip");
    assert_eq!(t.seq, CommitSeq(6), "the probe finds the true tip");
    assert_eq!(t.probes, 4);
}

#[test]
fn find_tip_stale_list_empty_hint_valid() {
    // Review M4: a lagging LIST that returns nothing from the hint must not
    // discard a hint whose slot exists.
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(10, 0);
    let env = Env::new();
    env.seed_all(&b);
    env.write_head(b"000000000000000a\n");
    stale_list(&env, 4000);
    let t = find_tip(&env.store).expect("tip");
    assert_eq!((t.seq, t.hint), (CommitSeq(10), HintUse::Used));
}

#[test]
fn find_tip_stale_list_leftover_run_below_floor() {
    // A window 6..=10 (commit 6 is a FULL with chain_floor 6), a leftover run
    // 0..=3 of an interrupted batch delete, and a LIST that lags to the run.
    // With the hint the true tip is found; the chain verifies at the tip.
    let vol = Vol::new(lunix_format::CryptoMode::Integrity, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(5, 0); // 1..=5
    for _ in 6..=10 {
        b.full(0, 6); // 6..=10, floor 6
    }
    let env = Env::new();
    env.seed(&b, 0, 3);
    env.seed(&b, 6, 10);
    env.write_head(b"000000000000000a\n");
    stale_list(&env, 6);
    let (t, v) = discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH).expect("verifies");
    assert_eq!(t.seq, CommitSeq(10));
    assert_eq!(t.hint, HintUse::Used);
    assert_eq!(v.chain_floor, CommitSeq(6));
}

#[test]
fn find_tip_gap_is_chain_gap() {
    for mode in MODES {
        let vol = Vol::new(mode, 2);
        let mut b = Builder::new(vol.codec());
        b.fulls(3, 0); // 1..=3
        b.full(0, 2); // 4, floor 2
        b.epoch(1); // 5
        b.epoch(1); // 6
        b.epoch(1); // 7
                    // A missing commit between the tip and the newest FULL.
        let env = Env::new();
        env.seed(&b, 0, 5);
        env.seed(&b, 7, 7);
        let err = discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH).expect_err("gap");
        assert!(
            matches!(err, ChainError::ChainGap { seq } if seq == CommitSeq(6)),
            "{mode:?} {err:?}"
        );
        // A missing commit between the FULL and its chain_floor.
        let env = Env::new();
        env.seed(&b, 0, 2);
        env.seed(&b, 4, 7);
        let err = discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH).expect_err("gap");
        assert!(
            matches!(err, ChainError::ChainGap { seq } if seq == CommitSeq(3)),
            "{mode:?} {err:?}"
        );
    }
}

#[test]
fn find_tip_holes_below_chain_floor_ok() {
    for mode in MODES {
        let vol = Vol::new(mode, 2);
        let mut b = Builder::new(vol.codec());
        b.fulls(5, 0); // 1..=5
        b.full(0, 6); // 6, floor 6: its parent may be absent
        b.epoch(1);
        b.epoch(1);
        let env = Env::new();
        env.seed(&b, 0, 0);
        env.seed(&b, 3, 3);
        env.seed(&b, 6, 8);
        let (t, v) = discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH).expect("verifies");
        assert_eq!(
            (t.seq, v.chain_floor, v.newest_full),
            (CommitSeq(8), CommitSeq(6), CommitSeq(6))
        );
        let seqs: Vec<u64> = v.window.keys().map(|s| s.0).collect();
        assert_eq!(seqs, vec![6, 7, 8], "{mode:?}");
    }
}

#[test]
fn find_tip_kept_config_below_floor_ok() {
    let vol = Vol::new(lunix_format::CryptoMode::Encrypted, 3);
    let mut b = Builder::new(vol.codec());
    b.fulls(2, 0);
    b.config(1); // 3, the newest CONFIG kept by G13
    b.fulls(2, 1); // 4, 5
    b.full(1, 6); // 6, floor 6
    let env = Env::new();
    env.seed(&b, 3, 3);
    env.seed(&b, 6, 6);
    let (t, v) = discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH).expect("verifies");
    assert_eq!((t.seq, v.chain_floor), (CommitSeq(6), CommitSeq(6)));
    assert_eq!(v.window.len(), 1);
}

#[test]
fn find_tip_isolated_epoch_leftover_is_not_a_tip() {
    // M14 keeps every EPOCH commit for good, so a bucket can hold one far
    // below the window (here slot 3, floor 6) with nothing around it. It is a
    // leftover: not the tip, with or without a hint, and not part of the
    // verified window.
    for mode in MODES {
        let vol = Vol::new(mode, 2);
        let mut b = Builder::new(vol.codec());
        b.fulls(2, 0); // 1..=2
        b.epoch(1); // 3, the kept leftover
        b.fulls(2, 1); // 4, 5
        b.full(1, 6); // 6, floor 6
        b.full(1, 6); // 7
        b.full(1, 6); // 8
        let env = Env::new();
        env.seed(&b, 3, 3);
        env.seed(&b, 6, 8);
        let t = find_tip(&env.store).expect("tip");
        assert_eq!((t.seq, t.hint), (CommitSeq(8), HintUse::None), "{mode:?}");
        let (t, v) = discover_and_verify(&env.store, vol.codec(), &VOLUME_HASH).expect("verifies");
        assert_eq!(
            (t.seq, v.chain_floor),
            (CommitSeq(8), CommitSeq(6)),
            "{mode:?}"
        );
        let seqs: Vec<u64> = v.window.keys().map(|s| s.0).collect();
        assert_eq!(
            seqs,
            vec![6, 7, 8],
            "{mode:?}: the leftover is outside the window"
        );
        // A stale head that points at the leftover: its slot exists, the
        // listing after it still reaches the real tip.
        env.write_head(b"0000000000000003\n");
        let t = find_tip(&env.fresh_store()).expect("tip");
        assert_eq!((t.seq, t.hint), (CommitSeq(8), HintUse::Used), "{mode:?}");
    }
}

#[test]
fn find_tip_empty_prefix_is_no_commits() {
    let env = Env::new();
    let err = find_tip(&env.store).expect_err("empty");
    assert!(matches!(err, ChainError::NoCommits), "{err:?}");
    // A lagging LIST of a volume that does have its genesis is not "empty".
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let b = Builder::new(vol.codec());
    let env = Env::new();
    env.seed_all(&b);
    stale_list(&env, 4000);
    assert_eq!(find_tip(&env.store).expect("tip").seq, CommitSeq(0));
}

#[test]
fn find_tip_pages_through_a_long_listing_and_ignores_stray_keys() {
    let bucket = Bucket::builder().list_page(3).build();
    let env = Env::with_bucket(bucket);
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(9, 0);
    env.seed_all(&b);
    // Not commit slots: uppercase hex, another width, a suffix.
    for stray in [
        "commits/00000000000000FF",
        "commits/00000000000000fff",
        "commits/zz",
        "commits/tmp/0000000000000040",
        "commits/tmp/ffffffffffffffff",
    ] {
        let key = env.backend.volume_key(stray).expect("key");
        env.backend
            .put_plain(&key, bytes::Bytes::from_static(b"x"), lunix_s3::Lane::Bulk)
            .expect("stray");
    }
    assert_eq!(find_tip(&env.store).expect("tip").seq, CommitSeq(9));
    let listed = lunix_iface::store::CommitStore::list(&env.fresh_store()).expect("list");
    assert_eq!(listed.len(), 10);
}

#[test]
fn find_tip_probe_is_bounded() {
    let env = Env::new();
    for s in 0..=u64::from(PROBE_MAX) + 3 {
        env.put(s, b"x");
    }
    // The listing lags to the first commit; the probe has more than PROBE_MAX to find.
    stale_list(&env, 4000);
    let err = find_tip(&env.store).expect_err("bounded");
    assert!(
        matches!(err, ChainError::TipProbeExceeded { .. }),
        "{err:?}"
    );
}

#[test]
fn remote_commit_store_get_list_tip() {
    use lunix_iface::store::CommitStore;
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(3, 0);
    let env = Env::new();
    env.seed_all(&b);
    let s: &dyn CommitStore = &env.store;
    assert_eq!(s.tip().expect("tip"), Some(CommitSeq(3)));
    assert_eq!(s.list().expect("list").len(), 4);
    assert_eq!(s.get(CommitSeq(2)).expect("get"), b.get(2).bytes);
    assert_eq!(
        s.get(CommitSeq(9)).expect_err("absent").kind(),
        lunix_iface::ErrorKind::NotFound
    );
    let empty = Env::new();
    assert_eq!(CommitStore::tip(&empty.store).expect("tip"), None);
}

#[test]
fn remote_commit_store_is_read_only() {
    use lunix_iface::store::CommitStore;
    use lunix_iface::ErrorKind;
    let env = Env::new();
    let s: &RemoteCommitStore = &env.store;
    assert_eq!(
        s.put(CommitSeq(1), b"x").expect_err("put").kind(),
        ErrorKind::Refused
    );
    assert_eq!(
        s.delete(CommitSeq(1), CommitSeq(0))
            .expect_err("delete")
            .kind(),
        ErrorKind::Refused
    );
    assert_eq!(
        s.set_aside(CommitSeq(1)).expect_err("aside").kind(),
        ErrorKind::Refused
    );
    assert!(env.stored(1).is_none(), "nothing was written");
}

#[test]
fn find_tip_with_an_unreadable_head_is_a_store_error_not_no_hint() {
    // Review (Fable S4): a head that cannot be read after the client's retries
    // must not send discovery to a lagging LIST.
    let vol = Vol::new(lunix_format::CryptoMode::Plain, 1);
    let mut b = Builder::new(vol.codec());
    b.fulls(4, 0);
    let env = Env::new();
    env.seed_all(&b);
    env.handle.script(
        Select::Kind(OpKind::Get),
        "head",
        Calls::Every,
        Fault::Status(503),
    );
    let err = find_tip(&env.store).expect_err("unreadable head");
    assert!(matches!(err, ChainError::Store { .. }), "{err:?}");
}
