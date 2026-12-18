//! M17 A2: the persisted "condemned list was lost" marker at `Engine::open`,
//! the explicit backend-tenure record, and the dedup floor.
//!
//! A DELETE of an earlier life may have landed for a segment that is still
//! local and indexed. The list that recorded it is gone (undecodable, or absent
//! after a backend tenure, or already marked lost): the open writes the marker
//! first, then flags every indexed segment, then raises the tenure's dedup
//! floor, so that no dedup hit can land on a pre-tenure segment.

mod common;

use std::sync::Arc;

use common::*;
use lunix_engine::{Engine, EngineDeps, OpenError};
use lunix_format::gcfile::Condemned;
use lunix_format::{ChunkId, SegId, TimeMs};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{CondemnedState, GcStateStore, IdAllocator, SegmentStore};
use lunix_iface::{Error, Result};
use lunix_testkit::{
    FlatOverlay, JournalMode, MemIndex, MemJournal, MemSpace, MemSpaceConfig, MemStore,
};

const CS: u32 = 16 << 10;

/// What the doctored store says about the condemned file, whatever the
/// image holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum File {
    /// The image's own answer.
    Real,
    /// A file that is there and unusable.
    Invalid,
    /// No file.
    Absent,
    /// A read that fails.
    Unreadable,
}

/// The store with its condemned-file answer doctored; the marker, the tenure
/// record and every write go to the real store.
struct Doctored {
    inner: MemStore,
    file: File,
    /// `list_lost` fails.
    marker_unreadable: bool,
}

impl GcStateStore for Doctored {
    fn load_condemned(&self) -> Result<Option<Condemned>> {
        match self.file {
            File::Real => self.inner.load_condemned(),
            File::Invalid | File::Absent => Ok(None),
            File::Unreadable => Err(Error::invalid("condemned list unreadable")),
        }
    }
    fn condemned_state(&self) -> Result<CondemnedState> {
        match self.file {
            File::Real => self.inner.condemned_state(),
            File::Invalid => Ok(CondemnedState::Invalid),
            File::Absent => Ok(CondemnedState::Absent),
            File::Unreadable => Err(Error::invalid("condemned list unreadable")),
        }
    }
    fn store_condemned(&self, list: &Condemned) -> Result<()> {
        self.inner.store_condemned(list)
    }
    fn list_lost(&self) -> Result<bool> {
        if self.marker_unreadable {
            return Err(Error::invalid("marker unreadable"));
        }
        self.inner.list_lost()
    }
    fn mark_list_lost(&self) -> Result<()> {
        self.inner.mark_list_lost()
    }
    fn clear_list_lost(&self) -> Result<()> {
        self.inner.clear_list_lost()
    }
    fn backend_tenure(&self) -> Result<bool> {
        self.inner.backend_tenure()
    }
    fn mark_backend_tenure(&self) -> Result<()> {
        self.inner.mark_backend_tenure()
    }
    fn put_evidence(&self, pass: u64, lines: &[u8]) -> Result<()> {
        self.inner.put_evidence(pass, lines)
    }
    fn evidence_passes(&self) -> Result<Vec<u64>> {
        self.inner.evidence_passes()
    }
    fn delete_evidence(&self, pass: u64) -> Result<bool> {
        self.inner.delete_evidence(pass)
    }
    fn seed_pass_floor(&self, high: u64) {
        self.inner.seed_pass_floor(high);
    }
    fn next_pass(&self) -> Result<u64> {
        self.inner.next_pass()
    }
}

/// A volume with one sealed segment of the local epoch 0: the stopped volume,
/// that segment and the chunk it holds.
fn volume_with_a_segment() -> (Vol, SegId, ChunkId) {
    let mut v = Vol::create(CS, 64, 2, JournalMode::Mixed(13));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert!(r.write(0, 0, &pattern(1, CS as usize), false).is_ok());
    assert!(r.flush(0).is_ok());
    r.engine.commit_now(true).expect("commit");
    let mut found = Vec::new();
    r.index
        .iter_entries(&mut |e| found.push((e.hint.seg, e.id)))
        .expect("entries");
    let (seg, id) = *found.first().expect("a segment is indexed");
    let p = r.stop();
    v.absorb(p, 2);
    (v, seg, id)
}

