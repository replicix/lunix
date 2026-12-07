//! `chain_floor` against the rule the writer uses (plan 02 M8 item 3): the
//! older of the last `retain_last` FULL commits. Below the expected value is
//! an error, above it a warning.

mod common;

use common::*;
use lunix_format::commit::{Commit, CommitKind, CommonHeader, Full};
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, CryptoMode, Epoch, TimeMs};
use lunix_fsck::code;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, VolumeDir};

fn built(retain_last: u32) -> Built {
    let mut s = Spec::new(CryptoMode::Integrity, 16 * 1024);
    s.chunks = 4096;
    s.blobs = 300;
    s.per_commit = 300;
    s.commits = 4;
    s.retain_last = retain_last;
    build(&s)
}

/// Appends a FULL at `tip + 1` that repeats the tip's map and names `floor`.
fn append(b: &Built, floor: u64) -> u64 {
    let store = b.open_store();
    let tip_bytes = store.get(CommitSeq(b.known.tip)).expect("tip");
    let Commit::Full(tip) = b
        .crypto
        .meta()
        .open_commit(CommitSeq(b.known.tip), &tip_bytes)
        .expect("open tip")
    else {
        panic!("the tip is not a FULL")
    };
    let seq = b.known.tip + 1;
    let full = Full {
        common: CommonHeader {
            kind: CommitKind::Full,
            commit_seq: CommitSeq(seq),
            epoch: Epoch(0),
            parent_hash: b.known.tip_hash,
            created_at: TimeMs(CREATED_AT + seq * 1000),
        },
        cut_seq: tip.cut_seq,
        size: tip.size,
        chain_floor: CommitSeq(floor),
        map_root: tip.map_root,
        heat: None,
        map_packs: Vec::new(),
        new_segments: Vec::new(),
        index_packs: tip.index_packs.clone(),
    };
    let sealed = b
        .crypto
        .meta()
        .seal_commit(&Commit::Full(full))
        .expect("seal");
    store.put(CommitSeq(seq), &sealed.bytes).expect("put");
    store
        .raise_rollback_floor(&RollbackFloor {
            max_commit_seq: CommitSeq(seq),
            tip_hash: sealed.hash,
        })
        .expect("floor");
    seq
}

#[test]
fn the_writers_floor_is_clean() {
    for n in [1, 2, 3] {
        let b = built(n);
        let r = b.fsck(&b.opts());
        assert!(!r.has(code::CHAIN_FLOOR), "n {n}\n{}", r.render_text());
        assert!(!r.has(code::CHAIN_FLOOR_LOW), "n {n}\n{}", r.render_text());
    }
}

#[test]
fn a_floor_below_the_expected_value_is_an_error() {
    let b = built(2);
    // Tip 5 with retain_last 2: the older of FULLs 4 and 5 is 4; 3 is below.
    let seq = append(&b, 3);
    assert_eq!(seq, 5);
    let r = b.fsck(&b.opts());
    assert!(r.has(code::CHAIN_FLOOR_LOW), "{}", r.render_text());
    assert!(!r.has(code::CHAIN_FLOOR), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

#[test]
fn a_floor_above_the_expected_value_is_a_warning() {
    let b = built(2);
    // Expected 4; the floor names the tip itself.
    let seq = append(&b, 5);
    assert_eq!(seq, 5);
    let r = b.fsck(&b.opts());
    assert!(r.has(code::CHAIN_FLOOR), "{}", r.render_text());
    assert!(!r.has(code::CHAIN_FLOOR_LOW), "{}", r.render_text());
}
