//! R2 through the real map: a node served from the bucket is checked against
//! the hash its parent holds. An authentic node of an older commit, served in
//! place of the current one, passes the tier's own checks (it is a good node)
//! and is refused by the map; the map reports it with `reject_node` and the
//! tier drops that copy, so the slab never serves it.

#[path = "miss_common/engine.rs"]
mod bench;
mod miss_common;

use std::collections::BTreeMap;
use std::sync::Arc;

use bench::{reseal, HideLocal};
use lunix_cache::slab::entry::Key;
use lunix_format::segment::ContainerKind;
use lunix_format::IdLen;
use lunix_iface::map::{BlockMap, ChunkNo, NodeRef, NodeSource};
use lunix_iface::store::{PackRead, PackStore};
use lunix_iface::ErrorKind;
use lunix_map::{MapConfig, RadixMap};
use lunix_testkit::strategies::data_entry;
use lunix_testkit::{MemStore, MemStoreConfig};
use miss_common::real::cells;
use miss_common::tier::{Bed, Opts};

const CHUNKS: u64 = 5_000_000;
const ID_LEN: IdLen = IdLen::ThirtyTwo;

fn set_all(map: &RadixMap, version: u32) {
    let mut txn = map.begin_update().expect("begin");
    for i in 0..40u64 {
        txn.set(
            ChunkNo(i * 123_457),
            data_entry(i * 123_457, version, ID_LEN),
        )
        .expect("set");
    }
    txn.commit().expect("commit");
}

fn seal(map: &RadixMap, store: &MemStore) -> lunix_format::commit::MapRoot {
    let mut pack = store.open_pack().expect("pack");
    let res = map.seal(&mut *pack).expect("seal");
    if !pack.is_empty() {
        pack.seal().expect("seal pack");
    }
    res.root
}

fn nodes(map: &RadixMap, root: &lunix_format::commit::MapRoot) -> Vec<NodeRef> {
    let mut v = Vec::new();
    map.walk_nodes(root, &mut |n| v.push(*n)).expect("walk");
    v
}

#[test]
fn node_read_r2() {
    for f in cells() {
        let store = MemStore::with_config(MemStoreConfig {
            mode: f.mode,
            ..MemStoreConfig::default()
        });
        let cfg = MapConfig::new(512, ID_LEN);
        let src: Arc<dyn NodeSource> = Arc::new(store.clone());
        let map = RadixMap::new(Arc::clone(&f.extents), src, CHUNKS, cfg).expect("map");
        set_all(&map, 0);
        let r0 = seal(&map, &store);
        let old = nodes(&map, &r0);
        set_all(&map, 1);
        let r1 = seal(&map, &store);
        let new = nodes(&map, &r1);
        assert_ne!(r0.pack, r1.pack, "{f:?}: a pack per commit");

        // Every pack goes to the bucket only.
        let hide = HideLocal::new();
        hide.bind(Arc::new(store.clone()));
        let bed = Bed::sync_over(&f, Opts::default(), (hide.clone(), hide.clone()));
        let mut objects: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        for p in PackRead::list_packs(&store).expect("packs") {
            let file = store
                .container_file(ContainerKind::MapPack, p.pack)
                .expect("container");
            objects.insert(
                p.pack.raw(),
                reseal(&f, ContainerKind::MapPack, p.pack, &file),
            );
            hide.hide_pack(p.pack);
        }
        // A node of r1 below the root is replaced, in the bucket, by the older leaf
        // of the same level: authentic, the right length, the wrong node.
        let (victim, older) = new
            .iter()
            .rev()
            .filter(|n| Some(n.loc.pack) == r1.pack)
            .find_map(|n| {
                old.iter()
                    .find(|o| o.loc.len == n.loc.len && o.hash != n.hash)
                    .map(|o| (n, o))
            })
            .expect("a node of the new pack and an older one of its length");
        let mut raw = Vec::new();
        PackRead::read_node(&store, older.loc, &mut raw).expect("the older node");
        assert_eq!(
            raw.len(),
            usize::try_from(victim.loc.len).expect("len"),
            "{f:?}"
        );
        let at = usize::try_from(victim.loc.off).expect("off");
        objects.get_mut(&victim.loc.pack.raw()).expect("pack")[at..at + raw.len()]
            .copy_from_slice(&raw);
        for (id, bytes) in objects {
            bed.put_raw(
                ContainerKind::MapPack,
                lunix_format::ObjId::from_raw(id).expect("id"),
                bytes,
            );
        }

        let served: Arc<dyn NodeSource> = Arc::new(bed.tier.packs());
        let refused = RadixMap::open(Arc::clone(&f.extents), served, &r1, CHUNKS, cfg)
            .and_then(|m| m.walk_leaves(&r1, &mut |_, _| {}));
        let e = refused.expect_err("the map must refuse the older node");
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        bed.settle();
        assert_eq!(
            bed.tier.stats().remote_verify_failures,
            0,
            "{f:?}: the tier found nothing wrong with it; the map did"
        );
        let slab = bed.tier.slab().expect("slab");
        let key = |n: &NodeRef| Key::node(n.loc.pack.raw(), n.loc.off, n.loc.len);
        assert!(
            !slab.contains(&key(victim)),
            "{f:?}: the slab keeps the node the map refused"
        );
        // The nodes that were right are kept.
        assert!(
            new.iter()
                .any(|n| n.hash != victim.hash && slab.contains(&key(n))),
            "{f:?}: the slab does hold nodes"
        );
    }
}
