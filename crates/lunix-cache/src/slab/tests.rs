//! Unit tests of open, insert, checkpoint and the recovery scan over the real
//! file system. Crash points, power loss and the read side are in
//! `tests/miss_slab*.rs`.

use std::sync::Arc;

use super::entry::{Key, Kind, ENTRY_HEADER_LEN};
use super::file::FILE_HEADER_LEN;
use super::io::OsIo;
use super::*;
use lunix_format::TimeMs;
use lunix_iface::clock::ManualClock;
use lunix_testkit::space::{MemSpace, MemSpaceConfig};

const OVH: u32 = 68;
const CLEN: u32 = 100;
const ENTRY: u64 = ENTRY_HEADER_LEN as u64 + OVH as u64 + CLEN as u64;

fn key(i: u32) -> Key {
    Key {
        kind: Kind::Data,
        seg: 3,
        off: i * 4096,
        clen: CLEN,
    }
}

fn payload(i: u32) -> Vec<u8> {
    vec![u8::try_from(i % 251).expect("small"); (OVH + CLEN) as usize]
}

fn cfg() -> SlabConfig {
    // Room for the header and four entries.
    SlabConfig::new(OVH).with_file_len(FILE_HEADER_LEN + 4 * ENTRY)
}

fn gate() -> Arc<MemSpace> {
    MemSpace::new(
        MemSpaceConfig::new(1 << 30),
        Arc::new(ManualClock::new(TimeMs(0))),
    )
}

fn open(dir: &Path) -> Slab {
    open_with(dir, gate())
}

fn open_with(dir: &Path, gate: Arc<MemSpace>) -> Slab {
    Slab::open(Arc::new(OsIo), dir, cfg(), gate).expect("open")
}

fn cached(g: &MemSpace) -> u64 {
    g.snapshot().by_kind[SpaceKind::Cache.index()]
}

fn put(s: &Slab, range: std::ops::Range<u32>) {
    for i in range {
        assert_eq!(s.insert(key(i), &payload(i)), InsertOutcome::Stored, "{i}");
    }
}

fn have(s: &Slab, range: std::ops::Range<u32>) -> bool {
    range.clone().count() > 0 && range.into_iter().all(|i| s.contains(&key(i)))
}

fn cache(dir: &Path) -> PathBuf {
    dir.join(CACHE_DIR)
}

#[test]
fn a_fresh_slab_is_empty_and_creates_the_directory() {
    let dir = tempfile::tempdir().expect("tmp");
    let s = open(dir.path());
    assert!(cache(dir.path()).is_dir());
    assert_eq!(s.stats().entries, 0);
    assert!(s.file_numbers().is_empty());
}

#[test]
fn insert_indexes_rolls_and_refuses_what_does_not_fit() {
    let dir = tempfile::tempdir().expect("tmp");
    let s = open(dir.path());
    put(&s, 0..10);
    assert_eq!(s.file_numbers(), [1, 2, 3]);
    assert!(have(&s, 0..10));
    assert_eq!(s.insert(key(3), &payload(3)), InsertOutcome::AlreadyThere);
    assert_eq!(s.insert(key(50), &[0u8; 5]), InsertOutcome::Rejected);
    let big = Key {
        clen: 10_000,
        ..key(60)
    };
    assert_eq!(
        s.insert(big, &vec![0u8; 10_000 + OVH as usize]),
        InsertOutcome::Rejected
    );
    let st = s.stats();
    assert_eq!((st.entries, st.inserts, st.inserts_rejected), (10, 10, 2));
    assert_eq!(st.live_bytes, 10 * ENTRY);
    assert!(!s.contains(&key(50)));
}

#[test]
fn a_clean_shutdown_restarts_from_the_checkpoint_without_a_scan() {
    let dir = tempfile::tempdir().expect("tmp");
    let before = {
        let s = open(dir.path());
        put(&s, 0..10);
        s.shutdown().expect("shutdown");
        assert_eq!(s.insert(key(99), &payload(99)), InsertOutcome::Rejected);
        s.stats()
    };
    let s = open(dir.path());
    let after = s.stats();
    assert!(have(&s, 0..10));
    assert_eq!(after.header_reads, 0, "a good checkpoint needs no scan");
    assert_eq!(after.bad_checkpoints, 0);
    assert_eq!(
        (
            after.entries,
            after.live_bytes,
            after.file_bytes,
            after.files
        ),
        (
            before.entries,
            before.live_bytes,
            before.file_bytes,
            before.files
        )
    );
}

