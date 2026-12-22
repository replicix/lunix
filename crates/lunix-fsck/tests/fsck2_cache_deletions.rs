//! `--repair --gc` and `--repair --delete-orphans` are refused on every
//! cache-role volume (`tier = cache`), whether anything is evicted or not and
//! whatever evidence is on the disk (M17 c13). A store-role volume is
//! unchanged.

#[path = "common/cache.rs"]
mod cache;
mod common;

use cache::{evict, set_cache};
use common::*;
use lunix_format::{CryptoMode, ExtentKind, Level, ObjId};
use lunix_fsck::{code, Options, Report};
use lunix_iface::crypto::EncodingDesc;
use lunix_iface::store::SegmentStore;

const RULE: &str = "cache role (tier = cache)";

fn spec() -> Spec {
    let mut s = Spec::new(CryptoMode::Integrity, 16 * 1024);
    s.chunks = 1024;
    s.blobs = 700;
    s.per_commit = 40;
    s.commits = 4;
    s.segment_target = 16 * 1024;
    s
}

fn gc(b: &Built) -> Options {
    Options {
        repair: true,
        gc: true,
        ..b.opts()
    }
}

fn orphans(b: &Built) -> Options {
    Options {
        repair: true,
        delete_orphans: true,
        ..b.opts()
    }
}

fn refusals(r: &Report) -> Vec<String> {
    r.findings
        .iter()
        .filter(|f| f.code == code::REPAIR_REFUSED)
        .map(|f| f.message.clone())
        .collect()
}

fn refused_by_the_rule(r: &Report) -> bool {
    refusals(r).iter().any(|m| m.contains(RULE))
}

fn segments(b: &Built) -> Vec<String> {
    list(&b.dir, "segments")
}

/// A genuine, sealed segment that no commit names.
fn orphan_segment(b: &Built) -> ObjId {
    let store = b.open_store();
    let data = lcg(777, b.spec.chunk_size as usize);
    let id = b.crypto.extents().chunk_id(ExtentKind::Data, &data);
    let mut ext = Vec::new();
    b.crypto
        .extents()
        .seal(
            ExtentKind::Data,
            &id,
            &EncodingDesc {
                codec: lunix_format::Codec::Raw,
                level: Level(0),
                ulen: b.spec.chunk_size,
                dict_id: None,
            },
            &data,
            &mut ext,
        )
        .expect("seal");
    let mut w = store.open_segment().expect("open");
    w.append_extent(&id, None, &ext).expect("append");
    let seg = w.id();
    w.seal(None).expect("seal");
    seg
}

fn both_refused(b: &Built, before: &[String], orphan: ObjId) {
    for opts in [gc(b), orphans(b)] {
        let r = b.fsck(&opts);
        assert!(refused_by_the_rule(&r), "{}", r.render_text());
        assert!(r
            .repairs
            .iter()
            .all(|a| a.action != "gc" && a.action != "delete_orphans"));
        assert!(!r.has(code::GC_REPAIRED), "{}", r.render_text());
        assert_eq!(segments(b), before, "nothing deleted");
        assert!(b.path(&b.seg_rel(orphan)).exists(), "the orphan stays");
    }
}

#[test]
fn nothing_evicted_both_are_refused_and_nothing_is_deleted() {
    let b = build(&spec());
    set_cache(&b);
    let orphan = orphan_segment(&b);
    let before = segments(&b);
    assert!(before.contains(&format!("{}.seg", orphan)), "{before:?}");
    both_refused(&b, &before, orphan);
}

#[test]
fn an_evicted_segment_with_no_sidecar_and_no_inventory_record_is_refused() {
    let b = build(&spec());
    set_cache(&b);
    let seg = *b.known.segments.last().expect("a segment of the tip");
    let (copy, _) = copy_segment(&b, seg);
    evict(&b, copy, false, false);
    assert!(!b.path(&b.seg_rel(copy)).exists(), "evicted");
    let orphan = orphan_segment(&b);
    let before = segments(&b);
    both_refused(&b, &before, orphan);
}

#[test]
fn an_orphan_beside_an_evicted_segment_is_not_deleted() {
    let b = build(&spec());
    set_cache(&b);
    let seg = *b.known.segments.last().expect("a segment of the tip");
    let (copy, _) = copy_segment(&b, seg);
    evict(&b, copy, true, true);
    let orphan = orphan_segment(&b);
    let before = segments(&b);
    both_refused(&b, &before, orphan);
}

/// The role is read from `volume.json`: when that is damaged the role is
/// unknown, and the `volume_json` error (or a volume that does not open) stops
/// both repairs all the same.
#[test]
fn a_damaged_volume_json_still_deletes_nothing() {
    for how in ["garbage", "missing"] {
        let b = build(&spec());
        set_cache(&b);
        let orphan = orphan_segment(&b);
        let before = segments(&b);
        if how == "garbage" {
            b.write("volume.json", b"{ not json");
        } else {
            std::fs::remove_file(b.path("volume.json")).expect("remove");
        }
        for opts in [gc(&b), orphans(&b)] {
            let r = b.fsck(&opts);
            assert_eq!(r.exit_code(), 2, "{how}: {}", r.render_text());
            assert!(
                r.repairs
                    .iter()
                    .all(|a| a.action != "gc" && a.action != "delete_orphans"),
                "{how}: {}",
                r.render_text()
            );
            assert_eq!(segments(&b), before, "{how}: nothing deleted");
            assert!(b.path(&b.seg_rel(orphan)).exists(), "{how}");
        }
    }
}

#[test]
fn store_role_both_still_run() {
    let b = build(&spec());
    let orphan = orphan_segment(&b);
    let r = b.fsck(&gc(&b));
    assert!(r.has(code::GC_REPAIRED), "{}", r.render_text());
    assert!(!refused_by_the_rule(&r), "{}", r.render_text());
    let r = b.fsck(&orphans(&b));
    assert!(!refused_by_the_rule(&r), "{}", r.render_text());
    assert!(
        r.repairs.iter().any(|a| a.action == "delete_orphans"),
        "{}",
        r.render_text()
    );
    assert!(
        !b.path(&b.seg_rel(orphan)).exists(),
        "the orphan is deleted"
    );
}
