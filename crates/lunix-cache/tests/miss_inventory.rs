//! The inventory: the file codec, a bad file as an empty inventory, durable
//! changes (power loss at every I/O call), `forget` that stays forgotten, and
//! the rebuild from a paged LIST.

mod miss_common;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use lunix_cache::inventory::{Entry, Inventory, State, INVENTORY_FILE};
use lunix_cache::slab::io::{OpenMode, SlabIo};
use lunix_format::ObjId;
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3::{ListEntry, ListPage};
use miss_common::real::obj;
use miss_common::{power_loss_at_every_call, Cut, MemDisk};

fn vol() -> &'static Path {
    Path::new("vol")
}

fn open(disk: &MemDisk) -> Inventory {
    Inventory::open(Arc::new(disk.clone()), vol()).expect("open inventory")
}

fn ev(size: u64) -> Entry {
    Entry {
        size,
        state: State::Evicted,
    }
}

fn rm(size: u64) -> Entry {
    Entry {
        size,
        state: State::Remote,
    }
}

fn state_of(inv: &Inventory) -> (BTreeMap<ObjId, Entry>, bool) {
    (inv.entries().into_iter().collect(), inv.listed())
}

fn key(id: ObjId) -> String {
    format!("segments/{id}")
}

/// A fake bucket listing: `names` sorted, `page` entries a page, an error at
/// the `fail_at`-th call. Records the `start_after` of every call.
struct Lister {
    names: Vec<(String, u64)>,
    page: usize,
    fail_at: Option<usize>,
    calls: RefCell<Vec<Option<String>>>,
}

