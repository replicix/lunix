//! A live volume: the owner's GC races the check. A 404 for an object a
//! retained root names is read again at the new tip. It is the warning
//! `bucket_live_race` only when the tip advanced and the new tip no longer
//! names the object (unit tests of `settle`); an object the tip names, a
//! commit at or above `chain_floor` included, is an error whoever holds the
//! lease.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use bucketfix::BucketFix;
use common::*;
use lunix_format::{CryptoMode, ObjId};
use lunix_fsck::code;
use lunix_s3fault::{Calls, Fault, OpKind, Select};

fn spec() -> Spec {
    Spec::new(CryptoMode::Encrypted, 16 * 1024)
}

fn lists_of_segments(f: &BucketFix) -> usize {
    f.bucket
        .ops()
        .iter()
        .filter(|o| &*o.handle == "fsck" && o.kind == OpKind::List && o.key.ends_with("segments"))
        .count()
}

fn hex(id: ObjId) -> String {
    format!("{:016x}", id.raw())
}

#[test]
fn bucket_live_lease_does_not_excuse_an_object_the_unchanged_tip_names() {
    // No GC deletes what the tip names, whoever holds the lease: the loss is
    // the error, and the pass is not repeated against a tip that stood still.
    let f = BucketFix::new(&spec());
    let id = *f.built.known.segments.first().expect("segment");
    f.delete(&f.seg(id));
    let r = f.check(&f.opts());
    assert!(r.has(code::BUCKET_MISSING_OBJECT), "{}", r.render_text());
    assert!(!r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    assert_eq!(
        lists_of_segments(&f),
        2,
        "read once, then once more to see that the tip stood still"
    );
    // With the lease released, or past its deadline, nothing changes.
    f.put_lease(1, 1, true);
    let r = f.check(&f.opts());
    assert!(r.has(code::BUCKET_MISSING_OBJECT) && !r.has(code::BUCKET_LIVE_RACE));
    assert_eq!(r.exit_code(), 2);
    f.put_lease(1, 1, false);
    let r = f.check(&f.opts());
    assert!(r.has(code::BUCKET_MISSING_OBJECT), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn bucket_live_race_clears_when_the_read_is_repeated() {
    // The owner's GC deletes a segment of the old window while the check
    // reads (one 404), and the next read at the new tip finds nothing wrong.
    let f = BucketFix::new(&spec());
    let id = *f.built.known.segments.first().expect("segment");
    let r = f.check_with(&f.opts(), |h| {
        h.script(
            Select::AnyGet,
            &format!("segments/{}", hex(id)),
            Calls::First(1),
            Fault::Status(404),
        );
    });
    assert!(r.worst().is_none(), "{}", r.render_text());
    assert!(lists_of_segments(&f) >= 2, "the pass was repeated");
}

#[test]
fn bucket_live_lease_does_not_excuse_a_commit_at_or_above_chain_floor() {
    let f = BucketFix::new(&spec());
    let tip = f.built.known.tip;
    f.delete(&f.commit(tip - 1));
    let r = f.check(&f.opts());
    assert!(r.has(code::COMMIT_MISSING), "{}", r.render_text());
    assert!(!r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

#[test]
fn bucket_live_lease_replayed_over_a_broken_chain_is_not_live() {
    // The chain does not load, so no epoch is known to judge the lease
    // against: it is judged against max_epoch, and never taken as live.
    let f = BucketFix::new(&spec());
    f.delete(&f.commit(f.built.known.tip - 1));
    let r = f.check(&f.opts());
    assert!(r.has(code::COMMIT_MISSING), "{}", r.render_text());
    assert!(!r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    assert!(r.uncovered.iter().any(|u| u.contains("no verified chain")));
    // The local copy has seen epoch 2: the lease of epoch 1 is a replay.
    let mut o = f.opts();
    o.max_epoch = 2;
    let r = f.check(&o);
    assert!(r.has(code::LEASE_STALE), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn bucket_live_lease_does_not_hide_a_damaged_object() {
    // Only absence is excused: a footer that does not authenticate is an
    // error whoever holds the lease.
    let f = BucketFix::new(&spec());
    let id = *f.built.known.segments.first().expect("segment");
    let obj = f.get(&f.seg(id));
    let tail = &obj[obj.len() - 64..];
    let footer_off = u64::from_le_bytes(tail[0..8].try_into().expect("8"));
    f.flip(&f.seg(id), usize::try_from(footer_off).expect("off") + 20);
    let r = f.check(&f.opts());
    assert!(r.has(code::FOOTER_AUTH), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
}

fn range_gets_of(f: &BucketFix, id: ObjId) -> usize {
    f.bucket
        .ops()
        .iter()
        .filter(|o| &*o.handle == "fsck" && o.kind == OpKind::GetRange && o.key.ends_with(&hex(id)))
        .count()
}

#[test]
fn bucket_live_retry_opens_extents_only_for_what_was_held_apart() {
    let f = BucketFix::new(&spec());
    let (x, y) = (f.built.known.segments[0], f.built.known.segments[1]);
    let before = range_gets_of(&f, y);
    assert_eq!(f.check(&f.opts()).exit_code(), 0, "shallow control");
    let shallow = range_gets_of(&f, y) - before;
    let shallow_x = range_gets_of(&f, x);
    let before = range_gets_of(&f, y);
    assert_eq!(f.check(&f.deep()).exit_code(), 0, "deep control");
    let deep = range_gets_of(&f, y) - before;
    assert!(deep > shallow, "--deep reads extents of segment y");
    // The first extent read of x answers 404: x is held apart, the pass is
    // read again at the tip and only x is opened again.
    let before = range_gets_of(&f, y);
    let r = f.check_with(&f.deep(), |h| {
        h.script(
            Select::AnyGet,
            &format!("segments/{}", hex(x)),
            Calls::Nth(shallow_x + 1),
            Fault::Status(404),
        );
    });
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    assert_eq!(
        range_gets_of(&f, y) - before,
        deep + shallow,
        "y: one deep pass and one shallow retry"
    );
}

/// The key of the commit above the tip, which every pass probes by HEAD.
fn probe_of(f: &BucketFix) -> String {
    f.commit(f.built.known.tip + 1)
}

#[test]
fn bucket_live_a_new_tip_between_rounds_clears_a_transient_404() {
    // Round 1 (tip T) loses a segment to one 404; the fixture commits T+1
    // while round 2 is about to read the tip; round 2 reads the segment.
    let f = BucketFix::new(&spec());
    let id = *f.built.known.segments.first().expect("segment");
    let r = f.check_between_rounds(
        &f.opts(),
        &probe_of(&f),
        |h| {
            h.script(
                Select::AnyGet,
                &format!("segments/{}", hex(id)),
                Calls::First(1),
                Fault::Status(404),
            );
        },
        |f| {
            f.append_epoch(1);
        },
    );
    assert_eq!(r.tip, Some(f.built.known.tip + 1), "round 2 read at T+1");
    assert!(!r.has(code::BUCKET_MISSING_OBJECT), "{}", r.render_text());
    assert!(lists_of_segments(&f) >= 2, "the pass was repeated");
}

#[test]
fn bucket_live_a_regressed_tip_does_not_make_the_loss_disappear() {
    // Round 1 loses a segment (404); before round 2 the tip commit is gone
    // (the tip regresses to T-1) and no longer names the segment. Nothing
    // read it again and the tip did not advance: the loss of round 1 is
    // reported as what it was, never dropped as clean.
    let f = BucketFix::new(&spec());
    let tip = f.built.known.tip;
    // A segment only the tip commit names: at T-1 it is not named at all.
    let id = *f.built.known.segments.last().expect("segment");
    let r = f.check_between_rounds(
        &f.opts(),
        &probe_of(&f),
        |h| {
            h.script(
                Select::AnyGet,
                &format!("segments/{}", hex(id)),
                Calls::First(1),
                Fault::Status(404),
            );
        },
        |f| f.delete(&f.commit(tip)),
    );
    assert_eq!(r.tip, Some(tip - 1), "round 2 read at the regressed tip");
    let seg = f.seg(id);
    assert!(
        r.findings
            .iter()
            .any(|x| x.code == code::BUCKET_MISSING_OBJECT && x.object == seg),
        "{}",
        r.render_text()
    );
    assert!(!r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

#[test]
fn bucket_live_a_cut_below_chain_floor_leaves_the_older_roots_unjudged() {
    // retain_last 3: GC keeps the FULLs of commits 2 and 3 below chain_floor.
    // Round 1 loses the map pack only commit 2's root names; before round 2
    // commit 3 stops authenticating and the tip advances. Round 2 cannot walk
    // root 2 any more: what only it names is unknown, so the loss of round 1
    // is the error, never the owner's GC, and nothing is judged an orphan.
    let mut s = spec();
    s.retain_last = 3;
    s.commits = 6;
    let f = BucketFix::new(&s);
    let tip = f.built.known.tip;
    // One pack per commit: the second is commit 2's.
    assert_eq!(f.built.known.packs.len(), 6, "one map pack per commit");
    let obj = f.pack(f.built.known.packs[1]);
    let mut o = f.opts();
    o.retain_last = 3;
    let r = f.check_between_rounds(
        &o,
        &probe_of(&f),
        |h| {
            h.script(Select::AnyGet, &obj, Calls::First(1), Fault::Status(404));
        },
        |f| {
            let name = f.commit(tip - 3);
            let len = f.get(&name).len();
            f.flip(&name, len / 2);
            f.append_epoch(1);
        },
    );
    assert_eq!(r.tip, Some(tip + 1), "round 2 read at the new tip");
    assert!(r.has(code::COMMIT_AUTH), "{}", r.render_text());
    assert!(!r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert!(
        r.findings
            .iter()
            .any(|x| x.code == code::BUCKET_MISSING_OBJECT && x.object == obj),
        "{}",
        r.render_text()
    );
    assert!(
        r.uncovered
            .iter()
            .any(|u| u.contains("map walk did not complete")),
        "{:?}",
        r.uncovered
    );
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

#[test]
fn bucket_live_a_cut_at_gc_floor_leaves_its_root_unjudged() {
    // retain_last 3: GC keeps the FULLs of commits 2 and 3 below chain_floor,
    // so commit 2 is the last retained root (gc_floor). Round 1 loses the map
    // pack only commit 2's root names; before round 2 commit 2 itself stops
    // authenticating. The walk fails exactly at gc_floor: its root is not
    // walked, so the walk is incomplete and nothing is judged an orphan.
    let mut s = spec();
    s.retain_last = 3;
    s.commits = 6;
    let f = BucketFix::new(&s);
    let tip = f.built.known.tip;
    // One pack per commit: the second is commit 2's.
    assert_eq!(f.built.known.packs.len(), 6, "one map pack per commit");
    let obj = f.pack(f.built.known.packs[1]);
    let mut o = f.opts();
    o.retain_last = 3;
    let r = f.check_between_rounds(
        &o,
        &probe_of(&f),
        |h| {
            h.script(Select::AnyGet, &obj, Calls::First(1), Fault::Status(404));
        },
        |f| {
            let name = f.commit(tip - 4);
            let len = f.get(&name).len();
            f.flip(&name, len / 2);
            f.append_epoch(1);
        },
    );
    assert_eq!(r.tip, Some(tip + 1), "round 2 read at the new tip");
    assert!(r.has(code::COMMIT_AUTH), "{}", r.render_text());
    assert!(!r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert!(
        r.findings
            .iter()
            .any(|x| x.code == code::BUCKET_MISSING_OBJECT && x.object == obj),
        "{}",
        r.render_text()
    );
    assert!(
        r.uncovered
            .iter()
            .any(|u| u.contains("map walk did not complete")),
        "{:?}",
        r.uncovered
    );
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}
