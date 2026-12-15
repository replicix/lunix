//! The compare of the clearing pass (M17 A2) against a scripted bucket: no
//! lease, no renewals, no live LIST. `account` and `ask_repairs` are the
//! decisions `compare` takes between the LIST and the repair queue.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use lunix_format::commit::Commit;
use lunix_format::{CryptoMode, ObjId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::ports::{Gen, ObjHead, RepairAnswer, RepairSink};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::BucketCompare;
use lunix_iface::store::{CommitStore, SegmentStore};
use lunix_iface::Error;
use lunix_sync::reap::scan::ObjectInventory;

use super::{account, ask_repairs, local_objects_of, marks_loss, Local};
use crate::testsupport::{payload, Driver, Scratch, VolumeBuilder};

/// This tenure's lease epoch; the objects below are of an earlier one.
const TENURE: u64 = 5;
const SIZE: u64 = 4096;

fn seg(counter: u64) -> Local {
    let id = ObjId::new(TENURE - 2, counter).expect("an id");
    Local {
        obj: ObjectRef::Segment(id),
        id,
        size: SIZE,
    }
}

/// The publisher's repair port: records what it was asked, answers `Done`.
#[derive(Default)]
struct Asked(Mutex<Vec<ObjectRef>>);

impl RepairSink for Asked {
    fn repair(&self, obj: ObjectRef, _gen: Gen, _not_before: Duration) -> RepairAnswer {
        self.0.lock().expect("asked").push(obj);
        RepairAnswer::Done
    }

    fn head_object(&self, _obj: ObjectRef, _not_before: Duration) -> ObjHead {
        ObjHead::Failed
    }
}

/// The compare's decisions over `local` with a LIST that lists nothing and a
/// HEAD answering `head`; the number of HEADs asked and what the publisher was
/// asked to repair.
fn run(
    local: &[Local],
    head: impl Fn(&Local) -> Result<Option<u64>, Error>,
) -> (BucketCompare, usize, Vec<ObjectRef>, bool) {
    let heads = Cell::new(0usize);
    let mut out = BucketCompare::default();
    let missing = account(
        local,
        &ObjectInventory::default(),
        &BTreeSet::new(),
        TENURE,
        &|o| {
            heads.set(heads.get() + 1);
            head(o)
        },
        "t",
        &mut out,
    );
    let marked = marks_loss(false, &missing);
    let sink = Asked::default();
    ask_repairs(&missing, Some(&sink), Duration::ZERO, &mut out);
    let asked = sink.0.into_inner().expect("asked");
    (out, heads.get(), asked, marked)
}

/// M-A2-15: the LIST lacks O, a HEAD that finds it at the local size accounts
/// for it: nothing is repaired, nothing is lost, the marker may clear.
#[test]
fn a_list_absence_with_a_head_200_of_the_same_size_is_accounted() {
    let o = seg(1);
    let (out, heads, asked, marked) = run(&[o], |_| Ok(Some(SIZE)));
    assert!(!marked, "no marker: the HEAD found it");
    assert_eq!(heads, 1, "the LIST absence is confirmed by a HEAD");
    assert_eq!((out.on_bucket, out.repairing, out.repaired), (1, 0, 0));
    assert_eq!((out.lost, out.unaccounted), (0, 0));
    assert!(asked.is_empty(), "nothing is put back: {asked:?}");
}

/// M-A2-15: a HEAD 404 (or another size under the id) sends the object to the
/// repair, which is the only thing that can make it accounted.
#[test]
fn a_list_absence_with_a_head_404_or_another_size_is_repaired() {
    let o = seg(2);
    for answer in [None, Some(SIZE + 1)] {
        let (out, heads, asked, marked) = run(&[o], |_| Ok(answer));
        assert!(marked, "{answer:?}: no marker stands, the loss writes it");
        assert_eq!(heads, 1);
        assert_eq!(asked, vec![o.obj], "{answer:?}: the repair is asked");
        assert_eq!((out.repaired, out.on_bucket), (1, 0), "{answer:?}");
    }
}

/// A HEAD error concludes nothing: the object stays unaccounted (the marker
/// stays) and nothing is put back on a guess.
#[test]
fn a_head_error_leaves_the_object_unaccounted_and_unrepaired() {
    let (out, _, asked, marked) = run(&[seg(3)], |_| Err(Error::Io(std::io::Error::other("503"))));
    assert_eq!((out.unaccounted, out.on_bucket, out.repaired), (1, 0, 0));
    assert!(!marked && asked.is_empty(), "{asked:?}");
}

/// An object the LIST shows at its size, one a list entry covers and one of
/// this tenure's epoch cost no HEAD and no repair.
#[test]
fn only_a_list_absence_costs_a_head() {
    let (listed, covered, mine) = (seg(4), seg(5), {
        let id = ObjId::new(TENURE, 6).expect("an id");
        Local {
            obj: ObjectRef::Segment(id),
            id,
            size: SIZE,
        }
    });
    let mut inv = ObjectInventory::default();
    inv.segments.insert(listed.id, SIZE);
    let mut out = BucketCompare::default();
    let heads = Cell::new(0usize);
    let missing = account(
        &[listed, covered, mine],
        &inv,
        &BTreeSet::from([covered.obj]),
        TENURE,
        &|_| {
            heads.set(heads.get() + 1);
            Ok(None)
        },
        "t",
        &mut out,
    );
    assert_eq!((out.on_bucket, out.listed, out.this_tenure), (1, 1, 1));
    assert!(missing.is_empty());
    assert_eq!(heads.get(), 0);
}

/// M-A2-10: a segment that only an older retained FULL names (the tip's name
/// list lacks it) and that is still local is part of the compare's local set,
/// so the bucket's lack of it is asked of the publisher, never dropped. The
/// compare reads the local files, not any commit's name list.
#[test]
fn an_object_named_only_by_an_older_full_is_still_compared() {
    const CS: u32 = 16 << 10;
    let scratch = Scratch::new("a2b-old-full");
    let tv = VolumeBuilder::new(scratch.path().join("a"))
        .mode(CryptoMode::Plain)
        .chunk_size(CS)
        .size_bytes(4 << 20)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv.open_with(|_| {}).expect("open");
    let write_chunks = |round: u64| {
        let mut d = Driver::new(&stack).expect("driver");
        for chunk in 0..8u64 {
            let data = payload(round * 100 + chunk, CS as usize);
            let st = d.write(0, chunk * u64::from(CS), &data, false);
            assert!(st.is_ok(), "write: {st:?}");
        }
        let st = d.flush(0);
        assert!(st.is_ok(), "flush: {st:?}");
    };
    let fulls = || {
        let codec: std::sync::Arc<dyn CommitCodec> = stack.crypto.meta().clone();
        let mut fulls = Vec::new();
        for info in CommitStore::list(&stack.store).expect("commits") {
            let bytes = CommitStore::get(&stack.store, info.seq).expect("commit");
            if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
                fulls.push(f);
            }
        }
        fulls.sort_by_key(|f| f.common.commit_seq);
        fulls
    };
    write_chunks(1);
    stack.engine.commit_now(true).expect("the first FULL");
    let first = fulls().pop().expect("a FULL").new_segments;
    write_chunks(2);
    stack.engine.commit_now(true).expect("the tip");
    let all = fulls();
    let tip = all.last().expect("the tip FULL").new_segments.clone();
    let old = *first.first().expect("the first FULL introduced a segment");
    assert!(all.len() >= 2, "an older FULL is retained");
    assert!(!tip.contains(&old), "the tip's name list lacks the segment");
    let on_disk: Vec<ObjId> = SegmentStore::list_local(&stack.store)
        .expect("local")
        .into_iter()
        .map(|s| s.seg)
        .collect();
    assert!(on_disk.contains(&old), "the segment is still local");

    let local = local_objects_of(&stack.store, &*stack.index).expect("the local objects");
    assert!(
        local.iter().any(|o| o.obj == ObjectRef::Segment(old)),
        "the compare's local set holds the segment only an older FULL names"
    );
    // The bucket lacks everything (a scripted 404): every local segment is
    // asked of the publisher, the old one included.
    let segs: Vec<Local> = local
        .iter()
        .copied()
        .filter(|o| matches!(o.obj, ObjectRef::Segment(_)))
        .collect();
    let (out, _, asked) = {
        let mut out = BucketCompare::default();
        let missing = account(
            &segs,
            &ObjectInventory::default(),
            &BTreeSet::new(),
            u64::MAX,
            &|_| Ok(None),
            "t",
            &mut out,
        );
        let sink = Asked::default();
        ask_repairs(&missing, Some(&sink), Duration::ZERO, &mut out);
        (out, (), sink.0.into_inner().expect("asked"))
    };
    assert!(asked.contains(&ObjectRef::Segment(old)), "asked: {asked:?}");
    assert_eq!(out.repaired, u64::try_from(segs.len()).expect("count"));
}
