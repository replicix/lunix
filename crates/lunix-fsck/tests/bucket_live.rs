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
        .filter(|o| {
            &*o.handle == "fsck" && o.kind == OpKind::GetRange && o.key.ends_with(&hex(id))
        })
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
