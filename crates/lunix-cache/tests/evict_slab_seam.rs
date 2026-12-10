//! The slab seams of M12: `entries_by_age`, `maintain_step_forced` (Fable S6:
//! the trigger and the bound on the copy) and the stale checkpoint of carry 15.

mod miss_common;

use std::path::Path;
use std::sync::Arc;

use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::slab::{InsertOutcome, Maintained, Slab};
use lunix_iface::space::SpaceGate;
use miss_common::*;

/// Bytes of an entry with a 100 byte payload part.
const E: u64 = EH + OVH as u64 + 100;
/// Entries a file holds.
const PER_FILE: u64 = 6;

fn k(i: u32) -> Key {
    Key {
        kind: Kind::Data,
        seg: u64::from(1 + i / 6),
        off: (i % 6) * 4096,
        clen: 100,
    }
}

fn file_len() -> u64 {
    PER_FILE * E + FH
}

fn open_on(disk: &MemDisk, space: Arc<lunix_testkit::space::MemSpace>) -> Slab {
    Slab::open(
        Arc::new(disk.clone()),
        Path::new("/vol"),
        cfg(file_len()),
        space,
    )
    .expect("open the slab")
}

fn open(disk: &MemDisk) -> Slab {
    open_on(disk, roomy())
}

fn put(s: &Slab, keys: impl IntoIterator<Item = Key>) {
    for key in keys {
        assert_eq!(s.insert(key, &payload(&key)), InsertOutcome::Stored);
    }
}

/// Two full files (keys 0..6, 6..12) and a third that holds keys 12 and 13 and
/// takes the appends.
fn three_files(disk: &MemDisk) -> Slab {
    let s = open(disk);
    put(&s, (0..14).map(k));
    assert_eq!(s.file_numbers().len(), 3, "the fixture has three files");
    s
}

fn keys_of(s: &Slab) -> Vec<Key> {
    s.entries_by_age().into_iter().map(|(key, _)| key).collect()
}

#[test]
fn entries_by_age_is_insertion_order_with_entry_bytes() {
    let disk = MemDisk::new();
    let s = three_files(&disk);
    let got = s.entries_by_age();
    assert_eq!(got.len(), 14, "every entry is listed");
    assert_eq!(got, (0..14).map(|i| (k(i), E)).collect::<Vec<_>>());

    // A removed entry is gone, and a key inserted again is the newest.
    assert!(s.remove(&k(3)));
    assert!(s.remove(&k(7)));
    put(&s, [k(3)]);
    let want: Vec<Key> = (0..14)
        .filter(|i| *i != 3 && *i != 7)
        .chain([3])
        .map(k)
        .collect();
    assert_eq!(keys_of(&s), want);

    // The same order after a restart.
    s.flush().expect("flush");
    drop(s);
    let again = open(&disk);
    assert_eq!(keys_of(&again), want);
}

#[test]
fn entries_by_age_gives_a_rewrite_the_age_of_its_copy() {
    let disk = MemDisk::new();
    let s = three_files(&disk);
    assert!(s.remove(&k(0)));
    let step = s.maintain_step_forced(E, u64::MAX).expect("forced step");
    assert!(matches!(
        step,
        Maintained::Rewritten {
            file: 1,
            kept: 5,
            ..
        }
    ));
    // Keys 1..6 were copied to a new file: they now come after everything that
    // was not, in their own order.
    let want: Vec<Key> = (6..14).chain(1..6).map(k).collect();
    assert_eq!(keys_of(&s), want);
}

/// The case the 25 % rule never reaches: every file keeps most of its entries.
#[test]
fn forced_step_frees_a_file_the_quarter_rule_leaves() {
    let disk = MemDisk::new();
    let gate = roomy();
    let s = open_on(&disk, gate.clone());
    put(&s, (0..14).map(k));
    assert!(s.remove(&k(0)));
    assert_eq!(
        s.maintain_step().expect("plain step"),
        Maintained::Idle,
        "5 of 6 entries are live: the plain step does nothing"
    );
    let before = s.stats();
    let used = gate.snapshot().used();

    let step = s.maintain_step_forced(E, u64::MAX).expect("forced step");
    assert_eq!(
        step,
        Maintained::Rewritten {
            file: 1,
            new_file: 4,
            kept: 5,
            dropped: 0
        }
    );
    let after = s.stats();
    assert_eq!(before.file_bytes - after.file_bytes, E, "one entry freed");
    assert_eq!(
        used - gate.snapshot().used(),
        E,
        "and given back to the gate"
    );
    assert_eq!(after.live_bytes, before.live_bytes, "no live byte is lost");
    assert_eq!(after.rewrite_kept, 5);
    // The bytes of what was kept are still served.
    for i in 1..14 {
        assert_eq!(get(&s, &k(i)), Some(payload(&k(i))), "key {i}");
    }
    assert_eq!(get(&s, &k(0)), None);
}

