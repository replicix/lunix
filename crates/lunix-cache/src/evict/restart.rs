//! What eviction does at start (M12, design section 8): the policy is memory
//! only, so it is rebuilt from what is on disk, after the reconcile that
//! undoes a kill between the inventory record and the unlink.
//!
//! Order: [`reconcile`] first (it changes the inventory), then the policies
//! are built from the disk ([`segment_policy`], [`slab_policy`]). Nothing new
//! is written for the policy, and no evidence is kept: every victim gets its
//! pins and its HEAD again.

use lunix_format::SegId;
use lunix_iface::store::{SegmentInfo, SegmentStore};
use lunix_iface::Result;

use crate::inventory::State;
use crate::slab::entry::Key;
use crate::tier::TieredSegments;

use super::S3Fifo;

/// What [`reconcile`] undid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Segments whose `Evicted` record was forgotten because their file is
    /// still local (a kill between the record and the unlink).
    pub forgotten: Vec<SegId>,
}

/// For each `Evicted` record whose segment is also in `list_local()`:
/// `Inventory::forget`. A record whose file is absent is never touched (that
/// is the state an eviction leaves). No backend: nothing to do.
///
/// # Errors
/// The local listing, or the host error of a forget (the earlier ones stay
/// done; the rest is tried again at the next start).
pub fn reconcile(tier: &TieredSegments) -> Result<Reconciled> {
    let mut out = Reconciled::default();
    let Some(inv) = tier.inventory() else {
        return Ok(out);
    };
    let local: std::collections::BTreeSet<SegId> =
        tier.list_local()?.into_iter().map(|s| s.seg).collect();
    for (seg, entry) in inv.entries() {
        let evicted = match entry.state {
            State::Evicted => true,
            State::Remote => false,
        };
        if evicted && local.contains(&seg) && inv.forget(seg)? {
            out.forgotten.push(seg);
        }
    }
    Ok(out)
}

/// The segment policy at start: every local segment, oldest id first, in the
/// main queue with frequency 0. Segments sealed later are picked up by the
/// per-pass diff.
///
/// # Errors
/// The local listing.
pub fn segment_policy(tier: &TieredSegments) -> Result<S3Fifo<SegId>> {
    Ok(segment_policy_of(&tier.list_local()?))
}

/// [`segment_policy`] over a listing the caller already has.
pub fn segment_policy_of(local: &[SegmentInfo]) -> S3Fifo<SegId> {
    let mut sorted: Vec<&SegmentInfo> = local.iter().collect();
    sorted.sort_by_key(|s| s.seg);
    let mut policy = S3Fifo::new();
    for s in sorted {
        policy.insert_main(s.seg, s.size_bytes);
    }
    policy
}

/// The slab-entry policy at start: every indexed entry, oldest first (file,
/// then offset), in the main queue with frequency 0. No small queue and no
/// ghost: every entry reads as demand. Empty without a slab.
pub fn slab_policy(tier: &TieredSegments) -> S3Fifo<Key> {
    let mut policy = S3Fifo::new();
    if let Some(slab) = tier.slab() {
        for (key, bytes) in slab.entries_by_age() {
            policy.insert_main(key, bytes);
        }
    }
    policy
}
