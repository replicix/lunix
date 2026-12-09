//! The evidence for a whole-segment eviction (M12 run C1): the pin check, one
//! HEAD, the pin check again (plan rules 1 and 2). The mutations of the review
//! each turn one of these red.

mod evict_common;
mod miss_common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use evict_common::*;
use lunix_cache::evict::{Evidence, Pin, PinReason, Verdict};
use lunix_format::commit::{
    Commit, CommitKind, CommonHeader, Delta, DeltaRef, Full, RecordsCodec, RefKind,
};
use lunix_format::{CommitSeq, Epoch, SegId, TimeMs, WriteSeq};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitInfo, CommitStore, PinKind, PinRoot, PinSource};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_testkit::plain::PlainCodec;
use lunix_testkit::MemStore;
use miss_common::real::{cells, Fixture};
use miss_common::MemDisk;

fn full(codec: &PlainCodec, seq: u64, segs: &[SegId]) -> Vec<u8> {
    let mut f = Full::genesis([1; 32], 1 << 20, [2; 32], TimeMs(0));
    f.common.commit_seq = CommitSeq(seq);
    f.new_segments = segs.to_vec();
    codec
        .seal_commit(&Commit::Full(f))
        .expect("seal a FULL")
        .bytes
}

fn delta(codec: &PlainCodec, seq: u64, segs: &[SegId]) -> Vec<u8> {
    let d = Delta {
        common: CommonHeader {
            kind: CommitKind::Delta,
            commit_seq: CommitSeq(seq),
            epoch: Epoch(0),
            parent_hash: [1; 32],
            created_at: TimeMs(0),
        },
        prev_cut_seq: WriteSeq(0),
        cut_seq: WriteSeq(1),
        size: 1 << 20,
        records_codec: RecordsCodec::Raw,
        records_ulen: 0,
        records: Vec::new(),
        refs: segs
            .iter()
            .map(|s| DeltaRef {
                kind: RefKind::Segment,
                id: s.raw(),
                hash: [3; 32],
            })
            .collect(),
    };
    codec
        .seal_commit(&Commit::Delta(d))
        .expect("seal a DELTA")
        .bytes
}

/// A commit store that lets a test change the world at its n-th `list`.
struct RacyCommits {
    inner: MemStore,
    lists: AtomicUsize,
    at: usize,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CommitStore for RacyCommits {
    fn put(&self, seq: CommitSeq, object: &[u8]) -> lunix_iface::Result<()> {
        self.inner.put(seq, object)
    }
    fn get(&self, seq: CommitSeq) -> lunix_iface::Result<Vec<u8>> {
        self.inner.get(seq)
    }
    fn list(&self) -> lunix_iface::Result<Vec<CommitInfo>> {
        let n = self.lists.fetch_add(1, Ordering::SeqCst) + 1;
        if n == self.at {
            if let Some(h) = self.hook.lock().expect("hook").take() {
                h();
            }
        }
        self.inner.list()
    }
    fn tip(&self) -> lunix_iface::Result<Option<CommitSeq>> {
        self.inner.tip()
    }
    fn delete(&self, seq: CommitSeq, floor: CommitSeq) -> lunix_iface::Result<u64> {
        self.inner.delete(seq, floor)
    }
    fn set_aside(&self, seq: CommitSeq) -> lunix_iface::Result<()> {
        self.inner.set_aside(seq)
    }
}

/// A pin source whose answer changes at its n-th call.
struct RacyPins {
    inner: MemStore,
    calls: AtomicUsize,
    at: usize,
    then: Vec<PinRoot>,
}

impl PinSource for RacyPins {
    fn roots(&self) -> lunix_iface::Result<Vec<PinRoot>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) + 1 >= self.at {
            return Ok(self.then.clone());
        }
        self.inner.roots()
    }
}

struct World {
    b: EvictBed,
    _dir: tempfile::TempDir,
    store: MemStore,
    codec: PlainCodec,
}

fn world(f: &Fixture) -> World {
    let dir = scratch();
    let root = dir.path().join("vol");
    let b = EvictBed::new(f, &root, Arc::new(MemDisk::new()));
    World {
        b,
        _dir: dir,
        store: MemStore::new(),
        codec: PlainCodec::new(),
    }
}

impl World {
    fn evidence(&self) -> Evidence {
        self.evidence_over(Arc::new(self.store.clone()), Arc::new(self.store.clone()))
    }

    fn evidence_over(&self, commits: Arc<dyn CommitStore>, pins: Arc<dyn PinSource>) -> Evidence {
        Evidence::new(
            self.b.tier.clone(),
            self.b.auth.clone(),
            pins,
            commits,
            Arc::new(self.codec),
        )
    }

    /// A sealed and uploaded segment.
    fn segment(&self, f: &Fixture, seed: u64) -> (SegId, u64) {
        let seg = self.b.seal(f, seed, 2);
        let size = self.b.upload(seg);
        (seg, size)
    }

