//! Volumes beyond the builder's: commits read back, a new tip whose map is the
//! old one passed through a function, a copy of a segment the index points at
//! (what compaction does). Shared by the GC and cache-role tests.

use std::sync::Arc;

use lunix_format::commit::{Commit, CommitKind, CommonHeader, Full, MapRoot};
use lunix_format::local::RollbackFloor;
use lunix_format::node::{Child, DataEntry, Entry, Interior, Leaf, LeafParams, NodeLoc};
use lunix_format::{ChunkId, Codec, CommitSeq, Epoch, ExtentKind, Hint, Level, ObjId, TimeMs};
use lunix_iface::crypto::{CommitCodec, EncodingDesc, OpenExpect, OpenOutput};
use lunix_iface::index::ChunkIndex;
use lunix_iface::map::{BlockMap, NodeSource};
use lunix_iface::store::{CommitStore, PackStore, SegmentFooters, SegmentStore, VolumeDir};
use lunix_index::LsmIndex;
use lunix_map::{MapConfig, RadixMap};

use super::{Built, CREATED_AT};

/// FULL `seq` of the volume.
pub fn full(b: &Built, seq: u64) -> Full {
    let vol = b.open_store();
    let bytes = vol.get(CommitSeq(seq)).expect("commit");
    match b
        .crypto
        .meta()
        .open_commit(CommitSeq(seq), &bytes)
        .expect("open")
    {
        Commit::Full(f) => f,
        _ => panic!("not a FULL"),
    }
}

/// Every entry of FULL `seq`'s map.
pub fn entries(b: &Built, seq: u64) -> Vec<(u64, DataEntry)> {
    let f = full(b, seq);
    let vol = b.open_store();
    let map = RadixMap::open(
        b.crypto.extents().clone(),
        Arc::new(vol.clone()) as Arc<dyn NodeSource>,
        &f.map_root,
        f.size / u64::from(b.spec.chunk_size),
        MapConfig::new(b.spec.fanout, b.spec.id_len),
    )
    .expect("map");
    let mut out = Vec::new();
    map.walk_leaves(&f.map_root, &mut |ci, e| out.push((ci.0, *e)))
        .expect("walk");
    out
}

pub fn open_node(b: &Built, loc: NodeLoc) -> Vec<u8> {
    let bytes = b.read(&b.pack_rel(loc.pack));
    let ext = &bytes[loc.off as usize..loc.off as usize + loc.len as usize];
    let mut out = Vec::new();
    b.crypto
        .extents()
        .open(
            ExtentKind::Node,
            ext,
            &OpenExpect {
                chunk_size: 65536,
                chunk_id: None,
                id_prefix: None,
                verify_id: false,
                output: OpenOutput::Plaintext,
            },
            &mut out,
        )
        .expect("open node");
    out
}

pub fn seal_node(b: &Built, hash: &[u8; 32], body: &[u8]) -> Vec<u8> {
    let mut ext = Vec::new();
    b.crypto
        .extents()
        .seal(
            ExtentKind::Node,
            &ChunkId(*hash),
            &EncodingDesc {
                codec: Codec::Raw,
                level: Level(0),
                ulen: body.len() as u32,
                dict_id: None,
            },
            body,
            &mut ext,
        )
        .expect("seal");
    ext
}

