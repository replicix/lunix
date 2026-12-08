//! M9, steps 0 to 3: restart at every crash point the code has converges. The
//! cells are generated from `POINTS` (the points of those steps; the matrix
//! over every point, the copy's included, runs on the real engine in
//! `backendadd_copy.rs`); a cell that does not kill, a point that
//! is never hit and a bucket with an object the sequence does not own each
//! fail the test. The rows of the later steps are added by the commits that
//! add their points.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;
#[path = "backendadd_common/world.rs"]
mod world;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use backendadd_common::*;
use flip::{data_keys, expected_keys, open_run, run_copy, Local, Run};
use lunix_format::{CryptoMode, FamilyId};
use lunix_iface::sync::AuthorityState;
use lunix_sync::backendadd::{AddError, IntentStore, MemIntentStore, Phase, Progress, POINTS};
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
            Ok(p @ (Progress::Copied { .. } | Progress::CopyDone { .. })) => {
                panic!("the copy ran in a steps 0 to 3 cell: {p:?}")
            }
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
    let early: Vec<&str> = POINTS
        .iter()
        .copied()
        .filter(|p| p.starts_with("backendadd."))
        .collect();
    assert!(!early.is_empty());
    let mut cells = 0u32;
    for mode in all_modes() {
        for &point in &early {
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
            for p in &early {
                assert!(
                    w.local.points.count(p) >= 1,
                    "{mode:?} {point}: {p} never ran"
                );
            }
            w.stop(&h);
            cells += 1;
        }
    }
    assert_eq!(cells as usize, 3 * early.len());
}

// ------------------------------------------------- the matrix on the real engine

/// One process: a session over the running engine, on the shared intent record
/// and the shared host.
fn process<'a>(
    l: &'a Local,
    r: &common::Running,
    host: &lease_common::Host,
    intents: &Arc<MemIntentStore>,
) -> Run<'a> {
    let deps = l.add_deps(r, intents.clone(), host, open_space());
    open_run(l, l.add_config(), deps)
}

/// The process dies: the engine stops (a crash right now) and opens again from
/// its images, with the holds from the intent's window, as the stack does.
fn restart(l: &mut Local, r: common::Running, intents: &MemIntentStore) -> common::Running {
    let lo = match intents.load().expect("load").map(|i| i.phase()) {
        Some(Phase::Copying { window_lo }) => window_lo,
        _ => u64::MAX,
    };
    l.v.absorb(r.stop(), 1);
    l.rewire(false);
    l.window_lo = lo;
    l.open()
}

/// What a cell leaves for the checks.
struct Cell {
    l: Local,
    host: lease_common::Host,
    intents: Arc<MemIntentStore>,
    r: common::Running,
}

/// A volume, a session that may be killed at `kill`, a restart if it was, and
/// the copy to its end.
fn cell(mode: CryptoMode, kill: Option<(&str, u64)>) -> Cell {
    let (mut l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    if let Some((point, nth)) = kill {
        l.points.kill_at(point, nth);
    }
    let mut add = process(&l, &r, &host, &intents);
    let first = run_copy(&mut add);
    let mut r = r;
    match (kill, first) {
        (None, Ok(_)) => {
            drop(add);
            return Cell {
                l,
                host,
                intents,
                r,
            };
        }
        (Some((point, nth)), Err(AddError::Point(_))) => {
            assert!(
                l.points.killed.load(Ordering::SeqCst),
                "{mode:?} {point}#{nth}: the kill never fired"
            );
            drop(add);
            r = restart(&mut l, r, &intents);
            l.points.disarm();
        }
        (kill, other) => panic!("{mode:?} {kill:?}: the cell did not die as planned: {other:?}"),
    }
    let mut add = process(&l, &r, &host, &intents);
    run_copy(&mut add).unwrap_or_else(|e| panic!("{mode:?} {kill:?}: the restart: {e}"));
    assert!(
        add.preflight_result().expect("step 0 ran").resumed,
        "{mode:?} {kill:?}: the intent is adopted"
    );
    drop(add);
    Cell {
        l,
        host,
        intents,
        r,
    }
}

/// Restart at every crash point the code has converges (`POINTS` generated, at
/// hits {first, middle, last}): the bucket holds exactly the owed objects, each
/// PUT once (a found object is proved, never put again), `volume` and the
/// keyring byte for byte, and the intent says `Copying`.
#[test]
fn add_resume_at_every_crash_point() {
    assert!(!POINTS.is_empty());
    let mut cells = 0u32;
    for mode in all_modes() {
        // The dry run: how often every point is hit.
        let clean = cell(mode, None);
        let hits: Vec<(&str, u64)> = POINTS
            .iter()
            .map(|&p| {
                let n = clean.l.points.count(p);
                assert!(n >= 1, "{mode:?}: {p} never ran");
                (p, n)
            })
            .collect();
        for (point, n) in hits {
            let mut nths = vec![1, n.div_ceil(2), n];
            nths.dedup();
            for nth in nths {
                let c = cell(mode, Some((point, nth)));
                let tag = format!("{mode:?} {point}#{nth}");
                let deps = c.l.add_deps(&c.r, c.intents.clone(), &c.host, open_space());
                let want = expected_keys(&deps);
                assert!(!want.is_empty(), "{tag}");
                assert_eq!(data_keys(&c.host.backend), want, "{tag}: the owed set");
                for rel in want.keys() {
                    let puts = stack::BucketLog(&c.l.rig.env.bucket).applied(rel).len();
                    assert_eq!(puts, 1, "{tag}: {rel} was PUT {puts} times");
                }
                let volume = c.host.backend.volume_key("volume").expect("key");
                assert_eq!(
                    c.host.backend.get(&volume, 1 << 20).expect("volume").body,
                    descriptor_bytes(mode),
                    "{tag}: volume byte for byte"
                );
                if mode != CryptoMode::Plain {
                    let key = c
                        .host
                        .backend
                        .keyring_key(&FamilyId([FAMILY_SEED; 16]))
                        .expect("key");
                    assert_eq!(
                        c.host.backend.get(&key, 1 << 20).expect("keyring").body,
                        keyring_bytes(mode, true, 9),
                        "{tag}: keyring byte for byte"
                    );
                }
                let phase = c.intents.load().expect("load").expect("intent").phase();
                assert!(matches!(phase, Phase::Copying { .. }), "{tag}: {phase:?}");
                for p in POINTS {
                    assert!(c.l.points.count(p) >= 1, "{tag}: {p} never ran");
                }
                cells += 1;
            }
        }
    }
    assert!(cells as usize >= 3 * POINTS.len(), "{cells} cells");
}