impl Lister {
    fn new(mut names: Vec<(String, u64)>, page: usize) -> Self {
        names.sort();
        Self {
            names,
            page,
            fail_at: None,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn call(&self, after: Option<&str>) -> Result<ListPage> {
        let n = self.calls.borrow().len();
        self.calls.borrow_mut().push(after.map(str::to_owned));
        if self.fail_at == Some(n) {
            return Err(Error::Io(std::io::Error::other("the bucket failed")));
        }
        let rest: Vec<&(String, u64)> = self
            .names
            .iter()
            .filter(|(k, _)| after.is_none_or(|a| k.as_str() > a))
            .collect();
        let entries: Vec<ListEntry> = rest
            .iter()
            .take(self.page)
            .map(|(k, s)| ListEntry {
                key: k.clone(),
                size: *s,
            })
            .collect();
        let next = (rest.len() > self.page)
            .then(|| entries.last().map(|e| e.key.clone()))
            .flatten();
        Ok(ListPage { entries, next })
    }
}

fn rebuild(
    inv: &Inventory,
    local: &BTreeSet<ObjId>,
    l: &Lister,
) -> Result<lunix_cache::inventory::Rebuilt> {
    inv.rebuild(local, &mut |after| l.call(after))
}

#[test]
fn marks_forget_and_sizes() {
    let disk = MemDisk::new();
    let inv = open(&disk);
    assert!(inv.needs_rebuild() && !inv.listed());
    assert!(inv.entries().is_empty());
    inv.mark_evicted(obj(2), 200).expect("evict");
    inv.mark_remote(obj(1), 100).expect("remote");
    assert_eq!(inv.get(obj(1)), Some(rm(100)));
    assert_eq!(inv.get(obj(2)), Some(ev(200)));
    assert_eq!(inv.size(obj(2)), Some(200));
    assert_eq!(inv.size(obj(3)), None);
    // A record keeps its state when the bucket reports it again; an evict
    // changes the state.
    inv.mark_remote(obj(2), 250).expect("remote again");
    assert_eq!(inv.get(obj(2)), Some(ev(250)));
    inv.mark_evicted(obj(1), 110).expect("evict");
    assert_eq!(inv.get(obj(1)), Some(ev(110)));
    let order: Vec<ObjId> = inv.entries().into_iter().map(|(k, _)| k).collect();
    assert_eq!(order, [obj(1), obj(2)]);
    // Nothing changed, nothing written.
    let ops = disk.ops();
    inv.mark_evicted(obj(1), 110).expect("same");
    inv.mark_remote(obj(2), 250).expect("same");
    assert!(!inv.forget(obj(9)).expect("absent"));
    assert_eq!(disk.ops(), ops, "a no-op wrote");
    assert!(inv.forget(obj(1)).expect("forget"));
    assert_eq!(inv.get(obj(1)), None);
    // Across a power loss: what returned is there.
    disk.crash();
    let again = open(&disk);
    assert_eq!(
        state_of(&again),
        (BTreeMap::from([(obj(2), ev(250))]), false)
    );
    assert!(!again.stats().bad_at_open);
    assert_eq!(again.stats().entries, 1);
}

#[test]
fn a_failed_write_changes_nothing() {
    let disk = MemDisk::new();
    let inv = open(&disk);
    inv.mark_evicted(obj(1), 10).expect("evict");
    let file = disk.read(INVENTORY_FILE).expect("file");
    disk.fail_writes(true);
    assert!(inv.mark_evicted(obj(2), 20).is_err());
    assert!(inv.mark_remote(obj(3), 30).is_err());
    assert!(inv.forget(obj(1)).is_err());
    disk.fail_writes(false);
    assert_eq!(state_of(&inv), (BTreeMap::from([(obj(1), ev(10))]), false));
    assert_eq!(disk.read(INVENTORY_FILE), Some(file));
    assert_eq!(inv.stats().write_failures, 3);
    inv.forget(obj(1)).expect("works again");
    assert!(inv.entries().is_empty());
}

fn fix_crc(b: &mut [u8]) {
    let n = b.len() - 4;
    let crc = crc32c::crc32c(&b[..n]);
    b[n..].copy_from_slice(&crc.to_le_bytes());
}

/// Whatever is in the file, the open succeeds and starts empty, needing a
/// rebuild; it is never an error that stops a mark, and the next mark replaces
/// the file.
#[test]
fn a_bad_file_is_an_empty_inventory_that_needs_a_rebuild() {
    let disk = MemDisk::new();
    let inv = open(&disk);
    for i in 1..=5 {
        inv.mark_evicted(obj(i), i * 100).expect("evict");
    }
    let good = disk.read(INVENTORY_FILE).expect("file");
    assert_eq!(good.len(), 12 + 5 * 17 + 4, "the layout");
    assert_eq!(&good[..4], b"LXIV");
    drop(inv);

    let mut bad: Vec<(String, Vec<u8>)> = vec![("empty".into(), Vec::new())];
    for n in 0..good.len() {
        bad.push((format!("cut to {n}"), good[..n].to_vec()));
    }
    for at in 0..good.len() {
        let mut b = good.clone();
        b[at] ^= 0x01;
        bad.push((format!("flip at {at}"), b));
    }
    bad.push(("trailing byte".into(), [&good[..], &[0]].concat()));
    // Wrong content under a right crc.
    let tweak = |what: &str, f: &dyn Fn(&mut Vec<u8>)| {
        let mut b = good.clone();
        f(&mut b);
        fix_crc(&mut b);
        (what.to_owned(), b)
    };
    bad.push(tweak("version 2", &|b| b[4] = 2));
    bad.push(tweak("listed 2", &|b| b[5] = 2));
    bad.push(tweak("reserved set", &|b| b[6] = 1));
    bad.push(tweak("magic", &|b| b[0] = b'X'));
    bad.push(tweak("state 0", &|b| b[12 + 16] = 0));
    bad.push(tweak("state 3", &|b| b[12 + 16] = 3));
    bad.push(tweak("seg 0", &|b| b[12..20].copy_from_slice(&[0; 8])));
    bad.push(tweak("count too high", &|b| b[8] = 6));
    bad.push(tweak("unsorted", &|b| {
        let (a, c) = (b[12..29].to_vec(), b[29..46].to_vec());
        b[12..29].copy_from_slice(&c);
        b[29..46].copy_from_slice(&a);
    }));
    bad.push(tweak("repeated id", &|b| {
        let a = b[12..20].to_vec();
        b[29..37].copy_from_slice(&a);
    }));
    for (what, bytes) in bad {
        if bytes == good {
            continue;
        }
        disk.damage(INVENTORY_FILE, |v| *v = bytes.clone());
        let inv = open(&disk);
        assert!(inv.entries().is_empty(), "{what}: not empty");
        assert!(inv.needs_rebuild() && !inv.listed(), "{what}");
        assert!(inv.stats().bad_at_open, "{what}");
        // The next mark goes through and replaces the file.
        inv.mark_evicted(obj(9), 9)
            .expect("a mark is never stopped");
        assert!(!open(&disk).stats().bad_at_open, "{what}");
    }
    // A missing file is the same.
    let empty = MemDisk::new();
    let inv = open(&empty);
    assert!(inv.stats().bad_at_open && inv.needs_rebuild());
    // A read error is not a bad file: the open fails (review 39 H1) and the
    // good file is still there for the next open.
    disk.damage(INVENTORY_FILE, |v| *v = good.clone());
    disk.fail_reads(true);
    Inventory::open(Arc::new(disk.clone()), vol()).expect_err("a read error fails the open");
    disk.fail_reads(false);
    let inv = open(&disk);
    assert_eq!(inv.entries().len(), 5, "the file was not replaced");
    assert!(!inv.stats().bad_at_open);
}

#[test]
fn a_temp_file_a_crash_left_is_removed_at_open() {
    let disk = MemDisk::new();
    for n in ["inventory.tmp", "slab.idx.tmp"] {
        disk.open(Path::new(n), OpenMode::CreateNew)
            .expect("create");
    }
    disk.sync_dir(vol()).expect("sync");
    let _inv = open(&disk);
    let names = disk.names();
    assert!(!names.iter().any(|n| n == "inventory.tmp"), "{names:?}");
    assert!(
        names.iter().any(|n| n == "slab.idx.tmp"),
        "not ours: {names:?}"
    );
}

/// 2500 objects over three pages, junk names ignored, local segments stay
/// local, `listed` set, and it all survives a restart.
#[test]
fn inventory_rebuild_from_list() {
    let mut names: Vec<(String, u64)> = (1..=2500u64).map(|i| (key(obj(i)), 1000 + i)).collect();
    let junk = [
        "segments/ABCDEF0123456789",
        "segments/00000000000000ff0",
        "segments/ff",
        "segments/zzzzzzzzzzzzzzzz",
        "segments/0000000000000000",
        "segments/000000ff00000001.tmp",
        "segments/sub/0000000100000001",
        "segments/readme.txt",
        "segments/",
        "commits/0000000100000001",
        "segments/ 000000010000000a",
    ];
    names.extend(junk.iter().map(|k| ((*k).to_owned(), 7)));
    let lister = Lister::new(names, 1000);

    let disk = MemDisk::new();
    let inv = open(&disk);
    // What was there before: an evicted segment the LIST still has (keeps its
    // state), and one it does not have (gone).
    inv.mark_evicted(obj(3), 111).expect("evict");
    inv.mark_evicted(obj(9000), 5).expect("evict");
    let local: BTreeSet<ObjId> = [obj(1), obj(2), obj(100), obj(1000), obj(2500)].into();
    let report = rebuild(&inv, &local, &lister).expect("rebuild");

    let calls = lister.calls.borrow().clone();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0], None);
    assert!(calls[1]
        .as_deref()
        .is_some_and(|k| k.starts_with("segments/")));
    assert!(
        calls[2] > calls[1],
        "the second page continues after the first"
    );
    assert_eq!(report.junk, 11, "{report:?}");
    assert_eq!(report.local, 5);
    assert_eq!(report.listed, 2500 + 11);
    assert_eq!(report.kept, 2495);
    assert!(inv.listed() && !inv.needs_rebuild());
    assert_eq!(inv.entries().len(), 2495);
    for i in [1u64, 2, 100, 1000, 2500] {
        assert_eq!(inv.get(obj(i)), None, "{i} is local and stays local");
    }
    assert_eq!(
        inv.get(obj(3)),
        Some(Entry {
            size: 1003,
            state: State::Evicted
        })
    );
    assert_eq!(inv.get(obj(4)), Some(rm(1004)));
    assert_eq!(inv.get(obj(2499)), Some(rm(3499)));
    assert_eq!(inv.get(obj(9000)), None, "not in the bucket any more");
    // No junk got in: every record is one of the 2500.
    assert!(inv
        .entries()
        .iter()
        .all(|(k, _)| k.counter() <= 2500 && k.epoch() == 1));