/// A new tip (commit `known.tip + 1`) whose map is the tip's with every
/// entry passed through `f`, naming `new_segments` (as M14's stale tests do;
/// the map is two levels deep in these volumes).
pub fn restamp(b: &Built, new_segments: Vec<ObjId>, f: impl Fn(u64, &mut DataEntry)) {
    let tip = full(b, b.known.tip);
    let store = b.open_store();
    let root_loc = NodeLoc {
        pack: tip.map_root.pack.expect("pack"),
        off: tip.map_root.off,
        len: tip.map_root.len,
    };
    let fanout = b.spec.fanout;
    let root = Interior::decode(&open_node(b, root_loc), fanout).expect("root");
    let params = LeafParams {
        fanout,
        id_len: b.spec.id_len,
        ovh: b.ovh() as u32,
    };
    let mut pw = store.open_pack().expect("pack");
    let mut kids: Vec<Child> = root.children.clone();
    for (i, kid) in kids.iter_mut().enumerate() {
        let Some(loc) = kid.loc else { continue };
        let mut leaf = Leaf::decode(&open_node(b, loc), &params).expect("leaf");
        for (slot, e) in leaf.entries.iter_mut().enumerate() {
            if let Entry::Data(d) = e {
                f(i as u64 * u64::from(fanout) + slot as u64, d);
            }
        }
        let mut body = Vec::new();
        leaf.encode(&params, &mut body).expect("encode leaf");
        let hash = b.crypto.extents().chunk_id(ExtentKind::Node, &body).0;
        kid.hash = hash;
        kid.loc = Some(
            pw.append_node(&hash, &seal_node(b, &hash, &body))
                .expect("append"),
        );
    }
    let new_root = Interior {
        level: root.level,
        children: kids,
    };
    let rhash = b
        .crypto
        .extents()
        .chunk_id(ExtentKind::Node, &new_root.hash_input().expect("input"))
        .0;
    let mut body = Vec::new();
    new_root.encode(&mut body).expect("encode");
    let rloc = pw
        .append_node(&rhash, &seal_node(b, &rhash, &body))
        .expect("root");
    let pack = pw.seal().expect("seal").pack;
    let seq = b.known.tip + 1;
    let next = Full {
        common: CommonHeader {
            kind: CommitKind::Full,
            commit_seq: CommitSeq(seq),
            epoch: Epoch(0),
            parent_hash: b.known.tip_hash,
            created_at: TimeMs(CREATED_AT + seq * 1000),
        },
        cut_seq: tip.cut_seq,
        size: tip.size,
        chain_floor: CommitSeq(
            tip.chain_floor
                .0
                .max(seq - u64::from(b.spec.retain_last - 1)),
        ),
        map_root: MapRoot {
            hash: rhash,
            pack: Some(pack),
            off: rloc.off,
            len: rloc.len,
        },
        heat: None,
        map_packs: vec![pack],
        new_segments,
        index_packs: Vec::new(),
    };
    let sc = b
        .crypto
        .meta()
        .seal_commit(&Commit::Full(next))
        .expect("seal commit");
    store.put(CommitSeq(seq), &sc.bytes).expect("put");
    store
        .raise_rollback_floor(&RollbackFloor {
            max_commit_seq: CommitSeq(seq),
            tip_hash: sc.hash,
        })
        .expect("floor");
}

/// Copies every extent of `seg` into a new sealed segment and points the
/// index's entries at the copies (what compaction does); returns the new
/// segment and the old-to-new hints.
pub fn copy_segment(b: &Built, seg: ObjId) -> (ObjId, Vec<(Hint, Hint)>) {
    let store = b.open_store();
    let footer = store.segment_footer(seg).expect("footer");
    let mut w = store.open_segment().expect("open segment");
    let mut moved = Vec::new();
    for e in &footer.entries {
        let old = Hint {
            seg,
            off: e.off,
            clen: e.clen,
        };
        let mut ext = Vec::new();
        store.read_extent(&old, &mut ext).expect("read");
        let new = w.append_extent(&e.chunk_id, None, &ext).expect("append");
        moved.push((old, new, e.chunk_id));
    }
    let out = w.id();
    w.seal(None).expect("seal");
    let idx = LsmIndex::open(&b.dir, store.ids(), b.spec.id_len).expect("index");
    let mut pairs = Vec::new();
    for (old, new, id) in moved {
        let new = Hint { seg: out, ..new };
        idx.relocate(&id, &old, &new).expect("relocate");
        pairs.push((old, new));
    }
    idx.persist(out).expect("persist");
    (out, pairs)
}
