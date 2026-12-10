//! M5 of the M13 review (destage half): an entry the warmer absorbed from a
//! bucket footer is a hint, and the real destage path confirms it at the
//! extent. A segment of the bucket with a damaged extent and an intact footer
//! must never make destage drop a good new write in favour of the damaged
//! copy (G26, ADR-9: an unconfirmed hit is a miss).

mod common;

use common::*;
use lunix_format::{ChunkId, SegId};
use lunix_iface::index::{ChunkIndex, Confirm, IndexMode};
use lunix_iface::map::entry_hint;
use lunix_iface::store::SegmentFooters;
use lunix_testkit::MemIndex;

const CS: u32 = 16 << 10;

/// A lazy index that holds only what absorbing the footer of `seg` gives, as
/// the warmer of a freshly imported volume has it.
fn absorbed(r: &Rig, seg: SegId) -> MemIndex {
    let ix = MemIndex::new(r.store.mem_ids());
    ix.replace_pending(&[], &[seg]).expect("lazy");
    let fb = r.store.segment_footer(seg).expect("footer");
    assert!(
        ix.absorb(&[(seg, fb)]).expect("absorb") > 0,
        "entries written"
    );
    assert_eq!(ix.mode(), IndexMode::Lazy);
    ix
}

#[test]
fn an_absorbed_hit_is_hinted() {
    let r = Rig::new(RigConfig::new(CS, 16));
    let x = text_bytes(41, CS as usize);
    r.write_chunk(0, &x);
    let seg = r.run_cut(r.last_seq()).segments[0].seg;
    let id: ChunkId = r.id_of(&x);
    let hit = absorbed(&r, seg)
        .get_for_dedup(&id)
        .expect("dedup")
        .expect("hit");
    assert_eq!(hit.confirm, Confirm::Hinted, "never Verified");
}

#[test]
fn an_absorbed_hit_naming_a_damaged_extent_never_drops_the_new_write() {
    for (name, codec) in codecs(CS) {
        let mut c = RigConfig::new(CS, 16);
        c.codec = codec;
        let r = Rig::new(c);
        let x = text_bytes(42, CS as usize);
        r.write_chunk(0, &x);
        let out = r.run_cut(r.last_seq());
        let seg = out.segments[0].seg;
        let hint = entry_hint(&r.snapshot()[&0]);
        let index = absorbed(&r, seg);

        // The bucket's copy of the extent is damaged (its last byte is the
        // last tag byte); the footer, and so the absorbed entry, is intact.
        let t = TamperStore::new(r.store.clone());
        let extent_len = r.codec.mode().extent_ovh() as usize + hint.clen as usize;
        *t.flip.lock().unwrap() = Some((seg, extent_len - 1));

        // The guest writes the same data again, and it is a good write.
        r.write_chunk(5, &x);
        let cut = r.cut(r.last_seq());
        let out = r.destage_with_index_via(&cut, &index, &t).expect("destage");
        assert_eq!(
            out.stats.dedup_hits, 0,
            "{name}: the damaged copy is not adopted"
        );
        assert_eq!(out.stats.dedup_rejected, 1, "{name}");
        assert_eq!(
            out.stats.unique_stored, 1,
            "{name}: the new write is stored"
        );
        assert_eq!(t.reads(), 1, "{name}: the hint was confirmed at the extent");
        r.finish(&cut, out);
        assert_ne!(
            r.snapshot()[&5].seg,
            seg,
            "{name}: the new chunk does not point at the damaged copy"
        );
        assert_eq!(r.read_chunk(5), x, "{name}: a later read returns the write");
        r.assert_equals(&r.model_at(r.last_seq()));
    }
}

#[test]
fn an_absorbed_hit_naming_a_good_extent_is_confirmed_and_adopted() {
    for (name, codec) in codecs(CS) {
        let mut c = RigConfig::new(CS, 16);
        c.codec = codec;
        let r = Rig::new(c);
        let x = text_bytes(43, CS as usize);
        r.write_chunk(0, &x);
        let seg = r.run_cut(r.last_seq()).segments[0].seg;
        let extents = r.extent_count();
        let index = absorbed(&r, seg);

        let t = TamperStore::new(r.store.clone());
        r.write_chunk(5, &x);
        let cut = r.cut(r.last_seq());
        let out = r.destage_with_index_via(&cut, &index, &t).expect("destage");
        assert_eq!(out.stats.dedup_confirmed, 1, "{name}");
        assert_eq!(out.stats.dedup_hits, 1, "{name}");
        assert_eq!(t.reads(), 1, "{name}: confirmed by one read, not trusted");
        r.finish(&cut, out);
        assert_eq!(r.extent_count(), extents, "{name}: nothing stored twice");
        assert_eq!(r.read_chunk(5), x);
    }
}

#[test]
fn an_absorbed_hit_whose_extent_is_only_in_the_bucket_is_a_miss() {
    // The extent is not on this host: the confirmation cannot read it, so the
    // write is stored rather than pointed at a copy nobody checked.
    let r = Rig::new(RigConfig::new(CS, 16));
    let x = text_bytes(44, CS as usize);
    r.write_chunk(0, &x);
    let seg = r.run_cut(r.last_seq()).segments[0].seg;
    let index = absorbed(&r, seg);
    let t = TamperStore::new(r.store.clone());
    t.cached_miss
        .store(true, std::sync::atomic::Ordering::SeqCst);
    r.write_chunk(5, &x);
    let cut = r.cut(r.last_seq());
    let out = r.destage_with_index_via(&cut, &index, &t).expect("destage");
    assert_eq!(out.stats.dedup_hits, 0);
    assert_eq!(out.stats.unique_stored, 1);
    r.finish(&cut, out);
    assert_eq!(r.read_chunk(5), x);
}
