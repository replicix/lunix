//! Carry 68 (review 44 E-c, M16 run D entry): a segment on the GC's condemned
//! list is flagged in the index again by the time an open returns, before
//! the first destage lookup can run. The scope's own epoch is ungated by the
//! dedup scope, so only the flag keeps a dedup hit off a segment that GC may
//! delete.
//!
//! * `restart`: the list names a segment the index does not flag (a crash
//!   between the list write and the flag).
//! * `manifest_fallback`: the newest index manifest is damaged and the older
//!   generation (without the flag) is used.
//!
//! No collector step runs between the open and the lookup (manual engine).

#![cfg(feature = "testsupport")]

use std::collections::BTreeMap;

use lunix_format::{ChunkId, ObjId, SegId, TimeMs};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::GcStateStore;
use lunixd::stack::VolumeStack;
use lunixd::testsupport::{close, payload, Driver, Scratch, TestVolume, VolumeBuilder};

const CS: u32 = 16 << 10;

/// Two chunks in two sealed segments: `(volume, victim chunk and segment,
/// bystander chunk and segment)`.
fn volume_with_two_segments(t: &Scratch) -> (TestVolume, (ChunkId, SegId), (ChunkId, SegId)) {
    let vol = VolumeBuilder::new(t.path())
        .manual()
        .chunk_size(CS)
        .size_bytes(8 << 20)
        .create()
        .expect("create");
    let stack = vol.open().expect("open");
    let mut d = Driver::new(&stack).expect("driver");
    for c in 0..2u64 {
        assert!(d
            .write(0, c * u64::from(CS), &payload(100 + c, CS as usize), false)
            .is_ok());
        assert!(d.flush(0).is_ok());
        stack.engine.commit_now(true).expect("commit");
    }
    drop(d);
    let mut found: BTreeMap<SegId, ChunkId> = BTreeMap::new();
    stack
        .index
        .iter_entries(&mut |e| {
            found.entry(e.hint.seg).or_insert(e.id);
        })
        .expect("entries");
    let mut it = found.into_iter();
    let (vs, vc) = it.next().expect("a first segment is indexed");
    let (bs, bc) = it.next().expect("a second segment is indexed");
    close(stack).expect("close");
    (vol, (vc, vs), (bc, bs))
}

/// The GC's list naming `seg`, as a collector that crashed after the list
/// write leaves it.
fn store_list(stack: &VolumeStack, seg: SegId) {
    let mut entries = BTreeMap::new();
    entries.insert(
        ObjectRef::Segment(ObjId::from_raw(seg.raw()).expect("object id")),
        CondemnedEntry {
            condemned_at: TimeMs(1),
            bytes: 1,
        },
    );
    let file = CondemnedList { entries }.to_file().expect("encode list");
    stack.store.store_condemned(&file).expect("store list");
}

fn assert_flagged_before_first_lookup(
    stack: &VolumeStack,
    victim: (ChunkId, SegId),
    bystander: (ChunkId, SegId),
    what: &str,
) {
    assert!(
        stack
            .index
            .get_for_dedup(&bystander.0)
            .expect("lookup")
            .is_some(),
        "{what}: control: the unlisted segment's chunk still dedups"
    );
    assert!(
        stack
            .index
            .condemned()
            .expect("condemned")
            .contains(&victim.1),
        "{what}: the listed segment is flagged when the open returns"
    );
    assert!(
        stack
            .index
            .get_for_dedup(&victim.0)
            .expect("lookup")
            .is_none(),
        "{what}: the first dedup lookup misses the listed segment"
    );
}

#[test]
fn condemned_reflagged_before_first_dedup_lookup_restart() {
    let t = Scratch::new("reflag-restart");
    let (vol, victim, bystander) = volume_with_two_segments(&t);
    // The list is written, the flag never was.
    let stack = vol.open().expect("reopen");
    assert!(
        stack.index.condemned().expect("condemned").is_empty(),
        "the flag is absent before the list is written"
    );
    assert!(stack
        .index
        .get_for_dedup(&victim.0)
        .expect("lookup")
        .is_some());
    store_list(&stack, victim.1);
    close(stack).expect("close");
    let stack = vol.open().expect("restart");
    assert_flagged_before_first_lookup(&stack, victim, bystander, "restart");
    close(stack).expect("close");
}

#[test]
fn condemned_reflagged_before_first_dedup_lookup_manifest_fallback() {
    let t = Scratch::new("reflag-fallback");
    let (vol, victim, bystander) = volume_with_two_segments(&t);
    let stack = vol.open().expect("reopen");
    stack.index.mark_condemned(victim.1).expect("flag");
    store_list(&stack, victim.1);
    close(stack).expect("close");
    // The newest manifest is damaged: the open falls back to the previous
    // generation, which has no flag.
    let manifest = vol.voldir.join("index").join("manifest");
    assert!(manifest.exists(), "the newest manifest exists");
    assert!(
        vol.voldir.join("index").join("manifest.prev").exists(),
        "the previous manifest exists"
    );
    std::fs::write(&manifest, b"damaged").expect("damage the manifest");
    let stack = vol.open().expect("restart");
    assert!(
        stack.index.open_report().fell_back,
        "the open fell back to the previous manifest"
    );
    assert_flagged_before_first_lookup(&stack, victim, bystander, "manifest fallback");
    close(stack).expect("close");
}
