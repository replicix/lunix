//! A cache-role volume holds no map pack by design (import fetches none, the
//! cache tier faults them in from the bucket): a node whose pack is not on
//! the disk is the warning `map_pack_remote`, the subtree below it is not
//! walked and nothing claims it. A store-role volume, or a pack that is on
//! the disk and damaged, is still `map_node_missing`.
//!
//! The default fixture has three commits and one map pack each. The tip's
//! root is in the newest pack; the tip reaches the middle pack through one
//! leaf; the oldest pack is only reached by an older retained root (a third
//! retained commit needs `retain_last = 3`).

mod common;

use common::*;
use lunix_format::segment::TRAILER_LEN;
use lunix_format::CryptoMode;
use lunix_fsck::{code, Options, Report, Severity};

fn set_json(b: &Built, key: &str, value: serde_json::Value) {
    let mut v: serde_json::Value = serde_json::from_slice(&b.read("volume.json")).expect("json");
    v[key] = value;
    b.write(
        "volume.json",
        &serde_json::to_vec_pretty(&v).expect("encode"),
    );
}

fn volume(spec: &Spec, cache: bool) -> Built {
    let b = build(spec);
    assert!(b.known.packs.len() >= 3, "a pack per commit");
    if cache {
        set_json(&b, "tier", "cache".into());
    }
    b
}

fn spec(retain_last: u32) -> Spec {
    let mut s = Spec::new(CryptoMode::Encrypted, 16 * 1024);
    s.retain_last = retain_last;
    s
}

fn remove_pack(b: &Built, index: usize) -> String {
    let id = b.known.packs[index];
    std::fs::remove_file(b.path(&b.pack_rel(id))).expect("remove the pack");
    format!("map/{:016x}", id.raw())
}

fn errors(r: &Report) -> Vec<String> {
    r.findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .map(|f| format!("{}: {}", f.code, f.object))
        .collect()
}

fn skipped_line(r: &Report) -> &str {
    r.uncovered
        .iter()
        .find(|u| u.contains("map subtrees"))
        .expect("the not-covered list names the skipped subtrees")
}

#[test]
fn cache_role_a_tip_map_pack_that_is_not_on_disk_is_a_warning() {
    let b = volume(&spec(2), true);
    let control = b.fsck(&b.deep());
    assert_eq!(control.exit_code(), 0, "{}", control.render_text());
    assert!(!control.has(code::MAP_PACK_REMOTE));
    // The pack of the tip's root.
    let obj = remove_pack(&b, b.known.packs.len() - 1);
    let r = b.fsck(&b.deep());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    assert!(errors(&r).is_empty(), "{:?}", errors(&r));
    assert!(!r.has(code::MAP_NODE_MISSING));
    let f: Vec<_> = r.with_code(code::MAP_PACK_REMOTE).collect();
    assert_eq!(f.len(), 1, "{}", r.render_text());
    assert_eq!(f[0].object, obj);
    assert!(f[0].message.contains("--bucket"), "{:?}", f[0]);
    // Nothing below the node was walked, so no figure claims it.
    assert!(r.ratios.is_none(), "{:?}", r.ratios);
    assert!(r.gc_dry_run.is_none());
    assert!(skipped_line(&r).contains("--bucket"));
}

#[test]
fn store_role_the_same_missing_pack_is_still_an_error() {
    let b = volume(&spec(2), false);
    let obj = remove_pack(&b, b.known.packs.len() - 1);
    let r = b.fsck(&b.deep());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    assert!(!r.has(code::MAP_PACK_REMOTE));
    let f: Vec<_> = r.with_code(code::MAP_NODE_MISSING).collect();
    assert!(!f.is_empty(), "{}", r.render_text());
    assert!(f.iter().any(|f| f.object == obj), "{f:?}");
}

#[test]
fn cache_role_a_pack_on_disk_that_fails_its_own_checks_is_still_an_error() {
    let b = volume(&spec(2), true);
    let id = b.known.packs[b.known.packs.len() - 1];
    let rel = b.pack_rel(id);
    let len = b.read(&rel).len();
    // The footer's trailer.
    b.flip(&rel, len - TRAILER_LEN);
    let r = b.fsck(&b.deep());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    let obj = format!("map/{:016x}", id.raw());
    assert!(
        r.with_code(code::MAP_NODE_MISSING).any(|f| f.object == obj),
        "{}",
        r.render_text()
    );
    assert!(!r.has(code::MAP_PACK_REMOTE), "{}", r.render_text());
}

