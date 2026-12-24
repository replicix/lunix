//! M14 run C2: the wiring of the collector's remote half over the reaper and
//! the tier (`reap::half`). Obligations RC1 (prep, `sending`, `cancel`, no
//! clear), RC10 (the HEAD thread), RC15 (a closed worker is visible), O12 (a
//! 404 retires the cache first), S4 (a deleted object leaves the scan set).

mod chain_common;
mod lease_common;
mod reap_common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::{CommitSeq, CryptoMode, Hint, ObjId, PackId, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::commits::Probe;
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::gate::Authority as GateAuthority;
use lunix_gc::remote::ports::{
    Asked, AuthorityRead, CommitKinds, HeadAnswer, Heads, KindAnswer, KindReads, LocalSide,
    OwnEpoch, Sender, Settle, SourceAnswer, SubmitFail, Unsent as GcUnsent,
};
use lunix_iface::clock::SystemClock;
use lunix_iface::gc::{RemoteDir, RemoteEntry, RemoteKey, RemoteObjects, RemotePage};
use lunix_iface::index::ChunkIndex;
use lunix_iface::sync::FenceState;
use lunix_iface::{Error, Result};
use lunix_sync::reap::half::{
    build_half, HalfWiring, HeadWorker, KindWorker, LeaseView, RealTier, ReaperSender,
    SourceWorker, TierLocal, TierPrep, TierSeams,
};
use lunix_sync::reap::scan::Scanner;
use lunix_sync::reap::window::PublishRoots;
use lunix_sync::reap::ReapError;
use lunix_sync::reap::{NoPoints, Prep, Reaper};
use reap_common::*;

const WAIT: Duration = Duration::from_secs(20);

/// A tier that records every call and answers by switches.
#[derive(Default)]
struct RecTier {
    log: Mutex<Vec<String>>,
    mark: Mutex<bool>,
    fail_retire: Mutex<bool>,
    read_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// Holds `retire_cache` (the prep) until the test opens it.
    prep_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    read_done: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl RecTier {
    fn new() -> Arc<Self> {
        let t = Self::default();
        *t.mark.lock().expect("mark") = true;
        Arc::new(t)
    }
    fn events(&self) -> Vec<String> {
        self.log.lock().expect("log").clone()
    }
    fn note(&self, s: String) {
        self.log.lock().expect("log").push(s);
    }
}

impl TierSeams for RecTier {
    fn retire_cache(&self, seg: SegId) -> Result<()> {
        self.note(format!("retire_cache {}", seg.raw()));
        if let Some(gate) = self.prep_gate.lock().expect("gate").as_ref() {
            // A test that failed must not leave the thread held for ever.
            gate.recv_timeout(WAIT).expect("the gate is opened");
        }
        if *self.fail_retire.lock().expect("fail") {
            return Err(Error::Io(std::io::Error::other("retire failed")));
        }
        Ok(())
    }
    fn delete_sent(&self, seg: SegId) -> bool {
        self.note(format!("delete_sent {}", seg.raw()));
        *self.mark.lock().expect("mark")
    }
    fn cancel_delete(&self, seg: SegId) -> bool {
        self.note(format!("cancel_delete {}", seg.raw()));
        true
    }
    fn retire_pack(&self, pack: PackId) -> Result<()> {
        self.note(format!("retire_pack {}", pack.raw()));
        Ok(())
    }
    fn unlink_local(&self, seg: SegId) -> Result<u64> {
        self.note(format!("unlink_local {}", seg.raw()));
        Ok(7)
    }
    fn clear_delete_mark(&self, seg: SegId) -> bool {
        self.note(format!("clear_delete_mark {}", seg.raw()));
        true
    }
    fn clear_pack_mark(&self, pack: PackId) -> bool {
        self.note(format!("clear_pack_mark {}", pack.raw()));
        true
    }
    fn mark_remote(&self, seg: SegId, size: u64) -> Result<()> {
        self.note(format!("mark_remote {} {size}", seg.raw()));
        Ok(())
    }
    fn read_source(&self, seg: SegId, groups: &[Vec<Hint>], step: &dyn Fn()) -> SourceAnswer {
        // A test holds the read here until it opens the gate.
        if let Some(gate) = self.read_gate.lock().expect("gate").as_ref() {
            // A test that failed must not leave the thread held for ever.
            gate.recv_timeout(WAIT).expect("the gate is opened");
        }
        step();
        let hints: Vec<&Hint> = groups.iter().flatten().collect();
        self.note(format!("read_source {} {}", seg.raw(), hints.len()));
        // The offset is the payload: the test can tell which came back.
        let answer = SourceAnswer {
            results: hints
                .iter()
                .map(|h| Ok(h.off.to_le_bytes().to_vec()))
                .collect(),
            fetched: 7,
            footer: Err(Error::not_found("footer (not modelled)")),
        };
        if let Some(done) = self.read_done.lock().expect("done").as_ref() {
            done.send(()).expect("the test listens");
        }
        answer
    }
}

fn id(n: u64) -> ObjId {
    ObjId::new(1, n).expect("id")
}

/// RC1: `prepare` is `retire_cache` for a segment and `retire_pack` for a
/// pack, nothing for runs, commits and evidence; `sending` is `delete_sent`
/// and its `false` stops the send; `cancel` is `cancel_delete`; the adapter
/// never calls a clear.
#[test]
fn prep_maps_each_kind_and_never_clears() {
    let tier = RecTier::new();
    let prep = TierPrep::new(tier.clone(), Arc::new(NoPoints));
    let (s, p, r) = (seg(5), pack(6), run_key(7));
    for rel in [&s, &p, &r, &commit_key(8)] {
        prep.prepare(&rk(rel)).expect("prepare");
    }
    assert!(prep.sending(&rk(&s)));
    assert!(prep.sending(&rk(&p)));
    assert!(prep.sending(&rk(&r)));
    prep.cancel(&rk(&s));
    prep.cancel(&rk(&p));
    assert_eq!(
        tier.events(),
        vec![
            format!("retire_cache {}", id(5).raw()),
            format!("retire_pack {}", id(6).raw()),
            format!("delete_sent {}", id(5).raw()),
            format!("cancel_delete {}", id(5).raw()),
        ]
    );
    assert!(
        tier.events().iter().all(|e| !e.starts_with("clear")),
        "the adapter never clears a mark"
    );
    *tier.mark.lock().expect("mark") = false;
    assert!(!prep.sending(&rk(&s)), "no mark: the request is not sent");
    assert!(prep.prepare(&rk("lease")).is_err(), "not a deletable name");
    assert!(!prep.sending(&rk("lease")));
}

/// M17 A1b: a repair's not-before time is anchored on the time the worker
/// settled the key, on the clock the reaper runs on, not on the time the
/// result is taken. The drain is held while the clock moves a long way; the
/// stamp must still be the settle time.
#[test]
fn the_settle_stamp_is_the_workers_not_the_drains() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let tier = RecTier::new();
    let reaper = Arc::new(
        rig.builder()
            .prep(Arc::new(TierPrep::new(tier.clone(), Arc::new(NoPoints))))
            .build()
            .expect("reaper"),
    );
    let sender = ReaperSender::new(reaper.clone());
    rig.put(&seg(1));
    let before = rig.clock.monotonic();
    sender.submit(&rk(&seg(1))).expect("submit");
    assert!(reaper.wait_idle(WAIT), "the worker settled the key");
    let after_settle = rig.clock.monotonic();
    // Nothing takes the result while the volume clock runs on.
    let held = Duration::from_secs(10_000);
    rig.manual.advance(held);
    let got = sender.drain();
    assert_eq!(got.len(), 1, "one settled key");
    assert_eq!(got[0].settle, Settle::Deleted);
    let at = got[0].settled_at;
    assert!(
        before <= at && at <= after_settle,
        "stamped at the settle ({before:?}..{after_settle:?}), not at the drain: {at:?}"
    );
    assert!(
        rig.clock.monotonic().saturating_sub(at) >= held,
        "the drain happened long after the stamp"
    );
}

/// O1, RC1: through the real reaper the order is retire, then the send, and a
/// `false` from `sending` sends no request.
#[test]
fn the_reaper_runs_the_tier_prep_and_a_refused_mark_sends_nothing() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let tier = RecTier::new();
    let reaper = Arc::new(
        rig.builder()
            .prep(Arc::new(TierPrep::new(tier.clone(), Arc::new(NoPoints))))
            .build()
            .expect("reaper"),
    );
    let sender = ReaperSender::new(reaper.clone());
    rig.put(&seg(1));
    rig.put(&seg(2));
    sender.submit(&rk(&seg(1))).expect("submit");
    assert!(reaper.wait_idle(WAIT));
    let got = sender.drain();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].settle, Settle::Deleted);
    assert!(!rig.exists(&seg(1)));
    assert_eq!(
        tier.events(),
        vec![
            format!("retire_cache {}", id(1).raw()),
            format!("delete_sent {}", id(1).raw())
        ]
    );
    // The tier's mark is gone: nothing is sent for seg 2.
    *tier.mark.lock().expect("mark") = false;
    let before = rig.deletes();
    sender.submit(&rk(&seg(2))).expect("submit");
    assert!(reaper.wait_idle(WAIT));
    let got = sender.drain();
    assert_eq!(got[0].settle, Settle::Unsent(GcUnsent::Prep));
    assert_eq!(rig.deletes(), before, "no request without the mark");
    assert!(rig.exists(&seg(2)));
    assert!(!sender.is_closed());
    // The key can be submitted again after its result was drained.
    sender.submit(&rk(&seg(2))).expect("again");
    // (A second submit of the key while it is unsettled is `Busy`: the queue's
    // own unit test pins it; here the worker may have settled it already.)
    assert!(sender.submit(&rk("lease")).is_err());
}

