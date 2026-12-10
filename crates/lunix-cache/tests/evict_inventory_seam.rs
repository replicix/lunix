//! The inventory and sidecar seams of M12: `Sidecars::put_forced` (F7),
//! `Inventory::mark_evicted_many` (one rewrite per batch, Fable S5) and the
//! disk-unknown flag (carry 13, review 30 N4).

mod miss_common;

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use lunix_cache::inventory::sidecar::Sidecars;
use lunix_cache::inventory::{load, Entry, Inventory, Loaded, State, INVENTORY_FILE};
use lunix_cache::slab::io::{OpenMode, SlabFile, SlabIo};
use lunix_cache::tier::footer::parse_trailer;
use lunix_format::segment::ContainerKind;
use lunix_format::ObjId;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::ErrorKind;
use lunix_testkit::space::{MemSpace, MemSpaceConfig};
use miss_common::real::{build, cells, obj};
use miss_common::{power_loss_at_every_call, roomy, Cut, MemDisk};

fn vol() -> &'static Path {
    Path::new("vol")
}

fn open(disk: &MemDisk) -> Inventory {
    Inventory::open(Arc::new(disk.clone()), vol()).expect("open the inventory")
}

fn ev(size: u64) -> Entry {
    Entry {
        size,
        state: State::Evicted,
    }
}

// ---- put_forced -----------------------------------------------------------

/// A gate that refuses every `try_charge` and takes every `charge`.
fn tiny_gate() -> Arc<MemSpace> {
    MemSpace::new(
        MemSpaceConfig::new(10),
        Arc::new(lunix_iface::clock::ManualClock::new(lunix_format::TimeMs(
            0,
        ))),
    )
}

#[test]
fn put_forced_writes_when_the_gate_refuses_a_try_charge() {
    for f in cells() {
        let b = build(&f, ContainerKind::Segment, obj(5), 31, 3);
        let size = u64::try_from(b.object.len()).expect("len");
        let t = parse_trailer(b.trailer_bytes(), Some(size), b.kind, b.id).expect("trailer");

        // The plain put is refused under this gate...
        let gate = tiny_gate();
        let disk = MemDisk::new();
        let sc = Sidecars::open_with_gate(Arc::new(disk.clone()), vol(), gate.clone())
            .expect("open sidecars");
        let e = sc.put(b.id, &t, b.envelope()).expect_err("refused");
        assert_eq!(e.kind(), ErrorKind::NoSpace, "{f:?}");
        assert!(
            disk.read(&b.id.to_string()).is_none(),
            "{f:?}: nothing written"
        );
        assert_eq!(sc.stats().bytes, 0);

        // ... the forced one is not, and charges what it wrote.
        sc.put_forced(b.id, &t, b.envelope()).expect("forced put");
        let written = disk.read(&b.id.to_string()).expect("the sidecar file");
        let len = u64::try_from(written.len()).expect("len");
        assert_eq!(sc.stats().bytes, len, "{f:?}");
        assert_eq!(
            gate.snapshot().by_kind[SpaceKind::Cache.index()],
            len,
            "{f:?}: charged to Cache, over the limit"
        );
        assert!(len > 10, "the sidecar is larger than the gate's limit");

        // It is the same file `put` writes, and it opens.
        let plain_disk = MemDisk::new();
        let plain = Sidecars::open_with_gate(Arc::new(plain_disk.clone()), vol(), roomy())
            .expect("open sidecars");
        plain.put(b.id, &t, b.envelope()).expect("put");
        assert_eq!(plain_disk.read(&b.id.to_string()), Some(written), "{f:?}");
        assert!(
            sc.open_footer(&*f.meta, f.ovh, b.kind, b.id).is_some(),
            "{f:?}: the forced sidecar opens"
        );
        // Removing it gives the bytes back.
        assert!(sc.remove(b.id).expect("remove"));
        assert_eq!(gate.snapshot().by_kind[SpaceKind::Cache.index()], 0);
    }
}

#[test]
fn put_forced_refuses_what_put_refuses() {
    let f = &cells()[0];
    let b = build(f, ContainerKind::Segment, obj(5), 31, 3);
    let other = build(f, ContainerKind::Segment, obj(6), 32, 3);
    let size = u64::try_from(b.object.len()).expect("len");
    let t = parse_trailer(b.trailer_bytes(), Some(size), b.kind, b.id).expect("trailer");
    let disk = MemDisk::new();
    let sc = Sidecars::open_with_gate(Arc::new(disk.clone()), vol(), tiny_gate()).expect("open");
    // A trailer of another object, and an envelope of another length.
    let e = sc
        .put_forced(other.id, &t, b.envelope())
        .expect_err("identity");
    assert_eq!(e.kind(), ErrorKind::Invalid);
    let e = sc
        .put_forced(b.id, &t, &b.envelope()[1..])
        .expect_err("length");
    assert_eq!(e.kind(), ErrorKind::Invalid);
    assert_eq!(sc.stats().files, 0);
}

// ---- mark_evicted_many ----------------------------------------------------

