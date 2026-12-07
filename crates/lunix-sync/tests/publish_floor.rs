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
