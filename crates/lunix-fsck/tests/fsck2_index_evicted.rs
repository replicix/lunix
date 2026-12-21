//! `index_extra` / `index_stale` on a cache-role volume for segments that were
//! evicted and are named by no retained map (condemned or compacted away, held
//! by GC's retention window): the index keeps their entries until GC deletes
//! the segment, so they are judged against the segment's sidecar footer.

mod common;

use std::sync::Arc;

use common::*;
use lunix_cache::inventory::{sidecar, Inventory};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::footer::parse_trailer;
use lunix_format::segment::{ContainerKind, TRAILER_LEN};
use lunix_format::{ChunkId, Codec, CryptoMode, ExtentKind, Hint, Level, ObjId};
use lunix_fsck::code;
use lunix_iface::crypto::EncodingDesc;
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{SegmentStore, VolumeDir};
use lunix_index::LsmIndex;

fn spec() -> Spec {
    let mut s = Spec::new(CryptoMode::Encrypted, 16 * 1024);
    s.chunks = 2048;
    s.blobs = 100;
    s.per_commit = 100;
    s
}

fn set_cache(b: &Built) {
    let mut v: serde_json::Value = serde_json::from_slice(&b.read("volume.json")).expect("json");
    v["tier"] = "cache".into();
    b.write(
        "volume.json",
        &serde_json::to_vec_pretty(&v).expect("encode"),
    );
}

/// A new sealed segment of raw chunks no commit names, and the chunks' ids and
/// hints (the segment id filled in). The index is not touched.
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

/// Inserts the entries and persists the index up to `high`.
fn index(b: &Built, high: ObjId, entries: &[(ChunkId, Hint)]) {
    let store = b.open_store();
    let idx = LsmIndex::open(&b.dir, store.ids(), b.spec.id_len).expect("index");
    for (id, h) in entries {
        idx.insert(*id, *h).expect("insert");
    }
    idx.persist(high).expect("persist");
}

/// What eviction leaves, then the file is gone.
fn evict(b: &Built, id: ObjId, with_sidecar: bool, with_inventory: bool) {
    let rel = b.seg_rel(id);
    let bytes = b.read(&rel);
    if with_sidecar {
        let tail = &bytes[bytes.len() - TRAILER_LEN..];
        let size = u64::try_from(bytes.len()).expect("size");
        let t = parse_trailer(tail, Some(size), ContainerKind::Segment, id).expect("trailer");
        let off = usize::try_from(t.footer_off).expect("off");
        let env = &bytes[off..off + t.footer_len as usize];
        let file = sidecar::encode(&t, env).expect("sidecar");
        let dir = b.path("cache/foot");
        std::fs::create_dir_all(&dir).expect("cache dir");
        std::fs::write(dir.join(id.to_string()), file).expect("write sidecar");
    }
    if with_inventory {
        let inv = Inventory::open(Arc::new(OsIo), &b.dir).expect("inventory");
        inv.mark_evicted(id, u64::try_from(bytes.len()).expect("size"))
            .expect("mark evicted");
    }
    std::fs::remove_file(b.path(&rel)).expect("evict");
}

/// A volume whose segment `n` (two chunks) is indexed, named by no map, and
/// resident. The control run says nothing is wrong with the index yet.
fn fixture(cache: bool) -> (Built, ObjId, Vec<(ChunkId, Hint)>) {
    let b = build(&spec());
    if cache {
        set_cache(&b);
    }
    let (n, chunks) = add_segment(&b, &[1, 2]);
    index(&b, n, &chunks);
    let control = b.fsck(&b.opts());
    assert!(
        !control.has(code::INDEX_EXTRA) && !control.has(code::INDEX_STALE),
        "control:\n{}",
        control.render_text()
    );
    (b, n, chunks)
}

#[test]
fn cache_evicted_unnamed_segment_with_sidecar_has_no_index_extra() {
    // Without the inventory record only the sidecar can vouch for the entries.
    for inventory in [false, true] {
        let (b, n, _) = fixture(true);
        evict(&b, n, true, inventory);
        let r = b.fsck(&b.opts());
        assert!(!b.path(&b.seg_rel(n)).exists());
        assert!(
            !r.has(code::INDEX_EXTRA),
            "inventory {inventory}:\n{}",
            r.render_text()
        );
        assert!(!r.has(code::INDEX_STALE), "{}", r.render_text());
    }
}