#[test]
fn the_tail_after_the_checkpoint_is_found_by_a_header_only_scan() {
    let dir = tempfile::tempdir().expect("tmp");
    {
        let s = open(dir.path());
        put(&s, 0..6);
        s.flush().expect("flush");
        // Still the second file (four entries fit): no roll, no checkpoint.
        put(&s, 6..8);
        // No shutdown: the last two are only in the file tail.
    }
    let s = open(dir.path());
    assert!(have(&s, 0..8));
    assert_eq!(
        s.stats().header_reads,
        2,
        "only the tail's headers are read"
    );
}

#[test]
fn a_bad_checkpoint_falls_back_to_scanning_every_file_and_is_replaced() {
    let dir = tempfile::tempdir().expect("tmp");
    {
        let s = open(dir.path());
        put(&s, 0..10);
        s.shutdown().expect("shutdown");
    }
    let idx = cache(dir.path()).join(INDEX_FILE);
    let mut bytes = std::fs::read(&idx).expect("idx");
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&idx, &bytes).expect("write");
    {
        let s = open(dir.path());
        assert!(have(&s, 0..10));
        let st = s.stats();
        assert_eq!((st.bad_checkpoints, st.header_reads), (1, 10));
    }
    let s = open(dir.path());
    assert_eq!(s.stats().bad_checkpoints, 0, "the scan wrote a good one");
    assert_eq!(s.stats().header_reads, 0);
    assert!(have(&s, 0..10));
}

#[test]
fn a_missing_checkpoint_is_a_scan() {
    let dir = tempfile::tempdir().expect("tmp");
    {
        let s = open(dir.path());
        put(&s, 0..7);
        s.shutdown().expect("shutdown");
    }
    std::fs::remove_file(cache(dir.path()).join(INDEX_FILE)).expect("rm");
    let s = open(dir.path());
    assert!(have(&s, 0..7));
    assert_eq!(s.stats().header_reads, 7);
    assert_eq!(s.stats().bad_checkpoints, 0);
}

#[test]
fn a_stale_checkpoint_temp_file_is_removed_at_open() {
    let dir = tempfile::tempdir().expect("tmp");
    drop(open(dir.path()));
    let tmp = cache(dir.path()).join("slab.idx.tmp");
    std::fs::write(&tmp, b"half a checkpoint").expect("write");
    let s = open(dir.path());
    assert!(!tmp.exists());
    assert_eq!(s.stats().entries, 0);
}

#[test]
fn a_file_with_a_bad_header_is_removed_and_its_number_stays_spent() {
    let dir = tempfile::tempdir().expect("tmp");
    {
        let s = open(dir.path());
        put(&s, 0..2);
        s.shutdown().expect("shutdown");
    }
    let f = cache(dir.path()).join(file::file_name(1));
    let mut b = std::fs::read(&f).expect("file");
    b[0] ^= 1;
    std::fs::write(&f, b).expect("write");
    let s = open(dir.path());
    assert!(!f.exists());
    assert_eq!(s.stats().bad_files, 1);
    assert_eq!(s.stats().entries, 0);
    put(&s, 0..1);
    assert_eq!(s.file_numbers(), [2], "number 1 is not reused");
}

#[test]
fn a_scan_that_stops_short_truncates_the_file_before_anything_is_appended() {
    let dir = tempfile::tempdir().expect("tmp");
    let f = cache(dir.path()).join(file::file_name(1));
    {
        let s = open(dir.path());
        put(&s, 0..2);
        s.flush().expect("flush");
    }
    let good = std::fs::metadata(&f).expect("meta").len();
    // A torn append after the checkpoint: half a header, then garbage.
    let mut b = std::fs::read(&f).expect("file");
    b.extend_from_slice(&[0xAB; 20]);
    std::fs::write(&f, &b).expect("write");
    {
        let s = open(dir.path());
        assert_eq!(
            std::fs::metadata(&f).expect("meta").len(),
            good,
            "truncated at open"
        );
        assert_eq!(s.stats().truncations, 1);
        assert!(have(&s, 0..2));
        put(&s, 2..3);
        assert_eq!(
            s.file_numbers(),
            [1],
            "the append continued in the same file"
        );
    }
    // The next start has to find the new entry by scanning the whole file:
    // it can only if nothing sits behind garbage.
    std::fs::remove_file(cache(dir.path()).join(INDEX_FILE)).expect("rm");
    let s = open(dir.path());
    assert!(have(&s, 0..3));
}