fn list_naming(seg: SegId) -> Condemned {
    let mut l = CondemnedList::default();
    l.entries.insert(
        ObjectRef::Segment(seg),
        CondemnedEntry {
            condemned_at: TimeMs(1),
            bytes: 1,
        },
    );
    l.to_file().expect("encode")
}

/// A list file whose envelope is whole and whose body the GC decoder rejects.
fn gc_rejected_list() -> Condemned {
    let list = Condemned {
        body_ver: 1,
        body: b"x".to_vec(),
    };
    assert!(
        CondemnedList::from_file(&list).is_none(),
        "the GC decoder rejects this body"
    );
    list
}

/// Deps over the volume's stopped image with the store doctored as asked. The
/// index is the testkit's own (no wrapper), so the dedup floor reaches it.
fn deps_over(
    v: &Vol,
    file: File,
    marker_unreadable: bool,
) -> (EngineDeps, Arc<MemIndex>, MemStore) {
    let store = MemStore::from_image(&v.store);
    let index = Arc::new(MemIndex::from_image(store.mem_ids(), &v.index));
    let journal = Arc::new(MemJournal::from_image(&v.journal));
    journal.set_completion_mode(v.jcfg.mode);
    let space = MemSpace::new(
        MemSpaceConfig::new(v.space_capacity).headroom(256 << 20),
        v.clock.clone(),
    );
    let g = GStore {
        inner: store.clone(),
        checks: Arc::clone(&v.checks),
        faults: Arc::clone(&v.read_faults),
    };
    let ext = Arc::clone(&v.ext);
    let deps = EngineDeps {
        dir: Arc::new(store.clone()),
        segments: Arc::new(g.clone()),
        packs: Arc::new(g.clone()),
        commits: Arc::new(g.clone()),
        checkpoint: Arc::new(store.clone()),
        pins: Arc::new(store.clone()),
        gc_state: Arc::new(Doctored {
            inner: store.clone(),
            file,
            marker_unreadable,
        }),
        floor: v.floor.clone(),
        journal: Arc::new(GJournal {
            inner: Arc::clone(&journal),
            checks: Arc::clone(&v.checks),
        }),
        overlay: Arc::new(FlatOverlay::new(u64::from(CS) / BLOCK)),
        index: Arc::clone(&index) as Arc<dyn ChunkIndex>,
        extents: Arc::clone(&ext),
        commit_codec: Arc::clone(&v.commit_codec),
        space: space.clone(),
        clock: v.clock.clone(),
        maps: Arc::new(FlatOpener {
            codec: ext,
            packs: Arc::new(g.clone()),
            id_len: v.id_len,
            dirty_cap: v.dirty_cap,
            walk_faults: Arc::clone(&v.walk_faults),
        }),
        destager: Arc::new(FaultyDestager {
            fail: Arc::clone(&v.destage_fault),
        }),
        collector: None,
        authority: Arc::clone(&v.authority),
        observer: Arc::clone(&v.observer),
        pressure: v.pressure.clone(),
        hooks: v.hooks.clone(),
    };
    (deps, index, store)
}

fn open(v: &Vol, file: File) -> (Result<Engine, OpenError>, Arc<MemIndex>, MemStore) {
    let (deps, index, store) = deps_over(v, file, false);
    (Engine::open(v.config(), deps), index, store)
}

fn on_backend(v: &mut Vol, epoch: u64) {
    v.authority = Arc::new(lunix_testkit::FakeAuthority::new(epoch));
}

/// M-A2-1, M-A2-3: the marker is durable before the flags. The open is
/// stopped at the crash point right after the marker's write: the marker is in
/// the image and the index has no flag yet. The next open flags every segment
/// and the marker stands.
#[test]
fn invalid_list_sets_the_marker_before_the_flags() {
    let (mut v, seg, _) = volume_with_a_segment();
    on_backend(&mut v, 1);
    v.hooks.arm("gc.lost.after_marker", 1);
    let (res, index, store) = open(&v, File::Invalid);
    assert!(res.is_err(), "the open stopped at the crash point");
    assert_eq!(
        v.hooks.crashed(),
        Some("gc.lost.after_marker"),
        "the open reached the point"
    );
    assert!(
        store.list_lost().expect("marker"),
        "the marker is durable at the point"
    );
    assert!(
        index.condemned().expect("condemned").is_empty(),
        "no flag was set before the marker"
    );
    // The next open: the marker stands, so every segment is flagged (the list
    // file itself is still unusable).
    v.hooks.disarm();
    v.store = store.close();
    let (res, index, store) = open(&v, File::Invalid);
    let _engine = res.expect("the open succeeds");
    assert!(store.list_lost().expect("marker"));
    assert_eq!(index.condemned().expect("condemned"), vec![seg]);
}

