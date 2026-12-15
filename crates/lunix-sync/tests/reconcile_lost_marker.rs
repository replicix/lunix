//! M17 A2c (review P8): the offline reconcile replaces the local timeline and
//! unlinks `state/gc/condemned` (it belongs to the old timeline), but it keeps
//! the two files that say what the list's absence means: `state/gc/tenure`
//! (the volume has had a backend tenure) and `state/gc/lost` (the marker).
//! With a tenure record, the absent list is a lost one, which the next
//! attach's `Engine::open` marks (`lunix-engine`'s `lost_marker`,
//! `absent_after_a_backend_tenure_is_lost`); a reconcile that dropped the
//! record would make that absent list "nothing" and fail open. The cost is the
//! evictor's absence for the whole next tenure (S7).
//!
//! Over the real offline reconcile on a real volume directory; the next open
//! is read as the engine reads it (the store's three answers), not run
//! (approximation, stated: the engine side is pinned in its own test).

mod chain_common;
mod lease_common;
mod publish_common;

#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/reconcile.rs"]
mod fx;
#[path = "import_common/policy.rs"]
mod policy;

use lunix_format::CryptoMode;
use lunix_iface::store::{CondemnedState, GcStateStore};
use lunix_sync::reconcile::OfflineOutcome;

use fx::*;

const CHUNK: u32 = 16_384;

fn reconcile_with(tenure: bool, marker: bool) -> (std::path::PathBuf, Bucket) {
    let w = Bucket::new(CryptoMode::Plain, CHUNK);
    let s = setup(&w, w.dir.path(), Scene::DivergedFull);
    seed_state(&w, &s.dir);
    let gc = s.dir.join("state/gc");
    if tenure {
        std::fs::write(gc.join("tenure"), b"").expect("the tenure record");
    }
    if marker {
        std::fs::write(gc.join("lost"), b"").expect("the marker");
    }
    assert!(gc.join("condemned").exists(), "the old list is seeded");
    let v = window(&w);
    let probe = Watch::new(&s.dir, None);
    match run_offline(&w, &s.dir, &v, &s.below, &probe).expect("offline") {
        OfflineOutcome::Done { .. } => {}
        OfflineOutcome::NotNeeded(_) => panic!("the offline steps ran"),
    }
    (s.dir, w)
}

#[test]
fn reconcile_keeps_the_tenure_record_and_the_marker() {
    let (dir, w) = reconcile_with(true, true);
    let gc = dir.join("state/gc");
    assert!(
        !gc.join("condemned").exists(),
        "the old timeline's list went"
    );
    assert!(gc.join("tenure").exists(), "the tenure record stays");
    assert!(gc.join("lost").exists(), "the marker stays");
    let vol = build::open_volume(&w, &dir);
    assert_eq!(
        vol.condemned_state().expect("state"),
        CondemnedState::Absent
    );
    assert!(vol.backend_tenure().expect("tenure"));
    assert!(vol.list_lost().expect("marker"));
}

/// The tenure record alone: the list is absent and a backend tenure happened,
/// which is exactly what the next `Engine::open` reads as lost and marks.
#[test]
fn reconcile_with_a_tenure_record_leaves_what_the_next_open_reads_as_lost() {
    let (dir, w) = reconcile_with(true, false);
    let vol = build::open_volume(&w, &dir);
    let absent = vol.condemned_state().expect("state") == CondemnedState::Absent;
    let tenure = vol.backend_tenure().expect("tenure");
    assert!(
        absent && tenure,
        "absent list after a tenure is what the engine marks as lost"
    );
    assert!(
        !vol.list_lost().expect("marker"),
        "the reconcile wrote no marker: the next attach does"
    );
}

/// No tenure record, no marker: a fresh import's reconcile leaves an absent
/// list that is nothing, and invents neither file.
#[test]
fn reconcile_of_a_volume_with_no_backend_life_invents_nothing() {
    let (dir, w) = reconcile_with(false, false);
    let vol = build::open_volume(&w, &dir);
    assert!(!vol.backend_tenure().expect("tenure"));
    assert!(!vol.list_lost().expect("marker"));
}
