//! The independent oracle of the M14 run F rig.
//!
//! It recounts reachability **from the roots** over the object set of the
//! bucket and the local store, and shares no code with the collector: a FULL
//! commit is opened through the commit codec, its map is walked from a fresh
//! `RadixMap` over the stored packs, and every name that falls out is a key
//! (`segments/…`, `map/…`, `index/…`) that must be present. It never asks the
//! collector, the condemned list or the half what is live.
//!
//! The one thing a hinted entry may need from an index is the **orphan
//! entry** (a hint into a segment that is gone, resolved through the index by
//! prefix, phase 1 history): the caller gives an index built from the runs
//! the roots name (`World::oracle_index`) and the oracle accepts the entry
//! only if a candidate of the prefix is present and its footer lists it.
#![allow(dead_code, reason = "each test binary uses part of the rig")]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use lunix_format::commit::{Commit, Full};
use lunix_format::node::{DataEntry, NodeLoc};
use lunix_format::{CommitSeq, IdLen, ObjId};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::index::ChunkIndex;
use lunix_iface::map::{BlockMap, NodeSource};
use lunix_iface::store::{CommitStore, PackRead, SegmentStore};
use lunix_iface::ErrorKind;

use super::common::Vol;
use super::fault::FaultStore;

pub fn segment_key(id: ObjId) -> String {
    format!("segments/{:016x}", id.raw())
}

pub fn pack_key(id: ObjId) -> String {
    format!("map/{:016x}", id.raw())
}

pub fn run_key(id: ObjId) -> String {
    format!("index/{:016x}", id.raw())
}

pub fn commit_key(seq: CommitSeq) -> String {
    lunix_format::paths::commit(seq)
}

/// Everything the local store holds, as bucket-style keys.
pub fn local_keys(v: &Vol) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = SegmentStore::list(&v.store)
        .expect("segments")
        .into_iter()
        .map(|s| segment_key(s.seg))
        .collect();
    keys.extend(
        PackRead::list_packs(&v.store)
            .expect("packs")
            .into_iter()
            .map(|p| pack_key(p.pack)),
    );
    keys.extend(
        CommitStore::list(&v.store)
            .expect("commits")
            .into_iter()
            .map(|c| commit_key(c.seq)),
    );
    keys
}

/// What one root names.
#[derive(Debug, Default)]
pub struct Named {
    /// Keys named outright: the FULL's own lists, the packs of its map nodes
    /// and the segments its entries hint into.
    pub keys: BTreeSet<String>,
    /// Entries that carry the key of their hinted segment: for a hint into
    /// a segment that is absent, the index decides.
    pub entries: Vec<(String, DataEntry)>,
    /// Why the map of this root could not be walked to its end: a pack it
    /// needs is gone from the local store (the rig holds no bytes of the
    /// bucket's copy). The pack's key is in `keys`.
    pub broken: Vec<String>,
}

/// A node source that notes the packs it did not find.
struct Watching {
    inner: Arc<dyn NodeSource>,
    gone: Mutex<BTreeSet<u64>>,
}

impl NodeSource for Watching {
    fn load_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        let r = self.inner.load_node(loc, out);
        if r.as_ref().is_err_and(|e| e.kind() == ErrorKind::NotFound) {
            self.gone
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(loc.pack.raw());
        }
        r
    }

    fn reject_node(&self, loc: NodeLoc) {
        self.inner.reject_node(loc);
    }
}

/// Opens FULL `seq` from `store` through `codec`.
pub fn full_of(store: &dyn CommitStore, codec: &dyn CommitCodec, seq: CommitSeq) -> Full {
    let bytes = store.get(seq).expect("the commit is there");
    match codec.open_commit(seq, &bytes).expect("it opens") {
        Commit::Full(f) => f,
        other => panic!("commit {seq:?} is not a FULL: {other:?}"),
    }
}