    // Across a restart (a power loss: the rebuild returned).
    let before = state_of(&inv);
    drop(inv);
    disk.crash();
    let again = open(&disk);
    assert_eq!(state_of(&again), before);
    assert!(again.listed() && !again.stats().bad_at_open);
}

/// A LIST that fails or does not finish changes nothing: nothing is persisted
/// and `listed` stays false, never "local only".
#[test]
fn list_rebuild_failure_is_error() {
    let names: Vec<(String, u64)> = (1..=2500u64).map(|i| (key(obj(i)), i)).collect();
    let disk = MemDisk::new();
    let inv = open(&disk);
    inv.mark_evicted(obj(7), 70).expect("evict");
    let before = (
        state_of(&inv),
        disk.read(INVENTORY_FILE),
        inv.stats().writes,
    );
    let none = BTreeSet::new();

    // Page 2 fails.
    for fail_at in [0usize, 1, 2] {
        let mut l = Lister::new(names.clone(), 1000);
        l.fail_at = Some(fail_at);
        let e = rebuild(&inv, &none, &l).expect_err("a failed LIST is an error");
        assert_eq!(e.kind(), ErrorKind::Io, "page {fail_at}");
        assert_eq!(l.calls.borrow().len(), fail_at + 1);
        assert_eq!(
            (
                state_of(&inv),
                disk.read(INVENTORY_FILE),
                inv.stats().writes
            ),
            before,
            "page {fail_at}: something was persisted"
        );
        assert!(!inv.listed() && inv.needs_rebuild());
    }
    // A listing that goes round in circles is an error too.
    let stuck = |_: Option<&str>| -> Result<ListPage> {
        Ok(ListPage {
            entries: vec![ListEntry {
                key: key(obj(1)),
                size: 1,
            }],
            next: Some(key(obj(1))),
        })
    };
    let mut n = 0;
    let e = inv
        .rebuild(&none, &mut |a| {
            n += 1;
            assert!(n < 10, "the loop never ends");
            stuck(a)
        })
        .expect_err("no progress");
    assert_eq!(e.kind(), ErrorKind::Corrupt);
    assert_eq!(state_of(&inv), before.0);
    // The rewrite itself fails: still nothing, still not listed.
    let l = Lister::new(names.clone(), 1000);
    disk.fail_writes(true);
    assert!(rebuild(&inv, &none, &l).is_err());
    disk.fail_writes(false);
    assert_eq!(
        (state_of(&inv), disk.read(INVENTORY_FILE)),
        (before.0.clone(), before.1.clone())
    );
    // And a good one goes through afterwards.
    let l = Lister::new(names, 1000);
    rebuild(&inv, &none, &l).expect("rebuild");
    assert!(inv.listed());
    assert_eq!(inv.entries().len(), 2500);
}

