//! M7: restart at every crash point converges to the bucket's truth (first,
//! middle, last hit), at the fault store's "applied, process dead" points
//! (S-7), and the list of points is the list the code has (N-5).
//!
//! The matrix measures what it claims: a cell that does not kill, a workload
//! that fails for another reason than the kill, a probe that never evaluated
//! and a loop that ends before the counted number of PUTs all fail the test.

mod chain_common;
mod lease_common;
mod publish_common;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::{CommitSeq, CryptoMode, Epoch};
use lunix_gc::remote::ports::{Gen, RepairAnswer};
use lunix_gc::ObjectRef;
use lunix_iface::gc::DeleteFence;
use lunix_iface::store::GcStateStore;
use lunix_iface::{Error, Result};
use lunix_s3fault::{CrashPoint, OpKind};
use lunix_sync::publish::{LocalVerify, ObjRef, PublishState, POINTS};
use publish_common::*;

const EVIDENCE: &[u8] = b"{\"time\":1,\"action\":\"delete\"}\n";

/// Hits that depend on timing (one `head` per virtual second): only the first
/// is a cell.
const TIMING: &[&str] = &["sync.head.after_put"];

/// A run is named by every later commit; the publisher forgets a published
/// object once no queued commit names it, so whether a run is dispatched
/// again (HEAD finds it, the point is evaluated once more) depends on whether
/// the next commit was queued before the previous one was published. Only the
/// first upload of each distinct run is certain: that many hits are a cell.
const REPEATS: &[&str] = &["sync.upload.after_run"];

/// The whole-file check before a repair PUT: an object the volume holds
/// verifies, one it does not is `NotFound`.
struct Verify(Arc<MemObjects>);

impl LocalVerify for Verify {
    fn verify(&self, obj: ObjRef) -> Result<()> {
        if self.0.contains(obj) {
            Ok(())
        } else {
            Err(Error::NotFound {
                what: "local object",
            })
        }
    }
}

fn install_verify(w: &World) {
    w.publisher()
        .set_repair_verify(Arc::new(Verify(w.objs.clone())))
        .expect("the check is installed while idle");
}

/// The repair targets of the workload: the last FULL's segment and map pack,
/// deleted from the bucket after everything was published, as a landed DELETE
/// the collector found referenced would have left them.
fn repair_targets(w: &World, last: u64) -> Vec<ObjRef> {
    let names = w.names(last);
    let obj_of = |key: &str| {
        let (kind, hex) = key.split_once('/').expect("a key");
        let id =
            lunix_format::ObjId::from_raw(u64::from_str_radix(hex, 16).expect("hex")).expect("id");
        match kind {
            "segments" => Some(ObjRef::Segment(id)),
            "map" => Some(ObjRef::MapPack(id)),
            _ => None,
        }
    };
    let targets: Vec<ObjRef> = names.iter().filter_map(|k| obj_of(k)).collect();
    assert!(
        targets.len() >= 2,
        "the last FULL names a segment and a map pack: {names:?}"
    );
    targets
}

fn gc_ref(o: ObjRef) -> ObjectRef {
    match o {
        ObjRef::Segment(id) => ObjectRef::Segment(id),
        ObjRef::MapPack(id) => ObjectRef::Pack(id),
        ObjRef::IndexRun(id) => ObjectRef::Run(id),
        ObjRef::Evidence(_) => panic!("evidence is not repaired"),
    }
}

