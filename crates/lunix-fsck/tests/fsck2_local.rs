//! The two p1 review items (M14 review, items 7 and 8) on a local volume and
//! on a bucket image: `pins.max_epoch` against the chain's epoch, and
//! `chain_floor` against the older of the last `retain_last` FULLs.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use bucketfix::BucketFix;
use common::*;
use lunix_format::local::LocalPinsFile;
use lunix_format::CryptoMode;
use lunix_fsck::code;

fn spec() -> Spec {
    Spec::new(CryptoMode::Integrity, 16 * 1024)
}

fn set_max_epoch(b: &Built, epoch: u64) {
    let mut f = LocalPinsFile::decode(&b.read("state/pins")).expect("pins");
    f.pins.max_epoch = epoch;
    let mut out = Vec::new();
    f.encode(&mut out).expect("encode");
    b.write("state/pins", &out);
}

fn set_retain_last(b: &Built, n: u32) {
    let mut v: serde_json::Value = serde_json::from_slice(&b.read("volume.json")).expect("json");
    v["retain_last"] = n.into();
    b.write(
        "volume.json",
        &serde_json::to_vec_pretty(&v).expect("encode"),
    );
}

#[test]
fn pins_max_epoch_finding() {
    // Local: a pin above the chain's epoch (0) is an error, equal is fine.
    let b = build(&spec());
    assert_eq!(b.fsck(&b.opts()).exit_code(), 0, "control");
    set_max_epoch(&b, 0);
    assert!(!b.fsck(&b.opts()).has(code::EPOCH_BELOW_PIN));
    set_max_epoch(&b, 5);
    let r = b.fsck(&b.opts());
    assert!(r.has(code::EPOCH_BELOW_PIN), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
    // Bucket: the same pin of a local copy.
    let f = BucketFix::dead(&spec());
    let mut o = f.opts();
    o.max_epoch = 0;
    assert!(!f.check(&o).has(code::EPOCH_BELOW_PIN));
    o.max_epoch = 5;
    let r = f.check(&o);
    assert!(r.has(code::EPOCH_BELOW_PIN), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn chain_floor_below_expected_error() {
    // Written with retain_last 2: chain_floor is the older of the last two
    // FULLs. Judged against retain_last 1 the expected floor is the tip's
    // own, so the stored one is below it: an error. Against 3 it is above:
    // a warning.
    let b = build(&spec());
    assert_eq!(b.fsck(&b.opts()).exit_code(), 0, "control");
    set_retain_last(&b, 1);
    let r = b.fsck(&b.opts());
    assert!(r.has(code::CHAIN_FLOOR_LOW), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
    set_retain_last(&b, 3);
    let r = b.fsck(&b.opts());
    assert!(
        r.has(code::CHAIN_FLOOR) && !r.has(code::CHAIN_FLOOR_LOW),
        "{}",
        r.render_text()
    );
    assert_eq!(r.exit_code(), 1);

    let f = BucketFix::dead(&spec());
    let mut o = f.opts();
    assert_eq!(f.check(&o).exit_code(), 0, "control");
    o.retain_last = 1;
    let r = f.check(&o);
    assert!(r.has(code::CHAIN_FLOOR_LOW), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
    o.retain_last = 3;
    let r = f.check(&o);
    assert!(
        r.has(code::CHAIN_FLOOR) && !r.has(code::CHAIN_FLOOR_LOW),
        "{}",
        r.render_text()
    );
    assert_eq!(r.exit_code(), 1);
}

#[test]
fn an_unreadable_pins_file_leaves_the_epoch_pin_uncompared_and_says_so() {
    let b = build(&spec());
    let control = b.fsck(&b.opts());
    assert!(!control
        .uncovered
        .iter()
        .any(|u| u.contains("epoch_below_pin")));
    // A directory where the file belongs: a read error that is not NotFound.
    std::fs::remove_file(b.path("state/pins")).expect("remove pins");
    std::fs::create_dir(b.path("state/pins")).expect("pins as a directory");
    let r = b.fsck(&b.opts());
    assert!(r.has(code::IO), "{}", r.render_text());
    assert!(
        r.uncovered.iter().any(|u| u.contains("epoch_below_pin")),
        "{:?}",
        r.uncovered
    );
}
