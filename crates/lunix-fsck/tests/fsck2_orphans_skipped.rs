//! Orphans are judged from the whole map. While a cache-role walk skipped a
//! subtree, a container that nothing walked references may be referenced
//! below it, so no `orphan` / `crash_leftover` is said and the not-covered
//! list says so. An unreadable pack that is on the disk is never "absent".

mod common;

use common::*;
use lunix_format::{CryptoMode, ObjId};
use lunix_fsck::{code, Options, Report, Severity};

fn volume(retain_last: u32, cache: bool) -> Built {
    let mut spec = Spec::new(CryptoMode::Encrypted, 16 * 1024);
    spec.retain_last = retain_last;
    let b = build(&spec);
    assert!(b.known.packs.len() >= 3, "a pack per commit");
    if cache {
        let mut v: serde_json::Value =
            serde_json::from_slice(&b.read("volume.json")).expect("json");
        v["tier"] = "cache".into();
        b.write(
            "volume.json",
            &serde_json::to_vec_pretty(&v).expect("encode"),
        );
    }
    b
}

fn above_high_water(b: &Built) -> ObjId {
    let top = b
        .known
        .segments
        .iter()
        .chain(&b.known.packs)
        .chain(&b.known.runs)
        .map(|i| i.raw())
        .max()
        .expect("ids");
    ObjId::from_raw(top + 1000).expect("id")
}

/// A segment and a map pack that no retained commit names and that lie above
/// every id a retained commit names (copies of real files under new ids).
fn add_candidates(b: &Built) -> (String, String) {
    let id = above_high_water(b);
    let seg = b.seg_rel(id);
    b.write(&seg, &b.read(&b.seg_rel(b.known.segments[0])));
    let id2 = ObjId::from_raw(id.raw() + 1).expect("id");
    let pack = b.pack_rel(id2);
    b.write(&pack, &b.read(&b.pack_rel(b.known.packs[0])));
    (seg, pack)
}

fn remove_pack(b: &Built, index: usize) {
    std::fs::remove_file(b.path(&b.pack_rel(b.known.packs[index]))).expect("remove the pack");
}

fn orphans(r: &Report) -> Vec<String> {
    r.findings
        .iter()
        .filter(|f| f.code == code::ORPHAN || f.code == code::CRASH_LEFTOVER)
        .map(|f| f.object.clone())
        .collect()
}

fn errors(r: &Report) -> Vec<String> {
    r.findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .map(|f| format!("{}: {}", f.code, f.object))
        .collect()
}

fn delete_opts(b: &Built) -> Options {
    Options {
        repair: true,
        delete_orphans: true,
        ..b.opts()
    }
}

#[test]
fn control_a_fully_walked_volume_reports_the_unnamed_containers() {
    let b = volume(2, true);
    let (seg, pack) = add_candidates(&b);
    let r = b.fsck(&b.deep());
    let o = orphans(&r);
    assert!(o.contains(&seg) && o.contains(&pack), "{o:?}");
    assert!(!r
        .uncovered
        .iter()
        .any(|u| u.contains("orphans are not judged")));
}

#[test]
fn cache_role_no_orphan_is_judged_while_the_tip_walk_skipped_a_subtree() {
    let b = volume(2, true);
    add_candidates(&b);
    remove_pack(&b, b.known.packs.len() - 1);
    let r = b.fsck(&b.deep());
    assert!(r.has(code::MAP_PACK_REMOTE), "{}", r.render_text());
    assert!(orphans(&r).is_empty(), "{}", r.render_text());
    assert!(
        r.uncovered
            .iter()
            .any(|u| u.contains("orphans are not judged: ") && u.contains("map subtrees")),
        "{:?}",
        r.uncovered
    );
}

#[test]
fn cache_role_no_orphan_is_judged_while_only_an_older_root_was_skipped() {
    let b = volume(3, true);
    add_candidates(&b);
    remove_pack(&b, 0);
    let r = b.fsck(&b.deep());
    assert!(r.has(code::MAP_PACK_REMOTE), "{}", r.render_text());
    assert!(r.ratios.is_some(), "the tip was walked whole");
    assert!(orphans(&r).is_empty(), "{}", r.render_text());
    assert!(r
        .uncovered
        .iter()
        .any(|u| u.contains("orphans are not judged")));
}

#[test]
fn cache_role_delete_orphans_refuses_and_says_why() {
    // c13: refused on every cache volume, before the walk is looked at.
    let b = volume(3, true);
    let (seg, pack) = add_candidates(&b);
    remove_pack(&b, 0);
    let r = b.fsck(&delete_opts(&b));
    assert!(
        r.with_code(code::REPAIR_REFUSED)
            .any(|f| f.message.contains("cache role (tier = cache)")),
        "{}",
        r.render_text()
    );
    assert!(b.path(&seg).exists() && b.path(&pack).exists());
}

#[test]
fn cache_role_an_unreadable_pack_that_is_on_the_disk_is_not_absent() {
    for how in ["empty", "unreadable"] {
        let b = volume(2, true);
        let id = b.known.packs[b.known.packs.len() - 1];
        let rel = b.pack_rel(id);
        if how == "empty" {
            b.truncate(&rel, 0);
        } else {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(b.path(&rel), std::fs::Permissions::from_mode(0o000))
                .expect("chmod");
            assert!(
                std::fs::File::open(b.path(&rel)).is_err(),
                "this test needs a non-root user"
            );
        }
        let r = b.fsck(&b.deep());
        let obj = format!("map/{:016x}", id.raw());
        assert_eq!(r.exit_code(), 2, "{how}: {}", r.render_text());
        assert!(
            r.with_code(code::MAP_NODE_MISSING).any(|f| f.object == obj),
            "{how}: {}",
            r.render_text()
        );
        assert!(!r.has(code::MAP_PACK_REMOTE), "{how}: {}", r.render_text());
        assert!(!errors(&r).is_empty());
    }
}