/// O10 through the adapter: a key that is queued or running is `Busy`
/// (`AlreadyQueued`), deterministically: the prep is held on a gate, so the
/// key cannot settle before the second submit.
#[test]
fn a_second_submit_of_an_unsettled_key_is_busy() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let tier = RecTier::new();
    let (open, gate) = std::sync::mpsc::channel();
    *tier.prep_gate.lock().expect("gate") = Some(gate);
    let reaper = Arc::new(
        rig.builder()
            .prep(Arc::new(TierPrep::new(tier.clone(), Arc::new(NoPoints))))
            .build()
            .expect("reaper"),
    );
    let sender = ReaperSender::new(reaper.clone());
    rig.put(&seg(2));
    sender.submit(&rk(&seg(2))).expect("submit");
    let want = format!("retire_cache {}", id(2).raw());
    for _ in 0..50_000_000u64 {
        if tier.events().contains(&want) {
            break;
        }
        std::thread::yield_now();
    }
    assert!(tier.events().contains(&want), "the prep is running, held");
    assert_eq!(sender.submit(&rk(&seg(2))), Err(SubmitFail::Busy));
    open.send(()).expect("open");
    assert!(reaper.wait_idle(WAIT));
    assert_eq!(sender.drain().len(), 1);
}

/// The fence refusal of a claim that is not confirmed is `Unsent(Fence)`.
#[test]
fn an_unconfirmed_owner_settles_unsent_fence() {
    let rig = ReapRig::with(CryptoMode::Plain, false);
    let reaper = Arc::new(rig.reaper());
    let sender = ReaperSender::new(reaper.clone());
    rig.put(&seg(1));
    sender.submit(&rk(&seg(1))).expect("submit");
    assert!(reaper.wait_idle(WAIT));
    let got = sender.drain();
    assert_eq!(got[0].settle, Settle::Unsent(GcUnsent::Fence));
    assert!(rig.exists(&seg(1)));
}