/// The marker outlives the rebuild of the list and a reopen: a list that now
/// decodes does not lift it.
#[test]
fn marker_survives_the_list_rebuild_and_a_reopen() {
    let (mut v, seg, _) = volume_with_a_segment();
    on_backend(&mut v, 1);
    let (res, _index, store) = open(&v, File::Invalid);
    let engine = res.expect("open");
    assert!(store.list_lost().expect("marker"));
    // The collector's next mark rebuilds the list (a good one).
    store
        .store_condemned(&list_naming(seg))
        .expect("the rebuilt list");
    drop(engine);
    v.store = store.close();
    let (res, index, store) = open(&v, File::Real);
    let _engine = res.expect("reopen");
    assert!(
        store.list_lost().expect("marker"),
        "a list that decodes does not clear the marker"
    );
    assert_eq!(
        index.condemned().expect("condemned"),
        vec![seg],
        "and every indexed segment is flagged again"
    );
    assert_eq!(index.dedup_floor_epoch(), 1, "and the floor stands");
}

/// M-A2-8: a volume with no backend has nothing to mark; an unusable list there
/// is only a hint to re-mark.
#[test]
fn no_marker_without_a_backend() {
    let (v, _seg, _) = volume_with_a_segment();
    let (res, index, store) = open(&v, File::Invalid);
    let _engine = res.expect("open");
    assert!(!store.list_lost().expect("marker"), "no marker");
    assert!(index.condemned().expect("condemned").is_empty());
    assert_eq!(index.dedup_floor_epoch(), 0, "no floor");
}

/// M3, M-A2-9: an absent list on a volume that has had a backend tenure is lost.
#[test]
fn absent_after_a_backend_tenure_is_lost() {
    let (mut v, seg, _) = volume_with_a_segment();
    on_backend(&mut v, 1);
    let store = MemStore::from_image(&v.store);
    store.mark_backend_tenure().expect("the tenure record");
    v.store = store.close();
    let (res, index, store) = open(&v, File::Absent);
    let _engine = res.expect("open");
    assert!(store.list_lost().expect("marker"), "absent after a tenure");
    assert_eq!(index.condemned().expect("condemned"), vec![seg]);
    assert_eq!(index.dedup_floor_epoch(), 1);
}

/// M3: a fresh import has had no tenure: an absent list is nothing.
#[test]
fn absent_on_a_fresh_import_is_not() {
    let (mut v, _seg, _) = volume_with_a_segment();
    on_backend(&mut v, 1);
    let (res, index, store) = open(&v, File::Absent);
    let _engine = res.expect("open");
    assert!(!store.backend_tenure().expect("tenure"), "none recorded");
    assert!(!store.list_lost().expect("marker"));
    assert!(index.condemned().expect("condemned").is_empty());
    assert_eq!(index.dedup_floor_epoch(), 0);
}

/// M-A2-7: a list or a marker that cannot be read fails the open; neither is
/// read as lost (no marker is written on an error).
#[test]
fn unreadable_list_fails_the_open_not_the_marker() {
    let (mut v, _seg, _) = volume_with_a_segment();
    on_backend(&mut v, 1);
    let (res, _index, store) = open(&v, File::Unreadable);
    match res {
        Err(OpenError::Store(_)) => {}
        Err(e) => panic!("another error: {e}"),
        Ok(_) => panic!("the open must fail"),
    }
    assert!(!store.list_lost().expect("marker"), "no marker on an error");
    let (deps, _index, store) = deps_over(&v, File::Real, true);
    match Engine::open(v.config(), deps) {
        Err(OpenError::Store(_)) => {}
        Err(e) => panic!("another error: {e}"),
        Ok(_) => panic!("an unreadable marker fails the open"),
    }
    assert!(!store.list_lost().expect("marker"));
}