    fn put(&self, seq: u64, bytes: Vec<u8>) {
        self.store
            .put(CommitSeq(seq), &bytes)
            .expect("put a commit");
    }

    fn verdict(&self, ev: &Evidence, seg: SegId, size: u64) -> Verdict {
        let mut t = self.b.tier.evict_ticket(seg).expect("ticket");
        let v = ev.classify(&mut t, size).expect("classify");
        // The ticket keeps the proof exactly when the verdict is Evictable.
        assert_eq!(
            t.proven(),
            matches!(v, Verdict::Evictable { .. }).then_some(size),
            "{v:?}"
        );
        v
    }

    fn heads(&self) -> u64 {
        self.b.count(OpKind::Head)
    }
}

fn above(after_head: bool) -> Verdict {
    Verdict::Pinned(Pin {
        reason: PinReason::AboveTip,
        after_head,
    })
}

#[test]
fn a_commit_above_the_tip_pins_its_segments_with_no_request() {
    for f in cells() {
        let w = world(&f);
        let (x, xs) = w.segment(&f, 1);
        let (y, ys) = w.segment(&f, 2);
        w.put(1, full(&w.codec, 1, &[y]));
        w.put(2, full(&w.codec, 2, &[x]));
        w.b.auth.set_published(Some(CommitSeq(1)), None);
        let ev = w.evidence();
        let heads = w.heads();
        // X is named by commit 2, above the tip 1: pinned, and no HEAD.
        assert_eq!(w.verdict(&ev, x, xs), above(false), "{f:?}");
        assert_eq!(w.heads(), heads, "{f:?}: no request for a pinned segment");
        // Y is named by commit 1, at the tip: published, so evictable.
        assert_eq!(
            w.verdict(&ev, y, ys),
            Verdict::Evictable { size: ys },
            "{f:?}"
        );
        let st = ev.stats();
        assert_eq!((st.pinned_above_tip, st.heads, st.evictable), (1, 1, 1));
    }
}

#[test]
fn without_a_confirmed_tip_every_local_commit_pins() {
    let f = &cells()[0];
    let w = world(f);
    let (x, xs) = w.segment(f, 1);
    w.put(0, full(&w.codec, 0, &[x]));
    let ev = w.evidence();
    assert_eq!(w.verdict(&ev, x, xs), above(false));
}

#[test]
fn a_delta_above_the_tip_pins_the_segments_it_references() {
    let f = &cells()[0];
    let w = world(f);
    let (x, xs) = w.segment(f, 1);
    w.put(1, full(&w.codec, 1, &[]));
    w.put(2, delta(&w.codec, 2, &[x]));
    w.b.auth.set_published(Some(CommitSeq(1)), None);
    let ev = w.evidence();
    assert_eq!(w.verdict(&ev, x, xs), above(false));
}

#[test]
fn a_root_pins_the_segments_of_its_commit() {
    for kind in [
        PinKind::Unpublished,
        PinKind::Snapshot,
        PinKind::Reader,
        PinKind::Hold,
    ] {
        let f = &cells()[0];
        let w = world(f);
        let (x, xs) = w.segment(f, 1);
        // Published (at the tip), so only the root pins it.
        w.put(1, full(&w.codec, 1, &[x]));
        w.b.auth.set_published(Some(CommitSeq(1)), None);
        let ev = w.evidence();
        assert_eq!(w.verdict(&ev, x, xs), Verdict::Evictable { size: xs });
        w.store.set_pins(vec![PinRoot {
            kind,
            name: "r".to_owned(),
            commit_seq: CommitSeq(1),
            deadline: None,
        }]);
        assert_eq!(
            w.verdict(&ev, x, xs),
            Verdict::Pinned(Pin {
                reason: PinReason::Root,
                after_head: false
            }),
            "{kind:?}"
        );
    }
}

#[test]
fn a_pin_that_cannot_be_read_is_an_error_and_sends_no_head() {
    let f = &cells()[0];
    let w = world(f);
    let (x, xs) = w.segment(f, 1);
    // A root names a commit that is not in the local store.
    w.store.set_pins(vec![PinRoot {
        kind: PinKind::Snapshot,
        name: "s".to_owned(),
        commit_seq: CommitSeq(7),
        deadline: None,
    }]);
    let ev = w.evidence();
    let heads = w.heads();
    let mut t = w.b.tier.evict_ticket(x).expect("ticket");
    ev.classify(&mut t, xs).expect_err("fail closed");
    // A pin source that fails.
    w.store.set_pins(Vec::new());
    w.store.fail_pins(true);
    ev.classify(&mut t, xs).expect_err("fail closed");
    // A commit that does not authenticate.
    w.store.fail_pins(false);
    w.put(1, b"not a commit".to_vec());
    ev.classify(&mut t, xs).expect_err("fail closed");
    assert_eq!(w.heads(), heads);
    assert_eq!(t.proven(), None);
}

