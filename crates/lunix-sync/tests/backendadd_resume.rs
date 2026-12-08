//! M9: restart at every crash point the code has converges. The cells are
//! generated from `POINTS`. `add_resume_at_every_crash_point_of_steps_0_to_3`
//! checks the buckets of the points of steps 0 to 3 on a bench with no engine;
//! `add_resume_at_every_crash_point` runs every point, those included, on the
//! real engine and **drives each restart to a finished, verified volume**
//! (review 28 S6); a cell that does not kill, a point that is never hit and a
//! bucket with an object the sequence does not own each fail the test.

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
use flip::{data_keys, expected_keys, open_run, reopen, resumed_session, wait_tip, Local, Run};
use lunix_format::commit::{BackendState, Commit};
use lunix_format::CommitSeq;
use lunix_format::{CryptoMode, FamilyId};
use lunix_iface::store::CommitStore;
use lunix_iface::sync::AuthorityState;
use lunix_iface::sync::{ControlCommits, FenceState};
use lunix_sync::backendadd::{
    open_plan, AddError, BackendAdd, ChainFacts, Finished, HeldClass, IntentStore, MemIntentStore,
    OpenPlan, Phase, Progress, StoreRole, CLAIM_POINTS, POINTS,
};
use lunix_sync::chain::discover_and_verify;
use lunix_sync::lease::Authority;
use lunix_sync::publish::PublishState;
use std::time::Duration;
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
                | Progress::ConfigInstalled { .. }
                | Progress::Done { .. }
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
    /// The end of the add: the CONFIG installed, the lease confirmed, the
    /// publisher live, the hold dropped, the intent cleared.
    Done,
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
            (To::Commits, Progress::CommitsPut { .. }) | (To::Done, Progress::Done { .. }) => {
                return Ok(p)
            }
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
    let mut converged = 0u32;
    let mut ended = 0u32;
    let mut finished: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for mode in all_modes() {
        // The dry run: how often every point is hit.
        let clean = cell(mode, None);
        let hits: Vec<(&str, u64)> = POINTS
            .iter()
            .filter(|p| is_early(p))
            .map(|&p| {
                let n = clean.l.points.count(p);
                assert!(n >= 1, "{mode:?}: {p} never ran");
                (p, n)
            })
            .collect();
        for (point, n) in hits {
            for nth in nths(n) {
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
                        c.host
                            .backend
                            .get(&key, 1 << 24)
                            .expect("commit")
                            .body
                            .to_vec(),
                        CommitStore::get(&c.r.store, lunix_format::CommitSeq(*s)).expect("local"),
                        "{tag}: commit {s}"
                    );
                }
                for p in POINTS.iter().filter(|p| is_early(p)) {
                    assert!(c.l.points.count(p) >= 1, "{tag}: {p} never ran");
                }
                // And on to a finished, verified volume (review 28 S6): the
                // restart past 5a, the flip, the CONFIG, the lease, the end.
                let Cell {
                    mut l,
                    host,
                    intents,
                    r,
                } = c;
                converge(&mut l, r, &host, &intents, &tag, point);
                finished.insert(point);
                cells += 1;
            }
        }
        // The points past the `EpochPut` intent: killed, the durable evidence
        // checked against the table, then the restart the plan prescribes
        // and its convergence.
        let dry = flip_cell(mode, None);
        for point in late_points() {
            let n = dry.points.count(point);
            assert!(n >= 1, "{mode:?}: {point} never ran");
            for nth in nths(n) {
                flip_cell(mode, Some((point, nth)));
                converged += 1;
            }
        }
        let n = dry.points.count(FINAL_POINT);
        assert!(n >= 1, "{mode:?}: {FINAL_POINT} never ran");
        for nth in nths(n) {
            flip_cell(mode, Some((FINAL_POINT, nth)));
            ended += 1;
        }
    }
    let late = late_points().len();
    let early = POINTS.len() - (late - CLAIM_POINTS.len()) - 1;
    assert!(cells as usize >= 3 * early, "{cells} cells");
    // Every early point's restart ended in a finished, verified volume.
    for p in POINTS.iter().filter(|p| is_early(p)) {
        assert!(finished.contains(p), "{p}: no restart finished the add");
    }
    // Hits `{first, middle, last}` without repeats: the cells of a point hit
    // once are one cell, so the counts are lower bounds.
    assert!(
        converged as usize >= late,
        "{converged} late cells converged"
    );
    assert!(ended >= 3, "{ended} cells ended at the last point");
}

