//! M9 C14: `add_with_churn_gc_holds_objects`. The real collector runs on the
//! volume while the copy goes round after round and the volume rewrites the
//! same chunks between rounds: the copy's holds keep what the window names, the
//! copy ends with every object of the retained roots on the bucket, the peak of
//! what the holds kept is reported, the holds go with the add, and the
//! collector then frees what no root names. The live set here is the mark of
//! `lunix_gc::liveness` over the engine's handles (`backendadd_common::liveset`);
//! M16 re-runs this against the production `LiveSetSource` (S-10).

#[path = "../../lunix-engine/tests/async_common/mod.rs"]
mod async_common;
mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_common::{collector, gc_cfg};
use backendadd_common::*;
use common::{lock, pattern, Running};
use flip::*;
use lunix_engine::{CommitOutcome, CondemnOnCut};
use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, ObjId};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, SegmentStore};
use lunix_sync::backendadd::{AddError, MemIntentStore, Progress};

fn segments(r: &Running) -> BTreeSet<ObjId> {
    SegmentStore::list(&r.store)
        .expect("list")
        .iter()
        .map(|s| s.seg)
        .collect()
}

/// The segments the FULLs `from..` of the local store name.
fn named_from(r: &Running, codec: &dyn CommitCodec, from: u64) -> BTreeSet<ObjId> {
    let mut out = BTreeSet::new();
    for info in CommitStore::list(&r.store).expect("list") {
        if info.seq.0 < from {
            continue;
        }
        let bytes = CommitStore::get(&r.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            out.extend(f.new_segments.iter().copied());
        }
    }
    out
}

/// One FULL with the same four chunks rewritten, a grace later, one collector
/// step. The seq of the cut; `None` when the engine is held.
fn churn(r: &mut Running, clock: &lunix_iface::clock::ManualClock, n: u64) -> Option<CommitSeq> {
    for c in 0..4u64 {
        let d = pattern(1_000 * n + c, CS as usize);
        assert!(r
            .write((c % 2) as usize, c * u64::from(CS), &d, false)
            .is_ok());
    }
    clock.advance(Duration::from_secs(11));
    let cut = match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { commit_seq, .. } => Some(commit_seq),
        CommitOutcome::Held => None,
        other => panic!("not committed: {other:?}"),
    };
    r.engine.tick().expect("tick");
    cut
}