#[test]
fn cache_relocated_chunk_with_the_index_on_the_old_evicted_copy_is_not_stale() {
    for inventory in [false, true] {
        let b = build(&spec());
        set_cache(&b);
        let (n, old) = add_segment(&b, &[1, 2]);
        // The newer copy of the first chunk is on disk; the index still hints
        // at the old, evicted one.
        let (m, newer) = add_segment(&b, &[1]);
        assert_eq!(old[0].0, newer[0].0);
        index(&b, m, &old);
        evict(&b, n, true, inventory);
        assert!(b.path(&b.seg_rel(m)).exists());
        let r = b.fsck(&b.opts());
        assert!(
            !r.has(code::INDEX_STALE),
            "inventory {inventory}:\n{}",
            r.render_text()
        );
        assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
    }
}

#[test]
fn cache_evicted_without_sidecar_but_in_the_inventory_is_not_judged_and_counted() {
    let (b, n, chunks) = fixture(true);
    evict(&b, n, false, true);
    let r = b.fsck(&b.opts());
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
    assert!(!r.has(code::INDEX_STALE), "{}", r.render_text());
    let line = format!(
        "cache role: {} index entries name evicted segments with no sidecar; not judged locally",
        chunks.len()
    );
    assert!(r.uncovered.contains(&line), "{:?}", r.uncovered);
}

#[test]
fn cache_segment_gone_without_sidecar_or_inventory_is_still_extra() {
    let (b, n, chunks) = fixture(true);
    evict(&b, n, false, false);
    let r = b.fsck(&b.opts());
    assert!(r.has(code::INDEX_EXTRA), "{}", r.render_text());
    let f = r.with_code(code::INDEX_EXTRA).next().expect("finding");
    assert!(
        f.message.starts_with(&format!("{} entries", chunks.len())),
        "{}",
        f.message
    );
    assert!(!r
        .uncovered
        .iter()
        .any(|u| u.contains("name evicted segments with no sidecar")));
}

#[test]
fn cache_sidecar_with_another_id_at_the_hinted_offset_is_still_stale() {
    let b = build(&spec());
    set_cache(&b);
    let (n, chunks) = add_segment(&b, &[1, 2, 3]);
    // The third chunk's entry hints at the first chunk's extent: the footer
    // lists another id there.
    let wrong = (chunks[2].0, chunks[0].1);
    index(&b, n, &[chunks[0], chunks[1], wrong]);
    evict(&b, n, true, true);
    let r = b.fsck(&b.opts());
    let f = r
        .with_code(code::INDEX_STALE)
        .next()
        .expect("stale finding");
    assert!(f.message.starts_with("1 entries"), "{}", f.message);
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
}

#[test]
fn cache_sidecar_footer_without_the_chunk_at_all_is_still_extra() {
    let b = build(&spec());
    set_cache(&b);
    let (n, chunks) = add_segment(&b, &[1, 2]);
    let ghost = (ChunkId([0xCD; 32]), chunks[0].1);
    index(&b, n, &[chunks[0], chunks[1], ghost]);
    evict(&b, n, true, true);
    let r = b.fsck(&b.opts());
    let f = r
        .with_code(code::INDEX_EXTRA)
        .next()
        .expect("extra finding");
    assert!(f.message.starts_with("1 entries"), "{}", f.message);
}

#[test]
fn store_role_evicted_unnamed_segment_is_unchanged() {
    let (b, n, chunks) = fixture(false);
    evict(&b, n, true, true);
    let r = b.fsck(&b.opts());
    let f = r
        .with_code(code::INDEX_EXTRA)
        .next()
        .expect("extra finding");
    assert!(
        f.message.starts_with(&format!("{} entries", chunks.len())),
        "{}",
        f.message
    );
    assert!(!r.has(code::INDEX_STALE), "{}", r.render_text());
    assert!(!r.uncovered.iter().any(|u| u.contains("cache role")));
}
