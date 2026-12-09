//! M10 cache seams at the destage call sites: the dedup confirmation reads
//! through `read_extent_cached` (a hit whose extent is not on this host is a
//! miss and never waits on a bucket, G26), and the base of a partial overwrite
//! keeps `read_extent` (a cold read-modify-write may fetch it).

mod common;

use std::sync::atomic::Ordering;

use common::*;
use lunix_iface::map::entry_hint;

const CS: u32 = 16 << 10;

fn rig() -> Rig {
    Rig::new(RigConfig::new(CS, 16))
}

#[test]
fn a_dedup_confirmation_reads_through_the_cached_seam() {
    let r = rig();
    let x = text_bytes(4, CS as usize);
    r.write_chunk(0, &x);
    r.run_cut(r.last_seq());
    r.reopen_index_hinted();

    let t = TamperStore::new(r.store.clone());
    r.write_chunk(5, &x);
    let cut = r.cut(r.last_seq());
    let out = r.destage_via(&cut, &t).expect("destage");
    assert_eq!(out.stats.dedup_hits, 1, "the hit was confirmed");
    assert_eq!(
        t.cached_reads.load(Ordering::SeqCst),
        1,
        "the confirmation is a cached read"
    );
    r.finish(&cut, out);
}

#[test]
fn a_hit_on_an_extent_only_the_bucket_holds_is_a_miss() {
    let r = rig();
    let x = text_bytes(4, CS as usize);
    r.write_chunk(0, &x);
    let first = r.run_cut(r.last_seq());
    let seg = first.segments[0].seg;
    r.reopen_index_hinted();

    let t = TamperStore::new(r.store.clone());
    t.cached_miss.store(true, Ordering::SeqCst);
    r.write_chunk(5, &x);
    let cut = r.cut(r.last_seq());
    let out = r.destage_via(&cut, &t).expect("destage");
    assert_eq!(out.stats.dedup_hits, 0, "not confirmed here: a miss");
    assert_eq!(out.stats.unique_stored, 1, "stored again");
    assert_eq!(t.cached_reads.load(Ordering::SeqCst), 1);
    r.finish(&cut, out);
    assert_ne!(
        entry_hint(&r.snapshot()[&5]).seg,
        seg,
        "the new chunk is not adopted from the remote-only copy"
    );
    assert_eq!(r.read_chunk(5), x);
}

#[test]
fn the_base_of_a_partial_overwrite_keeps_the_full_read() {
    let r = rig();
    let a = random_bytes(1, CS as usize);
    r.write_chunk(0, &a);
    r.run_cut(r.last_seq());

    let t = TamperStore::new(r.store.clone());
    t.cached_miss.store(true, Ordering::SeqCst);
    r.write(0, &random_bytes(2, BLOCK));
    let cut = r.cut(r.last_seq());
    let out = r.destage_via(&cut, &t).expect("a cold base read may fetch");
    assert_eq!(
        t.cached_reads.load(Ordering::SeqCst),
        0,
        "the base is not read through the cached seam"
    );
    assert!(t.reads() >= 1, "the base was read");
    r.finish(&cut, out);
}
