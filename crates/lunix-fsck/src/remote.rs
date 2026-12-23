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
//!   they are left out of the resolution and the ratios are not reported (and
//!   the index entries that hint at it are not judged; every other local
//!   check runs as for a store-role volume);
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
use lunix_format::commit::Commit;
use lunix_format::local::Tier;
use lunix_format::segment::ContainerKind;
use lunix_format::{ChunkId, IdLen, ObjId};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::PinSource;

use crate::code;
use crate::containers::Container;
use crate::facts::Facts;
use crate::indexcheck::IndexView;
use crate::mapwalk::EntryRec;
use crate::report::{Finding, Sink};
use crate::session::Session;

/// What the cache role knows about segments the disk lacks.
#[derive(Default)]
struct Evicted {
    /// Sidecars that opened, by segment.
    footers: BTreeMap<ObjId, Footer>,
    /// Segments the inventory records as `evicted`.
    inventory: BTreeSet<ObjId>,
    /// Segments the inventory has a record for, in any state.
    recorded: BTreeSet<ObjId>,
    /// The inventory file was missing or did not decode.
    inventory_unknown: bool,
}

fn read(s: &Session) -> Evicted {
    let mut out = Evicted::default();
    match inventory::load(&OsIo, &s.dir) {
        Ok(Loaded::Good { entries, .. }) => {
            out.recorded = entries.keys().copied().collect();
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

/// Whether the volume is a cache-role one (`tier = cache`).
pub(crate) fn is_cache(facts: &Facts) -> bool {
    facts.json.as_ref().is_some_and(|j| j.tier == Tier::Cache)
}

/// Why `--repair --gc` and `--repair --delete-orphans` are refused on a
/// cache-role volume, or `None` for any other role. Nothing on the disk is
/// consulted: an offline pass sees the disk's segments only, while the copy of
/// a chunk the index names may be in the bucket alone (evictions leave a
/// torn or absent inventory and sidecar behind, so "nothing evicted" cannot be
/// proven offline).
pub(crate) fn deletion_refusal(facts: &Facts) -> Option<&'static str> {
    is_cache(facts).then_some(
        "cache role (tier = cache): garbage collection of such a volume is the daemon's, which reads evicted segments through the bucket; an offline pass reads the disk only and could delete the last copy. Open the volume instead",
    )
}

/// What [`apply`] found, for the checks that read the disk's segments.
#[derive(Clone, Default, Debug)]
pub(crate) struct Applied {
    /// Segments a retained map names that are not on disk (evicted or
    /// missing), with a sidecar stand-in or not.
    pub(crate) absent: HashSet<ObjId>,
    /// Those of them with no footer to check against.
    pub(crate) without_footer: HashSet<ObjId>,
    /// The walked entries taken out of the resolution with those segments.
    dropped: Vec<EntryRec>,
}

/// Applies the cache role between the map walk and the resolution: every
/// segment the walked entries name and the disk lacks gets a stand-in, is
/// dropped from the resolution (evicted by inventory), or is `missing_local`.
/// A no-op for a store-role volume.
pub(crate) fn apply(s: &Session, sink: &mut Sink, facts: &mut Facts) -> Applied {
    if !is_cache(facts) {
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
    let mut dropped_entries = Vec::new();
    let absent = wanted.iter().copied().collect::<HashSet<ObjId>>();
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
        for list in [&mut walk.tip_entries, &mut walk.other_entries] {
            let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(list)
                .into_iter()
                .partition(|e| dropped.contains(&e.seg));
            *list = kept;
            dropped_entries.extend(gone);
        }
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
        absent,
        without_footer: dropped,
        dropped: dropped_entries,
    }
}

/// What the retained roots say about the condemned segments without cache
/// records (`candidates`).
struct Roots {
    /// The candidates a retained root names or references.
    referenced: HashSet<ObjId>,
    /// Every root of GC's mark was looked at, so a candidate that is not in
    /// `referenced` is referenced by none.
    complete: bool,
}

/// Names and references of `candidates` by GC's root set as fsck walked it
/// (the retained FULLs and `gc_extra`; a commit below them, condemned or not,
/// is no root of the mark either). A reference is resolved as the liveness
/// recount resolves it with the candidate's footer unknown: an entry its hint
/// confirms keeps that copy; any other entry keeps its hinted segment and
/// every segment the index names for its prefix.
fn roots(
    s: &Session,
    view: &IndexView,
    facts: &Facts,
    applied: &Applied,
    candidates: &HashSet<ObjId>,
    sink: &Sink,
) -> Roots {
    let fulls = || {
        facts
            .retained
            .iter()
            .chain(&facts.gc_extra)
            .filter_map(|r| match &r.commit {
                Commit::Full(f) => Some(f),
                _ => None,
            })
    };
    // A pin outside the walked commits, or a commit of GC's window that does
    // not open, is a root fsck did not look at.
    let walked: HashSet<u64> = fulls().map(|f| f.common.commit_seq.0).collect();
    let mut complete = !sink
        .findings
        .iter()
        .any(|f| f.code == code::COMMIT_BELOW_FLOOR)
        && s.vol
            .roots()
            .is_ok_and(|pins| pins.iter().all(|p| walked.contains(&p.commit_seq.0)));
    let mut referenced: HashSet<ObjId> = fulls()
        .flat_map(|f| f.new_segments.iter().copied())
        .filter(|seg| candidates.contains(seg))
        .collect();
    // Entries no container confirms: those the resolution met, and those
    // taken out of it with their segment.
    let entries = facts
        .unhinted
        .iter()
        .copied()
        .chain(applied.dropped.iter().map(|e| (e.seg, e.prefix)));
    for (seg, prefix) in entries {
        if candidates.contains(&seg) {
            referenced.insert(seg);
        }
        if s.desc.id_len == IdLen::Zero {
            continue;
        }
        match view.idx.get_by_prefix(&prefix) {
            Ok(copies) => referenced.extend(
                copies
                    .iter()
                    .map(|c| c.hint.seg)
                    .filter(|seg| candidates.contains(seg)),
            ),
            // Reported by the resolution; here it only vouches for nothing.
            Err(_) => complete = false,
        }
    }
    Roots {
        referenced,
        complete,
    }
}

/// `index_extra` and `index_stale` as `indexcheck::compare` counts them, for
/// the entries of segments that are on disk or have a footer stand-in. An
/// entry whose hint names a segment in `skip` (absent with no footer to check
/// it against) is not judged: the segment is in the bucket. With `unwalked`
/// (map subtrees were skipped) the walk cannot say which segments are evicted,
/// so an entry that hints at a segment fsck holds no container for is not
/// judged either.
///
/// In the cache role (`cache_role`) a segment that is evicted and named by no
/// retained map (condemned or compacted away, still held by GC's retention
/// window) has no container, but its index entries stay until GC deletes it.
/// Such an entry is judged against the segment's sidecar footer when one
/// opens (R3: untrusted disk), kept apart from `facts.segments` so that no
/// orphan, ratio, liveness or repair input changes. The chunks of those
/// footers count as stored for the `extra` / `stale` split: a sidecar footer
/// is an authenticated list of a segment that exists (in the bucket), so a
/// chunk it holds is "stored somewhere", the definition of `stale`. An entry
/// with no sidecar whose segment the inventory records `evicted` is not
/// judged; their number is returned for the "not covered" list. An entry whose
/// segment has no container, no sidecar and no inventory record is judged as
/// in the store role, with one exception: unfinished GC work. An entry whose
/// segment is flagged condemned in the index AND on GC's condemned list
/// (`state/gc/condemned`, which must decode) is not judged: the reaper drops a
/// segment's cache records (slab, sidecar, inventory record) before it sends
/// the DELETE, and the entries go only when the pass finishes
/// (`retire`: entries dropped and flag cleared in one update), so a stop in
/// between leaves exactly this state, and `get_for_dedup` never returns a
/// flagged entry. Those entries are counted in a `gc_pending` note, but only
/// when no retained root names or references the segment ([`roots`]); one that
/// a root does is the warning `condemned_referenced`. A warning, not an error:
/// the object may well be in the bucket (the DELETE was never sent), where the
/// daemon's HEAD restores the record; fsck is offline and cannot tell. One of
/// the two alone (flag without list, list without flag), an inventory record
/// of any state, or an inventory that does not read, keeps the entry judged;
/// so does a root set fsck did not see whole.
pub(crate) fn index_residual(
    s: &Session,
    view: &IndexView,
    facts: &Facts,
    applied: &Applied,
    unwalked: bool,
    cache_role: bool,
    sink: &mut Sink,
) -> u64 {
    let skip = &applied.without_footer;
    let (extra_foot, inventory, recorded, gc_listed): (
        BTreeMap<ObjId, Container>,
        BTreeSet<ObjId>,
        BTreeSet<ObjId>,
        HashSet<ObjId>,
    ) = if cache_role {
        let ev = read(s);
        let footers = ev
            .footers
            .iter()
            .filter(|(id, _)| !facts.segments.contains_key(id))
            .map(|(id, f)| (*id, Container::from_footer(0, f)))
            .collect();
        // An inventory that does not read cannot say "no record": nothing is
        // taken as pending then.
        let listed = if ev.inventory_unknown {
            HashSet::new()
        } else {
            facts
                .condemned
                .as_ref()
                .map(crate::gc::condemned_segments)
                .unwrap_or_default()
        };
        (footers, ev.inventory, ev.recorded, listed)
    } else {
        (
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            HashSet::new(),
        )
    };
    let mut ids: Vec<ChunkId> = facts
        .segments
        .values()
        .chain(extra_foot.values())
        .filter(|c| c.good)
        .flat_map(|c| c.exts.iter().map(|e| e.id))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    // Condemned (flag and list) with no container, sidecar or record. Flags
    // that do not read give none: every entry is then judged.
    let candidates: HashSet<ObjId> = view
        .idx
        .condemned()
        .unwrap_or_default()
        .into_iter()
        .filter(|seg| {
            gc_listed.contains(seg)
                && !recorded.contains(seg)
                && !facts.segments.contains_key(seg)
                && !extra_foot.contains_key(seg)
        })
        .collect();
    let roots = if candidates.is_empty() {
        None
    } else {
        Some(roots(s, view, facts, applied, &candidates, sink))
    };
    let complete = roots.as_ref().is_some_and(|r| r.complete);
    let mut referenced: BTreeMap<ObjId, u64> = roots
        .iter()
        .flat_map(|r| &r.referenced)
        .map(|seg| (*seg, 0))
        .collect();
    let (mut stale, mut extra, mut unjudged) = (0u64, 0u64, 0u64);
    let mut pending_entries = 0u64;
    let mut pending_segs: HashSet<ObjId> = HashSet::new();
    let mut first_stale: Option<String> = None;
    let read = view.idx.iter_entries(&mut |e| {
        if let Some(n) = referenced.get_mut(&e.hint.seg) {
            *n += 1;
            return;
        }
        if skip.contains(&e.hint.seg) || (unwalked && !facts.segments.contains_key(&e.hint.seg)) {
            return;
        }
        let cont = facts
            .segments
            .get(&e.hint.seg)
            .or_else(|| extra_foot.get(&e.hint.seg));
        if cont.is_none() && inventory.contains(&e.hint.seg) {
            unjudged += 1;
            return;
        }
        if complete && candidates.contains(&e.hint.seg) {
            pending_entries += 1;
            pending_segs.insert(e.hint.seg);
            return;
        }
        let at_hint = cont.is_some_and(|c| {
            c.good
                && c.find(e.hint.off)
                    .is_some_and(|x| x.id == e.id && x.clen == e.hint.clen)
        });
        if at_hint {
            return;
        }
        if ids.binary_search(&e.id).is_err() {
            extra += 1;
        } else {
            stale += 1;
            first_stale.get_or_insert_with(|| format!("{}", e.id));
        }
    });
    // The index that cannot be iterated is `compare`'s finding.
    if read.is_err() {
        return 0;
    }
    for (seg, entries) in referenced {
        sink.push(Finding::new(
            code::CONDEMNED_REFERENCED,
            format!("segments/{:016x}.seg", seg.raw()),
            format!(
                "a retained root names or references this condemned segment ({entries} index entries) and its container, sidecar and inventory record are gone: referenced data may be missing from the bucket. fsck is offline and cannot tell: run fsck --bucket"
            ),
        ));
    }
    if pending_entries > 0 {
        sink.push(Finding::new(
            code::GC_PENDING,
            "index/",
            format!(
                "{} index entries name {} condemned segments whose cache records are gone; the pass that settles them drops the entries",
                pending_entries,
                pending_segs.len()
            ),
        ));
    }
    if stale > 0 {
        sink.push(Finding::new(
            code::INDEX_STALE,
            "index/",
            format!(
                "{stale} entries name a copy that is not at that location (first id {})",
                first_stale.unwrap_or_default()
            ),
        ));
    }
    if extra > 0 {
        sink.push(Finding::new(
            code::INDEX_EXTRA,
            "index/",
            format!("{extra} entries are for chunks no segment holds"),
        ));
    }
    unjudged
}
