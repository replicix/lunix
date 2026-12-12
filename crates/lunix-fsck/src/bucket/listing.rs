//! One paged LIST of each object directory. A listing is a hint that chooses
//! what to read and bounds sizes; a key missing from it is checked by the
//! reads that name it, and nothing is ever judged absent from a listing alone
//! while the lease is live.

use std::collections::BTreeMap;

use lunix_format::ObjId;
use lunix_sync::reap::keys::{classify, Kind};

use super::io::read_failed;
use super::{Ctx, Out};
use crate::code;
use crate::report::Finding;

/// The bucket's objects by directory, with the sizes the LIST reported.
#[derive(Debug, Default)]
pub(super) struct Listing {
    pub(super) segments: BTreeMap<ObjId, u64>,
    pub(super) packs: BTreeMap<ObjId, u64>,
    pub(super) runs: BTreeMap<ObjId, u64>,
    /// `gc/` pass numbers, ascending.
    pub(super) evidence: Vec<u64>,
}

/// Lists `segments/`, `map/`, `index/` and `gc/`. `None` when a page failed:
/// a partial listing would turn into false orphans and false absences.
pub(super) fn list(cx: &Ctx<'_>, out: &mut Out) -> Option<Listing> {
    let mut l = Listing::default();
    let mut junk = 0u64;
    for (dir, kind) in [
        ("segments/", Kind::Segment),
        ("map/", Kind::Pack),
        ("index/", Kind::Run),
        ("gc/", Kind::Evidence),
    ] {
        let mut after: Option<String> = None;
        loop {
            let page = match cx.rd.list(dir, after.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    out.push(read_failed(dir, "list the directory", &e));
                    out.uncovered.push(format!(
                        "{dir}: the listing failed; objects were not judged"
                    ));
                    return None;
                }
            };
            for e in &page.entries {
                match classify(&e.key) {
                    Some(p) if p.kind == kind => match (kind, ObjId::from_raw(p.raw)) {
                        (Kind::Segment, Ok(id)) => {
                            l.segments.insert(id, e.size);
                        }
                        (Kind::Pack, Ok(id)) => {
                            l.packs.insert(id, e.size);
                        }
                        (Kind::Run, Ok(id)) => {
                            l.runs.insert(id, e.size);
                        }
                        (Kind::Evidence, _) => l.evidence.push(p.raw),
                        _ => junk += 1,
                    },
                    _ => junk += 1,
                }
            }
            match page.next {
                Some(next) if after.as_deref().is_some_and(|a| next.as_str() <= a) => {
                    out.push(read_failed(
                        dir,
                        "list the directory",
                        &lunix_iface::Error::Refused {
                            why: "the LIST cursor did not advance",
                        },
                    ));
                    return None;
                }
                Some(next) => after = Some(next),
                None => break,
            }
        }
    }
    l.evidence.sort_unstable();
    l.evidence.dedup();
    if junk > 0 {
        out.push(Finding::new(
            code::BUCKET_JUNK,
            "segments/ map/ index/ gc/",
            format!("{junk} keys are not object names of this format (never read)"),
        ));
    }
    Some(l)
}