fn delete_on_bucket(w: &World, obj: ObjRef) {
    let key = w
        .rig
        .env
        .backend
        .volume_key(&obj.key().expect("key"))
        .expect("volume key");
    let fence = DeleteFence {
        epoch: Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    w.rig.env.backend.delete(&key, &fence).expect("delete");
}

#[derive(Debug)]
enum Run {
    Done,
    Died,
    Failed(String),
}

/// An old tenure's backlog (4, 5, 6 at epoch 1, local only), one evidence
/// object, then the attach's `open`.
fn prepare(w: &mut World) {
    w.feed_as(1, Feed::default(), false);
    w.feed_as(
        1,
        Feed {
            segs: 2,
            ..Feed::default()
        },
        false,
    );
    w.feed_as(1, Feed::default(), false);
    w.objs.put(ObjRef::Evidence(1), EVIDENCE.to_vec());
    w.store.put_evidence(1, EVIDENCE).expect("evidence");
    w.open();
    install_verify(w);
}

fn is_dead(w: &World) -> bool {
    w.points.killed.load(Ordering::SeqCst)
        || matches!(w.publisher().state(), PublishState::Dead)
        || w.host.handle.is_dead()
}

/// The workload after `open`: begin, drain the backlog, claim, three live
/// FULLs, until everything is published (head and evidence too), the process
/// dies, or something else goes wrong (reported, never swallowed).
fn drive(w: &mut World, repaired: &mut Vec<ObjRef>) -> Run {
    let start = Instant::now();
    let fail = |w: &World, what: String| {
        if is_dead(w) {
            Run::Died
        } else {
            Run::Failed(what)
        }
    };
    if let Err(e) = w.begin(3) {
        return fail(w, format!("begin: {e}"));
    }
    let tip = w.eng.local_tip();
    loop {
        match w
            .publisher()
            .drain(CommitSeq(tip), Duration::from_millis(100))
        {
            Ok(lunix_sync::publish::Drained::Done) => break,
            Ok(_) => {}
            Err(e) => return fail(w, format!("drain: {e}")),
        }
        if is_dead(w) {
            return Run::Died;
        }
        if start.elapsed() > Duration::from_secs(60) {
            return Run::Failed("drain timed out".into());
        }
    }
    let claimed = match w.claim() {
        Ok(c) => c,
        Err(e) => return fail(w, format!("claim: {e}")),
    };
    w.auth().confirm(claimed.token()).expect("confirm");
    if let Err(e) = w.publisher().confirm(claimed.token()) {
        return fail(w, format!("confirm: {e}"));
    }
    for _ in 0..3 {
        w.feed(Feed::default());
    }
    let last = w.eng.local_tip();
    loop {
        let st = w.publisher().status();
        if st.authority_tip.is_some_and(|t| t.0 >= last)
            && st.counters.head_put >= 1
            && st.counters.evidence_put >= 1
        {
            return repair_phase(w, last, repaired, start);
        }
        if is_dead(w) {
            return Run::Died;
        }
        if let PublishState::Stopped(r) = w.publisher().state() {
            return Run::Failed(format!("stopped: {r}"));
        }
        if start.elapsed() > Duration::from_secs(60) {
            return Run::Failed(format!("timed out at {st:?}"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The repair of two objects the bucket lost after everything was published:
/// the collector's ask, repeated until `Done` (or the kill). `repaired` names
/// the targets from the moment they are deleted, so a restart finishes them.
fn repair_phase(w: &mut World, last: u64, repaired: &mut Vec<ObjRef>, start: Instant) -> Run {
    let targets = repair_targets(w, last);
    for o in &targets {
        delete_on_bucket(w, *o);
        repaired.push(*o);
    }
    let sink = w.publisher().repair_sink();
    loop {
        let mut done = 0;
        for o in &targets {
            if sink.repair(gc_ref(*o), Gen(0), Duration::ZERO) == RepairAnswer::Done {
                done += 1;
            }
        }
        if done == targets.len() {
            return Run::Done;
        }
        if is_dead(w) {
            return Run::Died;
        }
        if let PublishState::Stopped(r) = w.publisher().state() {
            return Run::Failed(format!("stopped in the repair: {r}"));
        }
        if start.elapsed() > Duration::from_secs(60) {
            return Run::Failed("the repair timed out".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// After a kill: a new tenure on the same local state and the same bucket.
fn restart_and_converge(
    w: &mut World,
    pre: &std::collections::HashSet<String>,
    repaired: &[ObjRef],
    label: &str,
) {
    w.crash();
    w.open();
    install_verify(w);
    let inv = w.invariant_probe(w.bucket_tip());
    let k = w.bucket_tip();
    // Reconcile (c): the bucket holds an EPOCH the dead process never
    // installed locally (bucket first): the local chain adopts it.
    if k > w.eng.local_tip() {
        w.eng.adopt_from(&w.rig.env, k);
    }
    w.begin(k)
        .unwrap_or_else(|e| panic!("{label}: begin({k}): {e}"));
    let tip = w.eng.local_tip();
    let d = w
        .drain(tip)
        .unwrap_or_else(|e| panic!("{label}: drain: {e}"));
    assert_eq!(d, lunix_sync::publish::Drained::Done, "{label}");
    let claimed = w.go_live();
    assert_eq!(
        claimed.seq().0,
        tip + 1,
        "{label}: the EPOCH follows the backlog"
    );
    w.assert_chains_equal();
    // The collector's next ask finishes a repair the kill cut short: every
    // object it was asked about is on the bucket at the end.
    let sink = w.publisher().repair_sink();
    for o in repaired {
        let begun = Instant::now();
        while sink.repair(gc_ref(*o), Gen(0), Duration::ZERO) != RepairAnswer::Done {
            assert!(
                begun.elapsed() < Duration::from_secs(30),
                "{label}: the repair of {o:?} never finished: {:?}",
                w.publisher().state()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            w.bucket_keys().contains(&o.key().expect("key")),
            "{label}: {o:?} is on the bucket after the repair"
        );
    }
    // A store check, not a publisher check: a create-only slot is applied at
    // most once whatever the publisher does.
    let ops = w.rig.env.bucket.ops();
    let mut per: BTreeMap<String, usize> = BTreeMap::new();
    for o in ops.iter().filter(|o| o.applied && o.kind == OpKind::Put) {
        if let Some(rel) = rel_of(&o.key) {
            if rel.starts_with("commits/") {
                *per.entry(rel).or_default() += 1;
            }
        }
    }
    for (rel, n) in &per {
        assert_eq!(*n, 1, "{label}: {rel} applied {n} times");
    }
    w.check_order(pre);
    assert_eq!(w.publisher().status().pinned, 0, "{label}: no pin left");
    (inv.run)("end of the restart");
    inv.assert_clean(label);
}

/// One cell: kill, examine the dead publisher's state, restart, converge.
fn cell(mode: CryptoMode, chunk: u32, label: &str, arm: &dyn Fn(&World), by_put: bool) {
    let t0 = Instant::now();
    let mut w = World::new(mode, chunk);
    let pre = w.bucket_keys();
    prepare(&mut w);
    let inv = w.invariant_probe(3);
    arm(&w);
    let mut repaired = Vec::new();
    let r = drive(&mut w, &mut repaired);
    match r {
        Run::Died => {}
        Run::Failed(why) => {
            panic!("{label}: the workload failed for another reason than the kill: {why}")
        }
        Run::Done => panic!("{label}: the workload finished, the kill never happened"),
    }
    let killed = if by_put {
        w.host.handle.is_dead()
    } else {
        w.points.killed.load(Ordering::SeqCst)
    };
    assert!(killed, "{label}: the kill never happened");
    // The state the cell exists for: the dead publisher's pins, floor and
    // hint against the bucket (commit applied, answer lost: the pin stays).
    (inv.run)("after the kill");
    inv.assert_clean(label);
    restart_and_converge(&mut w, &pre, &repaired, label);
    eprintln!("cell {label}: {:?}", t0.elapsed());
}

struct Counted {
    hits: BTreeMap<String, u64>,
    /// PUTs of the publisher and the claim after `open`, `head` excluded
    /// (its arrivals interleave with the rest).
    puts: u64,
    probe_evals: u64,
    /// Index runs the workload uploaded (each once: a floor for their hits).
    runs: u64,
}

fn counting_run(mode: CryptoMode, chunk: u32) -> Counted {
    let mut w = World::new(mode, chunk);
    prepare(&mut w);
    let base = w.host.handle.counters().count(OpKind::Put);
    let inv = w.invariant_probe(3);
    let mut repaired = Vec::new();
    let r = drive(&mut w, &mut repaired);
    assert_eq!(
        repaired.len(),
        2,
        "the workload repairs a segment and a pack"
    );
    assert!(
        matches!(r, Run::Done),
        "{mode:?}: the workload completes: {r:?}"
    );
    inv.assert_clean("counting run");
    let probe_evals = inv.evals.load(Ordering::SeqCst);
    let heads = w.host.handle.calls(OpKind::Put, "head") as u64;
    let puts = w.host.handle.counters().count(OpKind::Put) - base - heads;
    let hits = w
        .points
        .hits
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    // The last run fed is named by no commit: count what the bucket got.
    let runs = u64::try_from(
        w.rig
            .env
            .bucket
            .ops()
            .iter()
            .filter(|o| o.applied && o.kind == OpKind::Put)
            .filter_map(|o| rel_of(&o.key))
            .filter(|rel| rel.starts_with("index/"))
            .count(),
    )
    .expect("a run count fits u64");
    Counted {
        runs,
        hits,
        puts,
        probe_evals,
    }
}

#[test]
fn every_crash_point_is_hit_by_the_workload_and_listed() {
    let c = counting_run(CryptoMode::Integrity, 16_384);
    for p in POINTS {
        assert!(
            c.hits.get(*p).copied().unwrap_or(0) >= 1,
            "{p} has no hit: {:?}",
            c.hits
        );
    }
    assert_eq!(
        c.hits.len(),
        POINTS.len(),
        "a point is hit that POINTS does not list: {:?}",
        c.hits
    );
    assert!(
        c.probe_evals >= 10,
        "the probe looked {} times",
        c.probe_evals
    );
    assert!(c.puts >= 10, "the workload made {} PUTs", c.puts);
}

#[test]
fn points_is_the_list_of_the_sources() {
    let dir = src_dir("src/publish");
    let mut found = std::collections::BTreeSet::new();
    for e in std::fs::read_dir(dir).expect("dir") {
        let p = e.expect("entry").path();
        if p.extension().is_some_and(|x| x == "rs") {
            let text = std::fs::read_to_string(&p).expect("read");
            for part in text.split("point!(").skip(1) {
                // `point!(sh, "sync.x")`
                if let Some(q) = part.split('"').nth(1) {
                    if q.starts_with("sync.") {
                        found.insert(q.to_owned());
                    }
                }
            }
        }
    }
    let listed: std::collections::BTreeSet<String> =
        POINTS.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(found, listed, "POINTS and the point! sites differ");
}

fn crash_matrix(mode: CryptoMode) {
    for chunk in CHUNKS {
        let c = counting_run(mode, chunk);
        let (mut point_cells, mut put_cells) = (0u32, 0u32);
        for name in POINTS {
            let mut h = c.hits.get(*name).copied().unwrap_or(0);
            assert!(h >= 1, "{name} never hit");
            if REPEATS.contains(name) {
                assert!(
                    c.runs >= 1 && c.runs <= h,
                    "{name}: {} runs, {h} hits",
                    c.runs
                );
                h = c.runs;
            }
            let mut nths = if TIMING.contains(name) {
                vec![1]
            } else {
                vec![1, h.div_ceil(2), h]
            };
            nths.dedup();
            for nth in nths {
                let label = format!("{mode:?}/{chunk} {name}#{nth}");
                cell(
                    mode,
                    chunk,
                    &label,
                    &|w: &World| w.points.kill_at(name, nth),
                    false,
                );
                point_cells += 1;
            }
        }
        // S-7: applied in the bucket, the process dead before the answer, at
        // every PUT of the counted workload. The fault store counts every PUT
        // of the handle, `head` included, while `c.puts` leaves `head` out (its
        // number depends on virtual time): a cell may die in a `head` PUT, and
        // the last `head` PUTs of a run have no cell of their own; the
        // `sync.commit.after_put` cells cover that state.
        for nth in 1..=c.puts {
            let label = format!("{mode:?}/{chunk} s3.put.after_apply#{nth}");
            cell(
                mode,
                chunk,
                &label,
                &|w: &World| w.host.handle.crash_at(CrashPoint::PutAfterApply, nth),
                true,
            );
            put_cells += 1;
        }
        assert_eq!(
            u64::from(put_cells),
            c.puts,
            "{mode:?}/{chunk}: every counted PUT is a cell"
        );
        eprintln!(
            "crash matrix {mode:?}/{chunk}: {point_cells} point cells, {put_cells} after_apply cells ({} PUTs counted, {} probe evaluations in the counting run)",
            c.puts, c.probe_evals
        );
    }
}

#[test]
fn restart_resumes_from_bucket_truth_encrypted() {
    crash_matrix(CryptoMode::Encrypted);
}

#[test]
fn restart_resumes_from_bucket_truth_integrity() {
    crash_matrix(CryptoMode::Integrity);
}

#[test]
fn restart_resumes_from_bucket_truth_plain() {
    crash_matrix(CryptoMode::Plain);
}