/// The bound on the copy: only what frees something, and only as asked.
#[test]
fn forced_step_does_not_copy_a_file_with_nothing_dead() {
    let disk = MemDisk::new();
    let s = three_files(&disk);
    let before = s.stats();
    assert_eq!(
        s.maintain_step_forced(1 << 20, u64::MAX).expect("forced"),
        Maintained::Idle
    );
    let after = s.stats();
    assert_eq!(after.rewrites, 0);
    assert_eq!(
        after.payload_reads, before.payload_reads,
        "nothing was read"
    );
    assert_eq!(after.file_bytes, before.file_bytes);
    assert_eq!(after.files, before.files);
}

#[test]
fn forced_step_with_nothing_needed_copies_nothing() {
    let disk = MemDisk::new();
    let s = three_files(&disk);
    assert!(s.remove(&k(0)));
    assert!(s.remove(&k(6)));
    let before = s.stats();
    assert_eq!(
        s.maintain_step_forced(0, u64::MAX).expect("forced"),
        Maintained::Idle
    );
    let after = s.stats();
    assert_eq!(after.rewrites, 0);
    assert_eq!(after.payload_reads, before.payload_reads);
    assert_eq!(after.file_bytes, before.file_bytes);
    // The same slab, asked for one byte, does move one file.
    assert!(matches!(
        s.maintain_step_forced(1, u64::MAX).expect("forced"),
        Maintained::Rewritten { .. }
    ));
    assert_eq!(s.stats().rewrites, 1, "one step copies one file");
}

#[test]
fn forced_step_takes_the_sparsest_file_first() {
    let disk = MemDisk::new();
    let s = three_files(&disk);
    // File 1 loses one entry, file 2 loses three.
    assert!(s.remove(&k(0)));
    for i in 6..9 {
        assert!(s.remove(&k(i)));
    }
    let first = s.maintain_step_forced(1, u64::MAX).expect("first");
    assert!(
        matches!(
            first,
            Maintained::Rewritten {
                file: 2,
                kept: 3,
                ..
            }
        ),
        "{first:?}"
    );
    let second = s.maintain_step_forced(1, u64::MAX).expect("second");
    assert!(
        matches!(
            second,
            Maintained::Rewritten {
                file: 1,
                kept: 5,
                ..
            }
        ),
        "{second:?}"
    );
    assert_eq!(
        s.maintain_step_forced(1, u64::MAX).expect("third"),
        Maintained::Idle
    );
}

#[test]
fn forced_step_deletes_an_empty_file_before_it_copies() {
    let disk = MemDisk::new();
    let s = three_files(&disk);
    for i in 0..6 {
        assert!(s.remove(&k(i)));
    }
    assert!(s.remove(&k(6)));
    assert_eq!(
        s.maintain_step_forced(1, u64::MAX).expect("first"),
        Maintained::Deleted { file: 1 }
    );
    assert!(matches!(
        s.maintain_step_forced(1, u64::MAX).expect("second"),
        Maintained::Rewritten { file: 2, .. }
    ));
}

#[test]
fn forced_step_never_touches_the_file_that_takes_appends() {
    let disk = MemDisk::new();
    let s = open(&disk);
    put(&s, (0..8).map(k));
    assert_eq!(s.file_numbers().len(), 2);
    // File 2 takes the appends; both its entries go.
    assert!(s.remove(&k(6)));
    assert!(s.remove(&k(7)));
    assert_eq!(
        s.maintain_step_forced(1, u64::MAX).expect("forced"),
        Maintained::Idle
    );
    assert_eq!(s.file_numbers().len(), 2, "nothing was deleted");
}

/// Carry 15 (review 30 N6): a recovery that cut a file below its checkpoint
/// and could not write a new checkpoint must not leave the old one.
#[test]
fn a_failed_recovery_checkpoint_removes_the_stale_one() {
    let disk = MemDisk::new();
    {
        let s = three_files(&disk);
        s.flush().expect("flush");
        assert!(
            disk.read("slab.idx").is_some(),
            "the fixture has a checkpoint"
        );
    }
    // Slab file 1 loses its last two entries and a part of a third.
    disk.damage("slab-00000001", |b| {
        let keep = usize::try_from(FH + 3 * E + 10).expect("len");
        b.truncate(keep);
    });
    disk.fail_writes(true);
    let s = open(&disk);
    assert!(s.stats().truncations > 0, "the recovery truncated a file");
    assert!(
        disk.read("slab.idx").is_none(),
        "the old checkpoint names bytes that are gone"
    );
    drop(s);

    // The next start, with a healthy disk, scans and serves exact bytes only.
    disk.fail_writes(false);
    let s = open(&disk);
    let mut served = 0;
    for i in 0..14 {
        if let Some(b) = get(&s, &k(i)) {
            assert_eq!(b, payload(&k(i)), "key {i}");
            served += 1;
        }
    }
    assert_eq!(served, 3 + 6 + 2, "what survived is served");
}