#[test]
fn a_file_shorter_than_the_checkpoint_drops_the_entries_it_lost() {
    let dir = tempfile::tempdir().expect("tmp");
    let f = cache(dir.path()).join(file::file_name(1));
    {
        let s = open(dir.path());
        put(&s, 0..4);
        s.shutdown().expect("shutdown");
    }
    // Lose the last two entries and half of the one before.
    let keep = FILE_HEADER_LEN + ENTRY + ENTRY / 2;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&f)
        .expect("open");
    file.set_len(keep).expect("trunc");
    let s = open(dir.path());
    // Entry 1 is cut in half: its header is whole but the checkpoint's bound
    // (the file's length) does not cover it.
    assert!(s.contains(&key(0)));
    assert!(!s.contains(&key(1)) && !s.contains(&key(2)) && !s.contains(&key(3)));
    assert_eq!(s.stats().dropped_records, 3);
    assert_eq!(s.stats().entries, 1);
    // The half entry is cut off, so an append does not land behind it.
    assert_eq!(
        std::fs::metadata(&f).expect("meta").len(),
        FILE_HEADER_LEN + ENTRY
    );
    assert_eq!(s.stats().truncations, 1);
    put(&s, 10..11);
    drop(s);
    std::fs::remove_file(cache(dir.path()).join(INDEX_FILE)).expect("rm");
    let s = open(dir.path());
    assert!(s.contains(&key(0)) && s.contains(&key(10)));
}

#[test]
fn file_numbers_are_never_reused_even_when_the_newest_file_is_gone() {
    let dir = tempfile::tempdir().expect("tmp");
    {
        let s = open(dir.path());
        put(&s, 0..6);
        assert_eq!(s.file_numbers(), [1, 2]);
        s.shutdown().expect("shutdown");
    }
    std::fs::remove_file(cache(dir.path()).join(file::file_name(2))).expect("rm");
    let s = open(dir.path());
    assert_eq!(s.file_numbers(), [1]);
    put(&s, 100..105);
    assert_eq!(s.file_numbers(), [1, 3, 4], "the checkpoint remembers 2");
}

#[test]
fn an_unreadable_slab_directory_entry_is_ignored() {
    let dir = tempfile::tempdir().expect("tmp");
    std::fs::create_dir_all(cache(dir.path())).expect("dir");
    std::fs::write(cache(dir.path()).join("notes.txt"), b"x").expect("write");
    std::fs::write(cache(dir.path()).join("inventory"), b"x").expect("write");
    let s = open(dir.path());
    put(&s, 0..1);
    assert!(cache(dir.path()).join("notes.txt").exists());
    assert!(cache(dir.path()).join("inventory").exists());
}

#[test]
fn a_file_length_without_room_for_an_entry_is_refused() {
    let dir = tempfile::tempdir().expect("tmp");
    let r = Slab::open(
        Arc::new(OsIo),
        dir.path(),
        SlabConfig::new(OVH).with_file_len(FILE_HEADER_LEN + ENTRY_HEADER_LEN as u64),
        gate(),
    );
    assert!(matches!(r, Err(Error::Invalid { .. })));
}

fn get(s: &Slab, i: u32) -> Option<Vec<u8>> {
    let mut out = vec![0xEE; 3];
    s.get(&key(i), &mut out).then_some(out)
}

fn flip(path: &Path, at: u64) {
    let mut b = std::fs::read(path).expect("file");
    b[usize::try_from(at).expect("at")] ^= 0x01;
    std::fs::write(path, b).expect("write");
}

#[test]
fn get_serves_the_stored_payload_and_counts() {
    let dir = tempfile::tempdir().expect("tmp");
    let s = open(dir.path());
    put(&s, 0..6);
    for i in 0..6 {
        assert_eq!(get(&s, i), Some(payload(i)), "{i}");
    }
    let mut out = vec![9u8; 2];
    assert!(!s.get(&key(40), &mut out));
    assert_eq!(out, [9, 9], "a miss leaves the buffer alone");
    let st = s.stats();
    assert_eq!((st.hits, st.misses, st.payload_reads), (6, 1, 6));
    assert_eq!((st.bad_entries, st.read_errors), (0, 0));
}

