//! The cache role of a local volume (`tier = cache`): a segment evicted from
//! the disk is fine when it left a sidecar or an inventory record, a segment
//! that is gone without either is `missing_local`, and the local checks are
//! the same as for a store-role volume.

mod common;

use std::sync::Arc;

use common::*;
use lunix_cache::inventory::{sidecar, Inventory};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::footer::parse_trailer;
use lunix_format::segment::{ContainerKind, TRAILER_LEN};
use lunix_format::{CryptoMode, ObjId};
use lunix_fsck::code;
use lunix_iface::store::GcStateStore;

fn set_json(b: &Built, key: &str, value: serde_json::Value) {
    let mut v: serde_json::Value = serde_json::from_slice(&b.read("volume.json")).expect("json");
    v[key] = value;
    b.write(
        "volume.json",
        &serde_json::to_vec_pretty(&v).expect("encode"),
    );
}

fn cache_volume(mode: CryptoMode) -> Built {
    let b = build(&Spec::new(mode, 16 * 1024));
    set_json(&b, "tier", "cache".into());
    b
}

/// What eviction leaves: the sidecar and the inventory record, then the file
/// is gone.
struct Evict {
    sidecar: bool,
    inventory: bool,
}

fn evict(b: &Built, id: ObjId, how: &Evict) {
    let rel = b.seg_rel(id);
    let bytes = b.read(&rel);
    if how.sidecar {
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
    if how.inventory {
        let inv = Inventory::open(Arc::new(OsIo), &b.dir).expect("inventory");
        inv.mark_evicted(id, u64::try_from(bytes.len()).expect("size"))
            .expect("mark evicted");
    }
    std::fs::remove_file(b.path(&rel)).expect("evict");
}

/// A segment the tip's map really reads from (not a dead one): the first
/// segment, whose extents the first commit mapped.
fn victim(b: &Built) -> ObjId {
    *b.known.segments.first().expect("a segment")
}

#[test]
fn fsck_cache_role_evicted_is_clean() {
    for mode in ALL_MODES {
        let b = cache_volume(mode);
        let control = b.fsck(&b.opts());
        assert_eq!(
            control.exit_code(),
            0,
            "control:\n{}",
            control.render_text()
        );
        evict(
            &b,
            victim(&b),
            &Evict {
                sidecar: true,
                inventory: true,
            },
        );
        let r = b.fsck(&b.deep());
        assert_eq!(r.exit_code(), 0, "{}", r.render_text());
        assert!(!r.has(code::MISSING_LOCAL) && !r.has(code::MAP_ENTRY_UNRESOLVED));
        // The sidecar stands in for the footer: the ratios are still known.
        let ratios = r.ratios.expect("ratios with the sidecar");
        assert_eq!(ratios.unique_chunks, b.known.unique);
        assert!(r.uncovered.iter().any(|u| u.contains("cache role")));
    }
}

#[test]
fn fsck_cache_role_inventory_alone_or_sidecar_alone_is_clean() {
    for (sidecar, inventory) in [(false, true), (true, false)] {
        let b = cache_volume(CryptoMode::Encrypted);
        evict(&b, victim(&b), &Evict { sidecar, inventory });
        let r = b.fsck(&b.opts());
        assert_eq!(
            r.exit_code(),
            0,
            "sidecar {sidecar} inventory {inventory}:\n{}",
            r.render_text()
        );
    }
}

#[test]
fn fsck_cache_role_missing_without_sidecar_warns() {
    let b = cache_volume(CryptoMode::Encrypted);
    let id = victim(&b);
    evict(
        &b,
        id,
        &Evict {
            sidecar: false,
            inventory: false,
        },
    );
    let r = b.fsck(&b.opts());
    assert!(r.has(code::MISSING_LOCAL), "{}", r.render_text());
    assert_eq!(
        r.exit_code(),
        1,
        "a warning, not an error:\n{}",
        r.render_text()
    );
    assert!(!r.has(code::MAP_ENTRY_UNRESOLVED) && !r.has(code::MAP_NODE_MISSING));
    let f = r.with_code(code::MISSING_LOCAL).next().expect("finding");
    assert!(f.object.contains(&format!("{:016x}", id.raw())), "{f:?}");
}

#[test]
fn fsck_store_role_missing_segment_is_still_an_error() {
    // The same loss on a store-role volume is the phase 1 error.
    let b = build(&Spec::new(CryptoMode::Encrypted, 16 * 1024));
    std::fs::remove_file(b.path(&b.seg_rel(victim(&b)))).expect("remove");
    let r = b.fsck(&b.opts());
    assert!(r.has(code::MAP_ENTRY_UNRESOLVED), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn fsck_cache_role_a_damaged_sidecar_does_not_count() {
    let b = cache_volume(CryptoMode::Encrypted);
    let id = victim(&b);
    evict(
        &b,
        id,
        &Evict {
            sidecar: true,
            inventory: false,
        },
    );
    // The sidecar is untrusted disk: a flipped byte in it is as good as none.
    let path = b.path(&format!("cache/foot/{id}"));
    let mut bytes = std::fs::read(&path).expect("sidecar");
    let at = bytes.len() / 2;
    bytes[at] ^= 0x5a;
    std::fs::write(&path, bytes).expect("damage");
    let r = b.fsck(&b.opts());
    assert!(r.has(code::MISSING_LOCAL), "{}", r.render_text());
}

/// Every file below `dir` with its bytes (a directory as an empty marker).
fn snapshot(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        base: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        for e in std::fs::read_dir(dir).expect("read dir") {
            let e = e.expect("entry");
            let rel = e
                .path()
                .strip_prefix(base)
                .expect("below")
                .display()
                .to_string();
            if e.file_type().expect("type").is_dir() {
                out.insert(format!("{rel}/"), Vec::new());
                walk(base, &e.path(), out);
            } else {
                out.insert(rel, std::fs::read(e.path()).expect("read"));
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn fsck_cache_role_writes_nothing_to_the_local_tree() {
    for (sidecar, inventory) in [(false, true), (true, false), (true, true)] {
        let b = cache_volume(CryptoMode::Encrypted);
        evict(&b, victim(&b), &Evict { sidecar, inventory });
        let before = snapshot(&b.dir);
        assert!(before.len() > 5, "a real tree: {}", before.len());
        let r = b.fsck(&b.deep());
        assert_eq!(r.exit_code(), 0, "{}", r.render_text());
        assert_eq!(
            snapshot(&b.dir),
            before,
            "sidecar {sidecar} inventory {inventory}: fsck wrote"
        );
    }
}

#[test]
fn fsck_cache_role_still_decodes_gc_files_and_judges_the_index_while_evicted() {
    // A corrupt condemned list is a warning on a store-role volume; with a
    // segment evicted it still is (the GC checks that read no segment run).
    let b = cache_volume(CryptoMode::Encrypted);
    evict(
        &b,
        victim(&b),
        &Evict {
            sidecar: false,
            inventory: true,
        },
    );
    let vol = b.open_store();
    vol.store_condemned(&lunix_format::gcfile::Condemned {
        body_ver: 1,
        body: vec![9, 0, 0, 0, 1],
    })
    .expect("store");
    drop(vol);
    let r = b.fsck(&b.opts());
    assert!(r.has(code::CONDEMNED_INVALID), "{}", r.render_text());
    assert!(!r.has(code::GC_LIVENESS), "{}", r.render_text());
}

/// An index entry for a chunk no segment holds, hinted at a resident segment.
fn add_extra_index_entry(b: &Built, resident: ObjId) {
    use lunix_iface::index::ChunkIndex;
    use lunix_iface::store::VolumeDir;
    let store = b.open_store();
    let idx = lunix_index::LsmIndex::open(&b.dir, store.ids(), b.spec.id_len).expect("index");
    idx.insert(
        lunix_format::ChunkId([0xAB; 32]),
        lunix_format::Hint {
            seg: resident,
            off: 1,
            clen: 1,
        },
    )
    .expect("insert");
    idx.persist(*b.known.segments.last().expect("segment"))
        .expect("persist");
}

#[test]
fn fsck_cache_role_judges_the_index_entries_of_resident_segments_while_evicted() {
    let b = cache_volume(CryptoMode::Encrypted);
    let resident = *b.known.segments.last().expect("segment");
    assert_ne!(resident, victim(&b));
    add_extra_index_entry(&b, resident);
    let control = b.fsck(&b.opts());
    assert!(control.has(code::INDEX_EXTRA), "{}", control.render_text());
    evict(
        &b,
        victim(&b),
        &Evict {
            sidecar: false,
            inventory: true,
        },
    );
    let r = b.fsck(&b.opts());
    assert!(r.has(code::INDEX_EXTRA), "{}", r.render_text());
}
