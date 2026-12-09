//! The miss planner: a set of wanted extents becomes requests, pure.
//!
//! Wants of one container are sorted by offset and cut into runs:
//!
//! * a neighbour joins the run when the gap between them is **less than**
//!   [`GAP`] (1 MiB minus one byte merges, 1 MiB does not; an overlap is no
//!   gap);
//! * a run is cut so that no request spans more than [`MERGE_MAX`]; a single
//!   extent larger than that is a request of its own.
//!
//! A container whose size is known (the inventory's hint) and whose wanted
//! bytes are at least half of it, and which fits `range_max`, becomes one
//! whole-object request instead: it is verified by the footer in its own tail
//! and costs one GET. With no known size there is no whole-object decision.
//!
//! Requests for different containers are independent. The planner never
//! reads, caches or inspects anything; the bytes of a gap are fetched because
//! the range is one request and are dropped.

use std::collections::BTreeMap;
use std::ops::Range;

use lunix_s3::ReadClass;

use crate::slab::entry::{Key, Kind};

/// Wanted extents closer than this merge into one range request (1 MiB).
pub const GAP: u64 = 1 << 20;
/// A merged range request spans at most this much (8 MiB).
pub const MERGE_MAX: u64 = 8 << 20;

/// One wanted extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    /// The extent.
    pub key: Key,
    /// What the read is for.
    pub class: ReadClass,
}

/// What the planner needs to know about the volume.
#[derive(Clone, Copy, Debug)]
pub struct PlanConfig {
    /// `OVH` of the volume's mode.
    pub ovh: u32,
    /// The backend's largest single read (`BackendConfig::range_max`): a
    /// whole-object request is only made for a smaller object.
    pub range_max: u64,
}

/// What one request fetches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// Exactly these bytes of the object.
    Range(Range<u64>),
    /// The whole object, `size` bytes (the inventory's hint).
    Whole {
        /// The size the inventory gave.
        size: u64,
    },
}

/// One wanted extent inside a request's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Index into the wants the planner was given.
    pub want: usize,
    /// Where the extent starts in the response (for a whole-object request,
    /// its offset in the object).
    pub at: u64,
    /// The extent's length: `OVH + clen` for data, the whole length for a node.
    pub len: u64,
}

/// One request to the bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// A segment or a map pack.
    pub kind: Kind,
    /// Its id as stored.
    pub seg: u64,
    /// What to fetch.
    pub fetch: Fetch,
    /// The highest class of the wants in it: a merged request is as urgent as
    /// its most urgent want.
    pub class: ReadClass,
    /// The wanted extents inside it, ascending by `at`.
    pub placed: Vec<Placed>,
}

/// Why a set of wants cannot be planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// An extent's end does not fit the arithmetic (a lying hint).
    #[error("wanted extent does not fit its container")]
    Overflow,
}

fn rank(c: ReadClass) -> u8 {
    match c {
        ReadClass::Demand => 2,
        ReadClass::Gc => 1,
        ReadClass::Prefetch => 0,
    }
}

pub(crate) fn highest(a: ReadClass, b: ReadClass) -> ReadClass {
    if rank(b) > rank(a) {
        b
    } else {
        a
    }
}

/// Plans `wants`. `size_of(kind, seg)` is the known size of a container, if
/// any. The result is ordered by `(kind, seg, start)`; every want appears in
/// exactly one request.
///
/// # Errors
/// `Overflow` when a want's end does not fit a `u64`.
pub fn plan(
    cfg: &PlanConfig,
    wants: &[Want],
    size_of: &dyn Fn(Kind, u64) -> Option<u64>,
) -> Result<Vec<Request>, PlanError> {
    let mut groups: BTreeMap<(Kind, u64), Vec<Placed>> = BTreeMap::new();
    for (i, w) in wants.iter().enumerate() {
        let len = u64::from(w.key.payload_len(cfg.ovh).ok_or(PlanError::Overflow)?);
        let at = u64::from(w.key.off);
        at.checked_add(len).ok_or(PlanError::Overflow)?;
        groups
            .entry((w.key.kind, w.key.seg))
            .or_default()
            .push(Placed { want: i, at, len });
    }
    let mut out = Vec::new();
    for ((kind, seg), mut ps) in groups {
        ps.sort_by_key(|p| (p.at, p.len, p.want));
        let whole = size_of(kind, seg).filter(|size| {
            *size <= cfg.range_max && wanted_bytes(&ps).checked_mul(2).is_some_and(|w| w >= *size)
        });
        if let Some(size) = whole {
            out.push(request(kind, seg, Fetch::Whole { size }, ps, wants, 0));
            continue;
        }
        let mut run: Vec<Placed> = Vec::new();
        let (mut start, mut end) = (0u64, 0u64);
        for p in ps {
            let p_end = p.at + p.len;
            let joins = !run.is_empty()
                && p.at.saturating_sub(end) < GAP
                && p_end.max(end) - start <= MERGE_MAX;
            if joins {
                end = end.max(p_end);
            } else {
                if !run.is_empty() {
                    let done = std::mem::take(&mut run);
                    out.push(request(
                        kind,
                        seg,
                        Fetch::Range(start..end),
                        done,
                        wants,
                        start,
                    ));
                }
                start = p.at;
                end = p_end;
            }
            run.push(p);
        }
        if !run.is_empty() {
            out.push(request(
                kind,
                seg,
                Fetch::Range(start..end),
                run,
                wants,
                start,
            ));
        }
    }
    Ok(out)
}

/// The bytes the sorted extents cover, overlaps counted once.
fn wanted_bytes(sorted: &[Placed]) -> u64 {
    let mut total = 0u64;
    let mut covered_to = 0u64;
    for p in sorted {
        let end = p.at.saturating_add(p.len);
        let from = p.at.max(covered_to);
        if end > from {
            total = total.saturating_add(end - from);
            covered_to = end;
        }
    }
    total
}

fn request(
    kind: Kind,
    seg: u64,
    fetch: Fetch,
    mut placed: Vec<Placed>,
    wants: &[Want],
    base: u64,
) -> Request {
    let class = placed
        .iter()
        .filter_map(|p| wants.get(p.want))
        .map(|w| w.class)
        .fold(ReadClass::Prefetch, highest);
    for p in &mut placed {
        // Never below the request's start: the run began at its lowest extent.
        p.at = p.at.saturating_sub(base);
    }
    Request {
        kind,
        seg,
        fetch,
        class,
        placed,
    }
}
