//! Objects nothing names.
//!
//! The bucket keeps what a retained root names or reaches: the segments and
//! packs the walks reached, the objects the retained FULLs list, and the
//! index runs of the retained FULLs. What else is listed is an orphan, a
//! report and a cost and never an error: the owner's GC condemns and deletes
//! it (the ids in the local `state/gc/condemned`, when the caller gave them,
//! are expected leftovers and not reported, and so are the ids the decoded
//! `gc/` evidence objects of the bucket condemn). The class is the epoch of the id
//! against the chain's newest epoch and the lease's.
//!
//! Commit objects are not judged: the commits below `chain_floor` that GC
//! keeps (EPOCH commits, the newest CONFIG, anything it could not read) are
//! isolated leftovers, not orphans.

use std::collections::{BTreeMap, HashSet};

use lunix_format::{paths, Epoch, ObjId};
use lunix_sync::reap::keys::{classify, Kind};

use super::commits::Chain;
use super::listing::Listing;
use super::walk::Walked;
use super::{Ctx, Out};
use crate::code;
use crate::report::Finding;

/// Every id some retained root names or reaches.
#[derive(Default)]
pub(super) struct Named {
    segments: HashSet<ObjId>,
    packs: HashSet<ObjId>,
    runs: HashSet<ObjId>,
    /// The commits GC keeps: from the lowest retained `chain_floor` to the tip.
    commits: Option<std::ops::RangeInclusive<u64>>,
}

impl Named {
    pub(super) fn add_commits(&mut self, c: &Chain) {
        self.segments.extend(c.segments.iter().copied());
        self.packs.extend(c.packs.iter().copied());
        self.runs.extend(c.all_runs.iter().copied());
        self.commits = Some(c.gc_floor.0..=c.tip_seq.0);
    }

    #[cfg(test)]
    pub(super) fn of(segments: &[ObjId], commits: std::ops::RangeInclusive<u64>) -> Self {
        Self {
            segments: segments.iter().copied().collect(),
            commits: Some(commits),
            ..Self::default()
        }
    }

    /// Whether the retained roots name the object `rel` (a volume-relative
    /// key, as a finding carries it).
    pub(super) fn names(&self, rel: &str) -> bool {
        let Some(p) = classify(rel) else { return false };
        match p.kind {
            Kind::Commit => self.commits.as_ref().is_some_and(|r| r.contains(&p.raw)),
            Kind::Segment | Kind::Pack | Kind::Run => {
                let Ok(id) = ObjId::from_raw(p.raw) else {
                    return false;
                };
                match p.kind {
                    Kind::Segment => self.segments.contains(&id),
                    Kind::Pack => self.packs.contains(&id),
                    _ => self.runs.contains(&id),
                }
            }
            Kind::Evidence => false,
        }
    }

    pub(super) fn add_walk(&mut self, w: &Walked) {
        self.segments.extend(w.segments.iter().copied());
        self.packs.extend(w.packs.iter().copied());
    }
}

fn class(id: ObjId, chain: Option<Epoch>, lease: Option<Epoch>) -> &'static str {
    let e = id.epoch();
    match (chain, lease) {
        (Some(c), _) if e < c.0 => "epoch below the chain's newest: a past owner's leftover",
        (_, Some(l)) if e == l.0 => {
            "epoch of the current lease: an upload in flight, or a leftover of this owner"
        }
        _ => "epoch above the chain's newest: a newer owner's upload",
    }
}

/// One directory's objects that nothing retained names and GC has not
/// condemned (`skip`).
fn group(
    out: &mut Out,
    word: &str,
    listed: &BTreeMap<ObjId, u64>,
    names: &HashSet<ObjId>,
    skip: &HashSet<ObjId>,
    path: fn(ObjId) -> String,
    epochs: (Option<Epoch>, Option<Epoch>),
) {
    for (&id, &size) in listed {
        if names.contains(&id) || skip.contains(&id) {
            continue;
        }
        out.push(Finding::new(
            code::BUCKET_ORPHAN,
            path(id),
            format!(
                "a {word} of {size} bytes that nothing retained names; {}",
                class(id, epochs.0, epochs.1)
            ),
        ));
    }
}

pub(super) fn report(
    cx: &Ctx<'_>,
    listing: &Listing,
    named: &Named,
    condemned: &HashSet<ObjId>,
    e: (Option<Epoch>, Option<Epoch>),
    out: &mut Out,
) {
    // The ids the local GC condemned and the ids the bucket's own evidence
    // says it condemned are both expected leftovers.
    let skip: HashSet<ObjId> = cx.opts.condemned.union(condemned).copied().collect();
    group(
        out,
        "segment",
        &listing.segments,
        &named.segments,
        &skip,
        paths::segment,
        e,
    );
    group(
        out,
        "map pack",
        &listing.packs,
        &named.packs,
        &skip,
        paths::map_pack,
        e,
    );
    group(
        out,
        "index run",
        &listing.runs,
        &named.runs,
        &skip,
        paths::index_run,
        e,
    );
}