/// An open reaper says so (RC15); a cancel only sets a flag and answers
/// nothing (M1).
#[test]
fn an_open_reaper_is_visible_and_a_cancel_of_nothing_is_harmless() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let reaper = Arc::new(rig.reaper());
    let sender = ReaperSender::new(reaper.clone());
    assert!(!sender.is_closed());
    sender.cancel(&rk(&seg(9)));
    sender.settled_elsewhere(&rk(&seg(9)));
}

/// A prep that dies in `prepare`.
struct Dies;

impl Prep for Dies {
    fn prepare(&self, _key: &RemoteKey) -> Result<()> {
        panic!("injected panic in prepare");
    }
    fn sending(&self, _key: &RemoteKey) -> bool {
        true
    }
    fn cancel(&self, _key: &RemoteKey) {}
}

/// RC15, S9: a dead worker is visible through the sender and later submits
/// are `Closed`.
#[test]
fn a_dead_worker_is_visible_and_submits_are_closed() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let reaper = Arc::new(rig.builder().prep(Arc::new(Dies)).build().expect("reaper"));
    let sender = ReaperSender::new(reaper.clone());
    rig.put(&seg(1));
    sender.submit(&rk(&seg(1))).expect("queued");
    assert!(reaper.wait_idle(WAIT), "the dying worker settles its keys");
    assert!(sender.is_closed());
    assert_eq!(sender.submit(&rk(&seg(2))), Err(SubmitFail::Closed));
    let got = sender.drain();
    assert!(
        got.iter()
            .any(|s| matches!(s.settle, Settle::Unsent(_) | Settle::Ambiguous)),
        "the held key was settled: {got:?}"
    );
}

/// A fake bucket for the HEAD thread.
struct Heady {
    answers: Mutex<BTreeMap<String, Result<Option<u64>>>>,
}

impl RemoteObjects for Heady {
    fn list_page(&self, _dir: RemoteDir, _after: Option<&str>) -> Result<RemotePage> {
        Ok(RemotePage::default())
    }
    fn head(&self, key: &RemoteKey) -> Result<Option<u64>> {
        match self.answers.lock().expect("answers").get(key.as_str()) {
            Some(Ok(v)) => Ok(*v),
            Some(Err(_)) | None => Err(Error::Io(std::io::Error::other("head failed"))),
        }
    }
}

fn wait_for(h: &HeadWorker, seg: SegId) -> HeadAnswer {
    // The thread answers on its own; yield until it does (no wall-clock sleep).
    for _ in 0..50_000_000u64 {
        if let Some(a) = h.take(seg) {
            return a;
        }
        std::thread::yield_now();
    }
    panic!("no answer");
}

