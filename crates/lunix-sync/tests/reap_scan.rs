//! M14 run B3: the scan, absence confirmation, the evidence bound and the
//! pass floor (B5, B6, B7 of review 41; design sections 6 and 7).

mod chain_common;
mod lease_common;
mod reap_common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chain_common::MODES;
use lunix_format::{CommitSeq, CryptoMode, Epoch, ObjId, SegId, TimeMs};
use lunix_gc::remote::epoch::{AboveMark, AbsenceFault, LiveCopy, Named, Protect};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::gc::{RemoteDir, RemoteEntry, RemoteKey, RemoteObjects, RemotePage};
use lunix_iface::store::GcStateStore;
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::reap::absence::{confirm, Candidate, Retire};
use lunix_sync::reap::evidence::{self, KEEP, PER_PASS};
use lunix_sync::reap::passfloor;
use lunix_sync::reap::scan::{BucketReader, ScanStamp, Scanner};
use reap_common::*;

fn id(counter: u64) -> ObjId {
    ObjId::new(1, counter).expect("id")
}

fn rel(dir: &str, raw: u64) -> String {
    format!("{dir}/{raw:016x}")
}

type PageHook = Box<dyn Fn(RemoteDir, usize) + Send>;

/// A bucket listing in memory: every key with a size, pages of `page`, a
/// failure at one page, a hook after a page, and HEAD answers by key.
struct Fake {
    keys: Mutex<Vec<(String, u64)>>,
    page: usize,
    fail_at: Mutex<Option<(RemoteDir, usize)>>,
    after_page: Mutex<Option<PageHook>>,
    lists: AtomicUsize,
    heads: Mutex<BTreeMap<String, Result<Option<u64>>>>,
    head_calls: AtomicUsize,
}

impl Fake {
    fn new(page: usize) -> Arc<Self> {
        Arc::new(Self {
            keys: Mutex::new(Vec::new()),
            page,
            fail_at: Mutex::new(None),
            after_page: Mutex::new(None),
            lists: AtomicUsize::new(0),
            heads: Mutex::new(BTreeMap::new()),
            head_calls: AtomicUsize::new(0),
        })
    }

    fn add(&self, key: &str, size: u64) {
        let mut keys = self.keys.lock().expect("keys");
        keys.push((key.to_owned(), size));
        keys.sort();
    }

    fn head_is(&self, key: &str, answer: Result<Option<u64>>) {
        self.heads
            .lock()
            .expect("heads")
            .insert(key.to_owned(), answer);
    }
}

fn prefix(dir: RemoteDir) -> &'static str {
    match dir {
        RemoteDir::Map => "map/",
        RemoteDir::Index => "index/",
        RemoteDir::Commits => "commits/",
        RemoteDir::Gc => "gc/",
    }
}

impl RemoteObjects for Fake {
    fn list_page(&self, dir: RemoteDir, after: Option<&str>) -> Result<RemotePage> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        let all: Vec<(String, u64)> = self
            .keys
            .lock()
            .expect("keys")
            .iter()
            .filter(|(k, _)| k.starts_with(prefix(dir)) && after.is_none_or(|a| k.as_str() > a))
            .cloned()
            .collect();
        let n = all.len().min(self.page);
        let page_no = after.map_or(0, |a| {
            self.keys
                .lock()
                .expect("keys")
                .iter()
                .filter(|(k, _)| k.starts_with(prefix(dir)) && k.as_str() <= a)
                .count()
                / self.page
        });
        if *self.fail_at.lock().expect("fail") == Some((dir, page_no)) {
            return Err(Error::Closed);
        }
        let entries: Vec<RemoteEntry> = all[..n]
            .iter()
            .map(|(k, s)| RemoteEntry {
                key: RemoteKey::new(k.clone()).expect("key"),
                size: *s,
            })
            .collect();
        let next = (all.len() > n)
            .then(|| entries.last().map(|e| e.key.as_str().to_owned()))
            .flatten();
        if let Some(hook) = self.after_page.lock().expect("hook").as_ref() {
            hook(dir, page_no);
        }
        Ok(RemotePage { entries, next })
    }

    fn head(&self, key: &RemoteKey) -> Result<Option<u64>> {
        self.head_calls.fetch_add(1, Ordering::SeqCst);
        match self.heads.lock().expect("heads").get(key.as_str()) {
            Some(Ok(v)) => Ok(*v),
            Some(Err(_)) => Err(Error::Closed),
            None => Ok(Some(1)),
        }
    }
}

