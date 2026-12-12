//! Objects nothing names.
//!
//! The bucket keeps what a retained root names or reaches: the segments and
//! packs the walks reached, the objects the retained FULLs list, and the
//! index runs of the retained FULLs. What else is listed is an orphan, a
//! report and a cost and never an error: the owner's GC condemns and deletes
//! it (the ids in the local `state/gc/condemned`, when the caller gave them,
//! are expected leftovers and not reported). The class is the epoch of the id
//! against the chain's newest epoch and the lease's.
//!
//! Commit objects are not judged: the commits below `chain_floor` that GC
//! keeps (EPOCH commits, the newest CONFIG, anything it could not read) are
//! isolated leftovers, not orphans.

use std::collections::{BTreeMap, HashSet};

use lunix_format::{Epoch, ObjId};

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
}

impl Named {
    pub(super) fn add_commits(&mut self, c: &Chain) {
        self.segments.extend(c.segments.iter().copied());
        self.packs.extend(c.packs.iter().copied());
        self.runs.extend(c.all_runs.iter().copied());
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

pub(super) fn report(
    cx: &Ctx<'_>,
    listing: &Listing,
    named: &Named,
    chain: Option<Epoch>,
    lease: Option<Epoch>,
    out: &mut Out,
) {
    let groups: [(
        &str,
        &BTreeMap<ObjId, u64>,
        &HashSet<ObjId>,
        fn(ObjId) -> String,
    ); 3] = [
        (
            "segment",
            &listing.segments,
            &named.segments,
            lunix_format::paths::segment,
        ),
        (
            "map pack",
            &listing.packs,
            &named.packs,
            lunix_format::paths::map_pack,
        ),
        (
            "index run",
            &listing.runs,
            &named.runs,
            lunix_format::paths::index_run,
        ),
    ];
    for (word, listed, names, path) in groups {
        for (&id, &size) in listed {
            if names.contains(&id) || cx.opts.condemned.contains(&id) {
                continue;
            }
            out.push(Finding::new(
                code::BUCKET_ORPHAN,
                path(id),
                format!(
                    "a {word} of {size} bytes that nothing retained names; {}",
                    class(id, chain, lease)
                ),
            ));
        }
    }
}
