//! Step 3: the map walk from every retained root, and every entry resolved to
//! an object of the bucket.
//!
//! Nodes are read by ranged GET from `map/<pack>`; the walk is the local
//! fsck's (R2): `kind = node`, codec 0, the id the parent names, the hash,
//! level and fanout. The tip is walked first and whole; the other roots skip
//! every subtree already visited. Entries are then grouped by segment and
//! checked against the LIST (one per directory) and the segment's footer.

use std::collections::{BTreeMap, HashSet};

use lunix_format::commit::MapRoot;
use lunix_format::node::{
    empty_hashes, levels_for, Entry, Interior, Leaf, LeafParams, NodeLoc, MAX_NODE_EXTENT_LEN,
};
use lunix_format::segment::{ContainerKind, MAX_NODE_ULEN};
use lunix_format::{Codec, ExtentKind, ObjId};
use lunix_iface::crypto::{OpenExpect, OpenOutput};
use lunix_iface::ErrorKind;

use super::commits::{Chain, Root};
use super::footers::{rel, Footers};
use super::io::{not_found, read_failed};
use super::listing::Listing;
use super::{Ctx, Out};
use crate::code;
use crate::mapwalk::EntryRec;
use crate::report::Finding;

/// What the walks reached.
#[derive(Default)]
pub(super) struct Walked {
    /// Packs the walks read a node from.
    pub(super) packs: HashSet<ObjId>,
    /// Segments some retained root's entries name.
    pub(super) segments: HashSet<ObjId>,
    /// No walk failed: the references are complete.
    pub(super) complete: bool,
}

type Visited = HashSet<([u8; 32], u64, u32)>;

struct Walker<'a, 'b> {
    cx: &'a Ctx<'b>,
    listing: &'a Listing,
    footers: &'a mut Footers,
    out: &'a mut Out,
    visited: &'a mut Visited,
    skip_visited: bool,
    fanout: u16,
    params: LeafParams,
    empty: Vec<[u8; 32]>,
    chunks: u64,
    entries: Vec<EntryRec>,
    failed: bool,
}

pub(super) fn run(
    cx: &Ctx<'_>,
    chain: &Chain,
    listing: &Listing,
    footers: &mut Footers,
    out: &mut Out,
) -> Walked {
    let mut visited: Visited = HashSet::new();
    let mut walked = Walked {
        complete: true,
        ..Walked::default()
    };
    let mut tip_entries: Vec<EntryRec> = Vec::new();
    let mut other: Vec<EntryRec> = Vec::new();
    for (i, root) in chain.roots.iter().enumerate() {
        let is_tip = i == 0;
        let mut w = Walker::new(cx, listing, footers, out, &mut visited, !is_tip);
        if w.setup(root.size).is_none() {
            walked.complete = false;
            continue;
        }
        w.walk_root(root);
        if w.failed {
            walked.complete = false;
        }
        let entries = std::mem::take(&mut w.entries);
        if is_tip {
            tip_entries = entries;
        } else {
            other.extend(entries);
        }
    }
    walked.packs = visited
        .iter()
        .filter_map(|(_, p, _)| ObjId::from_raw(*p).ok())
        .collect();
    resolve(cx, listing, footers, out, &tip_entries, true, &mut walked);
    resolve(cx, listing, footers, out, &other, false, &mut walked);
    walked
}

/// Every entry against the LIST and the footer of its segment. A hint that
/// does not match an authenticated footer is judged for the tip only (a
/// stale hint of an older root may be an extent compaction moved).
fn resolve(
    cx: &Ctx<'_>,
    listing: &Listing,
    footers: &mut Footers,
    out: &mut Out,
    entries: &[EntryRec],
    is_tip: bool,
    walked: &mut Walked,
) {
    let ovh = u64::from(cx.ovh());
    // Per segment, sorted by offset, so a segment is opened once.
    let mut by_seg: BTreeMap<ObjId, Vec<&EntryRec>> = BTreeMap::new();
    for e in entries {
        by_seg.entry(e.seg).or_default().push(e);
    }
    for (seg, list) in by_seg {
        walked.segments.insert(seg);
        let listed = listing.segments.get(&seg).copied();
        let obj = rel(ContainerKind::Segment, seg);
        let mut short = 0u64;
        let mut first_short = None;
        for e in &list {
            let need = u64::from(e.off) + ovh + u64::from(e.clen);
            if listed.is_some_and(|size| size < need) {
                short += 1;
                first_short.get_or_insert((e.chunk, need));
            }
        }
        if let (Some(size), Some((chunk, need))) = (listed, first_short) {
            out.push(Finding::new(
                code::BUCKET_SIZE_MISMATCH,
                &obj,
                format!(
                    "{short} entries need more than the {size} bytes the bucket holds (chunk {chunk} needs {need})"
                ),
            ));
            walked.complete = false;
            continue;
        }
        let Some(foot) = footers.get(cx, ContainerKind::Segment, seg, listed, out) else {
            walked.complete = false;
            continue;
        };
        if !is_tip {
            continue;
        }
        let id_len = cx.desc.id_len;
        let mut unresolved = 0u64;
        let mut first = None;
        for e in &list {
            let ok = foot.container.find(e.off).is_some_and(|x| {
                x.clen == e.clen && (id_len == lunix_format::IdLen::Zero || e.prefix.matches(&x.id))
            });
            if !ok {
                unresolved += 1;
                first.get_or_insert(e.chunk);
            }
        }
        if let Some(chunk) = first {
            out.push(Finding::new(
                code::MAP_ENTRY_UNRESOLVED,
                &obj,
                format!(
                    "{unresolved} entries of the tip match no extent of the authenticated footer (first: chunk {chunk})"
                ),
            ));
            walked.complete = false;
        }
    }
}