#[test]
fn a_flipped_byte_anywhere_in_an_entry_is_never_served_and_the_entry_is_dropped() {
    let dir = tempfile::tempdir().expect("tmp");
    let f = cache(dir.path()).join(file::file_name(1));
    // Every byte of the header and a spread of payload bytes.
    let mut offsets: Vec<u64> = (0..ENTRY_HEADER_LEN as u64).collect();
    offsets.extend(
        (0..(OVH + CLEN) as u64)
            .step_by(7)
            .map(|o| ENTRY_HEADER_LEN as u64 + o),
    );
    for off in offsets {
        let s = open(dir.path());
        put(&s, 0..1);
        s.flush().expect("flush");
        flip(&f, FILE_HEADER_LEN + off);
        assert_eq!(get(&s, 0), None, "a flip at entry byte {off} was served");
        let st = s.stats();
        assert_eq!(
            (st.bad_entries, st.hits, st.entries),
            (1, 0, 0),
            "byte {off}"
        );
        drop(s);
        std::fs::remove_dir_all(cache(dir.path())).expect("reset");
    }
}

#[test]
fn a_dropped_entry_stays_dropped_after_a_restart() {
    let dir = tempfile::tempdir().expect("tmp");
    let f = cache(dir.path()).join(file::file_name(1));
    {
        let s = open(dir.path());
        put(&s, 0..2);
        s.flush().expect("flush");
        flip(&f, FILE_HEADER_LEN + ENTRY_HEADER_LEN as u64 + 3);
        assert_eq!(get(&s, 0), None);
        assert_eq!(s.stats().tombstones_written, 1);
    }
    let s = open(dir.path());
    // The checkpoint still names it; the tombstone ends it at the first read.
    assert_eq!(get(&s, 0), None);
    assert!(!s.contains(&key(0)));
    assert_eq!(get(&s, 1), Some(payload(1)));
}

#[test]
fn remove_and_remove_segment_settle_the_live_counters() {
    let dir = tempfile::tempdir().expect("tmp");
    let s = open(dir.path());
    put(&s, 0..4);
    let other = Key { seg: 4, ..key(0) };
    assert_eq!(s.insert(other, &payload(0)), InsertOutcome::Stored);
    let node = Key::node(3, 0, 200);
    assert_eq!(s.insert(node, &[5u8; 200]), InsertOutcome::Stored);
    let before = s.stats();
    assert_eq!(before.live_bytes, 5 * ENTRY + ENTRY_HEADER_LEN as u64 + 200);
    assert!(s.remove(&key(1)));
    assert!(!s.remove(&key(1)), "already gone");
    assert!(!s.remove(&key(77)));
    let st = s.stats();
    assert_eq!((st.entries, st.live_bytes), (5, before.live_bytes - ENTRY));
    assert_eq!(
        st.file_bytes, before.file_bytes,
        "dead bytes stay until a rewrite"
    );
    // Segment 3 holds key(0), (2), (3) as data and the node.
    assert_eq!(s.remove_segment(3), 4);
    assert!(s.contains(&other));
    assert_eq!(s.stats().entries, 1);
    assert_eq!(s.stats().live_bytes, ENTRY);
    assert_eq!(s.remove_segment(3), 0);
}

#[test]
fn removed_entries_stay_removed_whichever_way_the_restart_finds_them() {
    for variant in ["checkpoint_after", "tombstone_in_the_tail", "full_scan"] {
        let dir = tempfile::tempdir().expect("tmp");
        {
            let s = open(dir.path());
            put(&s, 0..3);
            if variant == "tombstone_in_the_tail" {
                s.flush().expect("flush");
            }
            put(&s, 3..4);
            if variant != "tombstone_in_the_tail" {
                s.flush().expect("flush");
            }
            assert!(s.remove(&key(1)));
            assert!(s.remove(&key(3)));
            if variant == "checkpoint_after" {
                s.flush().expect("flush");
            }
        }
        if variant == "full_scan" {
            std::fs::remove_file(cache(dir.path()).join(INDEX_FILE)).expect("rm");
        }
        let s = open(dir.path());
        let before = s.stats().entries;
        // A checkpoint taken before a removal still names the entry, and the
        // tombstone ends it at the first read; one taken after, and a scan,
        // never index it.
        assert_eq!(
            before,
            if variant == "tombstone_in_the_tail" {
                3
            } else {
                2
            },
            "{variant}"
        );
        assert_eq!(get(&s, 1), None, "{variant}");
        assert_eq!(get(&s, 3), None, "{variant}");
        assert_eq!(get(&s, 0), Some(payload(0)), "{variant}");
        assert_eq!(get(&s, 2), Some(payload(2)), "{variant}");
        assert!(!s.contains(&key(1)) && !s.contains(&key(3)), "{variant}");
        assert_eq!(s.stats().entries, 2, "{variant}");
        assert_eq!(s.stats().live_bytes, 2 * ENTRY, "{variant}");
    }
}

