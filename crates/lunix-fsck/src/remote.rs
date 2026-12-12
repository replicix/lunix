//! The cache role of a local volume (`tier = cache`, M15).
//!
//! A cache-role store keeps only some of its sealed segments: the evictor
//! drops a segment from the disk after it left a footer sidecar
//! (`cache/foot/<id>`) and an `evicted` record in `cache/inventory`. So a
//! segment that a retained map names and the disk lacks is legal when one of
//! the two says it was evicted:
//!
//! * a **sidecar** that opens (trailer and footer through the volume's
//!   `MetaCodec`, R3: the sidecar is untrusted disk) stands in for the
//!   container's footer, so the entries resolve against it exactly as against
//!   a local file;
//! * an **inventory** record in state `evicted` without a usable sidecar says
//!   the segment is in the bucket; its entries cannot be resolved locally, so
//!   they are left out of the resolution and the ratios are not reported;
//! * neither: `missing_local`, a warning (the bucket may still hold it; that
//!   is `fsck --bucket`'s question).
//!
//! Evicted data is never `map_entry_unresolved` or `missing`. Everything here
//! reads: `lunix_cache::inventory::load` writes nothing, and the sidecar
//! directory is read by name (`Sidecars::open` would create it).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::str::FromStr;

use lunix_cache::inventory::sidecar;
use lunix_cache::inventory::{self, Loaded, State};
use lunix_cache::slab::io::OsIo;
use lunix_cache::slab::CACHE_DIR;
use lunix_cache::tier::footer::{open_footer, Footer};
use lunix_format::local::Tier;
use lunix_format::segment::ContainerKind;
use lunix_format::ObjId;

use crate::code;
use crate::containers::Container;
use crate::facts::Facts;
use crate::report::{Finding, Sink};
use crate::session::Session;

/// What the cache role knows about segments the disk lacks.
#[derive(Default)]
struct Evicted {
    /// Sidecars that opened, by segment.
    footers: BTreeMap<ObjId, Footer>,
    /// Segments the inventory records as `evicted`.
    inventory: BTreeSet<ObjId>,
    /// The inventory file was missing or did not decode.
    inventory_unknown: bool,
}

fn read(s: &Session) -> Evicted {
    let mut out = Evicted::default();
    match inventory::load(&OsIo, &s.dir) {
        Ok(Loaded::Good { entries, .. }) => {
            out.inventory = entries
                .into_iter()
                .filter(|(_, e)| e.state == State::Evicted)
                .map(|(id, _)| id)
                .collect();
        }
        Ok(Loaded::Missing | Loaded::Bad(_)) | Err(_) => out.inventory_unknown = true,
    }
    let dir = s.dir.join(CACHE_DIR).join(sidecar::FOOT_DIR);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|n| ObjId::from_str(n).ok())
        else {
            continue;
        };
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let opened = sidecar::decode(&bytes).ok().and_then(|(trailer, env)| {
            open_footer(
                s.meta_codec(),
                s.ovh(),
                ContainerKind::Segment,
                id,
                &trailer,
                env,
            )
            .ok()
        });
        if let Some(f) = opened {
            out.footers.insert(id, f);
        }
    }
    out
}

/// What [`apply`] found, for the checks that read the disk's segments.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Applied {
    /// Some segment a retained map names is not on disk (evicted or missing).
    pub(crate) absent: bool,
    /// Some of them have no footer to check against.
    pub(crate) without_footer: bool,
}

/// Applies the cache role between the map walk and the resolution: every
/// segment the walked entries name and the disk lacks gets a stand-in, is
/// dropped from the resolution (evicted by inventory), or is `missing_local`.
/// A no-op for a store-role volume.
pub(crate) fn apply(s: &Session, sink: &mut Sink, facts: &mut Facts) -> Applied {
    if !facts.json.as_ref().is_some_and(|j| j.tier == Tier::Cache) {
        return Applied::default();
    }
    let Some(mut walk) = facts.walk.take() else {
        return Applied::default();
    };
    let wanted: BTreeSet<ObjId> = walk
        .tip_entries
        .iter()
        .chain(&walk.other_entries)
        .map(|e| e.seg)
        .filter(|seg| !facts.segments.contains_key(seg))
        .collect();
    if wanted.is_empty() {
        facts.walk = Some(walk);
        return Applied::default();
    }
    let evicted = read(s);
    let mut dropped: HashSet<ObjId> = HashSet::new();
    for seg in wanted {
        if let Some(f) = evicted.footers.get(&seg) {
            facts.segments.insert(seg, Container::from_footer(0, f));
        } else if evicted.inventory.contains(&seg) {
            dropped.insert(seg);
        } else {
            sink.push(Finding::new(
                code::MISSING_LOCAL,
                format!("segments/{:016x}.seg", seg.raw()),
                "a retained map names this sealed segment; it is not on disk and has neither a sidecar nor an inventory record of eviction",
            ));
            dropped.insert(seg);
        }
    }
    if !dropped.is_empty() {
        walk.tip_entries.retain(|e| !dropped.contains(&e.seg));
        walk.other_entries.retain(|e| !dropped.contains(&e.seg));
        // The figures would count only the entries that stayed.
        walk.tip_complete = false;
        facts.uncovered.push(format!(
            "cache role: {} segments are evicted or missing without a sidecar; their entries are not resolved locally and the chunk ratios are not reported",
            dropped.len()
        ));
    }
    if evicted.inventory_unknown {
        facts.uncovered.push(
            "cache role: cache/inventory is missing or does not decode; evicted segments are known by their sidecars only"
                .to_owned(),
        );
    }
    facts.uncovered.push(
        "cache role: evicted segments are checked against their sidecar footer only (extent bytes are in the bucket: run fsck --bucket)"
            .to_owned(),
    );
    facts.walk = Some(walk);
    Applied {
        absent: true,
        without_footer: !dropped.is_empty(),
    }
}
