//! The compare of the clearing pass (M17 A2) against a scripted bucket: no
//! lease, no renewals, no live LIST. `account` and `ask_repairs` are the
//! decisions `compare` takes between the LIST and the repair queue.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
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

use super::{
    above_tip_of, account, ask_repairs, compare_gen, local_objects_of, marks_loss, withdraw_asks,
    Ask, Known, Local,
};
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

/// The publisher's repair port: records what it was asked and withdrawn,
/// answers `Done` (a cached answer of an earlier loss of the key) unless
/// `pending`.
#[derive(Default)]
struct Asked {
    asks: Mutex<Vec<(ObjectRef, Gen)>>,
    withdrawn: Mutex<Vec<(ObjectRef, Gen)>>,
    pending: bool,
}

impl Asked {
    fn objects(&self) -> Vec<ObjectRef> {
        self.asks
            .lock()
            .expect("asked")
            .iter()
            .map(|(o, _)| *o)
            .collect()
    }
}

impl RepairSink for Asked {
    fn repair(&self, obj: ObjectRef, gen: Gen, _not_before: Duration) -> RepairAnswer {
        self.asks.lock().expect("asked").push((obj, gen));
        if self.pending {
            RepairAnswer::Pending
        } else {
            RepairAnswer::Done
        }
    }

    fn withdraw(&self, obj: ObjectRef, gen: Gen) {
        self.withdrawn.lock().expect("withdrawn").push((obj, gen));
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
    run_with(local, &BTreeSet::new(), &BTreeSet::new(), head)
}

fn run_with(
    local: &[Local],
    listed: &BTreeSet<ObjectRef>,
    above: &BTreeSet<ObjectRef>,
    head: impl Fn(&Local) -> Result<Option<u64>, Error>,
) -> (BucketCompare, usize, Vec<ObjectRef>, bool) {
    let heads = Cell::new(0usize);
    let mut out = BucketCompare::default();
    let missing = account(
        local,
        &Known {
            inv: &ObjectInventory::default(),
            listed,
            above,
            epoch: TENURE,
        },
        &|o| {
            heads.set(heads.get() + 1);
            head(o)
        },
        &|| false,
        "t",
        &mut out,
    );
    let marked = marks_loss(false, &missing);
    let sink = Asked {
        pending: true,
        ..Asked::default()
    };
    ask_repairs(
        &missing,
        Some(&sink),
        Duration::ZERO,
        &mut BTreeMap::new(),
        &mut out,
    );
    (out, heads.get(), sink.objects(), marked)
}

/// M-A2-15: the LIST lacks O, a HEAD that finds it at the local size accounts
/// for it: nothing is repaired, nothing is lost, the marker may clear.
#[test]
fn a_list_absence_with_a_head_200_of_the_same_size_is_accounted() {
    let o = seg(1);
    let (out, heads, asked, marked) = run(&[o], |_| Ok(Some(SIZE)));
    assert!(!marked, "no marker: the HEAD found it");
    assert_eq!(heads, 1, "the LIST absence is confirmed by a HEAD");
    assert_eq!((out.on_bucket, out.repairing), (1, 0));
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
        assert_eq!((out.repairing, out.on_bucket), (1, 0), "{answer:?}");
    }
}

/// A HEAD error concludes nothing: the object stays unaccounted (the marker
/// stays) and nothing is put back on a guess.
#[test]
fn a_head_error_leaves_the_object_unaccounted_and_unrepaired() {
    let (out, _, asked, marked) = run(&[seg(3)], |_| Err(Error::Io(std::io::Error::other("503"))));
    assert_eq!((out.unaccounted, out.on_bucket), (1, 0));
    assert!(!marked && asked.is_empty(), "{asked:?}");
}

/// An object the LIST shows at its size and one of this tenure's epoch cost no
/// HEAD and no repair.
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
        &[listed, mine],
        &Known {
            inv: &inv,
            listed: &BTreeSet::from([covered.obj]),
            above: &BTreeSet::new(),
            epoch: TENURE,
        },
        &|_| {
            heads.set(heads.get() + 1);
            Ok(None)
        },
        &|| false,
        "t",
        &mut out,
    );
    assert_eq!((out.on_bucket, out.listed, out.this_tenure), (1, 0, 1));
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
            &Known {
                inv: &ObjectInventory::default(),
                listed: &BTreeSet::new(),
                above: &BTreeSet::new(),
                epoch: u64::MAX,
            },
            &|_| Ok(None),
            &|| false,
            "t",
            &mut out,
        );
        let sink = Asked {
            pending: true,
            ..Asked::default()
        };
        ask_repairs(
            &missing,
            Some(&sink),
            Duration::ZERO,
            &mut BTreeMap::new(),
            &mut out,
        );
        (out, (), sink.objects())
    };
    assert!(asked.contains(&ObjectRef::Segment(old)), "asked: {asked:?}");
    assert_eq!(out.repairing, u64::try_from(segs.len()).expect("count"));
}