/// Flagging every segment does not go through the condemned list (whose body
/// is capped at `CONDEMNED_MAX_BODY`): the open flags each distinct indexed
/// segment itself, and writes no list. Over a volume of several segments, the
/// real open flags them all and the list file stays what it was (unusable,
/// nothing written). Mutation: build the flags from a `CondemnedList` (the
/// list is then written, or the set is truncated at its cap).
#[test]
fn flag_all_does_not_go_through_the_list() {
    // A segment target below a chunk: every chunk is a segment of its own.
    let mut v = Vol::create_sized(
        CS,
        64,
        2,
        JournalMode::Mixed(13),
        lunix_testkit::PlainCodec::new(),
        lunix_format::IdLen::Sixteen,
        1,
    );
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for i in 0..6u64 {
        let data = pattern(i + 1, CS as usize);
        assert!(r.write(0, i * u64::from(CS), &data, false).is_ok());
    }
    assert!(r.flush(0).is_ok());
    r.engine.commit_now(true).expect("commit");
    let mut segs = std::collections::BTreeSet::new();
    r.index
        .iter_entries(&mut |e| {
            segs.insert(e.hint.seg);
        })
        .expect("entries");
    let p = r.stop();
    v.absorb(p, 2);
    assert!(segs.len() >= 3, "several segments are indexed: {segs:?}");
    on_backend(&mut v, 1);
    let (res, index, store) = open(&v, File::Invalid);
    let _engine = res.expect("the open succeeds");
    let flagged: std::collections::BTreeSet<SegId> =
        index.condemned().expect("condemned").into_iter().collect();
    assert_eq!(flagged, segs, "every distinct indexed segment is flagged");
    assert!(
        store.load_condemned().expect("list").is_none(),
        "no list was written by the flagging"
    );
}

/// R2: a lazy index cannot list its segments, so nothing is flagged, and the
/// open no longer refuses: the floor stands in, and a pre-tenure segment is
/// never a dedup hit.
#[test]
fn lazy_index_with_a_lost_list_opens_and_refuses_pre_tenure_dedup() {
    let (mut v, seg_old, id) = volume_with_a_segment();
    on_backend(&mut v, 1);
    let (deps, index, store) = deps_over(&v, File::Invalid, false);
    index.replace_pending(&[], &[]).expect("a lazy index");
    assert_eq!(index.mode(), lunix_iface::index::IndexMode::Lazy);
    let _engine = Engine::open(v.config(), deps).expect("the open succeeds");
    assert!(store.list_lost().expect("marker"));
    assert!(index.condemned().expect("condemned").is_empty(), "no flags");
    assert_eq!(index.dedup_floor_epoch(), 1);
    // The runs a warm-up brings in later hint into pre-tenure segments:
    // `replace_pending` emptied the index, so put the entry back as a run
    // fetch would.
    index
        .insert(
            id,
            lunix_format::Hint {
                seg: seg_old,
                off: 0,
                clen: 1,
            },
        )
        .expect("insert");
    assert!(
        index.get(&id).expect("get").is_some(),
        "the entry is indexed"
    );
    assert!(
        index.get_for_dedup(&id).expect("dedup").is_none(),
        "the pre-tenure segment is not a hit"
    );
}

/// R2 (i): the floor only means something when the lease epoch is above every
/// id epoch of the directory: otherwise the open is refused as before. The
/// chain's own epoch check and the orphan sweep make a segment of such an id
/// unreachable through the harness, so the id here is an index run's (an id a
/// crashed earlier tenure of the same epoch allocated before its FULL named it).
#[test]
fn open_refuses_when_a_dir_epoch_is_not_below_the_lease() {
    let (mut v, _seg, _) = volume_with_a_segment();
    let store = MemStore::from_image(&v.store);
    let ix = MemIndex::from_image(store.mem_ids(), &v.index);
    // The next id is of epoch 2: the run `persist` writes carries it.
    store.mem_ids().observe((2 << 40) | 1);
    let cid = ChunkId([9; 32]);
    ix.insert(
        cid,
        lunix_format::Hint {
            seg: lunix_format::ObjId::new(0, 1).expect("seg"),
            off: 0,
            clen: 1,
        },
    )
    .expect("insert");
    let runs = ix
        .persist(lunix_format::ObjId::new(0, 1).expect("seg"))
        .expect("persist");
    assert_eq!(runs.len(), 1, "a run was written");
    assert_eq!(runs[0].id.epoch(), 2, "of epoch 2");
    v.index = ix.image();
    v.store = store.close();
    // A lost list and a lease epoch that is not above it (equal, then below).
    // (The chain tip is epoch 0, so the chain check passes at 1 and 2.)
    for epoch in [2, 1] {
        on_backend(&mut v, epoch);
        let (res, _index, store) = open(&v, File::Invalid);
        match res {
            Err(OpenError::Store(e)) => {
                assert!(e.to_string().contains("not above"), "{e}");
            }
            Err(e) => panic!("another error at epoch {epoch}: {e}"),
            Ok(_) => panic!("the open must refuse at epoch {epoch}"),
        }
        assert!(
            !store.list_lost().expect("marker"),
            "a refused open writes nothing"
        );
    }
    // Above it the open succeeds; and a good list at the same epochs is not
    // refused (the rule is for a lost list only).
    on_backend(&mut v, 3);
    let (res, _index, _store) = open(&v, File::Invalid);
    assert!(res.is_ok(), "the lease epoch is above every id epoch");
    on_backend(&mut v, 2);
    let (res, _index, _store) = open(&v, File::Real);
    assert!(res.is_ok(), "no lost list, no floor, no rule");
}