#[test]
fn a_batch_is_one_rewrite() {
    let disk = MemDisk::new();
    let inv = open(&disk);
    inv.mark_evicted(obj(1), 100).expect("single");
    let one_call = {
        let before = disk.ops();
        inv.mark_evicted(obj(2), 200).expect("single");
        disk.ops() - before
    };
    let writes = inv.stats().writes;
    let before = disk.ops();
    let batch: Vec<(ObjId, u64)> = (10..20).map(|i| (obj(i), i * 100)).collect();
    inv.mark_evicted_many(&batch).expect("batch");
    assert_eq!(
        disk.ops() - before,
        one_call,
        "ten records cost the I/O of one"
    );
    assert_eq!(inv.stats().writes, writes + 1, "one rewrite");
    for (id, size) in &batch {
        assert_eq!(inv.get(*id), Some(ev(*size)));
    }
    assert_eq!(inv.get(obj(1)), Some(ev(100)), "earlier records stay");
    // Durable as a whole.
    disk.crash();
    let again = open(&disk);
    assert_eq!(again.entries().len(), 12);
    assert_eq!(again.get(obj(19)), Some(ev(1900)));
}

#[test]
fn a_batch_that_changes_nothing_writes_nothing() {
    let disk = MemDisk::new();
    let inv = open(&disk);
    let opened = disk.ops();
    inv.mark_evicted_many(&[]).expect("empty");
    assert_eq!(disk.ops(), opened, "an empty batch wrote");
    inv.mark_evicted_many(&[(obj(1), 1), (obj(2), 2)])
        .expect("batch");
    let ops = disk.ops();
    inv.mark_evicted_many(&[(obj(2), 2), (obj(1), 1)])
        .expect("again");
    assert_eq!(disk.ops(), ops, "the same batch wrote");
    // One new record among old ones is a rewrite; a repeated id takes its
    // last size.
    inv.mark_evicted_many(&[(obj(1), 1), (obj(3), 3), (obj(3), 33)])
        .expect("mixed");
    assert!(disk.ops() > ops);
    assert_eq!(inv.get(obj(3)), Some(ev(33)));
}

#[test]
fn a_batch_is_all_or_nothing_across_a_power_loss() {
    let batch: Vec<(ObjId, u64)> = (1..=6).map(|i| (obj(i), i * 10)).collect();
    let total = power_loss_at_every_call(
        |disk| {
            Inventory::open(Arc::new(disk.clone()), vol())
                .is_ok_and(|inv| inv.mark_evicted_many(&batch).is_ok())
        },
        |disk, acked, cut| {
            let got = open(disk).entries();
            if *acked || cut == Cut::After {
                assert_eq!(got.len(), batch.len(), "{cut:?}: an acknowledged batch");
            } else {
                assert!(
                    got.is_empty() || got.len() == batch.len(),
                    "{cut:?}: a torn batch of {}",
                    got.len()
                );
            }
        },
    );
    assert!(total >= 3, "{total} calls");
}

// ---- the disk-unknown flag ------------------------------------------------

/// A disk whose directory sync fails while `fail` is set. The rename before
/// it has gone through, so the new file is on disk when the write reports
/// failure.
#[derive(Debug)]
struct FlakyDirSync {
    disk: MemDisk,
    fail: Arc<AtomicBool>,
}

impl SlabIo for FlakyDirSync {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        self.disk.create_dir_all(dir)
    }
    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        self.disk.list(dir)
    }
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Arc<dyn SlabFile>> {
        self.disk.open(path, mode)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.disk.rename(from, to)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        self.disk.remove(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected directory sync failure"));
        }
        self.disk.sync_dir(dir)
    }
}

#[test]
fn a_forget_after_a_failed_directory_sync_reaches_the_disk() {
    let disk = MemDisk::new();
    let fail = Arc::new(AtomicBool::new(false));
    let inv = Inventory::open(
        Arc::new(FlakyDirSync {
            disk: disk.clone(),
            fail: fail.clone(),
        }),
        vol(),
    )
    .expect("open");
    assert!(!inv.disk_unknown());

    // The rename went through, the directory sync did not: the disk has the
    // record, the memory does not.
    fail.store(true, Ordering::SeqCst);
    inv.mark_evicted(obj(7), 70).expect_err("the sync fails");
    assert_eq!(inv.get(obj(7)), None, "nothing was recorded in memory");
    assert!(inv.disk_unknown());
    assert_eq!(open(&disk).get(obj(7)), Some(ev(70)), "the disk has it");

    // M14's forget of that record: memory has nothing to remove, yet the disk
    // must lose it.
    fail.store(false, Ordering::SeqCst);
    assert!(!inv.forget(obj(7)).expect("forget"), "no record in memory");
    assert!(!inv.disk_unknown(), "the write succeeded");
    assert_eq!(open(&disk).get(obj(7)), None, "the disk no longer has it");

    // With nothing unknown a no-op writes nothing again.
    let ops = disk.ops();
    assert!(!inv.forget(obj(7)).expect("forget"));
    assert_eq!(disk.ops(), ops);
}

