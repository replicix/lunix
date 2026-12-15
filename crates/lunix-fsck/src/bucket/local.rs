//! What the bucket check says about a loss and about sizes once the caller
//! gave `--local-dir`, and what the `gc/` evidence says about a loss.
//!
//! [`judge`] runs on a finding only after `settle` has decided that the loss
//! stands (it is not `bucket_live_race`, not read again): a live owner's GC
//! race always has a `delete` line and must stay a warning.

use std::collections::HashSet;

use lunix_format::paths::{self, local as lpath};
use lunix_format::ObjId;
use lunix_sync::reap::keys::{classify, Kind};

use super::evidence::Evidence;
use super::listing::Listing;
use super::orphans::Named;
use super::{BucketOptions, LocalCopy, LocalList, Out};
use crate::code;
use crate::report::Finding;

/// What attribution needs of the pass whose findings stand.
#[derive(Debug, Default)]
pub(super) struct Attr {
    pub(super) evidence: Evidence,
    /// Map packs the LIST holds: a `map_node_missing` for one of these is a
    /// pack that failed its own checks, not an absent one.
    pub(super) packs_listed: HashSet<ObjId>,
}

impl Attr {
    pub(super) fn of(evidence: Evidence, listing: &Listing) -> Self {
        Self {
            evidence,
            packs_listed: listing.packs.keys().copied().collect(),
        }
    }
}

/// The object a finding says is absent from the bucket, with its kind.
///
/// A pack the LIST holds is not absent whichever code names it: it failed
/// its own checks (damage, not a deletion).
fn absent(f: &Finding, attr: &Attr) -> Option<(Kind, ObjId)> {
    if f.code != code::BUCKET_MISSING_OBJECT && f.code != code::MAP_NODE_MISSING {
        return None;
    }
    let p = classify(&f.object)?;
    let id = ObjId::from_raw(p.raw).ok()?;
    match p.kind {
        Kind::Segment | Kind::Run if f.code == code::BUCKET_MISSING_OBJECT => Some((p.kind, id)),
        Kind::Pack if !attr.packs_listed.contains(&id) => Some((p.kind, id)),
        _ => None,
    }
}

fn local_file(kind: Kind, id: ObjId) -> Option<String> {
    match kind {
        Kind::Segment => Some(lpath::segment_sealed(id)),
        Kind::Pack => Some(lpath::map_pack_sealed(id)),
        Kind::Run => Some(lpath::index_run(id)),
        Kind::Commit | Kind::Evidence => None,
    }
}

/// Why the evidence (or the local list) says the object is gone.
fn why(opts: &BucketOptions, attr: &Attr, id: ObjId) -> Option<&'static str> {
    if attr.evidence.deleted.contains(&id) {
        Some("a gc/ evidence line says GC deleted it")
    } else if attr.evidence.condemned.contains(&id) {
        Some("GC condemned it and has not released it")
    } else if opts
        .local
        .as_ref()
        .is_some_and(|c| c.list == LocalList::Decoded)
        && opts.condemned.contains(&id)
    {
        Some("the local condemned list holds it")
    } else {
        None
    }
}

/// Recodes a loss that stands. A loss the owner's GC explains (a `delete`
/// line, condemned and not released, a local list entry) is
/// `bucket_referenced_deleted` and says whether the owner's local copy
/// exists. With `--local-dir`, a loss with a local copy and no explanation
/// and no lost-list marker is an I-R1 violation (the retained root names an
/// object nothing accounts for): same code as before, its own detail.
pub(super) fn judge(opts: &BucketOptions, attr: &Attr, f: Finding) -> Finding {
    let Some((kind, id)) = absent(&f, attr) else {
        return f;
    };
    let copy = opts.local.as_ref();
    let has_copy = copy.zip(local_file(kind, id)).map(|(c, rel)| c.has(&rel));
    let repair = match has_copy {
        Some(true) => "repairable: true (the owner's local copy exists)",
        Some(false) => "repairable: false (the owner's local copy is gone)",
        None => "repairable: unknown (no --local-dir)",
    };
    if let Some(reason) = why(opts, attr, id) {
        return Finding::new(
            code::BUCKET_REFERENCED_DELETED,
            f.object,
            format!("{}; {reason}; {repair}", f.message),
        );
    }
    match (copy, has_copy) {
        (Some(c), Some(true)) if c.list_lost() => Finding::new(
            f.code,
            f.object,
            format!(
                "{}; local copy exists and the local condemned list is lost (gc_list_lost): the record of a DELETE may be gone; {repair}",
                f.message
            ),
        ),
        (Some(_), Some(true)) => Finding::new(
            f.code,
            f.object,
            format!(
                "{}; I-R1 violation: named by a retained root, missing from the bucket, local copy exists, no condemned entry, no evidence line, no state/gc/lost marker; {repair}",
                f.message
            ),
        ),
        _ => f,
    }
}

