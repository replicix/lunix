//! Restart after damage and after power loss. A `MemDisk` keeps only what was
//! synced; the power is cut at every I/O call of a workload in turn. Whatever
//! the disk holds, a reopen succeeds, never serves a byte that is not the
//! entry's own, serves what a completed flush made durable, and a lost entry is
//! a miss.

mod miss_common;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use lunix_cache::slab::entry::Key;
use lunix_cache::slab::{InsertOutcome, Maintained, Slab};
use miss_common::*;

const E: u64 = EH + OVH as u64 + 100;

fn ckey(i: u32) -> Key {
    Key {
        seg: u64::from(1 + i / 6),
        off: i * 4096,
        clen: 100,
        ..dkey(0)
    }
}

fn open_disk(disk: &MemDisk, file_len: u64) -> Slab {
    Slab::open(
        Arc::new(disk.clone()),
        Path::new("/vol"),
        cfg(file_len),
        roomy(),
    )
    .expect("open")
}

fn put(s: &Slab, keys: impl IntoIterator<Item = Key>) {
    for k in keys {
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored, "{k:?}");
    }
}

fn exact(s: &Slab, keys: impl IntoIterator<Item = Key>) -> usize {
    keys.into_iter()
        .filter(|k| {
            let got = get(s, k);
            assert!(
                got.as_ref().is_none_or(|b| *b == payload(k)),
                "{k:?} served wrong bytes"
            );
            got.is_some()
        })
        .count()
}

#[test]
fn a_checkpoint_never_names_bytes_a_power_loss_takes() {
    let disk = MemDisk::new();
    {
        let s = open_disk(&disk, 6 * E + FH);
        put(&s, (0..14).map(ckey));
        s.flush().expect("flush");
    }
    disk.crash();
    let s = open_disk(&disk, 6 * E + FH);
    assert_eq!(s.stats().payload_reads, 0, "reopening reads no payload");
    assert_eq!(s.stats().dropped_records, 0);
    assert_eq!(
        exact(&s, (0..14).map(ckey)),
        14,
        "what a flush covered is durable"
    );
}

#[test]
fn an_unflushed_tail_is_a_cold_miss_after_a_power_loss() {
    let disk = MemDisk::new();
    {
        let s = open_disk(&disk, 6 * E + FH);
        put(&s, (0..8).map(ckey));
        s.flush().expect("flush");
        put(&s, (8..10).map(ckey));
    }
    disk.crash();
    let s = open_disk(&disk, 6 * E + FH);
    assert_eq!(exact(&s, (0..8).map(ckey)), 8);
    // The tail may or may not have reached the disk; whatever did is exact.
    exact(&s, (8..10).map(ckey));
    put(&s, [ckey(40)]);
    s.flush().expect("flush");
    disk.crash();
    let s = open_disk(&disk, 6 * E + FH);
    assert_eq!(exact(&s, [ckey(0), ckey(7), ckey(40)]), 3);
}

#[test]
fn checkpoint_names_lost_bytes() {
    let build = || {
        let disk = MemDisk::new();
        {
            let s = open_disk(&disk, 100 * E);
            put(&s, (0..8).map(ckey));
            s.shutdown().expect("shutdown");
        }
        disk
    };
    let file = "slab-00000001";
    let at = |i: u64| usize::try_from(FH + i * E).expect("at");

    // Cut below valid_len, in the middle of the fourth entry.
    let disk = build();
    disk.damage(file, |b| b.truncate(at(3) + 50));
    let s = open_disk(&disk, 100 * E);
    assert_eq!(exact(&s, (0..8).map(ckey)), 3);
    assert_eq!(s.stats().dropped_records, 5);
    assert_eq!(s.stats().entries, 3);
    put(&s, [ckey(20)]);
    s.shutdown().expect("shutdown");
    let s = open_disk(&disk, 100 * E);
    assert_eq!(exact(&s, [ckey(0), ckey(2), ckey(20)]), 3);

    // The length is right and the bytes are gone: zeros where an entry was.
    let disk = build();
    disk.damage(file, |b| b[at(4)..at(5)].fill(0));
    let s = open_disk(&disk, 100 * E);
    assert_eq!(
        exact(&s, (0..8).map(ckey)),
        7,
        "exactly the zeroed entry is lost"
    );
    assert_eq!(s.stats().bad_entries, 1);

    // Zeros over the whole tail.
    let disk = build();
    disk.damage(file, |b| {
        let n = b.len();
        b[at(2)..n].fill(0);
    });
    let s = open_disk(&disk, 100 * E);
    assert_eq!(s.stats().bad_entries, 0, "no entry is read at open");
    assert_eq!(exact(&s, (0..8).map(ckey)), 2);
    assert_eq!(
        s.stats().bad_entries,
        6,
        "each is found bad by the read that would serve it"
    );

    // The file is gone altogether.
    let disk = build();
    disk.damage(file, |b| b.clear());
    let s = open_disk(&disk, 100 * E);
    assert_eq!(exact(&s, (0..8).map(ckey)), 0);
    put(&s, (0..3).map(ckey));
    assert_eq!(exact(&s, (0..3).map(ckey)), 3);
}

