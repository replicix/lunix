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
use flip::{data_keys, expected_keys, open_run, Local, Run};
use lunix_format::{CryptoMode, FamilyId};
use lunix_iface::sync::AuthorityState;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::ControlCommits;
use lunix_sync::backendadd::{
    open_plan, BackendAdd, AddError, ChainFacts, HeldClass, IntentStore, MemIntentStore, OpenPlan, Phase,
    Progress, CLAIM_POINTS, POINTS,
};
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
            Ok(
                p @ (Progress::Copied { .. }
                | Progress::CopyDone { .. }
                | Progress::CommitsPut { .. }
                | Progress::BarrierAborted { .. }
                | Progress::EpochClaimed { .. }
                | Progress::Stuck { .. }),
            ) => {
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
    // The points of steps 0 to 3: the list up to and including the lease's.
    let end = POINTS
        .iter()
        .position(|p| *p == "backendadd.after_lease")
        .expect("the lease point is listed");
    let early: Vec<&str> = POINTS[..=end].to_vec();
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
        // A restart in `Barrier` runs as `Copying` (S-3).
        Some(Phase::Barrier(m)) => m.window_lo,
        _ => u64::MAX,
    };
    l.v.absorb(r.stop(), 1);
    l.rewire(false);
    l.window_lo = lo;
    l.open()
}

/// How far a cell drives the add.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum To {
    /// The end of 5a: the commits on the bucket, the hold held.
    Commits,
    /// The end of the flip: the own EPOCH installed, held in `Claiming`.
    Epoch,
}

/// Steps the session to the end of `to`; a typed stop is no convergence.
fn drive_to(
    add: &mut BackendAdd,
    l: &Local,
    r: &common::Running,
    to: To,
) -> Result<Progress, AddError> {
    for _ in 0..256 {
        let p = add.step_with(&l.eng(&r.engine))?;
        match (to, p) {
            (To::Commits, Progress::CommitsPut { .. })
            | (To::Epoch, Progress::EpochClaimed { .. }) => return Ok(p),
            (_, Progress::Stuck { reason }) => panic!("stuck: {reason:?}"),
            _ => {}
        }
    }
    panic!("the add did not reach {to:?} in 256 steps");
}

/// What a cell leaves for the checks.
struct Cell {
    l: Local,
    host: lease_common::Host,
    intents: Arc<MemIntentStore>,
    r: common::Running,
}

/// A volume, a session that may be killed at `kill`, a restart if it was, and
/// the add to the end of 5a (the commits on the bucket, the hold held).
fn cell(mode: CryptoMode, kill: Option<(&str, u64)>) -> Cell {
    let (mut l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    if let Some((point, nth)) = kill {
        l.points.kill_at(point, nth);
    }
    let mut add = process(&l, &r, &host, &intents);
    let first = drive_to(&mut add, &l, &r, To::Commits);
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
            // The durable evidence is the intent and the chain: the plan for
            // an open is the unheld one (the barrier is not carried, S-3).
            let facts = ChainFacts::scan(&r.store, &*l.codec(), None)
                .expect("scan")
                .expect("a chain");
            let intent = intents.load().expect("load").expect("an intent");
            let hash = *blake3::hash(&descriptor_bytes(mode)).as_bytes();
            let plan = open_plan(&hash, Some(&intent), &facts).expect("plan");
            assert!(
                matches!(plan, OpenPlan::Unheld { .. }),
                "{mode:?} {point}#{nth}: {plan:?} from {:?}",
                intent.phase()
            );
            r = restart(&mut l, r, &intents);
            l.points.disarm();
        }
        (kill, other) => panic!("{mode:?} {kill:?}: the cell did not die as planned: {other:?}"),
    }
    let mut add = process(&l, &r, &host, &intents);
    drive_to(&mut add, &l, &r, To::Commits)
        .unwrap_or_else(|e| panic!("{mode:?} {kill:?}: the restart: {e}"));
    assert!(
        add.preflight_result().expect("step 0 ran").resumed,
        "{mode:?} {kill:?}: the intent is adopted"
    );
    // The barrier holds the restarted engine again, and 5a is on the bucket.
    assert!(
        matches!(r.engine.hold(), Err(ref e) if e.kind() == lunix_iface::ErrorKind::Busy),
        "{mode:?} {kill:?}: the restart reached the barrier"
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
/// keyring byte for byte, the commits of the chain, and the intent says
/// `Barrier` (the cell ends at 5a, with the hold held). The rows past the flip
/// are added by the commits that add their points.
#[test]
fn add_resume_at_every_crash_point() {
    assert!(!POINTS.is_empty());
    let mut cells = 0u32;
    let mut pending = 0u32;
    for mode in all_modes() {
        // The dry run: how often every point is hit.
        let clean = cell(mode, None);
        let hits: Vec<(&str, u64)> = POINTS
            .iter()
            .filter(|p| !PENDING_C12.contains(p))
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
                let Phase::Barrier(mark) = phase else {
                    panic!("{tag}: {phase:?}");
                };
                // 5a: the chain from its floor to the mark is on the bucket,
                // byte for byte, and nothing sits above it.
                let tip = CommitStore::tip(&c.r.store).expect("tip").expect("commit");
                assert_eq!(mark.tip_n, tip.0, "{tag}");
                let page = c.host.backend.list("commits", None, 1000).expect("list");
                let mut seqs: Vec<u64> = page
                    .entries
                    .iter()
                    .map(|e| {
                        u64::from_str_radix(e.key.rsplit('/').next().expect("name"), 16)
                            .expect("a commit number")
                    })
                    .collect();
                seqs.sort_unstable();
                assert_eq!(seqs.last().copied(), Some(tip.0), "{tag}: above the tip");
                for s in &seqs {
                    let key = c
                        .host
                        .backend
                        .volume_key(&lunix_format::paths::commit(lunix_format::CommitSeq(*s)))
                        .expect("key");
                    assert_eq!(
                        c.host.backend.get(&key, 1 << 24).expect("commit").body.to_vec(),
                        CommitStore::get(&c.r.store, lunix_format::CommitSeq(*s)).expect("local"),
                        "{tag}: commit {s}"
                    );
                }
                for p in POINTS.iter().filter(|p| !PENDING_C12.contains(p)) {
                    assert!(c.l.points.count(p) >= 1, "{tag}: {p} never ran");
                }
                cells += 1;
            }
        }
        // The points past the `EpochPut` intent: killed, the durable evidence
        // checked against the table; the restart is C12's.
        let dry = flip_cell(mode, None);
        for &point in PENDING_C12 {
            let n = dry.points.count(point);
            assert!(n >= 1, "{mode:?}: {point} never ran");
            for nth in [1, n.div_ceil(2), n] {
                flip_cell(mode, Some((point, nth)));
                pending += 1;
            }
        }
    }
    let early = POINTS.len() - PENDING_C12.iter().filter(|p| POINTS.contains(p)).count();
    assert!(cells as usize >= 3 * early, "{cells} cells");
    assert!(
        pending as usize >= 3 * PENDING_C12.len(),
        "{pending} pending cells"
    );
}