/// What `full` names, recounted from its map.
pub fn named_by(v: &Vol, full: &Full) -> Named {
    let mut out = Named::default();
    for s in &full.new_segments {
        out.keys.insert(segment_key(*s));
    }
    for p in full.map_packs.iter().chain(full.map_root.pack.iter()) {
        out.keys.insert(pack_key(*p));
    }
    for r in &full.index_packs {
        out.keys.insert(run_key(*r));
    }
    let watch = Arc::new(Watching {
        inner: Arc::new(v.store.clone()),
        gone: Mutex::new(BTreeSet::new()),
    });
    let source: Arc<dyn NodeSource> = watch.clone();
    let opened = lunix_map::RadixMap::open(
        v.codec.clone(),
        source,
        &full.map_root,
        v.chunks,
        lunix_map::MapConfig::new(256, IdLen::Sixteen),
    );
    let broken = |what: &str, e: &lunix_iface::Error, out: &mut Named| {
        let gone: Vec<u64> = watch
            .gone
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .copied()
            .collect();
        assert!(
            !gone.is_empty(),
            "{what}: the map of {:?} failed for a reason other than a missing pack: {e}",
            full.common.commit_seq
        );
        for raw in gone {
            let p = ObjId::from_raw(raw).expect("a pack id");
            out.keys.insert(pack_key(p));
            out.broken.push(format!(
                "the map of {:?} cannot be walked: pack {} is gone from the local store",
                full.common.commit_seq,
                pack_key(p)
            ));
        }
    };
    let map = match opened {
        Ok(m) => m,
        Err(e) => {
            broken("open", &e, &mut out);
            return out;
        }
    };
    if let Err(e) = map.walk_nodes(&full.map_root, &mut |n| {
        out.keys.insert(pack_key(n.loc.pack));
    }) {
        broken("nodes", &e, &mut out);
        return out;
    }
    let mut entries = Vec::new();
    if let Err(e) = map.walk_leaves(&full.map_root, &mut |_ci, e| entries.push(*e)) {
        broken("leaves", &e, &mut out);
        return out;
    }
    for e in entries {
        out.entries.push((segment_key(e.seg), e));
    }
    out
}

/// What the oracle found.
#[derive(Debug, Default)]
pub struct Report {
    /// Roots counted.
    pub roots: usize,
    /// Distinct keys the roots name (hinted segments included).
    pub named: usize,
    /// Entries resolved through an index because their segment is absent.
    pub resolved_by_index: usize,
    /// Named keys present in neither the local store nor the bucket.
    pub missing: Vec<String>,
    /// Every key the roots name (an orphan entry counts as the key of the copy
    /// the index resolved it to being present, not the gone segment).
    pub names: BTreeSet<String>,
    /// What the oracle could not decide or found wrong in the rig itself (a
    /// footer read that failed for a reason other than "not found", a run a
    /// root names that the oracle's index does not hold). Never empty on a
    /// clean report.
    pub errors: Vec<String>,
}

impl Report {
    /// The invariant of design 12: nothing a root names is missing from both
    /// the local store and the bucket. The state must exist first.
    pub fn assert_clean(&self, what: &str) {
        assert!(
            self.roots > 0 && self.named > 0,
            "{what}: the oracle saw no roots or named nothing: {self:?}"
        );
        assert!(
            self.missing.is_empty(),
            "{what}: roots name objects that are gone from both sides: {:?}",
            self.missing
        );
        assert!(
            self.errors.is_empty(),
            "{what}: the oracle failed: {:?}",
            self.errors
        );
    }
}

/// Whether the footer of the copy's segment lists its id at its hint. The
/// footer is read from the local store, or, for a segment the local store
/// does not hold (`NotFound`: it lives in the bucket only), from the bucket
/// model's copy of it. A segment whose footer neither has is **not
/// confirmed**; any other read error is an oracle failure, pushed to
/// `errors`, and never a confirmation.
fn footer_lists(
    v: &Vol,
    bucket: Option<&FaultStore>,
    c: &lunix_iface::index::IndexedChunk,
    errors: &mut Vec<String>,
) -> bool {
    let body = match SegmentStore::footer(&v.store, c.hint.seg) {
        Ok(f) => Some(f),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bucket.and_then(|b| b.footer_of(&segment_key(c.hint.seg)))
        }
        Err(e) => {
            errors.push(format!(
                "the footer of {} could not be read: {e}",
                segment_key(c.hint.seg)
            ));
            return false;
        }
    };
    body.is_some_and(|f| {
        f.entries
            .iter()
            .any(|e| e.chunk_id == c.id && e.off == c.hint.off && e.clen == c.hint.clen)
    })
}

