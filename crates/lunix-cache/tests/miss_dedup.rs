//! G26 through the production destage: a dedup hit whose extent is not on this
//! host is a miss. The confirmation reads with `read_extent_cached` (`lunix-
//! destage`, `confirm_hint`); the tier answers from the local store and the
//! slab and never goes to the bucket for it.

#[path = "miss_common/engine.rs"]
mod bench;
#[path = "../../lunix-destage/tests/common/mod.rs"]
mod dcommon;
mod miss_common;

use std::sync::Arc;

use bench::{reseal, HideLocal};
use lunix_format::segment::ContainerKind;
use lunix_iface::map::entry_hint;
use lunix_iface::store::SegmentStore;
use lunix_s3fault::OpKind;
use miss_common::real::{cells, Fixture};
use miss_common::tier::{Bed, Opts};

struct Rigged {
    rig: dcommon::Rig,
    bed: Bed,
    hide: Arc<HideLocal>,
}

/// A rig whose chunk 0 was stored and indexed with a persisted hint, then
/// moved to the bucket only.
fn rigged(f: &Fixture) -> (Rigged, lunix_format::SegId, Vec<u8>) {
    let mut c = dcommon::RigConfig::new(f.chunk_size, 16);
    c.codec = Arc::clone(&f.extents);
    let rig = dcommon::Rig::new(c);
    let x = dcommon::text_bytes(4, f.chunk_size as usize);
    rig.write_chunk(0, &x);
    let first = rig.run_cut(rig.last_seq());
    let seg = first.segments[0].seg;
    rig.reopen_index_hinted();
    let hide = HideLocal::new();
    hide.bind(Arc::new(rig.store.clone()));
    let bed = Bed::sync_over(f, Opts::default(), (hide.clone(), hide.clone()));
    (Rigged { rig, bed, hide }, seg, x)
}

fn evict(r: &Rigged, f: &Fixture, seg: lunix_format::SegId) {
    let file = r
        .rig
        .store
        .container_file(ContainerKind::Segment, seg)
        .expect("container");
    let sealed = reseal(f, ContainerKind::Segment, seg, &file);
    r.bed.inventory_name(seg, sealed.len() as u64);
    r.bed.put_raw(ContainerKind::Segment, seg, sealed);
    r.hide.hide_seg(seg);
}

#[test]
fn dedup_hit_on_remote_is_a_miss() {
    for f in cells() {
        let (r, seg, x) = rigged(&f);
        evict(&r, &f, seg);
        r.rig.write_chunk(5, &x);
        let cut = r.rig.cut(r.rig.last_seq());
        let out = r
            .rig
            .destage_via(&cut, &r.bed.tier)
            .expect("destage through the tier");
        assert_eq!(out.stats.dedup_hits, 0, "{f:?}: not confirmed here: a miss");
        assert_eq!(out.stats.unique_stored, 1, "{f:?}: stored as new");
        assert!(
            r.bed.reads().is_empty(),
            "{f:?}: the confirmation never asked the bucket: {:?}",
            r.bed.reads()
        );
        assert_eq!(r.bed.count(OpKind::GetRange), 0, "{f:?}");
        r.rig.finish(&cut, out);
        assert_ne!(
            entry_hint(&r.rig.snapshot()[&5]).seg,
            seg,
            "{f:?}: the new chunk is not adopted from the remote-only copy"
        );
        assert_eq!(r.rig.read_chunk(5), x, "{f:?}");
    }
}

/// The other half: the same hit confirms once the slab holds the extent.
#[test]
fn a_hit_in_the_slab_confirms() {
    for f in cells() {
        let (r, seg, x) = rigged(&f);
        evict(&r, &f, seg);
        // A guest read brought the extent into the slab.
        let hint = entry_hint(&r.rig.snapshot()[&0]);
        let mut raw = Vec::new();
        r.bed
            .tier
            .read_extent(&hint, &mut raw)
            .expect("a miss read");
        r.bed.settle();
        let gets = r.bed.count(OpKind::GetRange);
        r.rig.write_chunk(5, &x);
        let cut = r.rig.cut(r.rig.last_seq());
        let out = r.rig.destage_via(&cut, &r.bed.tier).expect("destage");
        assert_eq!(out.stats.dedup_hits, 1, "{f:?}: confirmed from the slab");
        assert_eq!(r.bed.count(OpKind::GetRange), gets, "{f:?}: no new GET");
        r.rig.finish(&cut, out);
    }
}