impl<'a, 'b> Walker<'a, 'b> {
    fn new(
        cx: &'a Ctx<'b>,
        listing: &'a Listing,
        footers: &'a mut Footers,
        out: &'a mut Out,
        visited: &'a mut Visited,
        skip_visited: bool,
    ) -> Self {
        let fanout = cx.desc.map_fanout;
        Self {
            cx,
            listing,
            footers,
            out,
            visited,
            skip_visited,
            fanout,
            params: LeafParams {
                fanout,
                id_len: cx.desc.id_len,
                ovh: cx.ovh(),
            },
            empty: Vec::new(),
            chunks: 0,
            entries: Vec::new(),
            failed: false,
        }
    }

    fn fail(&mut self, f: Finding) {
        self.failed = true;
        self.out.push(f);
    }

    fn setup(&mut self, size: u64) -> Option<()> {
        let levels = match levels_for(size, self.cx.desc.chunk_size, self.fanout) {
            Ok(l) => l,
            Err(e) => {
                self.fail(Finding::new(
                    code::MAP_ROOT,
                    "commits/",
                    format!("the size {size} gives no valid map depth: {e}"),
                ));
                return None;
            }
        };
        let codec = self.cx.crypto.extents();
        match empty_hashes(self.fanout, levels, |b| {
            codec.chunk_id(ExtentKind::Node, b).0
        }) {
            Ok(e) => self.empty = e,
            Err(e) => {
                self.fail(Finding::new(code::MAP_ROOT, "commits/", format!("{e}")));
                return None;
            }
        }
        self.chunks = size / u64::from(self.cx.desc.chunk_size);
        Some(())
    }

    fn levels(&self) -> u8 {
        u8::try_from(self.empty.len().saturating_sub(1)).unwrap_or(u8::MAX)
    }

    fn walk_root(&mut self, root: &Root) {
        let MapRoot {
            hash,
            pack,
            off,
            len,
        } = root.map_root;
        let levels = self.levels();
        let Some(pack) = pack else {
            if !(1..levels).any(|k| self.empty.get(usize::from(k)) == Some(&hash)) {
                self.fail(Finding::new(
                    code::MAP_ROOT,
                    "commits/",
                    "an empty root whose hash is not the empty hash of any level of this size",
                ));
            }
            return;
        };
        let loc = NodeLoc { pack, off, len };
        if loc.len == 0 || loc.len > MAX_NODE_EXTENT_LEN {
            self.fail(Finding::new(
                code::MAP_ROOT,
                "commits/",
                "the root's location length is out of range",
            ));
            return;
        }
        self.node(hash, loc, levels.saturating_sub(1), 0);
    }

    fn node(&mut self, hash: [u8; 32], loc: NodeLoc, level: u8, first_leaf: u128) {
        let key = (hash, loc.pack.raw(), loc.off);
        if self.skip_visited && self.visited.contains(&key) {
            return;
        }
        let obj = rel(ContainerKind::MapPack, loc.pack);
        let at =
            |f: Finding| f.with_range(u64::from(loc.off), u64::from(loc.off) + u64::from(loc.len));
        let ovh = self.cx.ovh();
        let listed = self.listing.packs.get(&loc.pack).copied();
        let Some(foot) =
            self.footers
                .get(self.cx, ContainerKind::MapPack, loc.pack, listed, self.out)
        else {
            // Reported by the footer read; the pack counts as absent (R3).
            self.failed = true;
            return;
        };
        let ok = foot
            .container
            .find(loc.off)
            .is_some_and(|e| u64::from(ovh) + u64::from(e.clen) == u64::from(loc.len));
        if !ok {
            self.fail(at(Finding::new(
                code::MAP_NODE_LOC,
                &obj,
                "the child's location is not an extent of the pack",
            )));
            return;
        }
        let from = u64::from(loc.off);
        let buf = match self.cx.rd.range(&obj, from..from + u64::from(loc.len)) {
            Ok(b) => b,
            Err(e) if not_found(&e) => {
                self.fail(Finding::new(
                    code::MAP_NODE_MISSING,
                    &obj,
                    "listed, then gone when a node was read",
                ));
                return;
            }
            Err(e) => {
                self.fail(read_failed(&obj, "read a map node", &e));
                return;
            }
        };
        self.out.stats.map_nodes += 1;
        let mut body = Vec::new();
        let expect = OpenExpect {
            chunk_size: MAX_NODE_ULEN,
            chunk_id: None,
            id_prefix: None,
            verify_id: false,
            output: OpenOutput::Plaintext,
        };
        let meta = match self
            .cx
            .crypto
            .extents()
            .open(ExtentKind::Node, &buf, &expect, &mut body)
        {
            Ok(m) => m,
            Err(e) => {
                let (c, why) = if e.kind() == ErrorKind::Auth {
                    (code::MAP_NODE_AUTH, "the node extent does not authenticate")
                } else {
                    (code::MAP_NODE_CORRUPT, "the node extent does not decode")
                };
                self.fail(at(Finding::new(c, &obj, why)));
                return;
            }
        };
        if meta.desc.codec != Codec::Raw {
            self.fail(at(Finding::new(
                code::MAP_NODE_CODEC,
                &obj,
                format!(
                    "the node is stored with codec {}, not 0",
                    meta.desc.codec.id()
                ),
            )));
            return;
        }
        if meta.chunk_id.0 != hash {
            self.fail(at(Finding::new(
                code::MAP_NODE_ID,
                &obj,
                "the extent carries another id than the hash its parent names",
            )));
            return;
        }
        self.visited.insert(key);
        if level == 0 {
            self.leaf(&body, hash, &obj, loc, first_leaf);
        } else {
            self.interior(&body, hash, &obj, loc, level, first_leaf);
        }
    }