#[derive(Default)]
struct RecRetire {
    calls: Mutex<Vec<Vec<SegId>>>,
}

impl Retire for RecRetire {
    fn retire(&self, segs: &[SegId]) -> Result<()> {
        self.calls.lock().expect("calls").push(segs.to_vec());
        Ok(())
    }
}

fn clock() -> Arc<dyn Clock> {
    Arc::new(ManualClock::new(TimeMs(1)))
}

/// The scan keeps what the strict parsers know, counts the rest and never
/// makes a candidate of an unknown key (B6).
#[test]
fn unknown_keys_are_counted_never_candidates() {
    let f = Fake::new(2);
    f.add(&rel("map", id(1).raw()), 10);
    f.add(&rel("map", id(2).raw()), 20);
    f.add(&rel("index", id(3).raw()), 30);
    f.add(&rel("commits", 7), 40);
    f.add(&rel("gc", 5), 50);
    // Unknown: nested, uppercase, wrong width, a suffix, a foreign kind in a
    // known directory, a pass of zero.
    for bad in [
        "map/tmp/0000000000000001",
        "map/00000000000000AB",
        "map/0000000000000001.part",
        "index/zz",
        "commits/tmp/0000000000000007",
        "gc/space/0000000000000001",
        "gc/0000000000000000",
        "map/0000000000000000",
    ] {
        f.add(bad, 1);
    }
    let sc = Scanner::new(f.clone(), clock());
    let view = sc.run().expect("scan");
    assert_eq!(
        view.packs.keys().copied().collect::<Vec<_>>(),
        vec![id(1), id(2)]
    );
    assert_eq!(view.runs.keys().copied().collect::<Vec<_>>(), vec![id(3)]);
    assert_eq!(
        view.commits
            .as_ref()
            .map(|c| c.keys().copied().collect::<Vec<_>>()),
        Some(vec![CommitSeq(7)])
    );
    assert_eq!(view.evidence, vec![5]);
    assert_eq!(view.unknown, 8, "{view:?}");
    assert!(view.complete);
    assert!(view.started.is_some());
}

/// B6 / C10: a `commits/` listing that did not finish gives no commit view,
/// so no commit is deleted in that pass. The other directories keep what they
/// read.
#[test]
fn incomplete_commit_listing_gives_no_commit_view() {
    let f = Fake::new(2);
    for n in 1..=5 {
        f.add(&rel("commits", n), 10);
    }
    f.add(&rel("map", id(1).raw()), 10);
    // The second page of `commits/` fails.
    *f.fail_at.lock().expect("fail") = Some((RemoteDir::Commits, 1));
    let sc = Scanner::new(f.clone(), clock());
    let err = sc.run().expect_err("a page error");
    assert_eq!(err.kind(), ErrorKind::Closed);
    let view = sc.view();
    assert!(!view.complete);
    assert_eq!(view.commits, None, "no commit is a candidate");
    assert_eq!(view.packs.len(), 1, "the other directories are kept");
    // Healed: the next scan is complete and has every commit.
    *f.fail_at.lock().expect("fail") = None;
    let view = sc.run().expect("scan");
    assert_eq!(view.commits.map(|c| c.len()), Some(5));
}

/// S4 of review 40: stage C removes what it deleted, and a scan whose pages
/// were read before the DELETE does not bring it back.
#[test]
fn deleted_pack_is_not_listed_again() {
    let f = Fake::new(1);
    let (p1, p2) = (id(1), id(2));
    f.add(&rel("map", p1.raw()), 10);
    f.add(&rel("map", p2.raw()), 10);
    f.add(&rel("commits", 3), 10);
    let sc = Arc::new(Scanner::new(f.clone(), clock()));
    let view = sc.run().expect("scan");
    assert_eq!(view.packs.len(), 2, "existence: both were listed");
    sc.forget(&rk(&rel("map", p1.raw())));
    sc.forget(&rk(&rel("commits", 3)));
    let view = sc.view();
    assert_eq!(view.packs.keys().copied().collect::<Vec<_>>(), vec![p2]);
    assert_eq!(view.commits.map(|c| c.len()), Some(0));
    // A second scan whose first page was read before the DELETE: the hook
    // runs stage C right after the first `map/` page, which listed `p1`.
    let sc2 = sc.clone();
    let key = rk(&rel("map", p1.raw()));
    *f.after_page.lock().expect("hook") = Some(Box::new(move |dir, page| {
        if dir == RemoteDir::Map && page == 0 {
            sc2.forget(&key);
        }
    }));
    let view = sc.run().expect("rescan");
    assert!(
        !view.packs.contains_key(&p1),
        "a page read before the DELETE re-listed it: {view:?}"
    );
    assert!(view.packs.contains_key(&p2));
}

