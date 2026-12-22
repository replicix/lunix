//! A cache-role volume stopped in the middle of a remote delete: the reaper
//! drops a segment's cache records (slab, sidecar, inventory record) before
//! the DELETE, and the index entries go only when the pass finishes. An entry
//! whose segment is flagged condemned in the index AND on GC's condemned list,
//! with no container, no opening sidecar and no inventory record, is unfinished
//! GC work: a `gc_pending` note, not `index_extra`. One of the two alone is
//! judged as ever.

#[path = "common/cache.rs"]
mod cache;
mod common;

use cache::{evict, set_cache};
use common::*;
use std::sync::Arc;

use lunix_cache::inventory::Inventory;
use lunix_cache::slab::io::OsIo;
use lunix_format::{ChunkId, Codec, CryptoMode, ExtentKind, Hint, Level, ObjId, TimeMs};
use lunix_fsck::{code, Report};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::crypto::EncodingDesc;
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{GcStateStore, SegmentStore, VolumeDir};
use lunix_index::LsmIndex;

fn spec() -> Spec {
    let mut s = Spec::new(CryptoMode::Encrypted, 16 * 1024);
    s.chunks = 2048;
    s.blobs = 100;
    s.per_commit = 100;
    s
}

/// A new sealed segment of raw chunks no commit names, with the chunks' ids
/// and hints (the segment id filled in).
fn add_segment(b: &Built, seeds: &[usize]) -> (ObjId, Vec<(ChunkId, Hint)>) {
    let store = b.open_store();
    let mut w = store.open_segment().expect("open segment");
    let mut out = Vec::new();
    for seed in seeds {
        let data = lcg(0x9000 + *seed as u64, b.spec.chunk_size as usize);
        let id = b.crypto.extents().chunk_id(ExtentKind::Data, &data);
        let mut ext = Vec::new();
        b.crypto
            .extents()
            .seal(
                ExtentKind::Data,
                &id,
                &EncodingDesc {
                    codec: Codec::Raw,
                    level: Level(0),
                    ulen: b.spec.chunk_size,
                    dict_id: None,
                },
                &data,
                &mut ext,
            )
            .expect("seal extent");
        let hint = w.append_extent(&id, None, &ext).expect("append");
        out.push((id, hint));
    }
    let seg = w.id();
    w.seal(None).expect("seal segment");
    let out = out
        .into_iter()
        .map(|(id, h)| (id, Hint { seg, ..h }))
        .collect();
    (seg, out)
}

/// Inserts the entries, persists the index up to `seg`, and flags `seg`
/// condemned (durably, in the manifest) when `flag` is set.
fn index(b: &Built, seg: ObjId, entries: &[(ChunkId, Hint)], flag: bool) {
    let store = b.open_store();
    let idx = LsmIndex::open(&b.dir, store.ids(), b.spec.id_len).expect("index");
    for (id, h) in entries {
        idx.insert(*id, *h).expect("insert");
    }
    idx.persist(seg).expect("persist");
    if flag {
        idx.mark_condemned_all(&[seg]).expect("flag");
        assert_eq!(idx.condemned().expect("flags"), vec![seg], "state exists");
    }
}

/// Stores GC's condemned list with `seg` on it.
fn list(b: &Built, seg: ObjId) {
    let mut l = CondemnedList::default();
    l.entries.insert(
        ObjectRef::Segment(seg),
        CondemnedEntry {
            condemned_at: TimeMs(1),
            bytes: 1,
        },
    );
    b.open_store()
        .store_condemned(&l.to_file().expect("list"))
        .expect("store the list");
}

/// An inventory file that reads and has a record of another segment: a cache
/// volume that has evicted something. Without a file fsck cannot say "no
/// record", and nothing is taken as pending.
fn inventory_of_another_segment(b: &Built) {
    let other = ObjId::new(0, 0x7777).expect("id");
    Inventory::open(Arc::new(OsIo), &b.dir)
        .expect("inventory")
        .mark_evicted(other, 1)
        .expect("record");
}

/// A volume whose segment `n` (two chunks) is indexed and resident, flagged
/// and listed as asked; the control run says it is clean either way.
fn fixture(cache: bool, flag: bool, listed: bool) -> (Built, ObjId, usize) {
    let b = build(&spec());
    if cache {
        set_cache(&b);
        inventory_of_another_segment(&b);
    }
    let (n, chunks) = add_segment(&b, &[1, 2]);
    index(&b, n, &chunks, flag);
    if listed {
        list(&b, n);
    }
    let control = b.fsck(&b.opts());
    assert!(
        !control.has(code::INDEX_EXTRA) && !control.has(code::INDEX_STALE),
        "control:\n{}",
        control.render_text()
    );
    (b, n, chunks.len())
}

