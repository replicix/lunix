//! Carry 68: the segments the GC's condemned list names are flagged in the
//! index again by the time `Engine::open` returns. The destager runs only at
//! a cut, so no dedup lookup can come first.

mod common;

use std::sync::Arc;

use common::*;
use lunix_engine::{Engine, EngineDeps, OpenError};
use lunix_format::gcfile::Condemned;
use lunix_format::{SegId, TimeMs};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{CondemnedState, GcStateStore};
use lunix_iface::{Error, Result};
use lunix_testkit::{
    FlatOverlay, JournalMode, MemIndex, MemJournal, MemSpace, MemSpaceConfig, MemStore,
};

const CS: u32 = 16 << 10;

/// A volume with one sealed segment: the stopped volume and that segment.
fn volume_with_a_segment() -> (Vol, SegId) {
    let mut v = Vol::create(CS, 64, 2, JournalMode::Mixed(13));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert!(r.write(0, 0, &pattern(1, CS as usize), false).is_ok());
    assert!(r.flush(0).is_ok());
    r.engine.commit_now(true).expect("commit");
    let mut segs = Vec::new();
    r.index
        .iter_entries(&mut |e| segs.push(e.hint.seg))
        .expect("entries");
    let seg = *segs.first().expect("a segment is indexed");
    let p = r.stop();
    v.absorb(p, 2);
    (v, seg)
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

/// Stores `list` as the volume's condemned list, flags nothing.
fn store_list(v: &mut Vol, list: &Condemned) {
    let r = v.open().map_err(|e| e.0).expect("open to store the list");
    assert!(
        r.index.condemned().expect("condemned").is_empty(),
        "no flag before the list is stored"
    );
    r.store.store_condemned(list).expect("store list");
    let p = r.stop();
    v.absorb(p, 3);
}

#[test]
fn a_listed_segment_is_flagged_when_the_open_returns() {
    let (mut v, seg) = volume_with_a_segment();
    store_list(&mut v, &list_naming(seg));
    let r = v.open().map_err(|e| e.0).expect("restart");
    assert_eq!(
        r.index.condemned().expect("condemned"),
        vec![seg],
        "flagged before any cut can destage"
    );
}

#[test]
fn an_undecodable_list_opens_and_flags_nothing() {
    let (mut v, seg) = volume_with_a_segment();
    let mut bad = list_naming(seg);
    bad.body.truncate(bad.body.len() - 1);
    store_list(&mut v, &bad);
    let r = v.open().map_err(|e| e.0).expect("the open succeeds");
    assert!(r.index.condemned().expect("condemned").is_empty());
}

/// Review S2: on a volume with a backend an undecodable list is not "nothing
/// is condemned": a DELETE of an earlier life may have landed for a segment
/// that is still indexed, so dedup must refuse every indexed segment.
#[test]
fn an_undecodable_list_on_a_backend_volume_flags_every_indexed_segment() {
    let (mut v, seg) = volume_with_a_segment();
    let mut bad = list_naming(seg);
    bad.body.truncate(bad.body.len() - 1);
    store_list(&mut v, &bad);
    v.authority = Arc::new(lunix_testkit::FakeAuthority::new(1));
    let r = v.open().map_err(|e| e.0).expect("the open succeeds");
    assert_eq!(
        r.index.condemned().expect("condemned"),
        vec![seg],
        "the indexed segment is flagged: no dedup hit may name it"
    );
}

/// Counts the warn events of its thread (a minimal subscriber: no extra crate).
struct Warns(Arc<std::sync::atomic::AtomicUsize>);

struct NoFields;
impl tracing::field::Visit for NoFields {
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

impl tracing::Subscriber for Warns {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        e.record(&mut NoFields);
        if *e.metadata().level() == tracing::Level::WARN {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Review 55 S9: an undecodable list is said once at open (a decodable one
/// and an absent one are not).
#[test]
fn an_undecodable_list_warns_once_at_open() {
    let warns_with = |list: Option<fn(SegId) -> Condemned>| {
        let (mut v, seg) = volume_with_a_segment();
        if let Some(make) = list {
            store_list(&mut v, &make(seg));
        }
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        tracing::subscriber::with_default(Warns(Arc::clone(&n)), || {
            v.open().map_err(|e| e.0).expect("the open succeeds");
        });
        n.load(std::sync::atomic::Ordering::SeqCst)
    };
    fn good(seg: SegId) -> Condemned {
        list_naming(seg)
    }
    fn bad(seg: SegId) -> Condemned {
        let mut l = list_naming(seg);
        l.body.truncate(l.body.len() - 1);
        l
    }
    assert_eq!(warns_with(None), 0, "no list: no warning");
    assert_eq!(warns_with(Some(good)), 0, "a good list: no warning");
    assert_eq!(warns_with(Some(bad)), 1, "a bad list: one warning");
}

/// The store, but its condemned list cannot be read.
struct Unreadable(MemStore);

impl GcStateStore for Unreadable {
    fn load_condemned(&self) -> Result<Option<Condemned>> {
        Err(Error::invalid("condemned list unreadable"))
    }
    fn condemned_state(&self) -> Result<CondemnedState> {
        Err(Error::invalid("condemned list unreadable"))
    }
    fn store_condemned(&self, list: &Condemned) -> Result<()> {
        self.0.store_condemned(list)
    }
    fn list_lost(&self) -> Result<bool> {
        self.0.list_lost()
    }
    fn mark_list_lost(&self) -> Result<()> {
        self.0.mark_list_lost()
    }
    fn clear_list_lost(&self) -> Result<()> {
        self.0.clear_list_lost()
    }
    fn backend_tenure(&self) -> Result<bool> {
        self.0.backend_tenure()
    }
    fn mark_backend_tenure(&self) -> Result<()> {
        self.0.mark_backend_tenure()
    }
    fn put_evidence(&self, pass: u64, lines: &[u8]) -> Result<()> {
        self.0.put_evidence(pass, lines)
    }
    fn evidence_passes(&self) -> Result<Vec<u64>> {
        self.0.evidence_passes()
    }
    fn delete_evidence(&self, pass: u64) -> Result<bool> {
        self.0.delete_evidence(pass)
    }
    fn seed_pass_floor(&self, high: u64) {
        self.0.seed_pass_floor(high);
    }
    fn next_pass(&self) -> Result<u64> {
        self.0.next_pass()
    }
}

/// Deps over the volume's stopped image with `gc_state` as the GC state store,
/// and the index they open on.
fn deps_over(
    v: &Vol,
    gc_state: impl FnOnce(MemStore) -> Arc<dyn GcStateStore>,
) -> (EngineDeps, Arc<MemIndex>) {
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
        gc_state: gc_state(store.clone()),
        floor: v.floor.clone(),
        journal: Arc::new(GJournal {
            inner: Arc::clone(&journal),
            checks: Arc::clone(&v.checks),
        }),
        overlay: Arc::new(FlatOverlay::new(u64::from(CS) / BLOCK)),
        index: Arc::new(GIndex(Arc::clone(&index), Arc::clone(&v.persist_faults))),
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
    (deps, index)
}

#[test]
fn a_list_that_cannot_be_read_fails_the_open() {
    let (v, _seg) = volume_with_a_segment();
    let (deps, _index) = deps_over(&v, |s| Arc::new(Unreadable(s)));
    match Engine::open(v.config(), deps) {
        Err(OpenError::Store(_)) => {}
        Err(e) => panic!("another error: {e}"),
        Ok(_) => panic!("the open must fail"),
    }
}

/// The store, but its condemned file is there and unusable (as a corrupt file
/// of `LocalVolume`): `load_condemned` says `None` like for an absent one,
/// `condemned_state` tells them apart.
struct CorruptFile(MemStore);

impl GcStateStore for CorruptFile {
    fn load_condemned(&self) -> Result<Option<Condemned>> {
        Ok(None)
    }
    fn condemned_state(&self) -> Result<CondemnedState> {
        Ok(CondemnedState::Invalid)
    }
    fn store_condemned(&self, list: &Condemned) -> Result<()> {
        self.0.store_condemned(list)
    }
    fn list_lost(&self) -> Result<bool> {
        self.0.list_lost()
    }
    fn mark_list_lost(&self) -> Result<()> {
        self.0.mark_list_lost()
    }
    fn clear_list_lost(&self) -> Result<()> {
        self.0.clear_list_lost()
    }
    fn backend_tenure(&self) -> Result<bool> {
        self.0.backend_tenure()
    }
    fn mark_backend_tenure(&self) -> Result<()> {
        self.0.mark_backend_tenure()
    }
    fn put_evidence(&self, pass: u64, lines: &[u8]) -> Result<()> {
        self.0.put_evidence(pass, lines)
    }
    fn evidence_passes(&self) -> Result<Vec<u64>> {
        self.0.evidence_passes()
    }
    fn delete_evidence(&self, pass: u64) -> Result<bool> {
        self.0.delete_evidence(pass)
    }
    fn seed_pass_floor(&self, high: u64) {
        self.0.seed_pass_floor(high);
    }
    fn next_pass(&self) -> Result<u64> {
        self.0.next_pass()
    }
}

/// Final review S2: a corrupt condemned file on a backend volume is as lost as
/// an undecodable list: every indexed segment is flagged. On a local volume it
/// is only a hint to re-mark: nothing is flagged.
#[test]
fn a_corrupt_condemned_file_on_a_backend_volume_flags_every_indexed_segment() {
    let (mut v, seg) = volume_with_a_segment();
    v.authority = Arc::new(lunix_testkit::FakeAuthority::new(1));
    let (deps, index) = deps_over(&v, |s| Arc::new(CorruptFile(s)));
    let _engine = Engine::open(v.config(), deps)
        .map_err(|e| e.to_string())
        .expect("the open succeeds");
    assert_eq!(
        index.condemned().expect("condemned"),
        vec![seg],
        "the indexed segment is flagged: no dedup hit may name it"
    );
}

#[test]
fn a_corrupt_condemned_file_on_a_local_volume_flags_nothing() {
    let (v, _seg) = volume_with_a_segment();
    let (deps, index) = deps_over(&v, |s| Arc::new(CorruptFile(s)));
    let _engine = Engine::open(v.config(), deps)
        .map_err(|e| e.to_string())
        .expect("the open succeeds");
    assert!(index.condemned().expect("condemned").is_empty());
}