// ---- an unreadable file is not an empty one (review 39 H1) -----------------

/// A disk whose next open of a path ending in `inventory` fails once with EIO.
#[derive(Debug)]
struct FailInventoryOpenOnce {
    disk: MemDisk,
    armed: AtomicBool,
}

impl SlabIo for FailInventoryOpenOnce {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        self.disk.create_dir_all(dir)
    }
    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        self.disk.list(dir)
    }
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Arc<dyn SlabFile>> {
        if mode == OpenMode::Existing
            && path.file_name().is_some_and(|n| n == "inventory")
            && self.armed.swap(false, Ordering::SeqCst)
        {
            return Err(io::Error::from_raw_os_error(5));
        }
        self.disk.open(path, mode)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.disk.rename(from, to)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        self.disk.remove(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.disk.sync_dir(dir)
    }
}

#[test]
fn a_read_error_of_the_file_fails_the_open_and_loses_no_record() {
    let disk = MemDisk::new();
    let first = open(&disk);
    for i in 1..=3 {
        first.mark_evicted(obj(i), i * 10).expect("record");
    }
    assert_eq!(first.entries().len(), 3, "the three records are written");

    let flaky = Arc::new(FailInventoryOpenOnce {
        disk: disk.clone(),
        armed: AtomicBool::new(true),
    });
    let err = Inventory::open(flaky.clone(), vol()).expect_err("an EIO is not an empty file");
    assert_eq!(err.kind(), ErrorKind::Io, "{err}");

    // The retry reads the file; the earlier failure changed nothing on disk.
    let again = Inventory::open(flaky, vol()).expect("the retry opens");
    assert_eq!(again.entries().len(), 3);
    again.mark_evicted(obj(4), 40).expect("fourth");
    let got: Vec<_> = open(&disk).entries().iter().map(|(s, _)| *s).collect();
    assert_eq!(got, (1..=4).map(obj).collect::<Vec<_>>(), "no record lost");
}

#[test]
fn a_mark_after_a_failed_read_does_not_wipe_the_old_records() {
    let disk = MemDisk::new();
    let first = open(&disk);
    for i in 1..=3 {
        first.mark_evicted(obj(i), i * 10).expect("record");
    }
    let flaky = Arc::new(FailInventoryOpenOnce {
        disk: disk.clone(),
        armed: AtomicBool::new(true),
    });
    // A daemon that went on with whatever the open gave it.
    if let Ok(inv) = Inventory::open(flaky, vol()) {
        inv.mark_evicted(obj(4), 40).expect("fourth");
    }
    let got: Vec<_> = open(&disk).entries().iter().map(|(s, _)| *s).collect();
    assert!(
        (1..=3).map(obj).all(|s| got.contains(&s)),
        "the first three records survive: {got:?}"
    );
}

#[test]
fn a_missing_and_an_undecodable_file_open_empty_and_are_counted() {
    let disk = MemDisk::new();
    let none = open(&disk);
    let st = none.stats();
    assert!(st.bad_at_open && none.entries().is_empty());
    assert_eq!((st.open_missing, st.open_undecodable), (1, 0));

    none.mark_evicted(obj(1), 10).expect("record");
    let good = open(&disk).stats();
    assert!(!good.bad_at_open, "the file is good");
    assert_eq!((good.open_missing, good.open_undecodable), (0, 0));

    disk.damage(INVENTORY_FILE, |v| v.truncate(v.len() - 1));
    let bad = open(&disk);
    assert!(bad.entries().is_empty(), "an undecodable file is empty");
    let st = bad.stats();
    assert!(st.bad_at_open);
    assert_eq!((st.open_missing, st.open_undecodable), (0, 1));
}

#[test]
fn the_strict_loader_names_what_it_found_and_changes_nothing() {
    let disk = MemDisk::new();
    assert_eq!(load(&disk, vol()).expect("load"), Loaded::Missing);
    assert!(disk.names().is_empty(), "a load created {:?}", disk.names());

    let inv = open(&disk);
    inv.mark_evicted(obj(1), 10).expect("record");
    let names = disk.names();
    disk.open(
        &vol().join("cache").join("inventory.tmp"),
        OpenMode::Truncate,
    )
    .expect("a stale temp");
    let with_tmp = disk.names();
    assert_eq!(with_tmp.len(), names.len() + 1, "{with_tmp:?}");
    match load(&disk, vol()).expect("load") {
        Loaded::Good { listed, entries } => {
            assert!(!listed);
            assert_eq!(entries.get(&obj(1)), Some(&ev(10)));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(disk.names(), with_tmp, "a load removed or made a file");

    disk.damage(INVENTORY_FILE, |v| v.truncate(v.len() - 1));
    assert!(matches!(load(&disk, vol()), Ok(Loaded::Bad(_))));

    let flaky = FailInventoryOpenOnce {
        disk: disk.clone(),
        armed: AtomicBool::new(true),
    };
    let err = load(&flaky, vol()).expect_err("an EIO is an error, not a bad file");
    assert_eq!(err.kind(), ErrorKind::Io, "{err}");
}
