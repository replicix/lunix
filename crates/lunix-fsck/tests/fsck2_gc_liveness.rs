//! `gc_liveness` and `--repair --gc` on a cache-role volume that has evicted
//! segments (M17 c12). `lunix-gc`'s mark reads the disk's segment footers
//! only; fsck's recount must judge the same set of segments, so the stand-in
//! footer of an evicted segment (its sidecar) confirms no copy. An offline
//! `--repair --gc` of a cache volume is refused (c13: for every cache volume).

#[path = "common/cache.rs"]
mod cache;
mod common;

use std::collections::BTreeMap;

use cache::{evict, set_cache};
use common::*;
use lunix_format::{CryptoMode, ObjId};
use lunix_fsck::{code, Options, Report};

/// Four commits of 40 new chunks each, one extent per segment (the shape of
/// the GC hook's volumes).
fn spec() -> Spec {
    let mut s = Spec::new(CryptoMode::Integrity, 16 * 1024);
    s.chunks = 1024;
    s.blobs = 700;
    s.per_commit = 40;
    s.commits = 4;
    s.segment_target = 16 * 1024;
    s
}

fn gc_repair(b: &Built) -> Options {
    Options {
        repair: true,
        gc: true,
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

fn segments(b: &Built) -> Vec<String> {
    list(&b.dir, "segments")
}

/// What a compaction or a re-write leaves: the chunk of two map entries is
/// stored in segment `seg` (on the disk) and, as a copy, in segment `copy`;
/// the index's current copy is `copy`; one entry of the tip hints `seg`, the
/// other `copy` (so a retained map names `copy`).
struct Case {
    b: Built,
    seg: ObjId,
    copy: ObjId,
}

fn case(cache: bool) -> Case {
    let b = build(&spec());
    if cache {
        set_cache(&b);
    }
    let mut groups: BTreeMap<(ObjId, u32, u32), Vec<u64>> = BTreeMap::new();
    for (ci, e) in entries(&b, b.known.tip) {
        groups.entry((e.seg, e.off, e.clen)).or_default().push(ci);
    }
    let ((seg, off, clen), chunks) = groups
        .into_iter()
        .find(|(_, v)| v.len() >= 2)
        .expect("two chunks share one stored copy");
    let (copy, pairs) = copy_segment(&b, seg);
    let new = pairs
        .iter()
        .find(|(old, _)| old.off == off && old.clen == clen)
        .map(|(_, new)| *new)
        .expect("the extent was copied");
    let second = *chunks.last().expect("a second chunk");
    restamp(&b, vec![copy], |ci, d| {
        if ci == second && d.seg == seg && d.off == off && d.clen == clen {
            d.seg = new.seg;
            d.off = new.off;
        }
    });
    Case { b, seg, copy }
}

/// The copy's segment is evicted: sidecar and inventory record kept.
fn evicted(cache: bool) -> Case {
    let c = case(cache);
    evict(&c.b, c.copy, true, true);
    assert!(!c.b.path(&c.b.seg_rel(c.copy)).exists(), "evicted");
    assert!(c.b.path(&c.b.seg_rel(c.seg)).exists(), "the other copy");
    c
}

fn used_stand_in(r: &Report) -> bool {
    r.uncovered
        .iter()
        .any(|u| u.contains("evicted segments are checked against their sidecar footer only"))
}

#[test]
fn control_with_every_segment_on_the_disk_agrees() {
    for cache in [true, false] {
        let c = case(cache);
        let r = c.b.fsck(&c.b.deep());
        assert!(!r.has(code::GC_LIVENESS), "{}", r.render_text());
        assert!(!r.has(code::GC_UNCHECKED), "{}", r.render_text());
        assert!(r.exit_code() <= 1, "{}", r.render_text());
    }
}

/// The map entry hints segment `seg` on the disk, the index's current copy of
/// its chunk is in the evicted segment `copy` (named by another entry, so it
/// has a sidecar stand-in). The mark cannot confirm the copy (no footer on
/// the disk) and keeps the hinted extent; the recount must do the same.
#[test]
fn a_stand_in_footer_confirms_no_copy_in_the_recount() {
    let c = evicted(true);
    let r = c.b.fsck(&c.b.deep());
    assert!(used_stand_in(&r), "{:?}", r.uncovered);
    // The comparison really ran: its inputs were complete (an unfinished walk
    // would make the next assertions vacuous) and the note says it counted.
    assert!(r.ratios.is_some(), "the tip was walked whole");
    assert!(
        !r.uncovered
            .iter()
            .any(|u| u.contains("comparison did not run")),
        "{:?}",
        r.uncovered
    );
    assert!(!r.has(code::GC_LIVENESS), "{}", r.render_text());
    assert!(!r.has(code::GC_UNCHECKED), "{}", r.render_text());
    assert!(r.exit_code() <= 1, "{}", r.render_text());
}

/// A store-role volume has no stand-in: the same volume with the segment
/// file simply gone is a damaged volume and is reported as before.
#[test]
fn store_role_with_a_missing_segment_is_still_an_error() {
    let c = case(false);
    std::fs::remove_file(c.b.path(&c.b.seg_rel(c.copy))).expect("remove");
    let r = c.b.fsck(&c.b.deep());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    assert!(!used_stand_in(&r), "{:?}", r.uncovered);
}

/// An offline pass would judge the evicted copies gone: refused, and nothing
/// is deleted. Here a retained map names the evicted segment (its stand-in).
#[test]
fn repair_gc_is_refused_with_an_evicted_segment_a_map_names() {
    let c = evicted(true);
    let before = segments(&c.b);
    let r = c.b.fsck(&gc_repair(&c.b));
    assert!(
        refusals(&r).iter().any(|m| m.contains("cache role")),
        "{}",
        r.render_text()
    );
    assert!(!r.repairs.iter().any(|a| a.action == "gc"));
    assert_eq!(segments(&c.b), before, "nothing deleted");
}

/// The same when no retained map names the evicted segment: only its sidecar
/// and its inventory record are left, the index still points at it.
#[test]
fn repair_gc_is_refused_with_an_evicted_segment_no_map_names() {
    let b = build(&spec());
    set_cache(&b);
    let seg = *b.known.segments.last().expect("a segment of the tip");
    let (copy, _) = copy_segment(&b, seg);
    evict(&b, copy, true, true);
    let before = segments(&b);
    let r = b.fsck(&gc_repair(&b));
    assert!(
        refusals(&r).iter().any(|m| m.contains("cache role")),
        "{}",
        r.render_text()
    );
    assert!(!r.repairs.iter().any(|a| a.action == "gc"));
    assert_eq!(segments(&b), before, "nothing deleted");
}

/// The refusal does not depend on evictions (c13): a cache volume with all of
/// its segments on the disk is refused too, and a store-role volume is collected
/// as before.
#[test]
fn repair_gc_is_refused_for_the_cache_role_alone() {
    for cache in [true, false] {
        let b = build(&spec());
        if cache {
            set_cache(&b);
        }
        let seg = *b.known.segments.last().expect("a segment of the tip");
        let (copy, _) = copy_segment(&b, seg);
        let r = b.fsck(&gc_repair(&b));
        assert_eq!(
            refusals(&r).iter().any(|m| m.contains("cache role")),
            cache,
            "cache {cache}: {}",
            r.render_text()
        );
        assert!(b.path(&b.seg_rel(copy)).exists(), "the index's copy stays");
    }
}