/// K5, RC10, O12, S3: the answer comes from a thread, a 404 retires the cache
/// first, a 200 re-records the segment there, an error and a failed retire are
/// `Failed`.
#[test]
fn head_worker_answers_off_thread_and_a_404_retires_the_cache_first() {
    let tier = RecTier::new();
    let (a, b, c) = (id(1), id(2), id(3));
    let key = |s: SegId| format!("segments/{:016x}", s.raw());
    let objs = Arc::new(Heady {
        answers: Mutex::new(BTreeMap::from([
            (key(a), Ok(None)),
            (key(b), Ok(Some(4096))),
            (key(c), Err(Error::Closed)),
        ])),
    });
    let h = HeadWorker::start(objs, tier.clone()).expect("start");
    assert_eq!(h.take(a), None, "no answer before a request");
    assert_eq!(h.request(a), Asked::Taken);
    assert_eq!(wait_for(&h, a), HeadAnswer::Absent);
    assert_eq!(tier.events(), vec![format!("retire_cache {}", a.raw())]);
    assert_eq!(h.request(b), Asked::Taken);
    assert_eq!(wait_for(&h, b), HeadAnswer::Present);
    assert_eq!(
        tier.events().last(),
        Some(&format!("mark_remote {} 4096", b.raw())),
        "a 200 re-records the segment on the HEAD thread"
    );
    assert_eq!(h.request(c), Asked::Taken);
    assert_eq!(wait_for(&h, c), HeadAnswer::Failed);
    assert_eq!(tier.events().len(), 2, "an error changes nothing");
    *tier.fail_retire.lock().expect("fail") = true;
    assert_eq!(h.request(a), Asked::Taken);
    assert_eq!(
        wait_for(&h, a),
        HeadAnswer::Failed,
        "a failed retire is not Absent"
    );
    drop(h);
}

/// S4, O5, O6: stage C's calls go to the tier and a deleted object leaves the
/// scan set.
#[test]
fn tier_local_calls_the_two_stage_c_seams_and_forgets_the_scan_key() {
    struct Lists;
    impl RemoteObjects for Lists {
        fn list_page(&self, dir: RemoteDir, _after: Option<&str>) -> Result<RemotePage> {
            Ok(match dir {
                RemoteDir::Map => RemotePage {
                    entries: vec![RemoteEntry {
                        key: rk(&pack(4)),
                        size: 10,
                    }],
                    next: None,
                },
                RemoteDir::Index | RemoteDir::Commits | RemoteDir::Gc => RemotePage::default(),
            })
        }
        fn head(&self, _key: &RemoteKey) -> Result<Option<u64>> {
            Ok(None)
        }
    }
    let tier = RecTier::new();
    let scanner = Arc::new(Scanner::new(Arc::new(Lists), Arc::new(SystemClock)));
    let view = scanner.run().expect("scan");
    assert_eq!(view.packs.len(), 1, "the pack is listed");
    let local = TierLocal::new(tier.clone(), scanner.clone());
    assert_eq!(local.unlink_segment(id(1)).expect("unlink"), 7);
    assert!(local.clear_segment_mark(id(1)));
    assert!(local.clear_pack_mark(id(4)));
    local.forget_scanned(ObjectRef::Pack(id(4)));
    assert!(
        scanner.view().packs.is_empty(),
        "the scan set lost the pack"
    );
    assert_eq!(
        tier.events(),
        vec![
            format!("unlink_local {}", id(1).raw()),
            format!("clear_delete_mark {}", id(1).raw()),
            format!("clear_pack_mark {}", id(4).raw()),
        ]
    );
}