/// N4: a pack and a run can share a raw id; stage C removes by kind.
#[test]
fn forget_removes_by_kind() {
    let f = Fake::new(10);
    let same = id(5);
    f.add(&rel("map", same.raw()), 10);
    f.add(&rel("index", same.raw()), 20);
    let sc = Scanner::new(f.clone(), clock());
    let view = sc.run().expect("scan");
    assert!(view.packs.contains_key(&same) && view.runs.contains_key(&same));
    sc.forget(&rk(&rel("map", same.raw())));
    let view = sc.view();
    assert!(!view.packs.contains_key(&same));
    assert!(
        view.runs.contains_key(&same),
        "the run of the same id stays"
    );
}

/// FZ4: the stamp is a hint; damage or absence means "scan now".
#[test]
fn scan_stamp_is_a_hint() {
    let dir = tempfile::tempdir().expect("dir");
    let stamp = ScanStamp::new(dir.path());
    let week = Duration::from_secs(7 * 24 * 3600);
    assert_eq!(stamp.load().expect("load"), None);
    assert!(stamp.due(TimeMs(10), week).expect("due"), "no stamp");
    stamp.store(TimeMs(1_000_000)).expect("store");
    assert_eq!(stamp.load().expect("load"), Some(TimeMs(1_000_000)));
    assert!(!stamp.due(TimeMs(1_000_000 + 1000), week).expect("due"));
    assert!(stamp
        .due(TimeMs(1_000_000 + 7 * 24 * 3600 * 1000), week)
        .expect("due"));
    assert!(
        stamp.due(TimeMs(5), week).expect("due"),
        "a stamp in the future"
    );
    let path = dir.path().join("state/gc/remote-scan");
    let mut bytes = std::fs::read(&path).expect("read");
    bytes[3] ^= 1;
    std::fs::write(&path, bytes).expect("damage");
    assert_eq!(stamp.load().expect("load"), None, "damage is no stamp");
    assert!(stamp.due(TimeMs(1_000_000), week).expect("due"));
}

fn cand(seg: SegId, live: LiveCopy, named: Named) -> Candidate {
    Candidate {
        seg,
        above: AboveMark::NotAbove,
        live,
        named,
    }
}

/// B5 / import requirement 2: only an authenticated 404 retires. A present
/// object, a failed HEAD and a missing answer retire nothing, and a HEAD error
/// makes no call to the rule at all.
#[test]
fn absence_needs_a_404() {
    let f = Fake::new(10);
    let (old_gone, old_there, old_err) = (
        ObjId::new(1, 10).expect("id"),
        ObjId::new(1, 11).expect("id"),
        ObjId::new(1, 12).expect("id"),
    );
    f.head_is(&rel("segments", old_gone.raw()), Ok(None));
    f.head_is(&rel("segments", old_there.raw()), Ok(Some(9)));
    f.head_is(&rel("segments", old_err.raw()), Err(Error::Closed));
    let ret = RecRetire::default();
    let report = confirm(
        Epoch(2),
        &[
            cand(old_gone, LiveCopy::Dead, Named::Unnamed),
            cand(old_there, LiveCopy::Dead, Named::Unnamed),
            cand(old_err, LiveCopy::Dead, Named::Unnamed),
        ],
        f.as_ref(),
        &ret,
    )
    .expect("report");
    assert_eq!(report.retired, vec![old_gone]);
    assert_eq!(report.present, vec![old_there]);
    assert_eq!(report.head_failed, vec![old_err]);
    assert_eq!(
        *ret.calls.lock().expect("calls"),
        vec![vec![old_gone]],
        "one retire call, only the 404"
    );
    assert_eq!(f.head_calls.load(Ordering::SeqCst), 3);
}

