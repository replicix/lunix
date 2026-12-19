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

/// No root of the mark hints a segment that cannot carry its dependency. Any
/// such root is refused, whatever names the live copy: nothing proves that a
/// restore to it finds one. Waiting does not lift it (a root ages out only
/// when FULLs are cut), so the copy checks it before it asks for the barrier.
///
/// # Errors
/// [`ClosureGap::OrphanCopy`].
pub(super) fn no_orphans(live: &LiveSet) -> Result<(), AddError> {
    let Some((hinted, copies)) = live.orphans.iter().next() else {
        return Ok(());
    };
    let copy = copies.iter().next().ok_or(AddError::Invariant {
        what: "an orphan hint without a live copy",
    })?;
    Err(ClosureGap::OrphanCopy {
        hinted: ObjRef::Segment(*hinted).key().map_err(AddError::Local)?,
        copy: ObjRef::Segment(*copy).key().map_err(AddError::Local)?,
    }
    .into())
}

/// The mark settled everything: [`no_orphans`], and no entry without an
/// extent.
///
/// # Errors
/// [`ClosureGap::OrphanCopy`], [`ClosureGap::Unresolved`].
pub(super) fn settled(live: &LiveSet) -> Result<(), AddError> {
    no_orphans(live)?;
    if live.unresolved > 0 {
        return Err(ClosureGap::Unresolved {
            entries: live.unresolved,
        }
        .into());
    }
    Ok(())
}

/// The final mark covers the window the barrier publishes: it is at `tip`,
/// every FULL of `[floor ..= tip]` is one of its roots (or a pinned one), and
/// the first object of the final upload set that is not on the bucket
/// (`missing`) is none.
///
/// # Errors
/// [`ClosureGap::MarkAtOtherTip`], [`ClosureGap::WindowRootNotMarked`],
/// [`ClosureGap::NotUploaded`].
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
    fn a_root_hinting_a_segment_that_cannot_carry_it_is_refused() {
        let mut l = live();
        assert!(settled(&l).is_ok());
        let (hinted, copy) = (
            ObjId::from_raw(7).expect("id"),
            ObjId::from_raw(9).expect("id"),
        );
        l.orphans.entry(hinted).or_default().insert(copy);
        let g = gap(settled(&l));
        assert_eq!(
            g,
            ClosureGap::OrphanCopy {
                hinted: ObjRef::Segment(hinted).key().expect("key"),
                copy: ObjRef::Segment(copy).key().expect("key"),
            }
        );
        assert!(g.is_structural());
    }

    #[test]
    fn an_unresolved_entry_is_not_settled() {
        let mut l = live();
        l.unresolved = 3;
        let g = gap(settled(&l));
        assert_eq!(g, ClosureGap::Unresolved { entries: 3 });
        assert!(!g.is_structural());
    }
}