/// The states a scenario passes through; after a power loss the inventory is
/// exactly one of the last acknowledged one and the one in flight.
fn assert_old_or_new(
    inv: &Inventory,
    states: &[(BTreeMap<ObjId, Entry>, bool)],
    acked: usize,
    cut: Cut,
    what: &str,
) {
    let got = state_of(inv);
    let ok = match cut {
        Cut::After => got == states[acked],
        Cut::During(_) => got == states[acked] || states.get(acked + 1).is_some_and(|s| got == *s),
    };
    assert!(ok, "{what} {cut:?}: {} acknowledged, found {got:?}", acked);
}

/// Power loss at every I/O call of three marks, a `forget` and a remote mark:
/// old or new, never torn, and what returned stays (a `forget` that returned
/// is never undone).
#[test]
fn inventory_changes_power_loss_at_every_call() {
    let s = |v: &[(u64, Entry)]| -> (BTreeMap<ObjId, Entry>, bool) {
        (v.iter().map(|(i, e)| (obj(*i), *e)).collect(), false)
    };
    let states = vec![
        s(&[]),
        s(&[(1, ev(10))]),
        s(&[(1, ev(10)), (2, ev(20))]),
        s(&[(2, ev(20))]),
        s(&[(2, ev(20)), (3, rm(30))]),
        s(&[(2, ev(25)), (3, rm(30))]),
    ];
    let run = |disk: &MemDisk| -> usize {
        let Ok(inv) = Inventory::open(Arc::new(disk.clone()), vol()) else {
            return 0;
        };
        let steps: [&dyn Fn() -> bool; 5] = [
            &|| inv.mark_evicted(obj(1), 10).is_ok(),
            &|| inv.mark_evicted(obj(2), 20).is_ok(),
            &|| inv.forget(obj(1)).is_ok(),
            &|| inv.mark_remote(obj(3), 30).is_ok(),
            &|| inv.mark_remote(obj(2), 25).is_ok(),
        ];
        let mut acked = 0;
        for step in steps {
            if !step() {
                break;
            }
            acked += 1;
        }
        acked
    };
    let check = |disk: &MemDisk, acked: &usize, cut: Cut| {
        let inv = open(disk);
        assert_old_or_new(&inv, &states, *acked, cut, "changes");
        if matches!(cut, Cut::After) {
            assert_eq!(*acked, 5);
        }
        if *acked >= 3 {
            assert_eq!(
                inv.get(obj(1)),
                None,
                "{cut:?}: a forget that returned was undone"
            );
        }
    };
    let total = power_loss_at_every_call(run, check);
    assert!(total >= 20, "{total} calls");
}

