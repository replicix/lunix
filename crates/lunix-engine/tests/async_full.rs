//! Carry (a) of M8: the full volume's window turn counts FULLs, not
//! `commit_seq` slots. EPOCH and CONFIG commits take slots and turn nothing
//! (the retained window is counted in FULLs, `chain_floor`), so a volume that
//! took control commits between the discard's FULL and the stop must still
//! owe, and cut, the whole turn.

mod async_common;
mod common;

use std::sync::Arc;
use std::time::Duration;

use async_common::*;
use common::*;
use lunix_engine::CommitOutcome;
use lunix_format::{CommitSeq, Epoch};
use lunix_iface::block::IoOp;
use lunix_iface::sync::{ConfigSpec, ControlCommits, ControlKind};
use lunix_testkit::{FakeAuthority, JournalMode, MemSpaceConfig};

const ENOSPC: i32 = 28;

/// A volume (lease epoch `L`, no backend) whose writes no longer fit: 1 MiB
/// of writes, three 256 KiB blocks written, `1 MiB` of reserved region left.
fn full_volume() -> (Vol, Running) {
    let mut v = Vol::create(CS, 256, 1, JournalMode::Immediate);
    v.space_cfg = Some(MemSpaceConfig::new(2 << 20).headroom(1 << 20));
    v.authority = Arc::new(FakeAuthority::new(L));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for i in 0..3u64 {
        let d = pattern(10 + i, 256 << 10);
        assert!(r.write(0, i * (256 << 10), &d, false).is_ok(), "fill {i}");
    }
    (v, r)
}

fn tip(r: &Running) -> u64 {
    r.engine.tip().0 .0
}

/// Installs an EPOCH of the lease epoch and then a CONFIG above the chain tip.
fn two_control_commits(r: &Running) {
    let hold = r.engine.hold().expect("hold");
    let slot = CommitSeq(store_tip(&r.store).0 + 1);
    let sealed = r
        .engine
        .seal(
            &hold,
            ControlKind::Epoch {
                slot,
                epoch: Epoch(L),
                authority: None,
            },
        )
        .expect("seal the EPOCH");
    r.engine.install(&hold, &sealed).expect("install the EPOCH");
    let slot = CommitSeq(slot.0 + 1);
    let sealed = r
        .engine
        .seal(
            &hold,
            ControlKind::Config {
                slot,
                epoch: Epoch(L),
                config: ConfigSpec {
                    config_version: 1,
                    detached: true,
                    authority: String::new(),
                    policy_ver: 0,
                    backends: Vec::new(),
                    policy: Vec::new(),
                },
            },
        )
        .expect("seal the CONFIG");
    r.engine
        .install(&hold, &sealed)
        .expect("install the CONFIG");
}

/// Ticks once a second until the window turn is over; returns the FULLs it
/// wrote.
fn turn(v: &Vol, r: &mut Running) -> u64 {
    let start = tip(r);
    let mut fulls = 0;
    for _ in 0..12 {
        assert_eq!(r.engine.tick().expect("tick"), CommitOutcome::Idle);
        v.clock.advance(Duration::from_secs(1));
        match r.engine.tick().expect("tick") {
            CommitOutcome::Committed { .. } => fulls += 1,
            CommitOutcome::Idle => break,
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    assert!(tip(r) > start || fulls == 0);
    fulls
}

/// The discard's FULL, then two control commits, then the stop: the turn owes
/// `retain_last + 1` = 3 FULLs and cuts all of them. Counted in `commit_seq`
/// slots the control commits would have paid for two of them.
#[test]
fn the_window_turn_counts_fulls_not_commit_seq_slots() {
    let (v, mut r) = full_volume();
    assert!(r.hole(0, IoOp::Discard, 0, 256 << 10).is_ok());
    r.engine.commit_now(false).expect("the discard is cut");
    let hole_full = tip(&r);
    two_control_commits(&r);
    assert_eq!(
        store_tip(&r.store).0,
        hole_full + 2,
        "the control commits sit above the FULL"
    );
    assert_eq!(r.engine.window_turn_left(), 0, "not refusing: owes nothing");
    assert_eq!(
        r.write(0, 0, &pattern(31, 1 << 20), false).errno(),
        Some(ENOSPC)
    );
    assert_eq!(r.engine.window_turn_left(), 3);
    assert_eq!(turn(&v, &mut r), 3, "three FULLs, not one");
    assert_eq!(r.engine.window_turn_left(), 0);
    assert_eq!(
        tip(&r),
        hole_full + 2 + 3,
        "three FULLs above the control commits"
    );
}