    fn leaf(&mut self, body: &[u8], hash: [u8; 32], obj: &str, loc: NodeLoc, first_leaf: u128) {
        let at =
            |f: Finding| f.with_range(u64::from(loc.off), u64::from(loc.off) + u64::from(loc.len));
        if self.cx.crypto.extents().chunk_id(ExtentKind::Node, body).0 != hash {
            self.fail(at(Finding::new(
                code::MAP_NODE_HASH,
                obj,
                "the leaf hashes to another value than its parent's child_hash",
            )));
            return;
        }
        let leaf = match Leaf::decode(body, &self.params) {
            Ok(l) => l,
            Err(e) => {
                self.fail(at(Finding::new(code::MAP_NODE_SHAPE, obj, format!("{e}"))));
                return;
            }
        };
        let mut beyond = 0u64;
        for (slot, e) in leaf.entries.iter().enumerate() {
            let Entry::Data(d) = e else { continue };
            let chunk = first_leaf
                .saturating_mul(u128::from(self.fanout))
                .saturating_add(slot as u128);
            match u64::try_from(chunk) {
                Ok(chunk) if chunk < self.chunks => self.entries.push(EntryRec {
                    chunk,
                    seg: d.seg,
                    off: d.off,
                    clen: d.clen,
                    prefix: d.prefix,
                }),
                _ => beyond += 1,
            }
        }
        if beyond > 0 {
            self.fail(at(Finding::new(
                code::MAP_ENTRY_RANGE,
                obj,
                format!("{beyond} entries lie past the end of the volume"),
            )));
        }
    }

    fn interior(
        &mut self,
        body: &[u8],
        hash: [u8; 32],
        obj: &str,
        loc: NodeLoc,
        level: u8,
        first_leaf: u128,
    ) {
        let at =
            |f: Finding| f.with_range(u64::from(loc.off), u64::from(loc.off) + u64::from(loc.len));
        let node = match Interior::decode(body, self.fanout) {
            Ok(n) => n,
            Err(e) => {
                self.fail(at(Finding::new(code::MAP_NODE_SHAPE, obj, format!("{e}"))));
                return;
            }
        };
        if node.level != level {
            self.fail(at(Finding::new(
                code::MAP_NODE_SHAPE,
                obj,
                format!(
                    "the node has level {} where its position needs level {level}",
                    node.level
                ),
            )));
            return;
        }
        let hashes_ok = node
            .hash_input()
            .is_ok_and(|h| self.cx.crypto.extents().chunk_id(ExtentKind::Node, &h).0 == hash);
        if !hashes_ok {
            self.fail(at(Finding::new(
                code::MAP_NODE_HASH,
                obj,
                "the node hashes to another value than its parent's child_hash",
            )));
            return;
        }
        let below = usize::from(level).saturating_sub(1);
        let span = u128::from(self.fanout)
            .checked_pow(u32::from(level).saturating_sub(1))
            .unwrap_or(u128::MAX);
        for (i, c) in node.children.iter().enumerate() {
            if self.empty.get(below) == Some(&c.hash) {
                continue;
            }
            let Some(cloc) = c.loc else {
                self.fail(at(Finding::new(
                    code::MAP_NODE_SHAPE,
                    obj,
                    "a non-empty child has no location",
                )));
                continue;
            };
            let first = first_leaf.saturating_add(span.saturating_mul(i as u128));
            self.node(c.hash, cloc, level - 1, first);
        }
    }
}