fn copy_cache(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.join("cache")).expect("dir");
    for e in std::fs::read_dir(from.join("cache")).expect("read_dir") {
        let e = e.expect("entry");
        std::fs::copy(e.path(), to.join("cache").join(e.file_name())).expect("copy");
    }
}

#[test]
fn a_torn_last_entry_cut_at_every_byte_is_never_served_and_never_an_error() {
    let base = tempfile::tempdir().expect("tmp");
    let last = ckey(5);
    let (size, entry) = {
        let s = open_os(base.path(), 1 << 20, roomy());
        put(&s, (0..5).map(ckey));
        s.flush().expect("flush");
        put(&s, [last]);
        (
            std::fs::metadata(base.path().join("cache/slab-00000001"))
                .expect("meta")
                .len(),
            E,
        )
    };
    assert_eq!(size, FH + 6 * E);
    for cut in 0..=entry {
        let dir = tempfile::tempdir().expect("tmp");
        copy_cache(base.path(), dir.path());
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("cache/slab-00000001"))
            .expect("open");
        f.set_len(FH + 5 * E + cut).expect("cut");
        drop(f);
        let s = open_os(dir.path(), 1 << 20, roomy());
        assert_eq!(exact(&s, (0..5).map(ckey)), 5, "cut {cut}");
        let served = get(&s, &last);
        assert_eq!(served.is_some(), cut == entry, "cut {cut}");
        if cut < entry {
            let on_disk = std::fs::metadata(dir.path().join("cache/slab-00000001"))
                .expect("meta")
                .len();
            assert_eq!(
                on_disk,
                FH + 5 * E,
                "cut {cut}: truncated to the last whole entry"
            );
            put(&s, [last]);
            s.shutdown().expect("shutdown");
            let again = open_os(dir.path(), 1 << 20, roomy());
            assert_eq!(get(&again, &last), Some(payload(&last)), "cut {cut}");
        }
    }
}

#[test]
fn scan_stop_truncates_before_append() {
    let dir = tempfile::tempdir().expect("tmp");
    let f = dir.path().join("cache/slab-00000001");
    {
        let s = open_os(dir.path(), 1 << 20, roomy());
        put(&s, (0..3).map(ckey));
        s.flush().expect("flush");
    }
    let good = std::fs::metadata(&f).expect("meta").len();
    let mut b = std::fs::read(&f).expect("file");
    // A garbage run after the last whole entry: the next bytes a scan meets.
    b.extend_from_slice(&[0xAB; 77]);
    std::fs::write(&f, b).expect("write");
    {
        let s = open_os(dir.path(), 1 << 20, roomy());
        assert_eq!(std::fs::metadata(&f).expect("meta").len(), good);
        assert_eq!(s.stats().truncations, 1);
        put(&s, [ckey(9)]);
    }
    // The only way to find ckey(9) now is to scan: it sits right after the
    // last whole entry, not behind the garbage.
    std::fs::remove_file(dir.path().join("cache/slab.idx")).expect("rm");
    let s = open_os(dir.path(), 1 << 20, roomy());
    assert_eq!(exact(&s, [ckey(0), ckey(1), ckey(2), ckey(9)]), 4);
}

