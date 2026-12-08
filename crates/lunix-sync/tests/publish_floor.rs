//! M8 (Fable N-7): publication never goes below the rollback floor. The engine
//! raises no floor with a backend, so a floor above the commit P5 just
//! confirmed was not raised by this chain: the publisher stops, fatally.

mod chain_common;
mod lease_common;
mod publish_common;

use lunix_format::local::RollbackFloor;
use lunix_format::CryptoMode;
use lunix_sync::publish::{PublishState, StopReason};
use publish_common::*;

#[test]
fn p5_meets_a_floor_above_the_commit_it_confirmed_and_stops() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let _ = w.attach_live();
    let s = w.feed(Feed::default());
    w.wait_published(s.0);
    // Something raised the floor past anything this chain will confirm next.
    let floor = RollbackFloor {
        max_commit_seq: lunix_format::CommitSeq(s.0 + 5),
        tip_hash: [7; 32],
    };
    lunix_iface::store::VolumeDir::raise_floor_and_epoch(&w.store, &floor, w.epoch())
        .expect("raise");
    let next = w.feed(Feed::default());
    w.wait_state("stopped below the floor", |st| {
        matches!(
            st,
            PublishState::Stopped(StopReason::FloorAbovePublished { slot, floor })
                if *slot == next.0 && *floor == s.0 + 5
        )
    });
    assert!(StopReason::FloorAbovePublished { slot: 0, floor: 1 }.is_fatal());
    // The commit was not published: its pin stays.
    let roots = w.publisher().pins().roots().expect("roots");
    assert!(
        roots.iter().any(|r| r.commit_seq == next),
        "the pin of the unconfirmed commit is kept: {roots:?}"
    );
}

/// M8 review S-7 (and the known over-report): the scan may read a FULL between
/// C6 and the observer's call; it then has no `bytes_admitted` for it. P5 takes
/// the edge at P5 time, when `committed()` has long run, so `unsynced` is exact
/// once the commit is confirmed. Before, the figure kept the previous commit's
/// admitted bytes and, with nothing left to cut, stayed at `B_max` for ever: a
/// stall nothing could end.
#[test]
fn an_edge_that_arrives_after_the_scan_still_clears_the_figure_at_p5() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use lunix_iface::space::PressureLevel;
    use lunix_s3fault::PartitionMode;

    const MIB: u64 = 1 << 20;
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.unsynced_max = 4 * MIB;
    let _ = w.attach_live();
    w.wait_published(4);
    let p = w.publisher().pressure();
    let h = &w.host.handle;
    let now = h.now();
    h.partition(now, now + Duration::from_secs(3600), PartitionMode::Before);
    // Eight MiB admitted, twice the cap, and one cut that covers all of it,
    // which the publisher scans before the observer is told.
    w.adm.0.fetch_add(8 * MIB, Ordering::SeqCst);
    let s = w.stage(Feed {
        admit: 0,
        ..Feed::default()
    });
    let start = std::time::Instant::now();
    while w.publisher().status().pinned == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the scan never took the commit"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        p.level(),
        PressureLevel::Stalled,
        "over the cap, unpublished"
    );
    w.report(s.0);
    h.heal();
    w.wait_published(s.0);
    assert_eq!(
        p.unsynced_bytes(),
        0,
        "the cut covers everything admitted: nothing is unsynced"
    );
    assert_ne!(p.level(), PressureLevel::Stalled, "no stall is left behind");
}

/// Fable re-check R-4: a `committed()` that arrives after P5 confirmed its
/// commit used to drop its edge, so the figure P5 had taken from the previous
/// commit stayed (the model's equality probe flaked on a store with no
/// latency, and the over-report could stick). The late call of the commit at
/// the tip now raises `pub_admitted`; one below the tip adds nothing.
#[test]
fn a_committed_after_p5_for_the_commit_at_the_tip_clears_the_figure() {
    use std::sync::atomic::Ordering;

    const MIB: u64 = 1 << 20;
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.unsynced_max = 4 * MIB;
    let _ = w.attach_live();
    w.wait_published(4);
    let p = w.publisher().pressure();
    let before = p.unsynced_bytes();
    w.adm.0.fetch_add(8 * MIB, Ordering::SeqCst);
    // The commit is on the local disk and the scan takes it before any edge
    // is reported: P5 carries the previous figure.
    let s = w.stage(Feed {
        admit: 0,
        ..Feed::default()
    });
    w.wait_published(s.0);
    assert_eq!(
        p.unsynced_bytes(),
        before + 8 * MIB,
        "P5 had no edge: the figure is the previous commit's"
    );
    w.report(s.0);
    assert_eq!(p.unsynced_bytes(), 0, "the late edge is not lost");
    w.report(s.0);
    assert_eq!(p.unsynced_bytes(), 0, "a repeat changes nothing");
}