/// R2 (ii): the floor is set on the complete-index path too, because an
/// un-condemn clears a flag within the tenure.
#[test]
fn floor_is_set_on_the_complete_index_path() {
    let (mut v, seg, id) = volume_with_a_segment();
    on_backend(&mut v, 1);
    let (res, index, _store) = open(&v, File::Invalid);
    let _engine = res.expect("open");
    assert_eq!(index.mode(), lunix_iface::index::IndexMode::Complete);
    assert_eq!(index.condemned().expect("condemned"), vec![seg]);
    assert_eq!(index.dedup_floor_epoch(), 1, "the floor is set");
    // The collector un-condemns the segment within the tenure.
    index.unmark_condemned_all(&[seg]).expect("un-condemn");
    assert!(index.condemned().expect("condemned").is_empty());
    assert!(
        index.get_for_dedup(&id).expect("dedup").is_none(),
        "still not a hit: the floor, not the flag, refuses it"
    );
}

/// The end to end of R2 (iii): the destager's dedup lookup is the only way a
/// new reference to an old segment is made. With a lost list the same chunk is
/// written again into a new segment of this tenure; with a good list (the
/// control) it dedups into the old one.
#[test]
fn a_lost_list_never_dedups_into_a_pre_tenure_segment() {
    for lost in [false, true] {
        let (mut v, seg, id) = volume_with_a_segment();
        on_backend(&mut v, 1);
        if lost {
            // An undecodable list in the image: lost at the next open.
            let mut bad = list_naming(seg);
            bad.body.truncate(bad.body.len() - 1);
            let store = MemStore::from_image(&v.store);
            store.store_condemned(&bad).expect("store the bad list");
            v.store = store.close();
        }
        // The harness's own index wrapper would hide the floor from the
        // index: hand the engine the testkit's index itself.
        let image = v.index.clone();
        let seen: Arc<std::sync::Mutex<Option<Arc<MemIndex>>>> = Arc::default();
        let slot = Arc::clone(&seen);
        v.index_override = Some(Arc::new(move |store: &MemStore| {
            let ix = Arc::new(MemIndex::from_image(store.mem_ids(), &image));
            *slot.lock().expect("slot") = Some(Arc::clone(&ix));
            ix as Arc<dyn ChunkIndex>
        }));
        let mut r = v.open().map_err(|e| e.0).expect("open");
        assert!(r
            .write(0, u64::from(CS), &pattern(1, CS as usize), false)
            .is_ok());
        assert!(r.flush(0).is_ok());
        r.engine.commit_now(true).expect("commit");
        let index = seen.lock().expect("slot").clone().expect("the index");
        let newest = index
            .get(&id)
            .expect("get")
            .expect("the chunk is indexed")
            .hint
            .seg;
        if lost {
            assert_eq!(index.dedup_floor_epoch(), 1, "the floor stands");
            assert_ne!(newest, seg, "a new copy was written, no dedup hit");
            assert_eq!(newest.epoch(), 1, "into a segment of this tenure");
        } else {
            assert_eq!(index.dedup_floor_epoch(), 0);
            assert_eq!(
                newest, seg,
                "control: the chunk dedups into the old segment"
            );
        }
        let _ = r.stop();
    }
}