#[test]
fn add_with_churn_gc_holds_objects() {
    for mode in all_modes() {
        let mut l = Local::new(mode, 64, 2);
        l.v.tweak_more = Some(Arc::new(|c| gc_cfg(c, CondemnOnCut::Off)));
        *lock(&l.v.collector) = Some(Box::new(collector()));
        let codec = l.codec();
        let clock = l.v.clock.clone();
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents, &host, open_space());
        let mut cfg = l.add_config();
        // Keep the rounds going: each uploads more than a byte, so the copy runs
        // its eight rounds with the churn between them.
        cfg.barrier_bytes = 1;
        let mut add = open_run(&l, cfg, deps);

        // The first FULLs the window names are the ones to keep alive.
        let mut n = 0;
        let mut window_named = BTreeSet::new();
        let mut rounds = 0;
        loop {
            match add.step() {
                Ok(Progress::Copied { .. }) => {
                    rounds += 1;
                    for _ in 0..2 {
                        n += 1;
                        churn(&mut r, &clock, n);
                    }
                    let lo = l.holds().window_lo();
                    window_named.extend(named_from(&r, codec.as_ref(), lo));
                }
                Ok(Progress::CopyDone { .. }) => break,
                Ok(_) => {}
                Err(AddError::LocalObjectMissing { .. }) => {
                    panic!("{mode:?}: a held object went missing under the collector")
                }
                Err(e) => panic!("{mode:?}: {e}"),
            }
        }
        assert!(rounds >= 2, "{mode:?}: churn between rounds: {rounds}");
        assert!(
            window_named.len() >= 4,
            "{mode:?}: the window names segments: {}",
            window_named.len()
        );

        // The barrier and the flip, no churn under the hold.
        let mut config_slot = None;
        for _ in 0..256 {
            match add.step_with(&l.eng(&r.engine)) {
                Ok(Progress::Done { config_slot: s }) => {
                    config_slot = Some(s);
                    break;
                }
                Ok(Progress::Stuck { reason }) => panic!("{mode:?}: stuck {reason:?}"),
                Ok(_) => {}
                Err(AddError::LocalObjectMissing { .. }) => {
                    panic!("{mode:?}: an object went missing at the barrier")
                }
                Err(e) => panic!("{mode:?}: {e}"),
            }
        }
        config_slot.expect("the add ended");
        // The barrier and the flip, no churn under the hold.
        let mut config_slot = None;
        for _ in 0..256 {
            match add.step_with(&l.eng(&r.engine)) {
                Ok(Progress::Done { config_slot: s }) => {
                    config_slot = Some(s);
                    break;
                }
                Ok(Progress::Stuck { reason }) => panic!("{mode:?}: stuck {reason:?}"),
                Ok(_) => {}
                Err(AddError::LocalObjectMissing { .. }) => {
                    panic!("{mode:?}: an object went missing at the barrier")
                }
                Err(e) => panic!("{mode:?}: {e}"),
            }
        }
        config_slot.expect("the add ended");

        // Every object of the retained roots (and of the window) is on the
        // bucket with its local size, and every segment the window's FULLs name
        // that the volume still has is there too.
        let check = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
        let on_bucket = data_keys(&host.backend);
        let expected = expected_keys(&check);
        assert!(!expected.is_empty(), "{mode:?}");
        for (key, size) in &expected {
            assert_eq!(on_bucket.get(key), Some(size), "{mode:?}: {key} is missing");
        }
        let (_, floor) =
            lunix_sync::backendadd::testsupport::local_window(&r.store, codec.as_ref())
                .expect("window");
        for seg in named_from(&r, codec.as_ref(), floor.0) {
            let key = lunix_format::paths::segment(seg);
            assert!(on_bucket.contains_key(&key), "{mode:?}: {key}");
        }

        // The holds went with the add; the collector then frees what no root
        // names, and the bucket keeps what it has (GC of the bucket is M14's).
        assert!(!l.w.pins.has_holds(), "{mode:?}");
        let f = add.finish().expect("done");
        let mut cut = None;
        let started = std::time::Instant::now();
        let mut freed = false;
        let mut waited = Ok(());
        let mut m = 1_000;
        while !freed && started.elapsed() < Duration::from_secs(60) && m < 1_200 {
            m += 1;
            cut = churn(&mut r, &clock, m);
            if let Some(seq) = cut {
                // The publisher's own pins cover a FULL until it is published.
                waited = wait_tip(&l, &f.publisher, seq);
            }
            let here = segments(&r);
            // What the retained roots keep live now.
            let live = l
                .add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space())
                .live
                .live_set(false)
                .expect("mark");
            freed = window_named
                .iter()
                .all(|s| live.segments.contains_key(s) || !here.contains(s))
                && window_named.iter().any(|s| !here.contains(s));
        }
        stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
        l.pumped(|| f.authority.stop_renewer());
        assert_eq!(waited, Ok(()), "{mode:?}: the publisher took every cut");
        assert!(cut.is_some(), "{mode:?}: the volume cut after the add");
        assert!(
            freed,
            "{mode:?}: the collector never freed what the holds kept"
        );
    }
}

/// Answers the round's hook when it goes, whatever the test thread did.
struct AckOnDrop(std::sync::mpsc::Sender<()>);

impl Drop for AckOnDrop {
    fn drop(&mut self) {
        // The receiver may be gone with the hook; nobody waits then.
        self.0.send(()).unwrap_or_default();
    }
}