/// M2: the commit-kind GETs run on the worker; the first failure drops the
/// requests still queued, so they are asked again later.
#[test]
fn kind_worker_reads_off_thread_and_stops_at_the_first_error() {
    struct Kinds {
        calls: Mutex<Vec<u64>>,
        gate: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl CommitKinds for Kinds {
        fn probe(&self, seq: CommitSeq) -> Result<Option<Probe>> {
            self.calls.lock().expect("calls").push(seq.0);
            match seq.0 {
                1 => Ok(Some(Probe::Undecodable)),
                2 => Ok(None),
                _ => {
                    // The read of 3 holds until 4 and 5 are queued behind it.
                    self.gate.lock().expect("gate").recv().expect("released");
                    Err(Error::Io(std::io::Error::other("kind read failed")))
                }
            }
        }
    }
    let (open, gate) = std::sync::mpsc::channel();
    let kinds = Arc::new(Kinds {
        calls: Mutex::new(Vec::new()),
        gate: Mutex::new(gate),
    });
    let w = KindWorker::start(kinds.clone()).expect("start");
    let take = |seq: u64| {
        for _ in 0..50_000_000u64 {
            if let Some(a) = w.take(CommitSeq(seq)) {
                return a;
            }
            std::thread::yield_now();
        }
        panic!("no answer");
    };
    assert_eq!(w.take(CommitSeq(1)), None, "no answer before a request");
    assert_eq!(w.request(CommitSeq(1)), Asked::Taken);
    assert_eq!(take(1), KindAnswer::Known(Probe::Undecodable));
    assert_eq!(w.request(CommitSeq(2)), Asked::Taken);
    assert_eq!(take(2), KindAnswer::Gone);
    // 3 fails; 4 and 5 were queued behind it and are dropped, not answered.
    assert_eq!(w.request(CommitSeq(3)), Asked::Taken);
    assert_eq!(w.request(CommitSeq(4)), Asked::Taken);
    assert_eq!(w.request(CommitSeq(5)), Asked::Taken);
    open.send(()).expect("release");
    assert_eq!(take(3), KindAnswer::Failed);
    drop(w);
    let calls = kinds.calls.lock().expect("calls").clone();
    assert!(calls.contains(&3));
    assert!(
        !calls.contains(&4) && !calls.contains(&5),
        "stopped at the error: {calls:?}"
    );
}

/// RC22, M2, S12, N14: `CachedCommits` serves what `warm` read (a commit that
/// exists, and a 404 as absent), and nothing else.
#[test]
fn cached_commits_serve_only_what_was_warmed() {
    use lunix_gc::remote::commit_store::{BucketCommits, BucketRead};
    let rig = ReapRig::new(CryptoMode::Plain);
    rig.put(&commit_key(7));
    let remote = lunix_sync::chain::RemoteCommitStore::new(rig.backend.clone());
    let c = lunix_sync::reap::half::CachedCommits::start(remote).expect("start");
    c.warm(CommitSeq(7)).expect("a commit that exists");
    assert_eq!(
        c.lookup(CommitSeq(7)),
        BucketRead::Read(b"object".to_vec()),
        "warm kept the bytes"
    );
    c.warm(CommitSeq(9_999_999)).expect("a 404 is an answer");
    assert_eq!(
        c.lookup(CommitSeq(9_999_999)),
        BucketRead::Absent,
        "the 404 is remembered as absent, not as unread"
    );
}

/// S12: an unread commit is `NotRead` (never absent) and the lookup asks for
/// the read on the memo's thread, which answers read or absent later.
#[test]
fn cached_commits_ask_for_the_read_and_answer_later() {
    use lunix_gc::remote::commit_store::{BucketCommits, BucketRead};
    let rig = ReapRig::new(CryptoMode::Plain);
    rig.put(&commit_key(7));
    let remote = lunix_sync::chain::RemoteCommitStore::new(rig.backend.clone());
    let c = lunix_sync::reap::half::CachedCommits::start(remote).expect("start");
    let poll = |seq: u64| {
        for _ in 0..50_000_000u64 {
            match c.lookup(CommitSeq(seq)) {
                BucketRead::NotRead => std::thread::yield_now(),
                answered => return answered,
            }
        }
        panic!("no answer");
    };
    assert_eq!(
        c.lookup(CommitSeq(7)),
        BucketRead::NotRead,
        "asked, not yet"
    );
    assert_eq!(poll(7), BucketRead::Read(b"object".to_vec()));
    assert_eq!(poll(9_999_999), BucketRead::Absent);
}

/// Takes the answer of `seg` once the thread has stored it.
fn take_source(w: &SourceWorker, seg: SegId) -> SourceAnswer {
    use lunix_gc::remote::ports::SourceReads;
    for _ in 0..50_000_000u64 {
        if let Some(a) = w.take(seg) {
            return a;
        }
        std::thread::yield_now();
    }
    panic!("no answer");
}

fn hint_at(seg: SegId, off: u32) -> Hint {
    Hint { seg, off, clen: 10 }
}

/// Design 10, RC10: the ranged reads run on the worker's thread; the answer has
/// one result per hint, the groups in order, the bytes the tier fetched and
/// the footer's result, and a second request while the answer waits is not
/// queued again.
#[test]
fn source_worker_reads_off_thread_one_result_per_hint_in_order() {
    use lunix_gc::remote::ports::SourceReads;
    let tier = RecTier::new();
    let (open, gate) = std::sync::mpsc::channel();
    let (done_tx, done) = std::sync::mpsc::channel();
    *tier.read_gate.lock().expect("gate") = Some(gate);
    *tier.read_done.lock().expect("done") = Some(done_tx);
    let w = SourceWorker::start(tier.clone()).expect("start");
    let h = |off: u32| hint_at(id(5), off);
    assert!(w.take(id(5)).is_none(), "no answer before a request");
    let groups = vec![vec![h(0), h(100)], vec![h(9_000)]];
    assert_eq!(w.request(id(5), groups.clone()), Asked::Taken);
    // Asked again while the read runs: the same request, not a second one.
    assert_eq!(w.request(id(5), groups), Asked::Taken);
    open.send(()).expect("open");
    done.recv().expect("the read finished");
    let got = take_source(&w, id(5));
    let offs: Vec<Vec<u8>> = got.results.into_iter().map(|r| r.expect("ok")).collect();
    assert_eq!(
        offs,
        vec![
            0u32.to_le_bytes().to_vec(),
            100u32.to_le_bytes().to_vec(),
            9_000u32.to_le_bytes().to_vec()
        ]
    );
    assert_eq!(got.fetched, 7);
    assert!(got.footer.is_err(), "the footer's result travels with it");
    assert_eq!(
        tier.events(),
        vec![format!("read_source {} 3", id(5).raw())],
        "one tier call for the whole source"
    );
    drop(w);
}

/// M2: a request that is forgotten while its read runs (or waits) leaves no
/// answer, and a later request for the same source gets its own answer, never
/// the stale one. An answer already stored is dropped by the forget too.
#[test]
fn source_worker_forget_drops_the_answer_of_a_running_read() {
    use lunix_gc::remote::ports::SourceReads;
    let tier = RecTier::new();
    let (open, gate) = std::sync::mpsc::channel();
    *tier.read_gate.lock().expect("gate") = Some(gate);
    // One opening per read that can happen: the first may be skipped.
    for _ in 0..3 {
        open.send(()).expect("open");
    }
    let w = SourceWorker::start(tier.clone()).expect("start");
    assert_eq!(
        w.request(id(5), vec![vec![hint_at(id(5), 1)]]),
        Asked::Taken
    );
    w.forget(id(5));
    // The queue holds one job: the new request is `Full` until the thread
    // has taken the forgotten one.
    let again = (0..50_000_000u64).any(|_| {
        std::thread::yield_now();
        w.request(id(5), vec![vec![hint_at(id(5), 2), hint_at(id(5), 3)]]) == Asked::Taken
    });
    assert!(again, "the new request was taken");
    let got = take_source(&w, id(5));
    assert_eq!(got.results.len(), 2, "the answer of the new request");
    assert!(w.take(id(5)).is_none(), "and nothing else is held");
    // Forgotten after the read ran: no answer, whether or not it was stored.
    let asked6 = (0..50_000_000u64).any(|_| {
        std::thread::yield_now();
        w.request(id(6), vec![vec![hint_at(id(6), 1)]]) == Asked::Taken
    });
    assert!(asked6, "taken");
    let want = format!("read_source {} 1", id(6).raw());
    for _ in 0..50_000_000u64 {
        if tier.events().contains(&want) {
            break;
        }
        std::thread::yield_now();
    }
    assert!(tier.events().contains(&want), "the read ran");
    w.forget(id(6));
    for _ in 0..1_000_000u64 {
        assert!(w.take(id(6)).is_none(), "a forgotten answer came back");
    }
    drop(w);
}

/// R-S1: a read that was forgotten while it ran fetched its bytes all the
/// same: the worker hands them out once (`take_dropped`) so the compactor can
/// charge them, and its answer is not kept. Progress grows while it reads.
#[test]
fn source_worker_reports_the_bytes_of_a_dropped_read_once() {
    use lunix_gc::remote::ports::SourceReads;
    let tier = RecTier::new();
    let (open, gate) = std::sync::mpsc::channel();
    *tier.read_gate.lock().expect("gate") = Some(gate);
    let w = SourceWorker::start(tier.clone()).expect("start");
    assert_eq!(w.take_dropped(), 0);
    assert_eq!(
        w.request(id(5), vec![vec![hint_at(id(5), 1)]]),
        Asked::Taken
    );
    // The thread started the read (progress) and waits on the gate.
    for _ in 0..50_000_000u64 {
        if w.progress() >= 1 {
            break;
        }
        std::thread::yield_now();
    }
    assert!(w.progress() >= 1, "the read started");
    w.forget(id(5));
    open.send(()).expect("open");
    let mut dropped = 0;
    for _ in 0..50_000_000u64 {
        dropped = w.take_dropped();
        if dropped > 0 {
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(dropped, 7, "the read's fetched bytes");
    assert_eq!(w.take_dropped(), 0, "once");
    assert!(w.take(id(5)).is_none(), "no answer is kept");
    drop(w);
}

/// S16: a commit-read thread that died is `Closed` (not "not read"), once
/// logged and counted; the commit store maps it to an error that is not
/// `Busy`, so the engine does not take it for "nothing to do".
#[test]
fn a_dead_commit_read_thread_is_reported_and_is_not_busy() {
    use lunix_gc::remote::commit_store::{BucketCommits, BucketRead, RemoteCommits};
    use lunix_iface::store::{CommitInfo, CommitStore};
    use lunix_iface::ErrorKind;
    struct Boom;
    impl CommitStore for Boom {
        fn put(&self, _s: CommitSeq, _o: &[u8]) -> Result<()> {
            Ok(())
        }
        fn get(&self, _s: CommitSeq) -> Result<Vec<u8>> {
            panic!("the read panics (the test kills the thread)");
        }
        fn list(&self) -> Result<Vec<CommitInfo>> {
            Ok(Vec::new())
        }
        fn tip(&self) -> Result<Option<CommitSeq>> {
            Ok(None)
        }
        fn delete(&self, _s: CommitSeq, _f: CommitSeq) -> Result<u64> {
            Ok(0)
        }
        fn set_aside(&self, _s: CommitSeq) -> Result<()> {
            Ok(())
        }
    }
    struct NoScan;
    impl lunix_gc::remote::commit_store::ScannedCommits for NoScan {
        fn commits(&self) -> Option<BTreeMap<CommitSeq, u64>> {
            None
        }
    }
    let c = Arc::new(lunix_sync::reap::half::CachedCommits::start(Boom).expect("start"));
    assert_eq!(c.lookup(CommitSeq(1)), BucketRead::NotRead, "asked");
    let closed = (0..50_000_000u64).any(|_| {
        std::thread::yield_now();
        c.lookup(CommitSeq(2)) == BucketRead::Closed
    });
    assert!(closed, "a dead thread must be seen");
    assert_eq!(c.commit_reads_closed(), 1, "counted once");
    let rc = RemoteCommits::new(
        Arc::new(lunix_testkit::MemStore::new()),
        Arc::new(NoScan),
        c.clone(),
    );
    let e = rc.get(CommitSeq(3)).expect_err("a commit nobody can read");
    assert_ne!(e.kind(), ErrorKind::Busy);
    assert_eq!(e.kind(), ErrorKind::Refused);
}

/// S14: a kind thread that died answers `Closed`, not "queued".
#[test]
fn a_dead_kind_thread_answers_closed() {
    struct Boom;
    impl CommitKinds for Boom {
        fn probe(&self, _seq: CommitSeq) -> Result<Option<Probe>> {
            panic!("the probe panics (the test kills the thread)");
        }
    }
    let w = KindWorker::start(Arc::new(Boom)).expect("start");
    assert_eq!(w.request(CommitSeq(1)), Asked::Taken, "alive when asked");
    let closed = (0..50_000_000u64).any(|_| {
        std::thread::yield_now();
        w.request(CommitSeq(2)) == Asked::Closed
    });
    assert!(closed, "a dead thread must be seen");
}

/// S14: the same for the HEAD thread.
#[test]
fn a_dead_head_thread_answers_closed() {
    struct Boom;
    impl RemoteObjects for Boom {
        fn list_page(&self, _dir: RemoteDir, _after: Option<&str>) -> Result<RemotePage> {
            Ok(RemotePage::default())
        }
        fn head(&self, _key: &RemoteKey) -> Result<Option<u64>> {
            panic!("the HEAD panics (the test kills the thread)");
        }
    }
    let h = HeadWorker::start(Arc::new(Boom), RecTier::new()).expect("start");
    assert_eq!(h.request(id(1)), Asked::Taken, "alive when asked");
    let closed = (0..50_000_000u64).any(|_| {
        std::thread::yield_now();
        h.request(id(2)) == Asked::Closed
    });
    assert!(closed, "a dead thread must be seen");
}

/// M3, E-a: a half is built only over an index that dedups at exactly the
/// token's epoch; the scope is never raised here.
#[test]
fn build_half_refuses_an_index_that_is_not_at_the_tokens_scope() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let epoch = rig.claimed.token().epoch().0;
    assert!(epoch > 0, "state exists: the token has an epoch");
    let index = lunix_testkit::MemIndex::new(Arc::new(lunix_testkit::MemIds::new()));
    let (w, _tier, _reaper) = wiring(&rig);
    assert_eq!(index.dedup_scope(), 0, "an index opened plain");
    let err = build_half(&index, w).expect_err("scope 0 is refused");
    assert!(
        matches!(err, ReapError::DedupScope { scope: 0, epoch: e } if e == epoch),
        "{err}"
    );
    assert_eq!(index.dedup_scope(), 0, "and never raised by the check");
    for scope in [epoch, epoch + 1] {
        index.set_dedup_scope(scope);
        let (w, _t, _r) = wiring(&rig);
        let r = build_half(&index, w);
        assert_eq!(r.is_ok(), scope == epoch, "scope {scope}");
    }
}

fn wiring(rig: &ReapRig) -> (HalfWiring, Arc<RecTier>, Arc<Reaper>) {
    struct NoObjs;
    impl RemoteObjects for NoObjs {
        fn list_page(&self, _d: RemoteDir, _a: Option<&str>) -> Result<RemotePage> {
            Ok(RemotePage::default())
        }
        fn head(&self, _k: &RemoteKey) -> Result<Option<u64>> {
            Ok(None)
        }
    }
    struct NoKinds;
    impl CommitKinds for NoKinds {
        fn probe(&self, _s: CommitSeq) -> Result<Option<Probe>> {
            Ok(None)
        }
    }
    let tier = RecTier::new();
    let reaper = Arc::new(rig.reaper());
    let scanner = Arc::new(Scanner::new(Arc::new(NoObjs), Arc::new(SystemClock)));
    let roots = Arc::new(PublishRoots::new(
        Arc::new(lunix_testkit::MemStore::new()),
        Arc::new(rig.auth.clone()),
        Arc::new(lunix_testkit::MemStore::new()),
        Arc::new(lunix_testkit::MemStore::new()),
        Arc::new(lunix_testkit::PlainCodec::new()),
    ));
    let lease = Arc::new(LeaseView::new(
        rig.claimed.clone(),
        Arc::new(rig.auth.clone()),
        roots,
        scanner.clone(),
    ));
    let w = HalfWiring {
        config: RemoteConfig::default(),
        lease,
        open_floor: OpenFloor::new(id(1)),
        confirmed_at: Duration::ZERO,
        sender: Arc::new(ReaperSender::new(reaper.clone())),
        local: Arc::new(TierLocal::new(tier.clone(), scanner)),
        heads: Arc::new(HeadWorker::start(Arc::new(NoObjs), tier.clone()).expect("heads")),
        kinds: Arc::new(KindWorker::start(Arc::new(NoKinds)).expect("kinds")),
        source: Arc::new(SourceWorker::start(tier.clone()).expect("source")),
        repair: None,
        repair_floor: Duration::ZERO,
        upload_floor: Arc::new(|_| Duration::ZERO),
    };
    (w, tier, reaper)
}

/// RC4, RC8, RC9: `LeaseView` reads the token, the lease, the window of the
/// last roots read and the scan.
#[test]
fn lease_view_reads_token_lease_window_and_scan() {
    for (confirm, want) in [
        (true, GateAuthority::Confirmed),
        (false, GateAuthority::NotLive(FenceState::Claiming)),
    ] {
        let rig = ReapRig::with(CryptoMode::Plain, confirm);
        let (w, _t, _r) = wiring(&rig);
        let lease = w.lease.clone();
        assert_eq!(lease.epoch(), rig.claimed.token().epoch());
        assert_eq!(lease.authority(), want, "confirm={confirm}");
        assert_eq!(lease.window(), None, "no roots read yet: no window");
        assert!(
            !lease.commits_listed(),
            "no scan yet: no complete commit listing"
        );
    }
}

/// `RealTier` maps each seam to the tier (a tier with no bucket: no marks).
#[test]
fn real_tier_maps_every_seam_to_the_tier() {
    use lunix_cache::slab::io::OsIo;
    use lunix_cache::tier::{TierConfig, TierDeps, TieredSegments};
    use lunix_format::{IdLen, TimeMs, VolumeUuid};
    use lunix_iface::clock::ManualClock;
    use lunix_iface::crypto::{ExtentCodec, MetaCodec};
    use lunix_iface::store::SegmentStore;
    use lunix_testkit::{FakeAuthority, MemSpace, MemSpaceConfig, MemStore, PlainCodec};
    let dir = tempfile::tempdir().expect("dir");
    let store = MemStore::new();
    let codec = PlainCodec::new();
    let seg = {
        use lunix_format::{Codec, ExtentKind, Level};
        use lunix_iface::crypto::EncodingDesc;
        let data = vec![7u8; 16 << 10];
        let cid = codec.chunk_id(ExtentKind::Data, &data);
        let mut ext = Vec::new();
        ExtentCodec::seal(
            &codec,
            ExtentKind::Data,
            &cid,
            &EncodingDesc {
                codec: Codec::Raw,
                level: Level(0),
                ulen: 16 << 10,
                dict_id: None,
            },
            &data,
            &mut ext,
        )
        .expect("seal");
        let mut w = store.open_segment().expect("open");
        w.append_extent(&cid, None, &ext).expect("append");
        w.seal(None).expect("seal segment").seg
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    let tier = TieredSegments::new(
        TierDeps {
            local: Arc::new(store.clone()),
            local_packs: Arc::new(store.clone()),
            backend: None,
            volume: VolumeUuid([9; 16]),
            runtime: rt.handle().clone(),
            codec: Arc::new(codec) as Arc<dyn ExtentCodec>,
            meta: Arc::new(codec) as Arc<dyn MetaCodec>,
            space: MemSpace::new(MemSpaceConfig::new(1 << 40), clock.clone()),
            authority: Arc::new(FakeAuthority::new(0)),
            clock,
            io: Arc::new(OsIo),
            dir: dir.path().to_path_buf(),
        },
        TierConfig {
            chunk_size: 16 << 10,
            id_len: IdLen::ThirtyTwo,
            read_timeout: Duration::from_secs(10),
            remote_grace: Duration::from_secs(240),
            pending_max: 64,
            slab_file_len: 8 << 20,
        },
    )
    .expect("a tier with no backend");
    let real = RealTier {
        segs: Arc::new(tier.clone()),
        packs: Arc::new(tier.packs()),
    };
    assert!(real.retire_cache(seg).is_ok());
    assert!(real.delete_sent(seg), "no bucket, no marks");
    assert!(real.cancel_delete(seg));
    assert!(real.retire_pack(id(77)).is_ok());
    assert!(real.clear_pack_mark(id(77)));
    assert!(
        real.mark_remote(seg, 1).is_err(),
        "no inventory without a bucket"
    );
    assert!(real.unlink_local(seg).expect("unlink") > 0);
    assert!(!SegmentStore::list(&store)
        .expect("list")
        .iter()
        .any(|s| s.seg == seg));
    assert!(real.clear_delete_mark(seg));
}