/// The hits of a point a matrix kills at: the first, the middle and the last,
/// each once.
fn nths(n: u64) -> Vec<u64> {
    let mut v = vec![1, n.div_ceil(2), n];
    v.dedup();
    v
}

/// The point after which no restart is needed.
const FINAL_POINT: &str = "backendadd.after_done";

/// The first point past the `EpochPut` intent: from it on a restart is the
/// resume driver's, not step 0's.
const FIRST_LATE: &str = "backendadd.after_intent_epoch";

/// True for the points of steps 0 to 5a (the cells that end at 5a).
fn is_early(p: &str) -> bool {
    let from = POINTS
        .iter()
        .position(|q| *q == FIRST_LATE)
        .expect("the first late point is listed");
    POINTS
        .iter()
        .position(|q| *q == p)
        .is_some_and(|i| i < from)
}

/// Every point past the `EpochPut` intent, M5's claim points included, but not
/// the last one: each is killed and restarted to convergence. Generated from
/// `POINTS` and `CLAIM_POINTS`, never listed by hand.
fn late_points() -> Vec<&'static str> {
    POINTS
        .iter()
        .chain(CLAIM_POINTS)
        .copied()
        .filter(|p| !is_early(p) && *p != FINAL_POINT)
        .collect()
}

#[test]
fn every_point_is_in_the_matrix() {
    let all: Vec<&str> = POINTS.iter().chain(CLAIM_POINTS).copied().collect();
    let early = all.iter().filter(|p| is_early(p)).count();
    let late = late_points().len();
    assert!(early > 0 && late > 0, "both halves exist");
    // The last point is the one that needs no restart.
    assert_eq!(early + late + 1, all.len(), "{all:?}");
    assert!(POINTS.contains(&FINAL_POINT));
    // Every late point has a row in the table of evidence (it panics for one
    // that has none).
    for p in late_points() {
        let _ = evidence(p);
    }
    assert_eq!(
        late,
        11,
        "the late points of the resume table: {:?}",
        late_points()
    );
}

/// What the table says a crash at a point leaves.
struct Evidence {
    plan: Expect,
    epoch_on_bucket: bool,
    epoch_local: bool,
    config_on_bucket: bool,
    config_local: bool,
    /// The control hold is leaked (the process death keeps it) rather than free.
    hold_kept: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    Held(HeldClass),
    Finish,
    NoAdd,
}

fn evidence(point: &str) -> Evidence {
    let ev = |plan, e_b, e_l, c_b, c_l, hold_kept| Evidence {
        plan,
        epoch_on_bucket: e_b,
        epoch_local: e_l,
        config_on_bucket: c_b,
        config_local: c_l,
        hold_kept,
    };
    let a = Expect::Held(HeldClass::A);
    let b = Expect::Held(HeldClass::B);
    match point {
        "backendadd.after_intent_epoch" | "epoch.before_put" => {
            ev(a, false, false, false, false, true)
        }
        "epoch.after_put" => ev(a, true, false, false, false, true),
        "epoch.after_local_write" | "epoch.after_floor" | "backendadd.after_epoch" => {
            ev(b, true, true, false, false, true)
        }
        "backendadd.after_intent_config" => ev(b, true, true, false, false, true),
        "backendadd.after_config_put" => ev(b, true, true, true, false, true),
        "backendadd.after_config" | "backendadd.after_confirm" => {
            ev(Expect::Finish, true, true, true, true, true)
        }
        "backendadd.after_mode" => ev(Expect::Finish, true, true, true, true, false),
        "backendadd.after_done" => ev(Expect::NoAdd, true, true, true, true, false),
        other => panic!("{other} has no evidence row"),
    }
}

fn lease_epoch_of(phase: Phase) -> Option<u64> {
    match phase {
        Phase::EpochPut { lease_epoch, .. }
        | Phase::ConfigPut { lease_epoch, .. }
        | Phase::Finishing { lease_epoch, .. } => Some(lease_epoch),
        Phase::Begun | Phase::Copying { .. } | Phase::Barrier(_) | Phase::Aborted => None,
    }
}

