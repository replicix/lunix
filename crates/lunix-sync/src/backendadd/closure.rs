//! The closure checks of the barrier: what the add publishes is what its
//! mark and its upload covered (M17 c4 review F1-F2, F7).
//!
//! The upload set and the published window come from different code (the
//! collector's mark and the window floor of `copy::local_window`), so the
//! barrier proves, under the hold and before the commits go up, that they
//! agree. Each check refuses typed ([`ClosureGap`], retryable: the barrier is
//! released and the copy goes on); none repairs.

use std::collections::BTreeSet;

use lunix_format::CommitSeq;

use super::copy::LiveSet;
use super::error::{AddError, ClosureGap};
use crate::publish::ObjRef;

/// The mark settled everything: no pending orphan copy, no entry without an
/// extent. A durable orphan copy (a durable FULL names it) does not hold the
/// add back.
///
/// # Errors
/// [`ClosureGap::Unsettled`].
pub(super) fn settled(live: &LiveSet) -> Result<(), AddError> {
    let u = live.unsettled;
    if u.is_clear() {
        return Ok(());
    }
    Err(ClosureGap::Unsettled {
        pending_orphans: u.pending_orphans,
        unresolved: u.unresolved,
    }
    .into())
}

/// The final mark covers the window the barrier publishes: it is at `tip`,
/// every FULL of `[floor ..= tip]` is one of its roots (or a pinned one), every
/// durable orphan copy is in the upload set, and the first object of the final upload set that is not on the bucket
/// (`missing`) is none.
///
/// # Errors
/// [`ClosureGap::MarkAtOtherTip`], [`ClosureGap::WindowRootNotMarked`],
/// [`ClosureGap::OrphanNotInSet`], [`ClosureGap::NotUploaded`].
pub(super) fn closed(
    live: &LiveSet,
    window_fulls: &BTreeSet<CommitSeq>,
    tip: CommitSeq,
    missing: Option<ObjRef>,
) -> Result<(), AddError> {
    if live.tip != tip {
        return Err(ClosureGap::MarkAtOtherTip {
            mark: live.tip.0,
            tip: tip.0,
        }
        .into());
    }
    if let Some(seq) = window_fulls.iter().find(|s| !live.roots.contains(s)) {
        return Err(ClosureGap::WindowRootNotMarked { seq: seq.0 }.into());
    }
    if let Some(seg) = live
        .durable_orphans
        .iter()
        .find(|s| !live.segments.contains_key(s))
    {
        return Err(ClosureGap::OrphanNotInSet {
            key: ObjRef::Segment(*seg).key().map_err(AddError::Local)?,
        }
        .into());
    }
    if let Some(obj) = missing {
        return Err(ClosureGap::NotUploaded {
            key: obj.key().map_err(AddError::Local)?,
        }
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use lunix_format::ObjId;

    use super::*;

    fn live() -> LiveSet {
        let mut l = LiveSet {
            tip: CommitSeq(5),
            ..LiveSet::default()
        };
        l.roots.extend([CommitSeq(3), CommitSeq(5)]);
        l
    }

    fn fulls(seqs: &[u64]) -> BTreeSet<CommitSeq> {
        seqs.iter().map(|&s| CommitSeq(s)).collect()
    }

    fn gap(r: Result<(), AddError>) -> ClosureGap {
        match r {
            Err(AddError::NotClosed(g)) => g,
            other => panic!("not a closure refusal: {other:?}"),
        }
    }

    #[test]
    fn a_closed_window_passes_and_each_gap_is_named() {
        let l = live();
        assert!(closed(&l, &fulls(&[3, 5]), CommitSeq(5), None).is_ok());
        assert_eq!(
            gap(closed(&l, &fulls(&[3, 4, 5]), CommitSeq(5), None)),
            ClosureGap::WindowRootNotMarked { seq: 4 }
        );
        assert_eq!(
            gap(closed(&l, &fulls(&[3, 5]), CommitSeq(6), None)),
            ClosureGap::MarkAtOtherTip { mark: 5, tip: 6 }
        );
        let seg = ObjId::from_raw(7).expect("id");
        assert!(matches!(
            gap(closed(
                &l,
                &fulls(&[3, 5]),
                CommitSeq(5),
                Some(ObjRef::Segment(seg))
            )),
            ClosureGap::NotUploaded { .. }
        ));
    }

    #[test]
    fn a_durable_orphan_must_be_in_the_upload_set() {
        let mut l = live();
        let seg = ObjId::from_raw(7).expect("id");
        l.durable_orphans.insert(seg);
        assert!(matches!(
            gap(closed(&l, &fulls(&[3, 5]), CommitSeq(5), None)),
            ClosureGap::OrphanNotInSet { .. }
        ));
        l.segments.insert(seg, 10);
        assert!(closed(&l, &fulls(&[3, 5]), CommitSeq(5), None).is_ok());
    }

    #[test]
    fn a_pending_orphan_or_an_unresolved_entry_is_not_settled() {
        let mut l = live();
        assert!(settled(&l).is_ok());
        l.unsettled.pending_orphans = 1;
        assert!(matches!(
            gap(settled(&l)),
            ClosureGap::Unsettled {
                pending_orphans: 1,
                unresolved: 0
            }
        ));
        l.unsettled.pending_orphans = 0;
        l.unsettled.unresolved = 3;
        assert!(matches!(
            gap(settled(&l)),
            ClosureGap::Unsettled { unresolved: 3, .. }
        ));
    }
}
