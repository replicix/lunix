//! Unit tests of open, insert, checkpoint and the recovery scan over the real
//! file system. Crash points, power loss and the read side are in
//! `tests/miss_slab*.rs`.

use std::sync::Arc;

use super::entry::{Key, Kind, ENTRY_HEADER_LEN};
use super::file::FILE_HEADER_LEN;
use super::io::OsIo;
use super::*;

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

fn open(dir: &Path) -> Slab {
    Slab::open(Arc::new(OsIo), dir, cfg()).expect("open")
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
    );
    assert!(matches!(r, Err(Error::Invalid { .. })));
}