/// One volume driven through the whole add, killed at `kill` (or run to the
/// end). Returns the volume's bench for the counts.
fn flip_cell(mode: CryptoMode, kill: Option<(&str, u64)>) -> Local {
    let (mut l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    if let Some((point, nth)) = kill {
        l.points.kill_at(point, nth);
    }
    let mut add = process(&l, &r, &host, &intents);
    let res = drive_to(&mut add, &l, &r, To::Done);
    let Some((point, nth)) = kill else {
        res.expect("the undisturbed add");
        drop(add);
        assert_seam_once(&l, &format!("{mode:?} undisturbed"), true);
        return l;
    };
    let tag = format!("{mode:?} {point}#{nth}");
    let err = res.expect_err(&format!("{tag}: the cell did not kill"));
    assert!(matches!(err, AddError::Point(_)), "{tag}: {err:?}");
    assert!(
        l.points.killed.load(Ordering::SeqCst),
        "{tag}: no kill fired"
    );
    drop(add);

    let ev = evidence(point);
    // The hold: leaked while the intent is past the point of no return (M-3),
    // free once it was dropped.
    assert_eq!(
        matches!(r.engine.hold(), Err(ref e) if e.kind() == lunix_iface::ErrorKind::Busy),
        ev.hold_kept,
        "{tag}: the control hold"
    );
    let intent = intents.load().expect("load");
    let tip = CommitStore::tip(&r.store).expect("tip").expect("commit");
    let facts = ChainFacts::scan(&r.store, &*l.codec(), None)
        .expect("scan")
        .expect("a chain");
    let hash = *blake3::hash(&descriptor_bytes(mode)).as_bytes();
    let plan = open_plan(&hash, intent.as_ref(), &facts).expect("plan");
    let on_bucket = |seq: u64| {
        let key = host
            .backend
            .volume_key(&lunix_format::paths::commit(lunix_format::CommitSeq(seq)))
            .expect("key");
        host.backend.get(&key, 1 << 24).is_ok()
    };
    let phase = intent.as_ref().map(|i| i.phase());
    // The chain's own slots: the EPOCH follows the barrier's tip, the CONFIG
    // the EPOCH.
    let (epoch_slot, config_slot) = match phase.and_then(|p| p.mark().copied()) {
        Some(m) => (m.epoch_slot, m.epoch_slot + 1),
        None => {
            // After `after_done` no record is left: the chain says where they are.
            let config = facts.tip_seq.0;
            (config - 1, config)
        }
    };
    assert_eq!(
        on_bucket(epoch_slot),
        ev.epoch_on_bucket,
        "{tag}: EPOCH on the bucket"
    );
    assert_eq!(
        on_bucket(config_slot),
        ev.config_on_bucket,
        "{tag}: CONFIG on the bucket"
    );
    assert_eq!(
        tip.0 >= epoch_slot,
        ev.epoch_local,
        "{tag}: the local EPOCH"
    );
    assert_eq!(
        tip.0 >= config_slot,
        ev.config_local,
        "{tag}: the local CONFIG"
    );
    match (ev.plan, plan.clone()) {
        (
            Expect::Held(class),
            OpenPlan::Held {
                class: got,
                mark,
                lease_epoch,
            },
        ) => {
            assert_eq!(class, got, "{tag}");
            let p = phase.expect("an intent");
            assert_eq!(p.mark(), Some(&mark), "{tag}");
            assert_eq!(lease_epoch_of(p), Some(lease_epoch), "{tag}");
        }
        (Expect::Finish, OpenPlan::Finish) | (Expect::NoAdd, OpenPlan::NoAdd) => {}
        (want, got) => panic!("{tag}: wanted {want:?}, the plan is {got:?}"),
    }
    assert_eq!(
        plan.start_held(),
        matches!(ev.plan, Expect::Held(_)),
        "{tag}"
    );
    if point == FINAL_POINT {
        // Nothing to restart: no record, and the bucket is a volume another
        // host can discover: the chain verifies up to the CONFIG.
        assert!(intent.is_none(), "{tag}: the intent is cleared");
        assert_seam_once(&l, &tag, true);
        let volume_hash = l.codec().object_hash(&descriptor_bytes(mode));
        let (found, verified) = lunix_sync::chain::discover_and_verify(
            &l.rig.env.fresh_store(),
            &*l.codec(),
            &volume_hash,
        )
        .unwrap_or_else(|e| panic!("{tag}: the bucket does not verify: {e}"));
        assert_eq!(found.seq.0, config_slot, "{tag}");
        assert_eq!(verified.tip.seq.0, config_slot, "{tag}");
    } else {
        converge(&mut l, r, &host, &intents, &tag, point);
    }
    l
}

/// Step 6 ran exactly once over the whole cell, whichever process ran it: after
/// the CONFIG was local and `backendadd.after_mode` was hit, before the intent
/// went, with the role of a request without `--keep-store`.
///
/// `after_mode_first`: the add that ran step 6 had hit `after_mode` itself (a
/// class C restart of an earlier crash point runs step 6 without it).
fn assert_seam_once(l: &Local, tag: &str, after_mode_first: bool) {
    let calls = l.eviction.calls();
    assert_eq!(calls.len(), 1, "{tag}: the eviction seam ran {calls:?}");
    let c = calls[0];
    assert_eq!(c.role, StoreRole::Cache, "{tag}");
    assert!(c.config_is_tip, "{tag}: the CONFIG was local at the call");
    if after_mode_first {
        assert!(c.after_mode_hits >= 1, "{tag}: after_mode had not been hit");
    }
    assert!(c.intent_present, "{tag}: the intent was gone at the call");
}

/// Ends a finished add on virtual time, also when an assertion fails first.
struct Ending<'a> {
    l: &'a Local,
    f: Option<Finished>,
    lease: Option<Authority>,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        if let Some(Finished {
            authority,
            publisher,
            ..
        }) = self.f.take()
        {
            stack::with_clock_kick(&self.l.rig.clock, || publisher.shutdown());
            self.l.pumped(|| authority.stop_renewer());
        }
        if let Some(a) = self.lease.take() {
            self.l.pumped(|| a.stop_renewer());
        }
    }
}

