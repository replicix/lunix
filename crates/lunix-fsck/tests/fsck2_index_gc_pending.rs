//! A cache-role volume stopped in the middle of a remote delete: the reaper
//! drops a segment's cache records (slab, sidecar, inventory record) before
//! the DELETE, and the index entries go only when the pass finishes. An entry
//! whose segment is flagged condemned in the index AND on GC's condemned list,
//! with no container, no opening sidecar and no inventory record, is unfinished
//! GC work: a `gc_pending` note, not `index_extra`. One of the two alone is
//! judged as ever. A segment a retained root names or references gets the
//! warning `condemned_referenced` instead of the note.

#[path = "common/cache.rs"]
mod cache;
mod common;

use cache::{evict, set_cache};
use common::*;
use std::sync::Arc;

use lunix_cache::inventory::Inventory;
use lunix_cache::slab::io::OsIo;
use lunix_format::paths;
use lunix_format::pins::{Consistency, SnapshotPin};
use lunix_format::{
    ChunkId, Codec, CommitSeq, CryptoMode, ExtentKind, Hint, IdPrefix, Level, ObjId, ObjectKind,
    TimeMs,
};
use lunix_fsck::{code, Report};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::crypto::{EncodingDesc, MetaCodec};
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
        assert!(
            idx.condemned().expect("flags").contains(&seg),
            "state exists"
        );
    }
}