/// A segment's id epoch, as the open reads it (a guard on the test's own
/// premise: the volume's segment is of epoch 0).
#[test]
fn the_test_volume_holds_epoch_zero_segments() {
    let (v, seg, _) = volume_with_a_segment();
    assert_eq!(seg.epoch(), 0);
    let store = MemStore::from_image(&v.store);
    let local = SegmentStore::list_local(&store).expect("list");
    assert!(!local.is_empty());
    assert!(local.iter().all(|s| s.seg.epoch() == 0));
}

/// P5: a local open (epoch 0) of a volume whose backend life left a lost list
/// is refused: it would set neither the flags nor the floor. No marker is
/// written by the refused open. Mutation: drop the refusal (the open succeeds
/// with no floor and no flags).
#[test]
fn a_local_open_of_a_volume_with_a_lost_list_and_a_backend_life_is_refused() {
    let (v, _seg, _) = volume_with_a_segment();
    // A tenure record and an absent list, no lease.
    let store = MemStore::from_image(&v.store);
    store.mark_backend_tenure().expect("the tenure record");
    let mut v = v;
    v.store = store.close();
    let (res, _index, store) = open(&v, File::Absent);
    match res {
        Err(OpenError::Store(Error::Refused { .. })) => {}
        Err(e) => panic!("another error: {e}"),
        Ok(_) => panic!("a local open of a lost list after a tenure must be refused"),
    }
    assert!(
        !store.list_lost().expect("marker"),
        "the refusal wrote nothing"
    );
    // The marker alone is the same.
    let (v, _seg, _) = volume_with_a_segment();
    let store = MemStore::from_image(&v.store);
    store.mark_list_lost().expect("the marker");
    let mut v = v;
    v.store = store.close();
    let (res, _index, _store) = open(&v, File::Real);
    assert!(
        matches!(res, Err(OpenError::Store(Error::Refused { .. }))),
        "a standing marker refuses a local open"
    );
}

/// A3b carry: the engine open and the store/fsck agree on "lost". For every
/// shape of the condemned file, with and without the tenure record and the
/// marker, the open raises the dedup floor exactly when the shared rule
/// (`CondemnedState::list_lost`, which `LocalVolume::condemned_list_lost`
/// wraps) says the list is lost. The one shape the rule cannot see is a file
/// that decodes as a list envelope but whose body the GC's own decoder rejects
/// (shape 3): there the open is lost too, which only the GC crate can say.
/// Mutation: the engine's own copy of the rule (an absent file counts as lost
/// without a tenure), or dropping the GC decoder check (shape 3).
#[test]
fn the_open_agrees_with_the_shared_lost_rule() {
    let mut cases = 0;
    let mut lost_cases = 0;
    for shape in 0..4 {
        for tenure in [false, true] {
            for marker in [false, true] {
                let (mut v, seg, _) = volume_with_a_segment();
                on_backend(&mut v, 1);
                let store = MemStore::from_image(&v.store);
                if tenure {
                    store.mark_backend_tenure().expect("the tenure record");
                }
                if marker {
                    store.mark_list_lost().expect("the marker");
                }
                let file = match shape {
                    0 => File::Absent,
                    1 => File::Invalid,
                    2 => {
                        store
                            .store_condemned(&list_naming(seg))
                            .expect("a usable list");
                        File::Real
                    }
                    _ => {
                        store
                            .store_condemned(&gc_rejected_list())
                            .expect("an envelope the GC decoder rejects");
                        File::Real
                    }
                };
                v.store = store.close();
                let (res, index, _store) = open(&v, file);
                let _engine = res.expect("open");
                let state = match shape {
                    0 => CondemnedState::Absent,
                    1 => CondemnedState::Invalid,
                    2 => CondemnedState::List(list_naming(seg)),
                    _ => CondemnedState::List(gc_rejected_list()),
                };
                // The shared rule, plus the GC decoder's verdict on a body.
                let undecodable = match &state {
                    CondemnedState::List(f) => CondemnedList::from_file(f).is_none(),
                    CondemnedState::Absent | CondemnedState::Invalid => false,
                };
                assert_eq!(undecodable, shape == 3, "shape {shape}");
                let lost = state.list_lost(marker, tenure) || undecodable;
                assert_eq!(
                    index.dedup_floor_epoch() == 1,
                    lost,
                    "shape {shape} tenure {tenure} marker {marker}"
                );
                cases += 1;
                lost_cases += usize::from(lost);
            }
        }
    }
    assert_eq!(cases, 16);
    assert!(lost_cases > 0 && lost_cases < cases, "both answers occur");
}