/// The restart the plan prescribes (a resume past the flip, a fresh start
/// before it), driven to the end, and what convergence means: the intent is cleared, the bucket's chain verifies up to the last
/// commit, the hold is free, a held resume ends with a live authority and a
/// live publisher that confirmed the chain, and no commit slot of the bucket
/// was written twice or holds other bytes than the local chain.
fn converge(
    l: &mut Local,
    r: common::Running,
    host: &lease_common::Host,
    intents: &Arc<MemIntentStore>,
    tag: &str,
    point: &str,
) {
    l.points.disarm();
    let mut re = reopen(l, r, host, intents);
    let l: &Local = l;
    let mode = l.mode;
    let (end, last, config_version) = match re.plan.clone() {
        // A held open resumes; a crash before the flip restarts as a fresh
        // start from the intent (the early cells, review 28 S6).
        OpenPlan::Held { .. } | OpenPlan::Unheld { .. } | OpenPlan::NoAdd => {
            let mut add = if matches!(re.plan, OpenPlan::Held { .. }) {
                resumed_session(l, &mut re, host, intents)
            } else {
                process(l, &re.r, host, intents)
            };
            drive_to(&mut add, l, &re.r, To::Done)
                .unwrap_or_else(|e| panic!("{tag}: the restart did not converge: {e}"));
            let finished = add
                .finish()
                .unwrap_or_else(|_| panic!("{tag}: not finished"));
            let config_slot = finished.config_slot.0;
            let end = Ending {
                l,
                f: Some(finished),
                lease: None,
            };
            let f = end.f.as_ref().expect("finished");
            assert_eq!(
                f.authority.fence(),
                FenceState::Live,
                "{tag}: authority live"
            );
            assert_eq!(
                f.publisher.state(),
                PublishState::Live,
                "{tag}: publisher live"
            );
            // The publisher confirms the EPOCH and the CONFIG by GET.
            assert_eq!(
                wait_tip(l, &f.publisher, CommitSeq(config_slot)),
                Ok(()),
                "{tag}: the publisher confirmed the chain up to the CONFIG"
            );
            (end, config_slot, true)
        }
        OpenPlan::Finish => {
            // The attach path (M13) is not M9's: the add only finished.
            let tip = CommitStore::tip(&re.r.store)
                .expect("tip")
                .expect("a commit");
            let end = Ending {
                l,
                f: None,
                lease: re.auth.take(),
            };
            (end, tip.0, false)
        }
    };
    assert!(
        intents.load().expect("load").is_none(),
        "{tag}: the intent is cleared"
    );
    let finish_only = matches!(re.plan, OpenPlan::Finish) && point != "backendadd.after_mode";
    assert_seam_once(l, tag, !finish_only);
    assert!(
        re.r.engine.hold().is_ok(),
        "{tag}: the control hold is free"
    );
    // The bucket is a volume another host verifies, up to the last commit.
    let volume_hash = l.codec().object_hash(&descriptor_bytes(mode));
    let (found, verified) =
        discover_and_verify(&l.rig.env.fresh_store(), &*l.codec(), &volume_hash)
            .unwrap_or_else(|e| panic!("{tag}: the bucket does not verify: {e}"));
    assert_eq!(found.seq.0, last, "{tag}: the bucket's tip");
    assert_eq!(verified.tip.seq.0, last, "{tag}: the verified tip");
    // No slot was written twice, none holds other bytes than the local chain.
    let page = host.backend.list("commits", None, 1000).expect("list");
    let mut slots = 0u32;
    for e in &page.entries {
        let name = e.key.rsplit('/').next().expect("name");
        let seq = u64::from_str_radix(name, 16).expect("a commit number");
        let rel = lunix_format::paths::commit(CommitSeq(seq));
        assert_eq!(
            stack::BucketLog(&l.rig.env.bucket).applied(&rel).len(),
            1,
            "{tag}: slot {seq} was written more than once"
        );
        let key = host.backend.volume_key(&rel).expect("key");
        assert_eq!(
            host.backend
                .get(&key, 1 << 24)
                .expect("commit")
                .body
                .to_vec(),
            CommitStore::get(&re.r.store, CommitSeq(seq)).expect("local commit"),
            "{tag}: slot {seq} differs from the local chain"
        );
        slots += 1;
    }
    assert!(slots > 0, "{tag}: the bucket holds commits");
    // The CONFIG: version 1 for a first add, newest + 1 after a CONFIG of the
    // dead tenure was adopted (it was on the bucket at a crash after its PUT).
    if config_version {
        let bytes = CommitStore::get(&re.r.store, CommitSeq(last)).expect("the CONFIG");
        let Commit::Config(c) = l
            .codec()
            .open_commit(CommitSeq(last), &bytes)
            .expect("opens")
        else {
            panic!("{tag}: the last commit is not a CONFIG");
        };
        let want = if point == "backendadd.after_config_put" {
            2
        } else {
            1
        };
        assert_eq!(c.config_version, want, "{tag}: config_version");
        assert_eq!(c.backends.len(), 1, "{tag}");
        assert_eq!(c.backends[0].state, BackendState::InSync, "{tag}");
    }
    drop(end);
    let _ = re.r.stop();
}

