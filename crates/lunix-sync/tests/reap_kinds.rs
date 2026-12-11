//! M14 run B3: `CommitKinds` over the bucket (B4 of review 41 and the carried
//! note of 42: a damaged or short read is `Err`, never a memoized
//! `Undecodable`). The commits are real, in each crypto mode.

mod chain_common;

use std::sync::Arc;

use chain_common::{Builder, Env, Vol, MODES};
use lunix_format::commit::CommitKind;
use lunix_format::CommitSeq;
use lunix_gc::remote::commits::Probe;
use lunix_gc::remote::ports::{CommitKinds, OwnEpoch};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::reap::kinds::BucketKinds;

struct World {
    env: Env,
    kinds: BucketKinds,
    b_bytes: Vec<Vec<u8>>,
}

/// 0 genesis FULL, 1 FULL, 2 EPOCH, 3 CONFIG, 4 DELTA, 5 TRANSFER.
fn world(mode: lunix_format::CryptoMode) -> World {
    let vol = Vol::new(mode, 31);
    let env = Env::new();
    let mut b = Builder::new(vol.codec());
    b.full(1, 0);
    b.epoch(1);
    b.config(1);
    b.delta(1);
    b.transfer(1, "other");
    env.seed_all(&b);
    let codec: Arc<dyn CommitCodec> = vol.crypto.meta().clone();
    let kinds = BucketKinds::new(env.fresh_store(), codec);
    let b_bytes = b.items.iter().map(|i| i.bytes.clone()).collect();
    World {
        env,
        kinds,
        b_bytes,
    }
}

fn probe(w: &World, seq: u64) -> lunix_iface::Result<Option<Probe>> {
    w.kinds.probe(CommitSeq(seq))
}

fn gets(w: &World) -> usize {
    w.env.handle.calls(OpKind::Get, "commits/")
}

/// Overwrites the stored commit `seq` (a damaged object, a misplaced one).
fn replace(w: &World, seq: u64, bytes: &[u8]) {
    let k = w.env.backend.volume_key(&key(seq)).expect("key");
    w.env
        .backend
        .put_plain(
            &k,
            bytes::Bytes::copy_from_slice(bytes),
            lunix_s3::Lane::Bulk,
        )
        .expect("overwrite");
}

fn key(seq: u64) -> String {
    format!("commits/{seq:016x}")
}

/// B4: the kind comes from the bucket's bytes, for every kind.
#[test]
fn probe_reads_the_kind_from_the_bucket() {
    for mode in MODES {
        let w = world(mode);
        let want = [
            CommitKind::Full,
            CommitKind::Full,
            CommitKind::Epoch,
            CommitKind::Config,
            CommitKind::Delta,
            CommitKind::Transfer,
        ];
        for (seq, kind) in want.iter().enumerate() {
            let seq = u64::try_from(seq).expect("small");
            assert_eq!(
                probe(&w, seq).expect("probe"),
                Some(Probe::Kind(*kind)),
                "{mode:?} seq {seq}"
            );
        }
        assert_eq!(gets(&w), 6, "{mode:?}: one GET per commit that opens");
    }
}

/// An authenticated 404 is its own answer, not `Undecodable` and not an error.
#[test]
fn a_404_is_none() {
    let w = world(lunix_format::CryptoMode::Integrity);
    assert_eq!(probe(&w, 77).expect("probe"), None);
}

/// A transport or status failure is `Err`, never a verdict.
#[test]
fn a_transport_error_is_err_not_undecodable() {
    for fault in [Fault::Status(500), Fault::Timeout, Fault::Status(403)] {
        let w = world(lunix_format::CryptoMode::Encrypted);
        w.env
            .handle
            .script(OpKind::Get, &key(3), Calls::Every, fault);
        let err = probe(&w, 3).expect_err("an error");
        assert_ne!(err.kind(), ErrorKind::NotFound, "{fault:?}: {err}");
    }
}

/// A damaged or short read that a second read repairs is the repaired read:
/// the first bad read is not a verdict and is not memoized by the caller (the
/// probe returns the kind).
#[test]
fn a_damaged_first_read_is_repaired_by_the_second() {
    for mode in MODES {
        for fault in [
            Fault::Corrupt {
                offset: 12,
                mask: 0x08,
            },
            Fault::Truncated(9),
        ] {
            let w = world(mode);
            w.env
                .handle
                .script(OpKind::Get, &key(2), Calls::Nth(1), fault);
            assert_eq!(
                probe(&w, 2).expect("probe"),
                Some(Probe::Kind(CommitKind::Epoch)),
                "{mode:?} {fault:?}"
            );
            assert_eq!(gets(&w), 2, "{mode:?} {fault:?}: one more GET, no more");
        }
    }
}

/// Two bad reads that differ, and a bad read followed by a failed one, are
/// `Err`: the commit waits and nothing is decided.
#[test]
fn bad_reads_that_disagree_are_err() {
    for mode in MODES {
        let w = world(mode);
        w.env.handle.script(
            OpKind::Get,
            &key(3),
            Calls::Nth(1),
            Fault::Corrupt {
                offset: 12,
                mask: 0x08,
            },
        );
        w.env.handle.script(
            OpKind::Get,
            &key(3),
            Calls::Nth(2),
            Fault::Corrupt {
                offset: 14,
                mask: 0x01,
            },
        );
        let err = probe(&w, 3).expect_err("two different damaged reads");
        assert!(
            matches!(err.kind(), ErrorKind::Corrupt | ErrorKind::Auth),
            "{mode:?}: {err}"
        );
        // And the commit is fine afterwards: the failure left nothing behind.
        w.env.handle.clear();
        assert_eq!(
            probe(&w, 3).expect("probe"),
            Some(Probe::Kind(CommitKind::Config)),
            "{mode:?}"
        );
        // A bad read, then a server error on the second read.
        let w = world(mode);
        w.env
            .handle
            .script(OpKind::Get, &key(4), Calls::Nth(1), Fault::Truncated(7));
        w.env
            .handle
            .script(OpKind::Get, &key(4), Calls::Nth(2), Fault::Status(403));
        assert!(probe(&w, 4).is_err(), "{mode:?}");
    }
}

/// `Undecodable` needs two complete, identical reads that both fail to open:
/// the object itself is damaged.
#[test]
fn undecodable_needs_two_identical_failing_reads() {
    for mode in MODES {
        let w = world(mode);
        // The stored object is overwritten with bytes that do not open.
        let junk = vec![0xAB; 64];
        replace(&w, 2, &junk);
        assert_eq!(
            probe(&w, 2).expect("probe"),
            Some(Probe::Undecodable),
            "{mode:?}"
        );
        assert_eq!(gets(&w), 2, "{mode:?}: the bad bytes were read twice");
        // Another seq's commit in the slot does not open as this seq either.
        replace(&w, 4, &w.b_bytes[3]);
        assert_eq!(
            probe(&w, 4).expect("probe"),
            Some(Probe::Undecodable),
            "{mode:?}: a commit of another seq in the slot"
        );
    }
}

/// The token is the epoch of the claim (`OwnEpoch`).
#[test]
fn claimed_is_the_own_epoch() {
    fn needs<T: OwnEpoch>() {}
    needs::<lunix_sync::chain::Claimed>();
}