/// R11: a listing is never read for absence. The listing omits a segment (it
/// lags, or lies); the HEAD says it is there; nothing is retired, and the
/// confirm step made no LIST at all.
#[test]
fn list_lie_retires_nothing() {
    let f = Fake::new(10);
    let seg = ObjId::new(1, 40).expect("id");
    // The listing does not hold it; the object is there.
    f.head_is(&rel("segments", seg.raw()), Ok(Some(4096)));
    let ret = RecRetire::default();
    let report = confirm(
        Epoch(2),
        &[cand(seg, LiveCopy::Dead, Named::Unnamed)],
        f.as_ref(),
        &ret,
    )
    .expect("report");
    assert!(report.retired.is_empty());
    assert_eq!(report.present, vec![seg]);
    assert!(ret.calls.lock().expect("calls").is_empty());
    assert_eq!(f.lists.load(Ordering::SeqCst), 0, "absence never lists");
}

/// S8: a 404 for a segment something still needs is an integrity event, not a
/// retire; a protected id or an unjudged segment makes no HEAD.
#[test]
fn absent_but_named_segment_is_an_error_not_a_retire() {
    let f = Fake::new(10);
    let named = ObjId::new(1, 1).expect("id");
    let live = ObjId::new(1, 2).expect("id");
    let current = ObjId::new(2, 3).expect("id");
    let own = ObjId::new(1, 4).expect("id");
    let unjudged = ObjId::new(1, 5).expect("id");
    for s in [named, live, current, own, unjudged] {
        f.head_is(&rel("segments", s.raw()), Ok(None));
    }
    let ret = RecRetire::default();
    let report = confirm(
        Epoch(2),
        &[
            cand(named, LiveCopy::Dead, Named::ByFull),
            cand(live, LiveCopy::Live, Named::Unnamed),
            cand(current, LiveCopy::Dead, Named::Unnamed),
            Candidate {
                seg: own,
                above: AboveMark::Protected(Protect::OwnOpen),
                live: LiveCopy::Dead,
                named: Named::Unnamed,
            },
            cand(unjudged, LiveCopy::NotJudged, Named::Unnamed),
        ],
        f.as_ref(),
        &ret,
    )
    .expect("report");
    assert_eq!(
        report.integrity,
        vec![
            (named, AbsenceFault::NamedByFull),
            (live, AbsenceFault::LiveCopy),
            (current, AbsenceFault::CurrentOrLaterEpoch),
        ]
    );
    assert_eq!(report.not_judged, vec![own, unjudged]);
    assert!(report.retired.is_empty());
    assert!(
        ret.calls.lock().expect("calls").is_empty(),
        "nothing retired"
    );
    assert_eq!(
        f.head_calls.load(Ordering::SeqCst),
        3,
        "the protected and the unjudged ids cost no HEAD"
    );
}