/// Matrix cell `lease_expiry_in_park` (15.4): the flip is done, the writes
/// park in `Claiming`, and the lease runs out before the CONFIG is installed
/// (the renewer is gone and the clock moves past validity and grace). The
/// parked write ends with `EROFS`, one way until a restart, the hold is kept
/// and nothing is installed; the restart is class B and converges.
#[test]
fn lease_expiry_in_park() {
    use lunix_iface::block::IoOp;
    for mode in all_modes() {
        let (mut l, mut r) = Local::with_data(mode);
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let tag = format!("{mode:?} lease_expiry_in_park");
        {
            let mut add = process(&l, &r, &host, &intents);
            let mut slot = None;
            for _ in 0..256 {
                if let Progress::EpochClaimed { seq } = add
                    .step_with(&l.eng(&r.engine))
                    .unwrap_or_else(|e| panic!("{tag}: {e}"))
                {
                    slot = Some(seq);
                    break;
                }
            }
            let slot = slot.unwrap_or_else(|| panic!("{tag}: the flip did not end"));
            let parked = r.submit(
                0,
                IoOp::Write,
                true,
                0,
                flip::CS,
                &common::pattern(5, flip::CS as usize),
            );
            for _ in 0..50 {
                r.pump();
            }
            assert!(!r.is_done(parked), "{tag}: a write parks in Claiming");
            // The lease runs out: no renewal reaches the bucket any more.
            let authority = add.authority().cloned().expect("lease");
            l.pumped(|| authority.stop_renewer());
            l.rig.clock.advance(Duration::from_secs(10_000 + 31));
            assert_eq!(authority.fence(), FenceState::Fenced, "{tag}");
            let status = r.wait(&[parked]);
            assert_eq!(
                status[0].0.errno(),
                Some(30),
                "{tag}: the parked write gets EROFS"
            );
            // `Held` is judged before the lease: it says the hold is in force
            // although the engine is fenced (a fenced engine refuses a new
            // hold as read-only whoever has the old one).
            assert_eq!(
                r.engine.commit_now(true).expect("held"),
                lunix_engine::CommitOutcome::Held,
                "{tag}: the hold is kept"
            );
            assert!(add.status().held, "{tag}: the session keeps it");
            assert_eq!(
                CommitStore::tip(&r.store).expect("tip"),
                Some(CommitSeq(slot)),
                "{tag}: nothing but the EPOCH is local"
            );
            // The process dies here; the session's drop leaks the hold.
        }
        converge(&mut l, r, &host, &intents, &tag, "lease_expiry_in_park");
    }
}
