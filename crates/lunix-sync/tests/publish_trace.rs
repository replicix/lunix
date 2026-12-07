//! M7 gate: the model's trace "publish with the old owner fenced mid-way"
//! replays on the real code (F6 shape: A's commit PUT is in flight when B
//! steals, claims its EPOCH at the slot A's commit wanted; A's PUT lands as a
//! 412 and fences A). After every step the model's bucket chain is compared
//! with the real one, and at the settled points the owner's phase and pins.
//!
//! The model has no genesis (slot `i` is real slot `i + 1`), one tick is
//! 10 s, and the real clock stays still: nobody's lease runs out in a steal.

mod chain_common;
mod lease_common;
mod publish_common;

use std::time::{Duration, Instant};

use lunix_format::commit::Commit;
use lunix_format::CryptoMode;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_model::state::{Kind, Phase};
use lunix_model::{Action as A, LunixModel, Params, State};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::lease::{AcquireMode, LeaseConfig};
use lunix_sync::publish::PublishState;
use publish_common::*;
use stateright::Model;

fn params() -> Params {
    Params {
        owners: 2,
        slots: 6,
        tmax: 6,
        ttl: 3,
        skew: 1,
        grace: 1,
        emax: 3,
        obj: 2,
        renew_max: 3,
        ..Params::normal()
    }
    .narrow()
}

