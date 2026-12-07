//! M6: `acquire_race_8_way_1000_rounds`.

mod chain_common;
mod lease_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;

use lease_common::*;
use lunix_format::Epoch;
use lunix_s3fault::OpKind;
use lunix_sync::lease::{AcquireError, AcquireMode};

/// Eight hosts race for an expired lease, 1000 rounds in each crypto mode:
/// exactly one winner per round, epochs strictly increasing, every loser
/// `LeaseHeld` at the winner's epoch.
#[test]
fn acquire_race_8_way_1000_rounds() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let hosts: Vec<Host> = (0..8).map(|i| rig.host(&format!("h{i}"))).collect();
        let first = rig
            .acquire(&hosts[0], floor(0, 0), AcquireMode::Normal)
            .expect("the first lease");
        assert_eq!(lunix_iface::sync::AuthorityState::epoch(&first), Epoch(1));
        let lost_cas = AtomicU64::new(0);
        let immediate = AtomicU64::new(0);
        let mut last = 1u64;
        for round in 0..1000u64 {
            // Everything expired: all eight read the old lease and try to swap it.
            rig.clock.advance(secs(101));
            let barrier = Barrier::new(hosts.len());
            let puts_before: Vec<usize> = hosts
                .iter()
                .map(|h| h.handle.calls(OpKind::Put, "lease"))
                .collect();
            let results: Vec<_> = std::thread::scope(|s| {
                let handles: Vec<_> = hosts
                    .iter()
                    .map(|h| {
                        let (rig, barrier) = (&rig, &barrier);
                        s.spawn(move || {
                            barrier.wait();
                            rig.acquire(h, floor(0, 0), AcquireMode::Normal)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|t| t.join().expect("host"))
                    .collect()
            });
            let winners: Vec<usize> = (0..hosts.len()).filter(|i| results[*i].is_ok()).collect();
            assert_eq!(
                winners.len(),
                1,
                "{mode:?} round {round}: exactly one winner"
            );
            let w = winners[0];
            let epoch =
                lunix_iface::sync::AuthorityState::epoch(results[w].as_ref().expect("won")).0;
            assert_eq!(
                epoch,
                last + 1,
                "{mode:?} round {round}: strictly increasing"
            );
            last = epoch;
            for (i, r) in results.iter().enumerate() {
                if i == w {
                    continue;
                }
                match r {
                    Err(AcquireError::LeaseHeld { host, epoch: e, .. }) => {
                        assert_eq!(host, &hosts[w].name, "round {round}");
                        assert_eq!(e.0, last, "round {round}");
                        let puts = hosts[i].handle.calls(OpKind::Put, "lease") - puts_before[i];
                        if puts > 0 {
                            lost_cas.fetch_add(1, Ordering::SeqCst);
                        } else {
                            immediate.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    other => panic!(
                        "{mode:?} round {round}: loser {i}: {:?}",
                        other.as_ref().err()
                    ),
                }
            }
            assert_eq!(rig.read_lease().expect("object").0.epoch.0, last);
        }
        let (lost, imm) = (
            lost_cas.load(Ordering::SeqCst),
            immediate.load(Ordering::SeqCst),
        );
        eprintln!("acquire_race_8_way_1000_rounds {mode:?}: losers that lost the CAS {lost}, that read the winner {imm}");
        assert_eq!(lost + imm, 7000, "1000 of 1000 rounds, 7 losers each");
        assert!(lost > 0, "{mode:?}: the lost-CAS path was never raced");
    }
}
