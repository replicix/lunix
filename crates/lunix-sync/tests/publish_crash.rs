//! M7: restart at every crash point converges to the bucket's truth (first,
//! middle, last hit), at the fault store's "applied, process dead" points
//! (S-7), and the list of points is the list the code has (N-5).

mod chain_common;
mod lease_common;
mod publish_common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::store::GcStateStore;
use lunix_s3fault::{CrashPoint, OpKind};
use lunix_sync::publish::{ObjRef, PublishState, POINTS};
use publish_common::*;

const EVIDENCE: &[u8] = b"{\"time\":1,\"action\":\"delete\"}\n";

/// The workload: an old tenure's backlog (4, 5, 6 at epoch 1, local only), the
/// attach (begin, drain, claim), three live FULLs, one evidence object. Runs
/// until everything is published, or the publisher dies.
fn scenario(w: &mut World, kill: Option<(&str, u64)>) -> bool {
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
    w.store.put_evidence(1, EVIDENCE).expect("evidence");
    w.objs.put(ObjRef::Evidence(1), EVIDENCE.to_vec());
    w.open();
    if let Some((n, nth)) = kill {
        w.points.kill_at(n, nth);
    }
    let bad = w.invariant_probe(3);
    let dead = |w: &World| {
        w.points.killed.load(std::sync::atomic::Ordering::SeqCst)
            || matches!(w.publisher().state(), PublishState::Dead)
            || w.host.handle.is_dead()
    };
    if w.begin(3).is_err() {
        return false;
    }
    let tip = w.eng.local_tip();
    let start = Instant::now();
    loop {
        match w
            .publisher()
            .drain(lunix_format::CommitSeq(tip), Duration::from_millis(100))
        {
            Ok(_)
                if w.publisher()
                    .status()
                    .authority_tip
                    .is_some_and(|t| t.0 >= tip) =>
            {
                break
            }
            Ok(_) => {}
            Err(_) => return false,
        }
        if dead(w) || start.elapsed() > Duration::from_secs(60) {
            return false;
        }
    }
    let Ok(claimed) = w.claim() else { return false };
    w.auth().confirm(claimed.token()).expect("confirm");
    if w.publisher().confirm(claimed.token()).is_err() {
        return false;
    }
    for _ in 0..3 {
        w.feed(Feed::default());
    }
    let last = w.eng.local_tip();
    loop {
        let st = w.publisher().status();
        let done = st.authority_tip.is_some_and(|t| t.0 >= last)
            && st.counters.head_put >= 1
            && st.counters.evidence_put >= 1;
        if done {
            break;
        }
        if dead(w) || start.elapsed() > Duration::from_secs(60) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let bad = bad.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(bad.is_empty(), "{bad:?}");
    true
}

/// After a kill: a new tenure on the same local state and the same bucket.
fn restart_and_converge(w: &mut World, pre: &std::collections::HashSet<String>, label: &str) {
    w.crash();
    w.open();
    let bad = w.invariant_probe(w.bucket_tip());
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
    let bad = bad.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(bad.is_empty(), "{label}: {bad:?}");
}

fn counting_run(mode: CryptoMode, chunk: u32) -> (BTreeMap<String, u64>, u64) {
    let mut w = World::new(mode, chunk);
    assert!(scenario(&mut w, None), "{mode:?}: the workload completes");
    let hits = w
        .points
        .hits
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let puts = w.rig.env.bucket.counters().count(OpKind::Put);
    (hits, puts)
}

#[test]
fn every_crash_point_is_hit_by_the_workload_and_listed() {
    let (hits, _) = counting_run(CryptoMode::Integrity, 16_384);
    for p in POINTS {
        assert!(
            hits.get(*p).copied().unwrap_or(0) >= 1,
            "{p} has no hit: {hits:?}"
        );
    }
    assert_eq!(
        hits.len(),
        POINTS.len(),
        "a point is hit that POINTS does not list: {hits:?}"
    );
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
        let (hits, _puts) = counting_run(mode, chunk);
        for name in POINTS {
            let h = hits.get(*name).copied().unwrap_or(0);
            assert!(h >= 1, "{name} never hit");
            let mut nths = vec![1, h.div_ceil(2), h];
            nths.dedup();
            for nth in nths {
                let label = format!("{mode:?}/{chunk} {name}#{nth}");
                let t0 = Instant::now();
                let mut w = World::new(mode, chunk);
                let pre = w.bucket_keys();
                let finished = scenario(&mut w, Some((name, nth)));
                assert!(
                    !finished || w.points.killed.load(std::sync::atomic::Ordering::SeqCst),
                    "{label}: the kill never happened"
                );
                restart_and_converge(&mut w, &pre, &label);
                eprintln!("cell {label}: {:?}", t0.elapsed());
            }
        }
        // S-7: applied in the bucket, the process dead before the answer.
        for nth in 1u64.. {
            let label = format!("{mode:?}/{chunk} s3.put.after_apply#{nth}");
            let t0 = Instant::now();
            let mut w = World::new(mode, chunk);
            let pre = w.bucket_keys();
            // Not setup: the claim and the lease are before the scenario's
            // first publisher PUT only for the objects; arm after `open`.
            // `scenario` opens inside, so arm through a hook on first use.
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
            w.store.put_evidence(1, EVIDENCE).expect("evidence");
            w.objs.put(ObjRef::Evidence(1), EVIDENCE.to_vec());
            w.open();
            // Counted from now: the publisher's PUTs only (the lease is done).
            w.host.handle.crash_at(CrashPoint::PutAfterApply, nth);
            drive_after_open(&mut w);
            if !w.host.handle.is_dead() {
                // Past the last PUT of the workload: the matrix is complete.
                assert!(nth > 10, "{label}: too few PUTs to be a workload");
                w.crash();
                break;
            }
            restart_and_converge(&mut w, &pre, &label);
            eprintln!("cell {label}: {:?}", t0.elapsed());
        }
    }
}

/// The scenario after `open`, tolerant of a dead handle.
fn drive_after_open(w: &mut World) {
    let bad = w.invariant_probe(3);
    if w.begin(3).is_err() {
        return;
    }
    let tip = w.eng.local_tip();
    let start = Instant::now();
    loop {
        if w.host.handle.is_dead() || start.elapsed() > Duration::from_secs(10) {
            return;
        }
        match w
            .publisher()
            .drain(lunix_format::CommitSeq(tip), Duration::from_millis(100))
        {
            Ok(lunix_sync::publish::Drained::Done) => break,
            Ok(_) => {}
            Err(_) => return,
        }
    }
    let Ok(claimed) = w.claim() else { return };
    w.auth().confirm(claimed.token()).expect("confirm");
    if w.publisher().confirm(claimed.token()).is_err() {
        return;
    }
    for _ in 0..3 {
        w.feed(Feed::default());
    }
    let last = w.eng.local_tip();
    while !w.host.handle.is_dead()
        && !w
            .publisher()
            .status()
            .authority_tip
            .is_some_and(|t| t.0 >= last)
        && start.elapsed() < Duration::from_secs(20)
    {
        std::thread::sleep(Duration::from_millis(2));
    }
    let bad = bad.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(bad.is_empty(), "{bad:?}");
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
