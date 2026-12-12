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

use lunix_format::{paths, Epoch, ObjId};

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

/// One directory's objects that nothing retained names.
fn group(
    cx: &Ctx<'_>,
    out: &mut Out,
    word: &str,
    listed: &BTreeMap<ObjId, u64>,
    names: &HashSet<ObjId>,
    path: fn(ObjId) -> String,
    epochs: (Option<Epoch>, Option<Epoch>),
) {
    for (&id, &size) in listed {
        if names.contains(&id) || cx.opts.condemned.contains(&id) {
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
    chain: Option<Epoch>,
    lease: Option<Epoch>,
    out: &mut Out,
) {
    let e = (chain, lease);
    group(
        cx,
        out,
        "segment",
        &listing.segments,
        &named.segments,
        paths::segment,
        e,
    );
    group(
        cx,
        out,
        "map pack",
        &listing.packs,
        &named.packs,
        paths::map_pack,
        e,
    );
    group(
        cx,
        out,
        "index run",
        &listing.runs,
        &named.runs,
        paths::index_run,
        e,
    );
}