/// Recounts `roots` (FULL commit numbers read from `commits`) over `present`
/// (the keys of the local store and the bucket together). `bucket` is the
/// bucket model: the footers of its segments, for the ones the local store
/// does not hold.
pub fn recount(
    v: &Vol,
    commits: &dyn CommitStore,
    roots: &[CommitSeq],
    present: &BTreeSet<String>,
    index: Option<&dyn ChunkIndex>,
    bucket: Option<&FaultStore>,
) -> Report {
    let mut report = Report {
        roots: roots.len(),
        ..Report::default()
    };
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut errors: Vec<String> = Vec::new();
    for seq in roots {
        let full = full_of(commits, &*v.commit_codec, *seq);
        let named = named_by(v, &full);
        errors.extend(named.broken.iter().cloned());
        names.insert(commit_key(*seq));
        for k in named.keys {
            names.insert(k);
        }
        for (key, entry) in named.entries {
            if present.contains(&key) {
                names.insert(key);
                continue;
            }
            // An orphan entry: its segment is gone. The index (the oracle's
            // own, built from the runs the roots name) must name a present
            // copy of the id by prefix, and the copy's footer must list an
            // id with that prefix at the hint (49 S6). The copies it names are
            // named by the roots from now on.
            let copies: Vec<String> = index
                .and_then(|ix| ix.get_by_prefix(&entry.prefix).ok())
                .into_iter()
                .flatten()
                .filter(|c| entry.prefix.matches(&c.id))
                .filter(|c| present.contains(&segment_key(c.hint.seg)))
                .filter(|c| footer_lists(v, bucket, c, &mut errors))
                .map(|c| segment_key(c.hint.seg))
                .collect();
            if copies.is_empty() {
                names.insert(key);
            } else {
                report.resolved_by_index += 1;
                names.extend(copies);
            }
        }
    }
    report.errors = errors;
    report.named = names.len();
    report.missing = names.difference(present).cloned().collect();
    report.names = names;
    report
}

/// The chain-walk check of `fsck --bucket` before M15 exists: from the FULL
/// `tip`, follow `parent_hash` down to `floor` through `commits`, and return
/// the sequence numbers walked. Panics on a broken link.
pub fn chain_walk(
    commits: &dyn CommitStore,
    codec: &dyn CommitCodec,
    tip: CommitSeq,
    floor: CommitSeq,
) -> Vec<CommitSeq> {
    let mut seq = tip;
    let mut out = vec![seq];
    while seq > floor {
        let bytes = commits.get(seq).expect("a commit of the chain");
        let parent = seq.0.checked_sub(1).map(CommitSeq).expect("seq above 0");
        let pb = commits
            .get(parent)
            .unwrap_or_else(|e| panic!("the chain breaks at {parent:?}: {e}"));
        let c = codec.open_commit(seq, &bytes).expect("it opens");
        assert_eq!(
            c.common().parent_hash,
            codec.object_hash(&pb),
            "commit {seq:?} is not the child of {parent:?}"
        );
        out.push(parent);
        seq = parent;
    }
    out
}

/// The M12 invariant at the tier (O11): every segment of the bucket is
/// local, or has an inventory record, or is **condemned**. Nothing else is
/// exempt. Returns the segments that break it.
pub fn tier_invariant(
    bucket_segments: &BTreeSet<ObjId>,
    local: &BTreeSet<ObjId>,
    recorded: &BTreeSet<ObjId>,
    condemned: &BTreeSet<ObjId>,
) -> Vec<ObjId> {
    bucket_segments
        .iter()
        .filter(|s| !local.contains(s) && !recorded.contains(s) && !condemned.contains(s))
        .copied()
        .collect()
}