#[test]
fn rebuild_power_loss_at_every_call() {
    let names: Vec<(String, u64)> = (10..=14u64).map(|i| (key(obj(i)), i)).collect();
    let before = (BTreeMap::from([(obj(1), ev(10))]), false);
    let after = (
        (10..=14u64)
            .map(|i| (obj(i), rm(i)))
            .collect::<BTreeMap<_, _>>(),
        true,
    );
    let states = vec![(BTreeMap::new(), false), before, after];
    let run = |disk: &MemDisk| -> usize {
        let Ok(inv) = Inventory::open(Arc::new(disk.clone()), vol()) else {
            return 0;
        };
        if inv.mark_evicted(obj(1), 10).is_err() {
            return 0;
        }
        let l = Lister::new(names.clone(), 2);
        match rebuild(&inv, &BTreeSet::new(), &l) {
            Ok(_) => 2,
            Err(_) => 1,
        }
    };
    let check = |disk: &MemDisk, acked: &usize, cut: Cut| {
        let inv = open(disk);
        assert_old_or_new(&inv, &states, *acked, cut, "rebuild");
        // Listed always comes with the whole listing.
        assert!(
            !inv.listed() || inv.entries().len() == 5,
            "{cut:?}: listed with a partial listing"
        );
    };
    power_loss_at_every_call(run, check);
}

/// A size learned from the bucket after the record was forgotten does not
/// bring the record back (review 30 S2): `update_size` changes a record that
/// exists and never creates one.
#[test]
fn a_late_size_update_does_not_recreate_a_forgotten_record() {
    let disk = MemDisk::new();
    let inv = open(&disk);
    inv.mark_evicted(obj(1), 100).expect("evicted");
    inv.mark_evicted(obj(2), 100).expect("evicted");
    assert!(inv.forget(obj(1)).expect("forget"));
    let writes = inv.stats().writes;

    assert!(!inv.update_size(obj(1), 120).expect("late update"));
    assert_eq!(
        inv.get(obj(1)),
        None,
        "the update named a forgotten segment"
    );
    assert_eq!(inv.stats().writes, writes, "an update of nothing wrote");
    assert_eq!(open(&disk).get(obj(1)), None, "nor does the file name it");

    // A record that exists takes the size and keeps its state; the same size
    // writes nothing.
    assert!(inv.update_size(obj(2), 130).expect("update"));
    assert_eq!(inv.get(obj(2)), Some(ev(130)));
    let writes = inv.stats().writes;
    assert!(!inv.update_size(obj(2), 130).expect("same size"));
    assert_eq!(inv.stats().writes, writes);
    assert_eq!(open(&disk).get(obj(2)), Some(ev(130)));
}

/// A segment that M12 evicted (`mark_evicted` returned, the file was
/// unlinked) after the rebuild's caller took its `local` snapshot is still in
/// that snapshot: its record stays (review 30 S4). A segment that is local and
/// was never marked stays local with no record.
#[test]
fn a_rebuild_keeps_the_evicted_record_of_a_segment_its_local_snapshot_still_has() {
    let names = vec![(key(obj(1)), 100), (key(obj(2)), 200), (key(obj(3)), 300)];
    let lister = Lister::new(names, 10);
    let disk = MemDisk::new();
    let inv = open(&disk);
    inv.mark_evicted(obj(1), 90).expect("evict");
    // The snapshot predates the eviction of 1 and holds 2, which is local.
    let local: BTreeSet<ObjId> = [obj(1), obj(2)].into();
    let report = rebuild(&inv, &local, &lister).expect("rebuild");
    assert_eq!(
        inv.get(obj(1)),
        Some(ev(100)),
        "the evicted record was lost"
    );
    assert_eq!(inv.get(obj(2)), None, "a local segment got a record");
    assert_eq!(inv.get(obj(3)), Some(rm(300)));
    assert_eq!((report.local, report.kept), (1, 2), "{report:?}");
    assert_eq!(open(&disk).get(obj(1)), Some(ev(100)), "and it is durable");
}
