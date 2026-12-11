//! The orphan sweep: which listed ids above the tip's high-water mark an
//! earlier owner left behind (R10, plan rule 5, G9).
//!
//! An id above the mark is protected, unless it is an earlier-epoch id **and**
//! below the first id this engine instance could allocate
//! ([`OrphanRule`]). This module only chooses the class; it does not condemn.
//! An [`AboveMark::Orphan`] still goes through liveness, the names of the
//! retained and window FULLs (C3), the condemn grace (the age test, D2) and
//! the recheck: the grace is not what makes collection safe, rule 4c and the
//! slot fence are (review 40 N9).

use lunix_format::ObjId;

use super::epoch::{AboveMark, HighWaterMark, OrphanRule};

/// The class of `id` in a pass whose half answered `rule`.
///
/// `None` is "no confirmed token" ([`RemoteHalf::orphan_rule`] is `None`): the
/// phase 1 rule applies, nothing above the mark is released (C4).
///
/// `mark` is read only without a rule. With a rule, the rule's own mark
/// decides: `RemoteHalf::orphan_rule(mark)` builds the rule from the same
/// mark the caller passes, so the two agree by construction (a rule built
/// from another mark would be the caller's bug, and the rule is the one in
/// force).
///
/// [`RemoteHalf::orphan_rule`]: super::ports::RemoteHalf::orphan_rule
pub fn above_mark(rule: Option<&OrphanRule>, mark: HighWaterMark, id: ObjId) -> AboveMark {
    match rule {
        Some(rule) => rule.classify(id),
        None => AboveMark::without_token(id, mark),
    }
}

/// The listed ids that [`above_mark`] releases as orphans, ascending.
///
/// A candidate list only: an id at or below the mark is judged by liveness
/// and names in the mark itself, and an orphan is judged the same way before
/// it is condemned (C3).
pub fn orphans(
    rule: Option<&OrphanRule>,
    mark: HighWaterMark,
    listed: impl IntoIterator<Item = ObjId>,
) -> Vec<ObjId> {
    let mut found: Vec<ObjId> = listed
        .into_iter()
        .filter(|id| above_mark(rule, mark, *id) == AboveMark::Orphan)
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}
