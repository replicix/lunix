//! M9, steps 0 to 3: restart at every crash point the code has converges. The
//! cells are generated from `POINTS`; a cell that does not kill, a point that
//! is never hit and a bucket with an object the sequence does not own each
//! fail the test. The rows of the later steps are added by the commits that
//! add their points.

mod backendadd_common;
mod chain_common;
mod lease_common;
#[path = "backendadd_common/world.rs"]
mod world;

use std::sync::atomic::Ordering;

use backendadd_common::*;
use lunix_format::{CryptoMode, FamilyId};
use lunix_iface::sync::AuthorityState;
use lunix_sync::backendadd::{AddError, IntentStore, Phase, Progress, POINTS};
use world::{Leased, W};

type Failed = Box<(AddError, Option<Leased>)>;

/// Steps 0 to 3 as one process would run them. An error after the lease is won
/// hands the session back (its renewer sleeps on virtual time and must be
/// stopped by the test).
fn drive(w: &W) -> Result<(Leased, bool), Failed> {
    let mut add = w.session();
    let mut resumed = false;
    loop {
        match add.step() {
            Ok(Progress::Preflighted { resumed: r }) => resumed = r,
            Ok(Progress::BucketReady) => {}
            Ok(Progress::Leased) => return Ok((Leased { add }, resumed)),
            Err(e) => {
                let leased = add.authority().is_some();
                return Err(Box::new((e, leased.then_some(Leased { add }))));
            }
        }
    }
}

fn bucket_keys(w: &W) -> Vec<String> {
    let image = chain_common::shared_rt()
        .block_on(w.lr.env.bucket.image())
        .expect("image");
    image.objects().map(|(k, _)| k.to_owned()).collect()
}

fn stored(w: &W, rel: &str) -> Option<Vec<u8>> {
    let key = w.lr.env.backend.volume_key(rel).expect("key");
    w.lr.env
        .backend
        .get(&key, 1 << 20)
        .ok()
        .map(|g| g.body.to_vec())
}

#[test]
fn add_resume_at_every_crash_point_of_steps_0_to_3() {
    assert!(!POINTS.is_empty());
    let mut cells = 0u32;
    for mode in all_modes() {
        for point in POINTS {
            let w = W::new(mode);
            w.local.points.kill_at(point, 1);
            let (err, holder) = match drive(&w) {
                Ok(_) => panic!("{mode:?} {point}: the cell did not kill"),
                Err(f) => *f,
            };
            assert!(
                matches!(err, AddError::Point(_)),
                "{mode:?} {point}: {err:?}"
            );
            assert!(
                w.local.points.killed.load(Ordering::SeqCst),
                "{mode:?} {point}: the kill never fired"
            );
            assert_eq!(w.local.points.count(point), 1, "{mode:?} {point}");
            let lease_won = holder.is_some();
            if let Some(h) = &holder {
                w.stop(h);
            }
            drop(holder);

            // The restart is a new process: same local state, same bucket.
            w.local.points.disarm();
            let (h, resumed) =
                drive(&w).unwrap_or_else(|f| panic!("{mode:?} {point}: restart: {}", f.0));
            assert!(resumed, "{mode:?} {point}: the intent is adopted");
            let i = w.local.intents.load().expect("load").expect("intent");
            assert_eq!(i.phase(), Phase::Begun);
            assert_eq!(
                h.authority().epoch().0,
                if lease_won { 2 } else { 1 },
                "{mode:?} {point}"
            );
            // The bucket holds exactly volume, lease and (not plain) the keyring.
            let keys = bucket_keys(&w);
            let want = if mode == CryptoMode::Plain { 2 } else { 3 };
            assert_eq!(keys.len(), want, "{mode:?} {point}: {keys:?}");
            assert_eq!(
                stored(&w, "volume").as_deref(),
                Some(w.local.descriptor.as_slice())
            );
            if mode != CryptoMode::Plain {
                let key =
                    w.lr.env
                        .backend
                        .keyring_key(&FamilyId([FAMILY_SEED; 16]))
                        .expect("key");
                let got = w.lr.env.backend.get(&key, 1 << 20).expect("keyring");
                assert_eq!(got.body.as_ref(), w.local.keyring.as_slice());
            }
            for p in POINTS {
                assert!(
                    w.local.points.count(p) >= 1,
                    "{mode:?} {point}: {p} never ran"
                );
            }
            w.stop(&h);
            cells += 1;
        }
    }
    assert_eq!(cells as usize, 3 * POINTS.len());
}