#[test]
fn removed_entry_stays_removed_after_restart() {
    for variant in [
        "checkpoint_before",
        "checkpoint_after",
        "no_checkpoint_at_all",
        "power_loss",
    ] {
        let disk = MemDisk::new();
        let len = 100 * E;
        {
            let s = open_disk(&disk, len);
            put(&s, (0..6).map(ckey));
            if variant != "no_checkpoint_at_all" {
                s.flush().expect("flush");
            }
            assert!(s.remove(&ckey(2)));
            assert_eq!(s.remove_segment(1), 5, "{variant}");
            if variant == "checkpoint_after" || variant == "power_loss" {
                s.flush().expect("flush");
            }
        }
        if variant == "power_loss" {
            disk.crash();
        }
        let s = open_disk(&disk, len);
        for i in 0..6 {
            assert_eq!(get(&s, &ckey(i)), None, "{variant}: {i} came back");
        }
        assert_eq!(s.stats().entries, 0, "{variant}");
    }
}

/// What a workload knows to be durable.
#[derive(Default)]
struct Rec {
    present: BTreeSet<Key>,
    /// Present when the last flush returned `Ok`.
    flushed: BTreeSet<Key>,
    inserted_since: BTreeSet<Key>,
    removed_since: BTreeSet<Key>,
    flush_ok: bool,
}

const FILE_LEN: u64 = 6 * E + FH;

/// The workload: rolls files, removes enough for a rewrite and a deletion,
/// flushes twice. Every call may fail once the power is off.
fn workload(s: &Slab, rec: &Mutex<Rec>) {
    let insert = |k: Key| {
        if s.insert(k, &payload(&k)) == InsertOutcome::Stored {
            let mut r = rec.lock().expect("rec");
            r.present.insert(k);
            r.inserted_since.insert(k);
            r.removed_since.remove(&k);
        }
    };
    let remove = |k: Key| {
        let _ = s.remove(&k);
        let mut r = rec.lock().expect("rec");
        r.present.remove(&k);
        r.removed_since.insert(k);
    };
    let flush = || {
        if s.flush().is_ok() {
            let mut r = rec.lock().expect("rec");
            r.flushed = r.present.clone();
            r.inserted_since.clear();
            r.removed_since.clear();
            r.flush_ok = true;
        }
    };
    (0..20).map(ckey).for_each(insert);
    flush();
    // File 1 all removed (deleted), file 2 five of six (rewritten).
    (0..11).map(ckey).for_each(remove);
    (20..26).map(ckey).for_each(insert);
    for _ in 0..4 {
        if matches!(s.maintain_step(), Ok(Maintained::Idle)) {
            break;
        }
    }
    flush();
    (26..30).map(ckey).for_each(insert);
    remove(ckey(13));
    let _ = s.maintain_step();
}

#[test]
fn power_loss_at_every_io_call() {
    // The calls of a whole run.
    let disk = MemDisk::new();
    let s = open_disk(&disk, FILE_LEN);
    workload(&s, &Mutex::new(Rec::default()));
    let total = disk.ops();
    drop(s);
    assert!(
        total > 60,
        "{total} calls: the workload covers rolls, a rewrite and checkpoints"
    );

    for n in 1..=total {
        let disk = MemDisk::new();
        let rec = Mutex::new(Rec::default());
        {
            disk.die_after(n);
            let s = open_disk(&disk, FILE_LEN);
            workload(&s, &rec);
        }
        assert!(disk.is_dead(), "call {n} of {total} was never reached");
        disk.revive();
        let s = open_disk(&disk, FILE_LEN);
        let r = rec.lock().expect("rec");
        let universe: Vec<Key> = (0..30).map(ckey).collect();
        for k in &universe {
            let got = get(&s, k);
            assert!(
                got.as_ref().is_none_or(|b| *b == payload(k)),
                "cut {n}: {k:?} served wrong bytes"
            );
            if r.flushed.contains(k) && !r.removed_since.contains(k) {
                assert!(got.is_some(), "cut {n}: {k:?} was flushed and is gone");
            }
            if r.flush_ok && !r.flushed.contains(k) && !r.inserted_since.contains(k) {
                assert!(
                    got.is_none(),
                    "cut {n}: {k:?} was removed durably and came back"
                );
            }
        }
        // The slab goes on: an insert, a flush, a restart, a rewrite pass.
        let fresh = ckey(60);
        assert_eq!(
            s.insert(fresh, &payload(&fresh)),
            InsertOutcome::Stored,
            "cut {n}"
        );
        while s.maintain_step().expect("step") != Maintained::Idle {}
        s.flush().expect("flush");
        drop(s);
        disk.crash();
        let s = open_disk(&disk, FILE_LEN);
        assert_eq!(get(&s, &fresh), Some(payload(&fresh)), "cut {n}");
    }
}