#[test]
fn the_ledger_holds_the_bytes_of_the_files() {
    let dir = tempfile::tempdir().expect("tmp");
    let g = gate();
    let s = open_with(dir.path(), Arc::clone(&g));
    assert_eq!(cached(&g), 0);
    put(&s, 0..9);
    assert_eq!(
        cached(&g),
        s.stats().file_bytes,
        "inserts, including the rolls"
    );
    assert!(s.remove(&key(2)));
    assert_eq!(cached(&g), s.stats().file_bytes, "dead bytes stay charged");
    assert_eq!(s.insert(key(2), &[0u8; 3]), InsertOutcome::Rejected);
    assert_eq!(
        cached(&g),
        s.stats().file_bytes,
        "a rejected insert charges nothing"
    );
    s.shutdown().expect("shutdown");
    let fresh = gate();
    let again = open_with(dir.path(), Arc::clone(&fresh));
    assert_eq!(
        cached(&fresh),
        again.stats().file_bytes,
        "open charges what exists"
    );
}

#[test]
fn a_gate_that_refuses_skips_the_insert_and_charges_nothing() {
    let dir = tempfile::tempdir().expect("tmp");
    // Room for two entries and the first file's header, not three.
    let g = MemSpace::new(
        MemSpaceConfig::new(FILE_HEADER_LEN + 2 * ENTRY),
        Arc::new(ManualClock::new(TimeMs(0))),
    );
    let s = open_with(dir.path(), Arc::clone(&g));
    put(&s, 0..2);
    assert_eq!(s.insert(key(2), &payload(2)), InsertOutcome::NoSpace);
    let st = s.stats();
    assert_eq!((st.entries, st.insert_skipped_space), (2, 1));
    assert_eq!(cached(&g), FILE_HEADER_LEN + 2 * ENTRY);
    assert_eq!(st.file_bytes, cached(&g));
    assert!(!s.contains(&key(2)));
}

/// A node key and its payload of `len` bytes.
fn node(seg: u64, off: u32, len: u32) -> (Key, Vec<u8>) {
    (
        Key::node(seg, off, len),
        vec![u8::try_from(off % 251).expect("small"); len as usize],
    )
}

/// A file that fills exactly (`FILE_LEN`): a live node of `x` bytes and a
/// dead one that takes the rest, then a second file that takes the appends.
const FILE_LEN: u64 = 544;

fn sparse_case(dir: &Path, gate: Arc<MemSpace>, x: u32) -> (Slab, Key, Key) {
    let s = Slab::open(
        Arc::new(OsIo),
        dir,
        SlabConfig::new(OVH).with_file_len(FILE_LEN),
        gate,
    )
    .expect("open");
    let (a, pa) = node(1, 0, x);
    let (b, pb) = node(1, 1000, 456 - x);
    assert_eq!(s.insert(a, &pa), InsertOutcome::Stored);
    assert_eq!(s.insert(b, &pb), InsertOutcome::Stored);
    let (c, pc) = node(2, 0, 100);
    assert_eq!(s.insert(c, &pc), InsertOutcome::Stored);
    assert_eq!(s.file_numbers(), [1, 2], "the first file is exactly full");
    assert!(s.remove(&b));
    (s, a, c)
}