/// N1: the above-tip set is what ONLY the unpublished FULL names. An object
/// the published FULL names too (a run every FULL lists, a pack a new root
/// keeps pointing at) is not awaiting publication: it needs LIST or HEAD
/// proof. Mutation: drop the subtraction of what the commits at or below the
/// tip name.
#[test]
fn the_above_tip_set_is_what_only_the_unpublished_full_names() {
    const CS: u32 = 16 << 10;
    let scratch = Scratch::new("a2d-above-tip");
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
    let codec: std::sync::Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let newest_full = || {
        let mut best = None;
        for info in CommitStore::list(&stack.store).expect("commits") {
            let bytes = CommitStore::get(&stack.store, info.seq).expect("commit");
            if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
                best = Some(f);
            }
        }
        best.expect("a FULL")
    };
    write_chunks(1);
    stack.engine.commit_now(true).expect("the first FULL");
    let first = newest_full();
    assert!(
        !first.new_segments.is_empty(),
        "the FULL introduced a segment"
    );
    write_chunks(2);
    stack.engine.commit_now(true).expect("the published FULL");
    let published = newest_full();
    write_chunks(3);
    stack.engine.commit_now(true).expect("the unpublished FULL");
    let above = newest_full();
    assert!(above.common.commit_seq > published.common.commit_seq);

    let names_of = |f: &lunix_format::commit::Full| -> BTreeSet<ObjectRef> {
        f.new_segments
            .iter()
            .map(|&s| ObjectRef::Segment(s))
            .chain(f.map_packs.iter().map(|&p| ObjectRef::Pack(p)))
            .chain(f.map_root.pack.map(ObjectRef::Pack))
            .chain(f.index_packs.iter().map(|&r| ObjectRef::Run(r)))
            .collect()
    };
    let (old, new) = (names_of(&published), names_of(&above));
    let shared: Vec<ObjectRef> = old.intersection(&new).copied().collect();
    // This volume's map is one pack that every FULL replaces, so the shared
    // names are the index runs every FULL lists (a pack a new root keeps
    // pointing at needs a larger map; the subtraction treats it the same).
    assert!(
        shared.iter().any(|o| matches!(o, ObjectRef::Run(_))),
        "the two FULLs share a run: {old:?} {new:?}"
    );
    let fresh = *above
        .new_segments
        .iter()
        .find(|s| !published.new_segments.contains(s))
        .expect("the unpublished FULL introduced a segment");

    let set = above_tip_of(&stack.store, &*codec, Some(published.common.commit_seq))
        .expect("the above-tip set");
    assert!(
        set.contains(&ObjectRef::Segment(fresh)),
        "a new segment awaits publication: {set:?}"
    );
    for o in &shared {
        assert!(!set.contains(o), "{o:?} is named by the published FULL");
    }
    // Nothing is published yet: every name is above the tip.
    let all = above_tip_of(&stack.store, &*codec, None).expect("no tip");
    assert!(shared.iter().all(|o| all.contains(o)), "no tip: all await");
}