/// B7 / rule 6: the bucket keeps its newest `KEEP` evidence objects, at most
/// `PER_PASS` die per call, the newest never dies, and the fence applies.
#[test]
fn evidence_bound_remote() {
    let rig = ReapRig::new(CryptoMode::Plain);
    let total = KEEP + 76;
    for pass in 1..=total {
        rig.put(&rel("gc", u64::try_from(pass).expect("small")));
    }
    let reader = BucketReader::new(rig.backend.clone());
    let sc = Scanner::new(Arc::new(reader), rig.clock.clone());
    let reaper = rig.reaper();
    // Before the bound: nothing to do. (Existence: the objects are listed.)
    let view = sc.run().expect("scan");
    assert_eq!(view.evidence.len(), total);
    let fence = rig.auth.delete_fence(rig.claimed.token()).expect("fence");
    // A fenced owner prunes nothing.
    let fenced = ReapRig::new(CryptoMode::Plain);
    for pass in 1..=total {
        fenced.put(&rel("gc", u64::try_from(pass).expect("small")));
    }
    let freaper = fenced.reaper();
    let ffence = fenced
        .auth
        .delete_fence(fenced.claimed.token())
        .expect("fence");
    fenced
        .auth
        .note_commit_lost(Epoch(fenced.auth.epoch().0 + 1));
    let out = evidence::prune(&view.evidence, &freaper, &ffence).expect("prune");
    assert!(
        out.deleted.is_empty() && out.kept.len() == PER_PASS,
        "{out:?}"
    );
    assert_eq!(fenced.deletes(), 0);

    let mut rounds = 0;
    let mut passes = view.evidence.clone();
    loop {
        let before = rig.deletes();
        let out = evidence::prune(&passes, &reaper, &fence).expect("prune");
        assert!(rig.deletes() - before <= PER_PASS, "at most 16 per call");
        rounds += 1;
        passes.retain(|p| !out.deleted.contains(p));
        if out.over == 0 {
            break;
        }
        assert!(rounds < 20, "converges");
    }
    assert_eq!(rounds, 5, "76 over, 16 per call");
    assert_eq!(passes.len(), KEEP);
    assert_eq!(passes.first().copied(), Some(77), "the oldest went first");
    assert_eq!(
        passes.last().copied(),
        Some(u64::try_from(total).expect("small"))
    );
    // The bucket agrees, and the pass floor did not move.
    let view = sc.run().expect("rescan");
    assert_eq!(view.evidence, passes);
    assert_eq!(
        lunix_sync::publish::bucket_gc_high(&rig.backend).expect("high"),
        u64::try_from(total).expect("small")
    );
    // At the bound nothing is sent.
    let before = rig.deletes();
    let out = evidence::prune(&passes, &reaper, &fence).expect("prune");
    assert_eq!((out.deleted.len(), out.over), (0, 0));
    assert_eq!(rig.deletes(), before);
}

/// G12 / FZ5: the first pass after an import does not collide with an earlier
/// owner's `gc/<pass>`.
#[test]
fn pass_floor_seeded_no_collision() {
    for mode in MODES {
        let rig = ReapRig::new(mode);
        for pass in [3u64, 9, 37] {
            rig.put(&rel("gc", pass));
        }
        let store = lunix_testkit::store::MemStore::new();
        assert_eq!(
            store.next_pass().expect("next"),
            1,
            "{mode:?}: without a seed the new owner's first pass collides with gc/1..37"
        );
        let high = passfloor::seed(&rig.backend, &store).expect("seed");
        assert_eq!(high, 37, "{mode:?}");
        assert!(store.next_pass().expect("next") > 37, "{mode:?}");
        // A LIST error seeds nothing and is an error.
        let store2 = lunix_testkit::store::MemStore::new();
        rig.host
            .handle
            .script(OpKind::List, "/gc", Calls::Every, Fault::Status(500));
        assert!(passfloor::seed(&rig.backend, &store2).is_err(), "{mode:?}");
        assert_eq!(
            store2.next_pass().expect("next"),
            1,
            "{mode:?}: nothing seeded"
        );
    }
}

/// The real reader over the fault bucket: pages, the strict parsers and a
/// HEAD that is `None` only for a 404.
#[test]
fn bucket_reader_lists_pages_and_heads() {
    let rig = ReapRig::new(CryptoMode::Plain);
    for n in 1..=7 {
        rig.put(&rel("map", id(n).raw()));
    }
    rig.put("map/not-a-pack");
    rig.put(&rel("commits", 900));
    let reader = Arc::new(BucketReader::new(rig.backend.clone()));
    let sc = Scanner::new(reader.clone(), rig.clock.clone());
    let view = sc.run().expect("scan");
    assert_eq!(view.packs.len(), 7);
    assert_eq!(view.unknown, 1, "the odd key is counted");
    // The claim wrote its own commits; the odd one is ours.
    assert!(view
        .commits
        .as_ref()
        .is_some_and(|c| c.contains_key(&CommitSeq(900))));
    assert_eq!(
        reader.head(&rk(&rel("map", id(1).raw()))).expect("head"),
        Some(6)
    );
    assert_eq!(
        reader.head(&rk(&rel("map", id(99).raw()))).expect("head"),
        None
    );
    rig.host
        .handle
        .script(OpKind::Head, "map/", Calls::Every, Fault::Bodiless(500));
    assert!(
        reader.head(&rk(&rel("map", id(1).raw()))).is_err(),
        "a server error is never `None`"
    );
}
