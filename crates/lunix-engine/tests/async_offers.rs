//! N-1 (Fable 23): the reference table's offers of dead segments are made by
//! `keep_floor` (the lowest `chain_floor` of a retained FULL), not by a count
//! of `commit_seq` slots, so control commits between FULLs do not make them
//! early.

mod async_common;
mod common;

use std::sync::Arc;
use std::time::Duration;

use async_common::*;
use common::*;
use lunix_engine::{CondemnOnCut, EngineConfig};
use lunix_format::{CommitSeq, Epoch};
use lunix_iface::sync::{ConfigSpec, ControlCommits, ControlKind};
use lunix_testkit::{FakeAuthority, JournalMode};

fn gc_on(c: &mut EngineConfig) {
    gc_cfg(c, CondemnOnCut::On);
}

/// N-1: the reference table offers a dead segment once its cut is at or below
/// the lowest retained `chain_floor`. With an EPOCH and a CONFIG after every
/// FULL the old rule (a count of `commit_seq` slots) offered early and the
/// collector rejected and forgot the offers.
#[test]
fn offers_follow_keep_floor_with_control_commits_between_fulls() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(3));
    let lease = Arc::new(FakeAuthority::new(L));
    v.authority = lease;
    v.tweak = gc_on;
    *lock(&v.collector) = Some(Box::new(collector()));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for (version, n) in (0..30u64).enumerate() {
        let version = u64::try_from(version).expect("small");
        // The same chunks over and over: the older segments die.
        for c in 0..4u64 {
            let d = pattern(1_000 + n * 4 + c, CS as usize);
            assert!(r.write(0, c * u64::from(CS), &d, false).is_ok());
        }
        v.clock.advance(Duration::from_secs(11));
        r.engine.commit_now(false).expect("cut");
        // A control commit above the FULL, every time.
        let hold = r.engine.hold().expect("hold");
        let slot = CommitSeq(store_tip(&r.store).0 + 1);
        let kind = if version == 0 {
            ControlKind::Epoch {
                slot,
                epoch: Epoch(L),
                authority: None,
            }
        } else {
            ControlKind::Config {
                slot,
                epoch: Epoch(L),
                config: ConfigSpec {
                    config_version: version,
                    detached: true,
                    authority: String::new(),
                    policy_ver: 0,
                    backends: Vec::new(),
                    policy: Vec::new(),
                },
            }
        };
        let sealed = r.engine.seal(&hold, kind).expect("seal");
        r.engine.install(&hold, &sealed).expect("install");
        drop(hold);
        r.engine.tick().expect("tick");
        let rc = r.engine.gc_status_handle().get().reclaim;
        assert_eq!(
            rc.proposal_rejected_early, 0,
            "the engine offered before keep_floor at round {n}"
        );
        assert_eq!(rc.propose_errors, 0);
    }
    let rc = r.engine.gc_status_handle().get().reclaim;
    assert!(
        rc.proposal_condemned > 0,
        "the offers were taken, so the rule is exercised: {rc:?}"
    );
}