#[test]
fn cache_role_a_real_problem_in_a_walked_subtree_is_still_reported() {
    let b = volume(&spec(2), true);
    // The middle pack is gone (the tip reaches one leaf in it; the older
    // retained root is in it whole); the tip's own pack is on the disk and
    // damaged.
    let gone = remove_pack(&b, 1);
    let id = b.known.packs[2];
    let rel = b.pack_rel(id);
    b.flip(&rel, 100);
    let r = b.fsck(&b.deep());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    let obj = format!("map/{:016x}", id.raw());
    assert!(
        r.with_code(code::MAP_NODE_AUTH).any(|f| f.object == obj),
        "{}",
        r.render_text()
    );
    assert!(
        r.with_code(code::MAP_PACK_REMOTE).any(|f| f.object == gone),
        "{}",
        r.render_text()
    );
}

#[test]
fn cache_role_a_leaf_in_an_absent_pack_is_skipped_and_the_rest_is_judged() {
    let b = volume(&spec(2), true);
    // The tip's leaf for chunks 512..1024 is in the middle pack; the tip's
    // root and other leaves are in the newest. The older retained root is in
    // the middle pack whole: two subtrees, one pack.
    remove_pack(&b, 1);
    let r = b.fsck(&b.deep());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    assert!(errors(&r).is_empty(), "{:?}", errors(&r));
    assert_eq!(r.with_code(code::MAP_PACK_REMOTE).count(), 1);
    assert!(
        skipped_line(&r).contains("2 map subtrees in 1 map packs"),
        "{}",
        skipped_line(&r)
    );
    assert!(r.ratios.is_none());
}

#[test]
fn cache_role_index_entries_of_segments_below_skipped_subtrees_are_not_judged() {
    let b = volume(&spec(2), true);
    for i in 0..b.known.packs.len() {
        remove_pack(&b, i);
    }
    // A segment no walked entry names (nothing was walked): neither a sidecar
    // nor an inventory record, and the index still has entries that hint at it.
    let seg = b.known.segments[0];
    std::fs::remove_file(b.path(&b.seg_rel(seg))).expect("remove the segment");
    let r = b.fsck(&b.deep());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    assert!(errors(&r).is_empty(), "{:?}", errors(&r));
    assert!(!r.has(code::INDEX_EXTRA), "{}", r.render_text());
    assert!(!r.has(code::INDEX_STALE), "{}", r.render_text());
    assert!(!r.has(code::GC_LIVENESS) && !r.has(code::GC_UNCHECKED));
}

#[test]
fn cache_role_a_skip_below_an_older_root_only_blocks_the_gc_checks_and_repairs() {
    // retain_last 3: the oldest commit is a retained root; the tip does not
    // reach its pack, so the tip walk completes and the ratios are known.
    let b = volume(&spec(3), true);
    let obj = remove_pack(&b, 0);
    let r = b.fsck(&b.deep());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    assert!(errors(&r).is_empty(), "{:?}", errors(&r));
    assert!(
        r.with_code(code::MAP_PACK_REMOTE).any(|f| f.object == obj),
        "{}",
        r.render_text()
    );
    assert!(r.ratios.is_some(), "the tip was walked whole");
    // GC's mark reads the local packs only: neither its figures nor its
    // dry run are reported.
    assert!(r.gc_dry_run.is_none());
    assert!(!r.has(code::GC_LIVENESS) && !r.has(code::GC_UNCHECKED));
    for (opts, why) in [
        (
            Options {
                repair: true,
                delete_orphans: true,
                ..b.opts()
            },
            "cache role (tier = cache)",
        ),
        (
            Options {
                repair: true,
                gc: true,
                ..b.opts()
            },
            "cache role (tier = cache)",
        ),
    ] {
        let r = b.fsck(&opts);
        assert!(
            r.with_code(code::REPAIR_REFUSED)
                .any(|f| f.message.contains(why)),
            "{}",
            r.render_text()
        );
        assert!(r
            .repairs
            .iter()
            .all(|a| a.action != "delete_orphans" && a.action != "gc"));
    }
}