fn pending_notes(r: &Report) -> Vec<String> {
    r.with_code(code::GC_PENDING)
        .filter(|f| f.object == "index/")
        .map(|f| f.message.clone())
        .collect()
}

fn assert_extra(r: &Report, entries: usize) {
    let f = r
        .with_code(code::INDEX_EXTRA)
        .next()
        .unwrap_or_else(|| panic!("index_extra expected:\n{}", r.render_text()));
    assert!(
        f.message.starts_with(&format!("{entries} entries")),
        "{}",
        f.message
    );
    assert!(pending_notes(r).is_empty(), "{}", r.render_text());
}

#[test]
fn flagged_and_listed_with_no_cache_records_is_gc_pending_not_index_extra() {
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, false, false);
    assert!(!b.path(&b.seg_rel(n)).exists());
    let r = b.fsck(&b.opts());
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
    assert!(!r.has(code::INDEX_STALE), "{}", r.render_text());
    assert_eq!(
        pending_notes(&r),
        vec![format!(
            "{entries} index entries name 1 condemned segments whose cache records are gone; the pass that deletes them drops the entries"
        )]
    );
    assert_eq!(r.exit_code(), 0, "a note only:\n{}", r.render_text());
}

#[test]
fn a_damaged_sidecar_is_as_good_as_none() {
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, true, false);
    let foot = format!("cache/foot/{n}");
    let mut bytes = b.read(&foot);
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    b.write(&foot, &bytes);
    let r = b.fsck(&b.opts());
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
    assert_eq!(pending_notes(&r).len(), 1, "{}", r.render_text());
    assert!(pending_notes(&r)[0].starts_with(&format!("{entries} index entries")));
}

#[test]
fn flagged_but_not_listed_is_still_index_extra() {
    let (b, n, entries) = fixture(true, true, false);
    evict(&b, n, false, false);
    assert_extra(&b.fsck(&b.opts()), entries);
}

#[test]
fn listed_but_not_flagged_is_still_index_extra() {
    let (b, n, entries) = fixture(true, false, true);
    evict(&b, n, false, false);
    assert_extra(&b.fsck(&b.opts()), entries);
}

#[test]
fn neither_flagged_nor_listed_is_still_index_extra() {
    let (b, n, entries) = fixture(true, false, false);
    evict(&b, n, false, false);
    assert_extra(&b.fsck(&b.opts()), entries);
}

#[test]
fn a_condemned_list_that_does_not_decode_vouches_for_nothing() {
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, false, false);
    let mut bytes = b.read("state/gc/condemned");
    let at = bytes.len() / 2;
    bytes[at] ^= 0xFF;
    b.write("state/gc/condemned", &bytes);
    let r = b.fsck(&b.opts());
    assert!(
        r.has(code::CONDEMNED_INVALID),
        "state exists: the list is damaged:\n{}",
        r.render_text()
    );
    assert_extra(&r, entries);
}

#[test]
fn a_missing_inventory_vouches_for_nothing() {
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, false, false);
    std::fs::remove_file(b.path("cache/inventory")).expect("remove the inventory");
    assert_extra(&b.fsck(&b.opts()), entries);
}

#[test]
fn an_inventory_that_does_not_read_vouches_for_nothing() {
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, false, true);
    b.write("cache/inventory", b"not an inventory");
    let r = b.fsck(&b.opts());
    assert_extra(&r, entries);
}

#[test]
fn an_inventory_record_keeps_the_older_rules() {
    // `evicted`: not judged and counted, as before; never a pending note.
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, false, true);
    let r = b.fsck(&b.opts());
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
    assert!(pending_notes(&r).is_empty(), "{}", r.render_text());
    let line = format!(
        "cache role: {entries} index entries name evicted segments with no sidecar; not judged locally"
    );
    assert!(r.uncovered.contains(&line), "{:?}", r.uncovered);
}

#[test]
fn a_resident_flagged_and_listed_segment_is_not_a_pending_note() {
    // The segment is on disk: its entries are checked against its footer, and
    // fsck's own pending note of the list is the per-object one.
    let (b, _, _) = fixture(true, true, true);
    let r = b.fsck(&b.opts());
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
    assert!(pending_notes(&r).is_empty(), "{}", r.render_text());
}

#[test]
fn store_role_is_unchanged() {
    let (b, n, entries) = fixture(false, true, true);
    evict(&b, n, false, false);
    let r = b.fsck(&b.opts());
    assert_extra(&r, entries);
    assert!(!r.uncovered.iter().any(|u| u.contains("cache role")));
}
