//! The M14 zombie case seen from `fsck --bucket`: a late DELETE of the old
//! owner lands after a takeover. The new owner's chain is intact, nothing it
//! names is gone, and the only thing a check reports without the old owner's
//! condemned list is its leftovers (`bucket_orphan`, a warning); with the list
//! the bucket is clean.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use bucketfix::BucketFix;
use common::*;
use lunix_format::{CryptoMode, ObjId};
use lunix_fsck::code;

#[test]
fn bucket_zombie_late_delete_is_clean_except_condemned_ids() {
    let f = BucketFix::dead(&Spec::new(CryptoMode::Encrypted, 16 * 1024));
    // What the first owner condemned: dead objects of epoch 0 that no
    // retained root names.
    let ids: Vec<ObjId> = (0..4)
        .map(|i| ObjId::new(0, 70_000 + i).expect("id"))
        .collect();
    for id in &ids {
        f.put(&f.seg(*id), vec![0u8; 64]);
    }
    // The takeover: the new owner's EPOCH commit and lease.
    f.append_epoch(2);
    f.put_lease(2, u64::MAX / 2, false);
    // The zombie's late DELETE of two of them lands now.
    f.delete(&f.seg(ids[0]));
    f.delete(&f.seg(ids[1]));
    // Without the list: only the two that were not deleted are reported, as
    // warnings, and nothing else is wrong.
    let r = f.check(&f.opts());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    assert_eq!(
        r.counts.get(code::BUCKET_ORPHAN),
        Some(&2),
        "{}",
        r.render_text()
    );
    for finding in &r.findings {
        assert!(
            finding.code == code::BUCKET_ORPHAN || finding.code == code::NO_FLOOR,
            "{finding:?}"
        );
    }
    // With it: clean.
    let mut o = f.opts();
    o.condemned.extend(ids.iter().copied());
    let r = f.check(&o);
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    assert!(r.worst().is_none());
    assert_eq!(r.tip, Some(f.built.known.tip + 1));
}