/// `bucket_size_differs_local` for every listed object a retained root names
/// whose sealed local file has another size. Objects are write-once, so one
/// of the two is damaged.
pub(super) fn sizes(cx: &super::Ctx<'_>, chain_named: &Named, listing: &Listing, out: &mut Out) {
    let Some(copy) = cx.opts.local.as_ref() else {
        return;
    };
    let all = listing
        .segments
        .iter()
        .map(|(&id, &n)| (Kind::Segment, id, n))
        .chain(listing.packs.iter().map(|(&id, &n)| (Kind::Pack, id, n)))
        .chain(listing.runs.iter().map(|(&id, &n)| (Kind::Run, id, n)));
    for (kind, id, bucket) in all {
        let Some(rel) = local_file(kind, id) else {
            continue;
        };
        let key = match kind {
            Kind::Segment => paths::segment(id),
            Kind::Pack => paths::map_pack(id),
            _ => paths::index_run(id),
        };
        if !chain_named.names(&key) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(copy.dir.join(&rel)) else {
            continue;
        };
        if meta.is_file() && meta.len() != bucket {
            out.push(Finding::new(
                code::BUCKET_SIZE_DIFFERS_LOCAL,
                key,
                format!(
                    "the bucket holds {bucket} bytes, the local file {} bytes",
                    meta.len()
                ),
            ));
        }
    }
}

/// The `gc_list_lost` warning, when `--local-dir` says the record of an
/// earlier DELETE may be gone.
pub(super) fn list_lost(copy: &LocalCopy) -> Option<Finding> {
    if !copy.list_lost() {
        return None;
    }
    let list = match &copy.list {
        super::LocalList::Decoded => "decodes".to_owned(),
        super::LocalList::Absent => "is absent".to_owned(),
        super::LocalList::Undecodable(why) => format!("does not decode ({why})"),
    };
    Some(Finding::new(
        code::GC_LIST_LOST,
        lpath::state_gc_condemned(),
        format!(
            "the local condemned list {list}; state/gc/lost {}; state/gc/tenure {}",
            if copy.lost_marker {
                "stands"
            } else {
                "is absent"
            },
            if copy.tenure { "stands" } else { "is absent" },
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> ObjId {
        ObjId::new(0, n).expect("id")
    }

    fn attr(listed: &[ObjId]) -> Attr {
        Attr {
            evidence: Evidence::default(),
            packs_listed: listed.iter().copied().collect(),
        }
    }

    fn finding(code: &'static str, object: String) -> Finding {
        Finding::new(code, object, "named by a retained root")
    }

    #[test]
    fn an_absent_pack_is_attributable_under_either_code() {
        for c in [code::MAP_NODE_MISSING, code::BUCKET_MISSING_OBJECT] {
            let f = finding(c, paths::map_pack(id(7)));
            assert_eq!(absent(&f, &attr(&[])), Some((Kind::Pack, id(7))), "{c}");
        }
    }

    #[test]
    fn a_listed_pack_is_never_absent_whichever_code_names_it() {
        for c in [code::MAP_NODE_MISSING, code::BUCKET_MISSING_OBJECT] {
            let f = finding(c, paths::map_pack(id(7)));
            assert_eq!(absent(&f, &attr(&[id(7)])), None, "{c}");
        }
    }

    #[test]
    fn segments_and_runs_are_attributable_only_under_bucket_missing_object() {
        for object in [paths::segment(id(3)), paths::index_run(id(4))] {
            let f = finding(code::BUCKET_MISSING_OBJECT, object.clone());
            assert!(absent(&f, &attr(&[])).is_some(), "{object}");
            let f = finding(code::MAP_NODE_MISSING, object.clone());
            assert_eq!(absent(&f, &attr(&[])), None, "{object}");
        }
    }
}