/// The collector runs inside a round. The round's mark named the objects of the
/// FULLs of the window; a cut inside the round moves the retained roots on, the
/// collector then finds the segment of the FULL that fell out dead, and only the
/// copy's holds keep it for the upload. The add runs on a thread of its own and
/// the test thread plays the volume at the crash point after the first object.
#[test]
fn add_round_keeps_what_its_mark_named_while_the_collector_runs_inside_it() {
    for mode in all_modes() {
        let mut l = Local::new(mode, 64, 2);
        l.v.tweak_more = Some(Arc::new(|c| gc_cfg(c, CondemnOnCut::Off)));
        *lock(&l.v.collector) = Some(Box::new(collector()));
        let codec = l.codec();
        let clock = l.v.clock.clone();
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        churn(&mut r, &clock, 1);
        churn(&mut r, &clock, 2);
        // The FULL the round's window will start at, and the segments only it
        // names (its chunks 0 to 3 are rewritten by the cut inside the round).
        let (tip_before, floor_before) =
            lunix_sync::backendadd::testsupport::local_window(&r.store, codec.as_ref())
                .expect("window");
        let doomed: BTreeSet<ObjId> = named_from(&r, codec.as_ref(), tip_before.0);
        assert!(!doomed.is_empty(), "{mode:?}: the tip FULL names segments");
        // A journal tail for the cut inside the round.
        for c in 0..4u64 {
            let d = pattern(77_000 + c, CS as usize);
            assert!(r
                .write((c % 2) as usize, c * u64::from(CS), &d, false)
                .is_ok());
        }

        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents, &host, open_space());
        let mut add = open_run(&l, l.add_config(), deps);
        while !matches!(add.step().expect("step"), Progress::Leased) {}

        let (ask_tx, ask_rx) = std::sync::mpsc::channel::<()>();
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
        let (ask_tx, ack_rx) = (std::sync::Mutex::new(ask_tx), std::sync::Mutex::new(ack_rx));
        l.points.set_hook(Some(Arc::new(move |name, nth| {
            if name == "copy.after_object" && nth == 1 {
                lock(&ask_tx).send(()).expect("the test is listening");
                lock(&ack_rx).recv().expect("the test answers");
            }
        })));
        let outcome = std::thread::scope(|s| {
            // The round waits in the hook for the answer. When the test thread
            // panics on the way (the cut, the tick) the guard answers as it
            // unwinds, so the scope's join fails the test instead of hanging
            // (review 28 S11).
            let ack = AckOnDrop(ack_tx);
            let round = s.spawn(|| add.step());
            // The volume cuts and the collector runs while the round uploads.
            let mut asked = false;
            while !round.is_finished() {
                if ask_rx.recv_timeout(Duration::from_millis(20)).is_ok() {
                    asked = true;
                    break;
                }
            }
            let mut cut = None;
            let mut gone = Vec::new();
            if asked {
                clock.advance(Duration::from_secs(11));
                cut = Some(r.engine.commit_now(true).expect("cut"));
                for _ in 0..4 {
                    clock.advance(Duration::from_secs(11));
                    r.engine.tick().expect("tick");
                    let here = segments(&r);
                    gone = doomed
                        .iter()
                        .filter(|s| !here.contains(s))
                        .copied()
                        .collect();
                }
                ack.0.send(()).expect("the round waits");
            }
            drop(ack);
            (round.join().expect("the round's thread"), asked, cut, gone)
        });
        let (round, asked, cut, gone) = outcome;
        assert!(asked, "{mode:?}: the round uploaded an object");
        assert!(
            matches!(cut, Some(CommitOutcome::Committed { .. })),
            "{mode:?}: {cut:?}"
        );
        assert!(
            gone.is_empty(),
            "{mode:?}: the collector reclaimed {gone:?} under the holds"
        );
        let p = round.unwrap_or_else(|e| panic!("{mode:?}: the round failed: {e}"));
        assert!(
            matches!(p, Progress::Copied { .. } | Progress::CopyDone { .. }),
            "{mode:?}: {p:?}"
        );
        let on_bucket = data_keys(&host.backend);
        for seg in &doomed {
            let key = lunix_format::paths::segment(*seg);
            assert!(on_bucket.contains_key(&key), "{mode:?}: {key} was uploaded");
        }
        let (_, floor_after) =
            lunix_sync::backendadd::testsupport::local_window(&r.store, codec.as_ref())
                .expect("window");
        assert!(
            floor_after > floor_before,
            "{mode:?}: the cut moved the retained roots on ({floor_before:?} to {floor_after:?})"
        );
        // Once the add lets go of the window the collector may take it (the
        // holds, not the volume, were what kept it).
        l.points.set_hook(None);
        l.w.pins.drop_holds();
        let mut freed = false;
        for n in 0..40 {
            churn(&mut r, &clock, 2_000 + n);
            let here = segments(&r);
            if doomed.iter().all(|s| !here.contains(s)) {
                freed = true;
                break;
            }
        }
        assert!(
            freed,
            "{mode:?}: with the holds dropped the collector frees them"
        );
    }
}
