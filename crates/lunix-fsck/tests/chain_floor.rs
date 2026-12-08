//! `chain_floor` against the rule the writer uses (plan 02 M8 item 3): the
//! older of the last `retain_last` FULL commits. Below the expected value is
//! an error, above it a warning.

mod common;

use common::*;
use lunix_format::commit::{
    Backend, BackendRole, BackendState, Commit, CommitKind, CommonHeader, ConfigCommit,
    EpochCommit, Full,
};
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, CryptoMode, Epoch, TimeMs};
use lunix_fsck::{code, Options};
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

// ------------------------------------------------- mixed kinds (M8 item 3)

/// What `append_next` puts at the next slot.
enum Next {
    /// A FULL repeating the newest FULL's map, with this `chain_floor`.
    Full(u64),
    Epoch,
    /// A detached CONFIG.
    Config,
    /// A CONFIG that names an authority backend.
    BackendConfig,
}

/// Appends one commit above the stored tip, whatever its kind, and raises the
/// rollback floor to it. Returns its slot.
fn append_next(b: &Built, next: Next) -> u64 {
    let store = b.open_store();
    let codec = b.crypto.meta();
    let tip = store.tip().expect("tip").expect("a commit");
    let tip_bytes = store.get(tip).expect("tip bytes");
    let seq = tip.0 + 1;
    let common = |kind| CommonHeader {
        kind,
        commit_seq: CommitSeq(seq),
        epoch: Epoch(0),
        parent_hash: codec.object_hash(&tip_bytes),
        created_at: TimeMs(CREATED_AT + seq * 1000),
    };
    let commit = match next {
        Next::Full(floor) => {
            // The newest FULL at or below the tip.
            let mut s = tip.0;
            let newest = loop {
                let bytes = store.get(CommitSeq(s)).expect("commit");
                if let Commit::Full(f) = codec.open_commit(CommitSeq(s), &bytes).expect("opens") {
                    break f;
                }
                s -= 1;
            };
            Commit::Full(Full {
                common: common(CommitKind::Full),
                cut_seq: newest.cut_seq,
                size: newest.size,
                chain_floor: CommitSeq(floor),
                map_root: newest.map_root,
                heat: None,
                map_packs: Vec::new(),
                new_segments: Vec::new(),
                index_packs: newest.index_packs.clone(),
            })
        }
        Next::Epoch => Commit::Epoch(EpochCommit {
            common: common(CommitKind::Epoch),
            claim_nonce: [7; 16],
            authority: None,
        }),
        Next::Config => Commit::Config(ConfigCommit {
            common: common(CommitKind::Config),
            config_version: 1,
            detached: true,
            authority: String::new(),
            policy_ver: 0,
            backends: Vec::new(),
            policy: Vec::new(),
        }),
        Next::BackendConfig => Commit::Config(ConfigCommit {
            common: common(CommitKind::Config),
            config_version: 1,
            detached: false,
            authority: "b1".into(),
            policy_ver: 0,
            backends: vec![Backend {
                id: "b1".into(),
                url: "s3://test/bucket".into(),
                role: BackendRole::Authority,
                state: BackendState::InSync,
                since_seq: CommitSeq(seq),
            }],
            policy: Vec::new(),
        }),
    };
    let sealed = codec.seal_commit(&commit).expect("seal");
    store.put(CommitSeq(seq), &sealed.bytes).expect("put");
    store
        .raise_rollback_floor(&RollbackFloor {
            max_commit_seq: CommitSeq(seq),
            tip_hash: sealed.hash,
        })
        .expect("floor");
    seq
}

/// An EPOCH or CONFIG commit at the tip is a legal chain tip (the engine's
/// tip model): the check walks down to the newest FULL for the map, the cut
/// and `chain_floor`, and the rollback floor is the chain tip's.
#[test]
fn a_control_commit_at_the_tip_is_not_tip_not_full() {
    for config in [false, true] {
        let b = built(2);
        let clean = b.fsck(&b.opts());
        assert_eq!(clean.exit_code(), 0, "{}", clean.render_text());
        let seq = append_next(&b, if config { Next::Config } else { Next::Epoch });
        assert_eq!(seq, b.known.tip + 1);
        let r = b.fsck(&b.opts());
        assert!(!r.has(code::TIP_NOT_FULL), "{}", r.render_text());
        assert_eq!(r.exit_code(), 0, "config {config}\n{}", r.render_text());
    }
}