#[test]
fn the_head_is_one_request_and_its_size_is_compared() {
    for f in cells() {
        let w = world(&f);
        let (x, xs) = w.segment(&f, 1);
        let ev = w.evidence();
        let before = w.b.bucket.ops().len();
        assert_eq!(w.verdict(&ev, x, xs), Verdict::Evictable { size: xs });
        let ops = w.b.bucket.ops();
        assert_eq!(ops.len(), before + 1, "{f:?}: one request per victim");
        assert_eq!(w.heads(), 1);

        // The bucket holds another size.
        let (z, zs) = w.segment(&f, 2);
        w.b.upload_bytes(z, vec![0u8; usize::try_from(zs).expect("size") + 5]);
        assert_eq!(
            w.verdict(&ev, z, zs),
            Verdict::Unproven,
            "{f:?}: other size"
        );

        // Not in the bucket.
        let m = w.b.seal(&f, 3, 2);
        let ms = u64::try_from(w.b.object_of(m).len()).expect("size");
        assert_eq!(w.verdict(&ev, m, ms), Verdict::Unproven, "{f:?}: 404");
        assert_eq!(ev.stats().unproven, 2);
    }
}

#[test]
fn a_head_error_is_an_error_not_unproven() {
    let f = &cells()[0];
    let w = world(f);
    let (x, xs) = w.segment(f, 1);
    let ev = w.evidence();
    w.b.fault
        .script(OpKind::Head, "", Calls::Every, Fault::Status(503));
    let mut t = w.b.tier.evict_ticket(x).expect("ticket");
    ev.classify(&mut t, xs).expect_err("a failing bucket");
    assert_eq!(t.proven(), None);
    assert_eq!(ev.stats().unproven, 0);
}

#[test]
fn a_commit_that_appears_while_the_head_is_out_pins_the_segment() {
    for f in cells() {
        let w = world(&f);
        let (x, xs) = w.segment(&f, 1);
        // The publisher uploaded X (it is in the bucket) and commit 1, which
        // names it, is written after the first scan and before the second.
        let store = w.store.clone();
        let commit = full(&w.codec, 1, &[x]);
        let racy = Arc::new(RacyCommits {
            inner: w.store.clone(),
            lists: AtomicUsize::new(0),
            at: 2,
            hook: Mutex::new(Some(Box::new(move || {
                store
                    .put(CommitSeq(1), &commit)
                    .expect("the commit appears");
            }))),
        });
        let ev = w.evidence_over(racy, Arc::new(w.store.clone()));
        assert_eq!(w.verdict(&ev, x, xs), above(true), "{f:?}");
        let st = ev.stats();
        assert_eq!((st.heads, st.pinned_after_head, st.evictable), (1, 1, 0));
    }
}

#[test]
fn a_root_that_appears_while_the_head_is_out_pins_the_segment() {
    let f = &cells()[0];
    let w = world(f);
    let (x, xs) = w.segment(f, 1);
    w.put(1, full(&w.codec, 1, &[x]));
    w.b.auth.set_published(Some(CommitSeq(1)), None);
    let pins = Arc::new(RacyPins {
        inner: w.store.clone(),
        calls: AtomicUsize::new(0),
        at: 2,
        then: vec![PinRoot {
            kind: PinKind::Snapshot,
            name: "s".to_owned(),
            commit_seq: CommitSeq(1),
            deadline: None,
        }],
    });
    let ev = w.evidence_over(Arc::new(w.store.clone()), pins);
    assert_eq!(
        w.verdict(&ev, x, xs),
        Verdict::Pinned(Pin {
            reason: PinReason::Root,
            after_head: true
        })
    );
}

#[test]
fn the_tip_is_read_again_after_the_head() {
    let f = &cells()[0];
    let w = world(f);
    let (x, xs) = w.segment(f, 1);
    w.put(1, full(&w.codec, 1, &[x]));
    // The first scan read the tip 1 (commit 1 published); a failover resets
    // the tip to nothing while the first scan is still listing.
    w.b.auth.set_published(Some(CommitSeq(1)), None);
    let auth = w.b.auth.clone();
    let racy = Arc::new(RacyCommits {
        inner: w.store.clone(),
        lists: AtomicUsize::new(0),
        at: 1,
        hook: Mutex::new(Some(Box::new(move || auth.set_published(None, None)))),
    });
    let ev = w.evidence_over(racy, Arc::new(w.store.clone()));
    assert_eq!(w.verdict(&ev, x, xs), above(true));
}

#[test]
fn stats_count_each_cause_once() {
    let f = &cells()[0];
    let w = world(f);
    let (x, xs) = w.segment(f, 1);
    let ev = w.evidence();
    let _ = w.verdict(&ev, x, xs);
    let st = ev.stats();
    let by: BTreeMap<&str, u64> = [
        ("above", st.pinned_above_tip),
        ("root", st.pinned_root),
        ("after", st.pinned_after_head),
        ("unproven", st.unproven),
        ("evictable", st.evictable),
    ]
    .into_iter()
    .collect();
    assert_eq!(by["evictable"], 1);
    assert_eq!(by.values().sum::<u64>(), 1);
}
