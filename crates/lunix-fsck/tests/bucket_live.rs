//! A live volume: the owner's GC races the check. A 404 for an object a
//! retained root names is read again at the new tip and, if it persists while
//! the lease is live, is the warning `bucket_live_race`, never an error.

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
fn bucket_live_missing_object_is_a_warning_not_an_error() {
    let f = BucketFix::new(&spec());
    let id = *f.built.known.segments.first().expect("segment");
    f.delete(&f.seg(id));
    let r = f.check(&f.opts());
    assert!(r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert!(!r.has(code::BUCKET_MISSING_OBJECT), "{}", r.render_text());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    assert!(
        lists_of_segments(&f) > 1,
        "the pass was read again before it gave up"
    );
    // The same loss with the lease released is the error.
    f.put_lease(1, 1, true);
    let r = f.check(&f.opts());
    assert!(r.has(code::BUCKET_MISSING_OBJECT) && !r.has(code::BUCKET_LIVE_RACE));
    assert_eq!(r.exit_code(), 2);
    // And with a lease past its deadline.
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
fn bucket_live_lease_commit_missing_is_a_warning_too() {
    let f = BucketFix::new(&spec());
    let tip = f.built.known.tip;
    f.delete(&f.commit(tip - 1));
    let r = f.check(&f.opts());
    assert!(r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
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
