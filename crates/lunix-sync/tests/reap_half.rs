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

use lunix_format::{CryptoMode, ObjId, PackId, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::ports::{
    HeadAnswer, Heads, LocalSide, Sender, Settle, SubmitFail, Unsent as GcUnsent,
};
use lunix_iface::clock::SystemClock;
use lunix_iface::gc::{RemoteDir, RemoteEntry, RemoteKey, RemoteObjects, RemotePage};
use lunix_iface::{Error, Result};
use lunix_sync::reap::half::{HeadWorker, ReaperSender, TierLocal, TierPrep, TierSeams};
use lunix_sync::reap::scan::Scanner;
use lunix_sync::reap::{NoPoints, Prep};
use reap_common::*;

const WAIT: Duration = Duration::from_secs(20);

/// A tier that records every call and answers by switches.
#[derive(Default)]
struct RecTier {
    log: Mutex<Vec<String>>,
    mark: Mutex<bool>,
    fail_retire: Mutex<bool>,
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
    let sender = ReaperSender::new(reaper.clone(), WAIT);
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
    assert_eq!(sender.submit(&rk(&seg(2))), Err(SubmitFail::Busy));
    assert!(sender.submit(&rk("lease")).is_err());
}

/// The fence refusal of a claim that is not confirmed is `Unsent(Fence)`.
#[test]
fn an_unconfirmed_owner_settles_unsent_fence() {
    let rig = ReapRig::with(CryptoMode::Plain, false);
    let reaper = Arc::new(rig.reaper());
    let sender = ReaperSender::new(reaper.clone(), WAIT);
    rig.put(&seg(1));
    sender.submit(&rk(&seg(1))).expect("submit");
    assert!(reaper.wait_idle(WAIT));
    let got = sender.drain();
    assert_eq!(got[0].settle, Settle::Unsent(GcUnsent::Fence));
    assert!(rig.exists(&seg(1)));
}

/// An open reaper says so (RC15), and a cancel of a key nobody queued is
/// `true`: nothing of it can still be sent.
#[test]
fn an_open_reaper_is_visible_and_a_cancel_of_nothing_is_true() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let reaper = Arc::new(rig.reaper());
    let sender = ReaperSender::new(reaper.clone(), WAIT);
    assert!(!sender.is_closed());
    assert!(
        sender.cancel(&rk(&seg(9))),
        "nothing queued, nothing to send"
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
    for _ in 0..2000 {
        if let Some(a) = h.take(seg) {
            return a;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("no answer");
}

/// K5, RC10, O12: the answer comes from a thread, a 404 retires the cache
/// first, a 200 is `Present`, an error and a failed retire are `Failed`.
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
    h.request(a);
    assert_eq!(wait_for(&h, a), HeadAnswer::Absent);
    assert_eq!(tier.events(), vec![format!("retire_cache {}", a.raw())]);
    h.request(b);
    assert_eq!(wait_for(&h, b), HeadAnswer::Present(4096));
    h.request(c);
    assert_eq!(wait_for(&h, c), HeadAnswer::Failed);
    assert_eq!(tier.events().len(), 1, "only a 404 retires");
    *tier.fail_retire.lock().expect("fail") = true;
    h.request(a);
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
    local.mark_remote(id(1), 5).expect("mark_remote");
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
            format!("mark_remote {} 5", id(1).raw()),
        ]
    );
}