fn cfg() -> LeaseConfig {
    LeaseConfig {
        ttl: Duration::from_secs(30),
        renew: Duration::from_secs(1),
        skew_allowance: Duration::from_secs(10),
        fence_grace: Duration::from_secs(10),
    }
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The model's bucket chain against the real one (slot `i` is real `i + 1`).
fn compare_bucket(i: usize, a: A, s: &State, w: &World, strict: bool) {
    for slot in 0..6u8 {
        let real = w.rig.env.stored(u64::from(slot) + 1);
        match (s.bucket.commits[usize::from(slot)], real) {
            (None, None) => {}
            // The publisher runs on its own: between Full and LandPub the real
            // bucket may be ahead of the model's step order.
            (None, Some(_)) if !strict => {}
            (Some(m), Some(bytes)) => {
                let c = w
                    .codec()
                    .open_commit(lunix_format::CommitSeq(u64::from(slot) + 1), &bytes)
                    .expect("opens");
                let (kind_ok, epoch) = match (&c, m.kind) {
                    (Commit::Full(_), Kind::Full) | (Commit::Epoch(_), Kind::Epoch) => {
                        (true, c.common().epoch.0)
                    }
                    _ => (false, 0),
                };
                assert!(
                    kind_ok,
                    "step {i} {a:?}: slot {slot}: model {:?}, real {c:?}",
                    m.kind
                );
                assert_eq!(
                    epoch,
                    u64::from(m.epoch),
                    "step {i} {a:?}: slot {slot} epoch"
                );
            }
            (m, r) => panic!(
                "step {i} {a:?}: slot {slot}: model {:?}, real {}",
                m.map(|c| c.kind),
                r.is_some()
            ),
        }
    }
}

#[test]
fn publish_with_the_old_owner_fenced_mid_way_replays() {
    for mode in [CryptoMode::Integrity, CryptoMode::Encrypted] {
        let model = LunixModel::new(params());
        let mut s = model.init_states()[0];
        let mut a = World::genesis_only(mode, 16_384);
        a.lease_cfg = cfg();
        a.manual_time = true;
        let mut b: Option<World> = None;
        let script = [
            A::Acquire(0, false, 0),
            A::Reconcile(0),
            A::EpochPut(0),
            A::EpochInstall(0),
            A::Write(0),
            A::Full(0, 0, true),
            A::Upload(0, 0),
            A::Publish(0),
            A::LandPub(0, true),
            A::Write(0),
            A::Full(0, 0, true),
            A::Upload(0, 1),
            A::Publish(0),
            A::Acquire(1, true, 0),
            A::Reconcile(1),
            A::EpochPut(1),
            A::EpochInstall(1),
            A::LandPub(0, true),
        ];
        let mut claimed_a = None;
        let mut claimed_b = None;
        let mut second = 0u64;
        for (i, act) in script.iter().enumerate() {
            let next = model.next_state(&s, *act).unwrap_or_else(|| {
                let mut en = Vec::new();
                model.actions(&s, &mut en);
                panic!("step {i} {act:?} is not enabled in the model; enabled: {en:?}")
            });
            // The real side.
            match *act {
                A::Acquire(0, ..) => a.open(),
                A::Reconcile(0) => a.begin(0).expect("begin"),
                A::EpochPut(0) => claimed_a = Some(a.claim().expect("A's EPOCH")),
                A::EpochInstall(0) => {
                    let c = claimed_a.as_ref().expect("claimed");
                    a.auth().confirm(c.token()).expect("confirm");
                    a.publisher().confirm(c.token()).expect("publisher confirm");
                }
                A::Write(_) => {}
                A::Full(0, ..) => {
                    let seq = a.eng.local_tip() + 1;
                    if second == 0 && seq > 2 {
                        // The second commit's PUT will be held in flight.
                        second = seq;
                        a.host.handle.script(
                            OpKind::Put,
                            &format!("commits/{seq:016x}"),
                            Calls::First(1),
                            Fault::Hold,
                        );
                    }
                    a.feed(Feed {
                        segs: 1,
                        packs: 0,
                        new_run: false,
                        admit: 1,
                        ..Feed::default()
                    });
                }
                A::Upload(0, _) => {
                    let seq = a.eng.local_tip();
                    wait("the object is on the bucket", || {
                        a.names(seq).iter().all(|n| a.bucket_keys().contains(n))
                    });
                }
                A::Publish(0) => {
                    if second != 0 {
                        wait("the commit PUT is in flight", || {
                            !a.rig.env.bucket.held().is_empty()
                        });
                    }
                }
                A::LandPub(0, true) if second == 0 => {
                    let seq = a.eng.local_tip();
                    a.wait_published(seq);
                }
                A::LandPub(0, true) => {
                    a.rig.env.bucket.release_all();
                    wait("A is fenced", || {
                        a.publisher().state() == PublishState::Fenced
                    });
                    assert_eq!(a.auth().fence(), FenceState::Fenced);
                }
                A::Acquire(1, true, _) => {
                    let mut w = World::joined(&a, "hb");
                    w.lease_cfg = cfg();
                    w.manual_time = true;
                    w.acquire_mode = AcquireMode::Steal;
                    w.open();
                    b = Some(w);
                }
                A::Reconcile(1) => {
                    let w = b.as_ref().expect("B");
                    // A's in-flight commit is not on the bucket yet: the
                    // window B adopts is what the bucket holds.
                    let k = w.bucket_tip();
                    w.begin(k).expect("begin");
                }
                A::EpochPut(1) => {
                    claimed_b = Some(b.as_ref().expect("B").claim().expect("B's EPOCH"))
                }
                A::EpochInstall(1) => {
                    let w = b.as_ref().expect("B");
                    let c = claimed_b.as_ref().expect("claimed");
                    w.auth().confirm(c.token()).expect("confirm");
                    w.publisher().confirm(c.token()).expect("publisher confirm");
                }
                other => panic!("the replay has no mapping for {other:?}"),
            }
            let strict = matches!(
                act,
                A::EpochPut(_) | A::EpochInstall(_) | A::Reconcile(_) | A::Acquire(..)
            ) || (matches!(act, A::LandPub(..)) && second != 0);
            compare_bucket(i, *act, &next, &a, strict);
            let wa = next.ow(0);
            match wa.phase {
                Phase::Fenced => assert_eq!(a.auth().fence(), FenceState::Fenced, "step {i}"),
                Phase::Live => assert!(
                    matches!(
                        a.auth().fence(),
                        FenceState::Live | FenceState::Fencing { .. }
                    ),
                    "step {i}: {:?}",
                    a.auth().fence()
                ),
                _ => {}
            }
            s = next;
        }
        // The end: A is fenced, its second commit stays local and pinned, the
        // bucket chain is B's, and A sent nothing more.
        assert_eq!(s.ow(0).phase, Phase::Fenced);
        let roots: Vec<u64> = a
            .publisher()
            .pins()
            .roots()
            .expect("roots")
            .iter()
            .map(|r| r.commit_seq.0)
            .collect();
        assert_eq!(
            roots,
            vec![second],
            "{mode:?}: the unpublished commit stays pinned"
        );
        assert!(s.bucket.commits[2].is_some_and(|c| c.kind == Kind::Epoch && c.epoch == 2));
        assert_ne!(
            a.rig.env.stored(second),
            a.eng.local_get(second),
            "A's commit never landed"
        );
    }
}