/// Stores GC's condemned list with `segs` on it.
fn list(b: &Built, segs: &[ObjId]) {
    let mut l = CondemnedList::default();
    for seg in segs {
        l.entries.insert(
            ObjectRef::Segment(*seg),
            CondemnedEntry {
                condemned_at: TimeMs(1),
                bytes: 1,
            },
        );
    }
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
        list(&b, &[n]);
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
            "{entries} index entries name 1 condemned segments whose cache records are gone; the pass that settles them drops the entries"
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

/// A new tip whose entry of the first mapped chunk hints at `seg`/`off` and
/// carries the prefix of `id`; its FULL names `names`.
fn retarget(b: &Built, names: Vec<ObjId>, seg: ObjId, hint: Hint, id: ChunkId) {
    let first = entries(b, b.known.tip)[0].0;
    let prefix = IdPrefix::of(&id, b.spec.id_len);
    restamp(b, names, |chunk, d| {
        if chunk == first {
            d.seg = seg;
            d.off = hint.off;
            d.clen = hint.clen;
            d.prefix = prefix;
        }
    });
}

/// A cache volume with a segment `n` (two chunks) flagged, listed and evicted
/// without records.
fn condemned_and_gone() -> (Built, ObjId, Vec<(ChunkId, Hint)>) {
    let b = build(&spec());
    set_cache(&b);
    inventory_of_another_segment(&b);
    let (n, chunks) = add_segment(&b, &[1, 2]);
    index(&b, n, &chunks, true);
    list(&b, &[n]);
    evict(&b, n, false, false);
    (b, n, chunks)
}

/// `condemned_referenced` for exactly `n` with `entries` index entries, no
/// `gc_pending` note for the index, no `index_extra`, a warning exit.
fn assert_referenced(r: &Report, n: ObjId, entries: usize) {
    let found: Vec<_> = r.with_code(code::CONDEMNED_REFERENCED).collect();
    assert_eq!(found.len(), 1, "{}", r.render_text());
    assert_eq!(found[0].object, format!("segments/{:016x}.seg", n.raw()));
    assert!(
        found[0]
            .message
            .contains(&format!("({entries} index entries)"))
            && found[0].message.contains("may be missing from the bucket")
            && found[0].message.contains("fsck --bucket"),
        "{}",
        found[0].message
    );
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
}

#[test]
fn a_segment_a_commit_hints_at_is_condemned_referenced_not_pending() {
    let (b, n, chunks) = condemned_and_gone();
    retarget(&b, Vec::new(), n, chunks[0].1, chunks[0].0);
    let r = b.fsck(&b.opts());
    assert_referenced(&r, n, chunks.len());
    assert_eq!(r.exit_code(), 1, "warnings:\n{}", r.render_text());
    assert!(pending_notes(&r).is_empty(), "{}", r.render_text());
}

#[test]
fn a_stale_hint_that_the_index_resolves_into_the_segment_references_it() {
    // The hint names a segment that exists and does not hold the chunk.
    let (b, n, chunks) = condemned_and_gone();
    let (_, e) = entries(&b, b.known.tip)[0];
    let stale = Hint {
        off: e.off + 1,
        ..chunks[0].1
    };
    retarget(&b, Vec::new(), e.seg, stale, chunks[0].0);
    let r = b.fsck(&b.opts());
    assert_referenced(&r, n, chunks.len());
    assert!(pending_notes(&r).is_empty(), "{}", r.render_text());
    // fsck has no footer of `n` to confirm the copy with.
    assert!(r.has(code::MAP_ENTRY_UNRESOLVED), "{}", r.render_text());
}

#[test]
fn a_segment_a_retained_full_only_names_is_condemned_referenced() {
    let (b, n, chunks) = condemned_and_gone();
    restamp(&b, vec![n], |_, _| {});
    let r = b.fsck(&b.opts());
    assert_referenced(&r, n, chunks.len());
    assert_eq!(r.exit_code(), 1, "a warning:\n{}", r.render_text());
}

#[test]
fn a_copy_the_hint_confirms_elsewhere_does_not_reference_the_segment() {
    // The same chunk is in `m`, resident, and the map hints at it: the recount
    // keeps that copy when it cannot read `n`'s footer.
    let b = build(&spec());
    set_cache(&b);
    inventory_of_another_segment(&b);
    let (m, in_m) = add_segment(&b, &[1]);
    let (n, in_n) = add_segment(&b, &[1, 2]);
    index(&b, n, &in_n, true);
    list(&b, &[n]);
    evict(&b, n, false, false);
    assert_eq!(in_m[0].0, in_n[0].0, "the same chunk in both");
    retarget(&b, Vec::new(), m, in_m[0].1, in_m[0].0);
    let r = b.fsck(&b.opts());
    assert!(!r.has(code::CONDEMNED_REFERENCED), "{}", r.render_text());
    assert_eq!(pending_notes(&r).len(), 1, "{}", r.render_text());
}

#[test]
fn one_referenced_and_one_unreferenced_segment_are_both_reported() {
    let b = build(&spec());
    set_cache(&b);
    inventory_of_another_segment(&b);
    let (used, used_chunks) = add_segment(&b, &[1, 2]);
    let (idle, idle_chunks) = add_segment(&b, &[3, 4, 5]);
    index(&b, used, &used_chunks, true);
    index(&b, idle, &idle_chunks, true);
    list(&b, &[used, idle]);
    evict(&b, used, false, false);
    evict(&b, idle, false, false);
    retarget(&b, Vec::new(), used, used_chunks[0].1, used_chunks[0].0);
    let r = b.fsck(&b.opts());
    assert_referenced(&r, used, used_chunks.len());
    assert_eq!(
        pending_notes(&r),
        vec![format!(
            "{} index entries name 1 condemned segments whose cache records are gone; the pass that settles them drops the entries",
            idle_chunks.len()
        )]
    );
}

#[test]
fn a_pin_outside_the_walked_commits_vouches_for_nothing() {
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, false, false);
    let mut body = Vec::new();
    SnapshotPin {
        consistency: Consistency::Crash,
        commit_seq: CommitSeq(999),
        created: TimeMs(1),
        label: "keep".into(),
    }
    .encode(&mut body)
    .expect("pin");
    let name = paths::snapshot("keep").expect("name");
    let sealed = b
        .crypto
        .meta()
        .seal(ObjectKind::Snapshots, &name, &body)
        .expect("seal");
    b.write("snapshots/keep", &sealed);
    {
        // The store holds the volume lock fsck takes.
        let store = b.open_store();
        let pins = lunix_iface::store::PinSource::roots(&store).expect("pins");
        assert_eq!(pins.len(), 1, "state exists");
    }
    assert_extra(&b.fsck(&b.opts()), entries);
}

#[test]
fn a_remote_inventory_record_keeps_the_older_rules() {
    // The state after a HEAD said 200 (`mark_remote`): a record, not `evicted`.
    let (b, n, entries) = fixture(true, true, true);
    evict(&b, n, false, false);
    Inventory::open(Arc::new(OsIo), &b.dir)
        .expect("inventory")
        .mark_remote(n, 1)
        .expect("record");
    assert_extra(&b.fsck(&b.opts()), entries);
}