/// The points past the `EpochPut` intent. The restart from each needs the
/// resume driver of C12 (held open, `adopt`, own EPOCH, CONFIG); here each is
/// killed on the real engine and the durable evidence and the class `open_plan`
/// gives are checked against the table (15.4). Listed, never skipped silently:
/// the test fails when a point of `POINTS` or `CLAIM_POINTS` is in neither
/// list.
const PENDING_C12: &[&str] = &[
    "backendadd.after_intent_epoch",
    "epoch.before_put",
    "epoch.after_put",
    "epoch.after_local_write",
    "epoch.after_floor",
    "backendadd.after_epoch",
];

#[test]
fn every_point_is_in_the_matrix() {
    let pre: Vec<&str> = POINTS
        .iter()
        .chain(CLAIM_POINTS)
        .copied()
        .filter(|p| !PENDING_C12.contains(p))
        .collect();
    for p in PENDING_C12 {
        assert!(
            POINTS.contains(p) || CLAIM_POINTS.contains(p),
            "{p} is listed pending but is no point"
        );
    }
    assert!(
        pre.iter().all(|p| POINTS.contains(p)),
        "a claim point that is not pending: {pre:?}"
    );
}

/// What the table says a crash at `point` leaves: the class of the held open,
/// whether the bucket holds the EPOCH slot, whether the local chain does.
fn evidence(point: &str) -> (HeldClass, bool, bool) {
    match point {
        "backendadd.after_intent_epoch" | "epoch.before_put" => (HeldClass::A, false, false),
        "epoch.after_put" => (HeldClass::A, true, false),
        "epoch.after_local_write" | "epoch.after_floor" | "backendadd.after_epoch" => {
            (HeldClass::B, true, true)
        }
        other => panic!("{other} has no evidence row"),
    }
}

/// One volume driven through the flip, killed at `kill` (or run to the end).
/// Returns the volume's bench for the counts.
fn flip_cell(mode: CryptoMode, kill: Option<(&str, u64)>) -> Local {
    let (l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    if let Some((point, nth)) = kill {
        l.points.kill_at(point, nth);
    }
    let mut add = process(&l, &r, &host, &intents);
    let res = drive_to(&mut add, &l, &r, To::Epoch);
    let Some((point, nth)) = kill else {
        res.expect("the undisturbed flip");
        drop(add);
        return l;
    };
    let tag = format!("{mode:?} {point}#{nth}");
    let err = res.expect_err(&format!("{tag}: the cell did not kill"));
    assert!(matches!(err, AddError::Point(_)), "{tag}: {err:?}");
    assert!(l.points.killed.load(Ordering::SeqCst), "{tag}: no kill fired");
    drop(add);

    // The hold is leaked, never released (M-3): the volume cannot cut.
    assert!(
        matches!(r.engine.hold(), Err(ref e) if e.kind() == lunix_iface::ErrorKind::Busy),
        "{tag}: the hold was released"
    );
    let intent = intents.load().expect("load").expect("an intent");
    let Phase::EpochPut { mark, lease_epoch } = intent.phase() else {
        panic!("{tag}: {:?}", intent.phase());
    };
    let (class, on_bucket, local) = evidence(point);
    let slot = mark.epoch_slot;
    let at_slot = host
        .backend
        .volume_key(&lunix_format::paths::commit(lunix_format::CommitSeq(slot)))
        .expect("key");
    assert_eq!(
        host.backend.get(&at_slot, 1 << 24).is_ok(),
        on_bucket,
        "{tag}: the bucket's EPOCH slot"
    );
    let tip = CommitStore::tip(&r.store).expect("tip").expect("commit");
    assert_eq!(tip.0 > mark.tip_n, local, "{tag}: the local chain's EPOCH");
    let facts = ChainFacts::scan(&r.store, &*l.codec(), None)
        .expect("scan")
        .expect("a chain");
    let hash = *blake3::hash(&descriptor_bytes(mode)).as_bytes();
    let plan = open_plan(&hash, Some(&intent), &facts).expect("plan");
    assert_eq!(
        plan,
        OpenPlan::Held {
            class,
            mark,
            lease_epoch
        },
        "{tag}"
    );
    assert!(plan.start_held(), "{tag}");
    l
}
