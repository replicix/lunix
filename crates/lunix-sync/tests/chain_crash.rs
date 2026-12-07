//! Restarts at each durable step of the EPOCH write (M5 crash points).
//!
//! Every acquire raises the epoch (plan 02 M6; the iface table), so a restart
//! is a **new** tenure: it meets the predecessor's EPOCH as a lower-epoch
//! commit, takes it through reconcile (c), and writes its own EPOCH at the
//! next slot. A path that accepted the predecessor's bytes as its own would
//! confirm a tenure with no EPOCH of its epoch.

mod chain_common;

use chain_common::*;
use lunix_format::{CommitSeq, Epoch};
use lunix_iface::store::VolumeDir;
use lunix_iface::sync::ControlCommits;
use lunix_sync::chain::{
    attach_checks, discover_and_verify, raise_pins, ClaimError, EpochClaim, NoPoints,
};
use lunix_testkit::MemStore;

const FIRST: u64 = 2;
const RESTART: u64 = 3;

const POINTS: [&str; 4] = [
    "epoch.before_put",
    "epoch.after_put",
    "epoch.after_local_write",
    "epoch.after_floor",
];

#[test]
fn claim_crash_points_restart_and_claim_once_per_epoch() {
    for mode in MODES {
        for point in POINTS {
            let vol = Vol::new(mode, 7);
            let mut b = Builder::new(vol.codec());
            b.fulls(3, 1);
            let env = Env::new();
            env.seed_all(&b);
            let eng = FakeEngine::with_local(vol.codec(), &b, 3, FIRST);
            let dir = MemStore::new();
            let points = CrashAt::new(point);

            // The first tenure dies at `point`.
            let hold = eng.hold().expect("hold");
            let mut c = EpochClaim::new(
                &eng,
                &env.backend,
                vol.codec(),
                &points,
                volume_uuid(),
                Epoch(FIRST),
            );
            let died = match c.claim(&hold, &eng.tip()) {
                Err(e) => e,
                Ok(claimed) => claimed
                    .raise_pins(&dir, &points)
                    .map(|()| panic!("{point}: the hook did not fire"))
                    .unwrap_err(),
            };
            assert!(
                matches!(died, ClaimError::Injected(_)),
                "{mode:?} {point}: {died:?}"
            );
            drop(hold);

            let landed = point != "epoch.before_put";
            assert_eq!(env.stored(4).is_some(), landed, "{mode:?} {point}: bucket");
            let local = matches!(point, "epoch.after_local_write" | "epoch.after_floor");
            assert_eq!(eng.local_get(4).is_some(), local, "{mode:?} {point}: local");
            assert_eq!(
                dir.rollback_floor().expect("floor").is_some(),
                point == "epoch.after_floor"
            );

            // The restart: a new tenure at a higher epoch.
            let eng2 = eng.restart(RESTART);
            let store = env.fresh_store();
            let (_, v) = discover_and_verify(&store, vol.codec(), &VOLUME_HASH).expect("verifies");
            let (floor, pin) = (
                dir.rollback_floor().expect("floor"),
                dir.local_pins().expect("pins").map_or(0, |p| p.max_epoch),
            );
            let checks = attach_checks(&store, vol.codec(), &VOLUME_HASH, &v, floor.as_ref(), pin)
                .expect("R4");
            raise_pins(&dir, &checks.raise).expect("raise");
            // Reconcile (c): the predecessor's EPOCH goes to the local chain.
            eng2.adopt_from(&env, v.tip.seq.0);
            let hold2 = eng2.hold().expect("hold");
            let mut c2 = EpochClaim::new(
                &eng2,
                &env.backend,
                vol.codec(),
                &NoPoints,
                volume_uuid(),
                Epoch(RESTART),
            );
            let claimed = c2.claim(&hold2, &eng2.tip()).expect("the restart claims");
            claimed.raise_pins(&dir, &NoPoints).expect("raise");

            let want_slot = if landed { 5 } else { 4 };
            assert_eq!(claimed.seq(), CommitSeq(want_slot), "{mode:?} {point}");
            let counts = epoch_commits_per_epoch(&env, vol.codec(), want_slot);
            assert_eq!(
                counts.get(&FIRST).copied().unwrap_or(0),
                usize::from(landed),
                "{mode:?} {point}: {counts:?}"
            );
            assert_eq!(
                counts.get(&RESTART),
                Some(&1),
                "{mode:?} {point}: {counts:?}"
            );
            let (t, v2) = discover_and_verify(&env.fresh_store(), vol.codec(), &VOLUME_HASH)
                .expect("verifies");
            assert_eq!((t.seq, v2.tip_epoch().0), (CommitSeq(want_slot), RESTART));
            assert_eq!(env.stored(want_slot), eng2.local_get(want_slot));
            assert_eq!(
                dir.rollback_floor()
                    .expect("floor")
                    .map(|f| f.max_commit_seq),
                Some(CommitSeq(want_slot))
            );
            assert_eq!(
                dir.local_pins().expect("pins").expect("some").max_epoch,
                RESTART
            );
        }
    }
}