/// A1: `Delta.refs` lists referenced objects, not introductions (nothing in
/// the format says a ref is a first mention), so a DELTA above the tip never
/// puts a segment into the above-tip set: a segment only such a ref names
/// needs the HEAD proof. A journal ref is refused (fail-closed). Mutation:
/// feed the DELTA refs to `introduced` instead of `referenced`.
#[test]
fn a_delta_above_the_tip_never_makes_a_segment_await_publication() {
    use lunix_format::commit::{CommitKind, CommonHeader, Delta, DeltaRef, RecordsCodec, RefKind};
    use lunix_format::{Epoch, TimeMs, WriteSeq};
    const CS: u32 = 16 << 10;
    let scratch = Scratch::new("a2e-delta-refs");
    let tv = VolumeBuilder::new(scratch.path().join("a"))
        .mode(CryptoMode::Plain)
        .chunk_size(CS)
        .size_bytes(4 << 20)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv.open_with(|_| {}).expect("open");
    let mut d = Driver::new(&stack).expect("driver");
    let data = payload(1, CS as usize);
    assert!(d.write(0, 0, &data, false).is_ok(), "write");
    assert!(d.flush(0).is_ok(), "flush");
    stack.engine.commit_now(true).expect("a FULL");
    let codec: std::sync::Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let tip = CommitStore::list(&stack.store)
        .expect("commits")
        .into_iter()
        .map(|i| i.seq)
        .max()
        .expect("a commit");
    // No retained commit at or below the tip names this segment.
    let orphan = ObjId::new(1, 99).expect("an id");
    let put_delta = |seq: u64, kind: RefKind| {
        let delta = Delta {
            common: CommonHeader {
                kind: CommitKind::Delta,
                commit_seq: lunix_format::CommitSeq(seq),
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
            refs: vec![DeltaRef {
                kind,
                id: orphan.raw(),
                hash: [3; 32],
            }],
        };
        let sealed = codec.seal_commit(&Commit::Delta(delta)).expect("seal");
        CommitStore::put(&stack.store, lunix_format::CommitSeq(seq), &sealed.bytes).expect("put");
    };
    put_delta(tip.0 + 1, RefKind::Segment);
    let set = above_tip_of(&stack.store, &*codec, Some(tip)).expect("the above-tip set");
    assert!(
        !set.contains(&ObjectRef::Segment(orphan)),
        "a DELTA ref does not await publication: {set:?}"
    );
    // The same read with no tip: nothing above either (a ref never introduces).
    let all = above_tip_of(&stack.store, &*codec, None).expect("no tip");
    assert!(
        !all.contains(&ObjectRef::Segment(orphan)),
        "no tip: {all:?}"
    );
    // The FULL above is still read: the set is not empty for the wrong reason.
    assert!(!all.is_empty(), "the FULL's names await: {all:?}");
    put_delta(tip.0 + 2, RefKind::Journal);
    let err = above_tip_of(&stack.store, &*codec, Some(tip)).expect_err("a journal ref");
    assert!(matches!(err, Error::Unsupported { .. }), "{err:?}");
}

/// A3: `not_before_ms` is `Some` only for a positive time left, and never
/// `Some(0)`: a remainder under a millisecond is rounded up, because the
/// clearing pause turns `Some(ms)` into a wait of `ms + poll` and a `Some(0)`
/// would poll a full LIST every `poll` for ever. Mutation: drop the `max(1)`.
#[test]
fn the_not_before_time_left_is_never_zero_once_it_is_before() {
    use super::not_before_left_ms;
    let nb = Duration::from_secs(10);
    assert_eq!(not_before_left_ms(nb, Duration::ZERO), Some(10_000));
    assert_eq!(
        not_before_left_ms(nb, Duration::from_millis(9_999)),
        Some(1)
    );
    assert_eq!(
        not_before_left_ms(nb, nb - Duration::from_micros(300)),
        Some(1),
        "a remainder under 1 ms is still before the time"
    );
    assert_eq!(not_before_left_ms(nb, nb), None);
    assert_eq!(not_before_left_ms(nb, nb + Duration::from_secs(1)), None);
}

/// M1 a: an object a list entry covers that neither the LIST nor a HEAD shows
/// at the local size is the collector's to resolve: it blocks the clear
/// (`unaccounted`), is not asked of the publisher and does not write the
/// marker. Mutation: count a listed object before the LIST/HEAD proof.
#[test]
fn a_listed_object_the_bucket_lacks_blocks_the_clear_and_is_not_asked() {
    let o = seg(7);
    for answer in [None, Some(SIZE + 1)] {
        let (out, heads, asked, marked) =
            run_with(&[o], &BTreeSet::from([o.obj]), &BTreeSet::new(), |_| {
                Ok(answer)
            });
        assert_eq!(heads, 1, "{answer:?}: the claim is checked by a HEAD");
        assert_eq!(
            (out.listed, out.unaccounted, out.on_bucket),
            (1, 1, 0),
            "{answer:?}"
        );
        assert!(
            asked.is_empty() && !marked,
            "{answer:?}: the collector owns it: {asked:?}"
        );
    }
    // The same entry with the object on the bucket (a HEAD at the size, or the
    // LIST) accounts for it.
    let (out, _, _, _) = run_with(&[o], &BTreeSet::from([o.obj]), &BTreeSet::new(), |_| {
        Ok(Some(SIZE))
    });
    assert_eq!((out.on_bucket, out.unaccounted, out.listed), (1, 0, 0));
    let mut inv = ObjectInventory::default();
    inv.segments.insert(o.id, SIZE);
    let mut out = BucketCompare::default();
    let missing = account(
        &[o],
        &Known {
            inv: &inv,
            listed: &BTreeSet::from([o.obj]),
            above: &BTreeSet::new(),
            epoch: TENURE,
        },
        &|_| panic!("the LIST shows it: no HEAD"),
        &|| false,
        "t",
        &mut out,
    );
    assert!(missing.is_empty());
    assert_eq!((out.on_bucket, out.unaccounted), (1, 0));
}

/// M1 b: a `Done` for an object this pass's own HEAD found absent is the
/// publisher's cached answer of an earlier loss. It is not accounted
/// (`repairing`, not on the bucket) and that object's next ask goes out under
/// another generation; another object's generation is not moved by it (the
/// bump is per object). Mutation: count `Done` as accounted; or bump one
/// counter for every object.
#[test]
fn a_done_the_pass_head_contradicts_is_not_accounted_and_the_next_ask_is_afresh() {
    let (o, p) = (seg(8), seg(16));
    let sink = Asked::default();
    let mut asked = BTreeMap::new();
    let mut out = BucketCompare::default();
    ask_repairs(&[o], Some(&sink), Duration::ZERO, &mut asked, &mut out);
    assert_eq!(
        (out.repairing, out.lost, out.on_bucket),
        (1, 0, 0),
        "the Done is contradicted by the HEAD that sent it here"
    );
    // The next ask of the same object is another generation; `p` joins now
    // and starts at the base one, though `o` was contradicted before.
    let mut out = BucketCompare::default();
    ask_repairs(&[o, p], Some(&sink), Duration::ZERO, &mut asked, &mut out);
    let mut out = BucketCompare::default();
    ask_repairs(&[o, p], Some(&sink), Duration::ZERO, &mut asked, &mut out);
    let asks = sink.asks.lock().expect("asks");
    assert_eq!(asks.len(), 5);
    assert_eq!(asks[0], (o.obj, compare_gen(0)));
    assert_eq!(asks[1], (o.obj, compare_gen(1)));
    assert_eq!(
        asks[2],
        (p.obj, compare_gen(0)),
        "one object's contradicted Done does not restart another's repair"
    );
    assert_eq!(asks[3], (o.obj, compare_gen(2)));
    assert_eq!(asks[4], (p.obj, compare_gen(1)));
}

/// S3: an object only a commit above the published tip names is awaiting
/// publication whatever epoch its id carries.
#[test]
fn an_earlier_epoch_object_above_the_tip_awaits_publication() {
    let (o, p) = (seg(9), seg(10));
    let (out, heads, asked, marked) =
        run_with(&[o, p], &BTreeSet::new(), &BTreeSet::from([o.obj]), |_| {
            Ok(None)
        });
    assert_eq!(out.this_tenure, 1, "the one above the tip waits");
    assert_eq!(heads, 1, "only the other costs a HEAD");
    assert_eq!(asked, vec![p.obj]);
    assert!(marked);
}

/// S3: an ask of an object that is no longer missing (listed by the collector
/// since, or on the bucket) is withdrawn under the generation it was asked.
#[test]
fn an_ask_that_is_no_longer_missing_is_withdrawn() {
    let (a, b) = (seg(11), seg(12));
    let mut asked = BTreeMap::from([
        (
            a.obj,
            Ask {
                gen: Some(compare_gen(0)),
                bumps: 0,
            },
        ),
        (
            b.obj,
            Ask {
                gen: Some(compare_gen(2)),
                bumps: 2,
            },
        ),
    ]);
    let sink = Asked::default();
    withdraw_asks(&mut asked, &[a], Some(&sink));
    assert_eq!(asked.keys().copied().collect::<Vec<_>>(), vec![a.obj]);
    assert_eq!(
        *sink.withdrawn.lock().expect("withdrawn"),
        vec![(b.obj, compare_gen(2))]
    );
}

/// S5: the HEAD loop looks at the stop flag between objects.
#[test]
fn the_head_loop_stops_between_objects() {
    let locals = [seg(13), seg(14), seg(15)];
    let heads = Cell::new(0usize);
    let mut out = BucketCompare::default();
    let missing = account(
        &locals,
        &Known {
            inv: &ObjectInventory::default(),
            listed: &BTreeSet::new(),
            above: &BTreeSet::new(),
            epoch: TENURE,
        },
        &|_| {
            heads.set(heads.get() + 1);
            Ok(None)
        },
        &|| heads.get() >= 1,
        "t",
        &mut out,
    );
    assert_eq!(heads.get(), 1, "no HEAD after the stop");
    assert_eq!(missing.len(), 1);
    assert_eq!(out.unaccounted, 2, "the rest concludes nothing");
}

/// P3: the reaper and the collector's view share one clock object; two clocks
/// are refused. Mutation: `one_clock` accepts any pair.
#[test]
fn the_reaper_and_the_view_must_share_one_clock() {
    use lunix_iface::clock::{Clock, SystemClock};
    let a: std::sync::Arc<dyn Clock> = std::sync::Arc::new(SystemClock);
    let b: std::sync::Arc<dyn Clock> = std::sync::Arc::new(SystemClock);
    assert!(super::one_clock(&a, &std::sync::Arc::clone(&a)).is_ok());
    assert!(super::one_clock(&a, &b).is_err(), "two clock objects");
}