/// FULL, EPOCH, CONFIG, FULL, EPOCH: the writer's `chain_floor` is the older
/// of the last two FULLs, whatever sits between them, and the chain tip is
/// the last EPOCH. A floor counted in slots (the phase 1 formula) is wrong here.
#[test]
fn a_chain_of_mixed_kinds_is_judged_over_its_fulls() {
    let b = built(2);
    let newest_full = b.known.tip;
    assert_eq!(append_next(&b, Next::Epoch), newest_full + 1);
    assert_eq!(append_next(&b, Next::Config), newest_full + 2);
    // Two FULLs are retained: this one and the previous one.
    let full = append_next(&b, Next::Full(newest_full));
    assert_eq!(full, newest_full + 3);
    assert_eq!(append_next(&b, Next::Epoch), newest_full + 4);
    let r = b.fsck(&b.opts());
    assert!(!r.has(code::TIP_NOT_FULL), "{}", r.render_text());
    assert!(!r.has(code::CHAIN_FLOOR), "{}", r.render_text());
    assert!(!r.has(code::CHAIN_FLOOR_LOW), "{}", r.render_text());
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    assert_eq!(
        r.tip,
        Some(newest_full + 4),
        "the report's tip is the chain tip"
    );
}

/// The same chain with the slot-counted floor (`full - 1`) is above the
/// expected one (a warning); one slot below the writer's value is an error.
#[test]
fn a_mixed_chain_with_a_wrong_floor_is_flagged_by_fulls() {
    let b = built(2);
    let newest_full = b.known.tip;
    append_next(&b, Next::Epoch);
    append_next(&b, Next::Config);
    // Below the older of the last two FULLs (`newest_full`).
    append_next(&b, Next::Full(newest_full - 1));
    let r = b.fsck(&b.opts());
    assert!(r.has(code::CHAIN_FLOOR_LOW), "{}", r.render_text());
    let b = built(2);
    let newest_full = b.known.tip;
    append_next(&b, Next::Epoch);
    append_next(&b, Next::Config);
    // The slot-counted value (the new FULL's slot minus 1).
    append_next(&b, Next::Full(newest_full + 2));
    let r = b.fsck(&b.opts());
    assert!(r.has(code::CHAIN_FLOOR), "{}", r.render_text());
    assert!(!r.has(code::CHAIN_FLOOR_LOW), "{}", r.render_text());
}

// ------------------------------------------------- review S-6

/// `--reset-floor` and `--repair-pins` set the floor to the local chain tip.
/// On a volume whose newest CONFIG names a backend that is a floor above what
/// the bucket may hold (unpublished commits): the next attach would publish
/// below it and the publisher stops fatally. Both refuse there and say to
/// re-attach; the same repairs on a detached volume are untouched.
#[test]
fn the_floor_repairs_refuse_when_the_newest_config_names_a_backend() {
    for detached in [false, true] {
        for pins in [false, true] {
            let b = built(2);
            append_next(
                &b,
                if detached {
                    Next::Config
                } else {
                    Next::BackendConfig
                },
            );
            if pins {
                b.flip("state/pins", 20);
            }
            let r = b.fsck(&Options {
                repair: true,
                reset_floor: !pins,
                repair_pins: pins,
                ..b.opts()
            });
            let tag = format!("detached {detached} pins {pins}\n{}", r.render_text());
            let refused = r.with_code(code::REPAIR_REFUSED).next();
            if detached {
                assert!(refused.is_none(), "{tag}");
            } else {
                let f = refused.unwrap_or_else(|| panic!("{tag}"));
                assert!(f.message.contains("re-attach"), "{tag}");
                assert!(r.repairs.is_empty(), "{tag}");
            }
        }
    }
}