#[test]
fn a_file_is_rewritten_below_a_quarter_live_and_not_at_or_above() {
    for (x, rewritten) in [(99u32, true), (100, false), (101, false)] {
        let dir = tempfile::tempdir().expect("tmp");
        let (s, a, _) = sparse_case(dir.path(), gate(), x);
        let st = s.stats();
        assert_eq!(
            st.file_bytes,
            FILE_LEN + FILE_HEADER_LEN + ENTRY_HEADER_LEN as u64 + 100
        );
        let r = s.maintain_step().expect("step");
        assert_eq!(
            matches!(r, Maintained::Rewritten { .. }),
            rewritten,
            "x = {x}: {r:?}"
        );
        let mut out = Vec::new();
        assert!(s.get(&a, &mut out), "x = {x}: the live entry is served");
        assert_eq!(out, node(1, 0, x).1);
    }
}

#[test]
fn a_rewrite_moves_live_entries_releases_the_old_file_and_survives_a_restart() {
    let dir = tempfile::tempdir().expect("tmp");
    let g = gate();
    let (s, a, c) = sparse_case(dir.path(), Arc::clone(&g), 99);
    let r = s.maintain_step().expect("step");
    assert_eq!(
        r,
        Maintained::Rewritten {
            file: 1,
            new_file: 3,
            kept: 1,
            dropped: 0
        }
    );
    assert_eq!(s.file_numbers(), [2, 3]);
    assert!(!s.file_path(1).exists());
    let st = s.stats();
    assert_eq!(
        st.file_bytes,
        cached(&g),
        "the old file's bytes are released"
    );
    assert_eq!(
        st.file_bytes,
        2 * FILE_HEADER_LEN + (ENTRY_HEADER_LEN as u64 + 99) + ENTRY_HEADER_LEN as u64 + 100
    );
    assert_eq!((st.rewrites, st.rewrite_kept, st.files_deleted), (1, 1, 1));
    let mut out = Vec::new();
    assert!(s.get(&a, &mut out) && s.get(&c, &mut out));
    assert_eq!(s.maintain_step().expect("step"), Maintained::Idle);
    drop(s);
    let fresh = gate();
    let s = open_with(dir.path(), Arc::clone(&fresh));
    assert!(s.get(&a, &mut out), "the checkpoint names the copy");
    assert_eq!(s.stats().header_reads, 0);
    assert_eq!(s.file_numbers(), [2, 3]);
    assert_eq!(cached(&fresh), s.stats().file_bytes);
}

#[test]
fn a_file_no_entry_names_is_deleted_and_released() {
    let dir = tempfile::tempdir().expect("tmp");
    let g = gate();
    let (s, a, _) = sparse_case(dir.path(), Arc::clone(&g), 99);
    assert!(s.remove(&a));
    let before = s.stats().file_bytes;
    let r = s.maintain_step().expect("step");
    assert_eq!(r, Maintained::Deleted { file: 1 });
    assert_eq!(s.stats().file_bytes, before - FILE_LEN);
    assert_eq!(cached(&g), s.stats().file_bytes);
    assert_eq!(s.file_numbers(), [2]);
    assert_eq!(s.maintain_step().expect("step"), Maintained::Idle);
}

#[test]
fn a_rewrite_does_not_carry_a_bad_entry_over() {
    let dir = tempfile::tempdir().expect("tmp");
    let (s, a, _) = sparse_case(dir.path(), gate(), 99);
    flip(
        &s.file_path(1),
        FILE_HEADER_LEN + ENTRY_HEADER_LEN as u64 + 5,
    );
    let r = s.maintain_step().expect("step");
    assert_eq!(
        r,
        Maintained::Rewritten {
            file: 1,
            new_file: 3,
            kept: 0,
            dropped: 1
        }
    );
    assert!(!s.contains(&a));
    assert_eq!(s.stats().rewrite_dropped, 1);
    // The empty copy is the newest number and stays; it is not copied again.
    assert_eq!(s.maintain_step().expect("step"), Maintained::Idle);
}

#[test]
fn an_empty_newest_file_is_not_rewritten_in_a_loop() {
    let dir = tempfile::tempdir().expect("tmp");
    let (s, a, c) = sparse_case(dir.path(), gate(), 99);
    assert!(s.remove(&a));
    assert!(s.remove(&c));
    let mut steps = 0;
    while s.maintain_step().expect("step") != Maintained::Idle {
        steps += 1;
        assert!(steps < 5, "maintenance does not settle");
    }
    assert!(s.stats().entries == 0);
}
