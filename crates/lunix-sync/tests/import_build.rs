//! The local half of an import (M13, run D): the directory `import` builds,
//! what it records and what it does not.

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use lunix_format::local::{RollbackFloor, Tier};
use lunix_format::{CommitSeq, CryptoMode, VolumeUuid};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::IdAllocator;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_index::LsmIndex;
use lunix_store::{IdCounter, RealFs};
use lunix_sync::import::{ImportError, ImportPorts};

use build::{
    commit_seqs, crash_at, died, final_dir, newer_keyring, open_volume, other_keyring, pins_file,
    run_ids, run_import, scratch_dir, seed_indexed, store_options, traffic, tree_digest, Ev, Hook,
    MemRegistry, Quiet, Rec,
};
use policy::{config, World, CHUNKS, MODES};

fn worlds() -> Vec<World> {
    MODES
        .iter()
        .flat_map(|m| CHUNKS.iter().map(|c| World::new(*m, *c)))
        .collect()
}

#[test]
fn import_records_no_floor_first_attach_does() {
    for w in worlds() {
        let label = w.label();
        let tip = seed_indexed(&w);
        let reg = MemRegistry::new();
        let done = run_import(&w, &Quiet, Arc::new(RealFs), &reg)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(!done.resumed, "{label}");
        assert_eq!(
            reg.entries(),
            vec![("vol".to_owned(), w.uuid(), final_dir(&w))],
            "{label}"
        );
        let dir = final_dir(&w);
        assert_eq!(done.dir, dir, "{label}");
        assert!(
            !scratch_dir(&w).exists(),
            "{label}: the scratch directory is renamed away"
        );

        // The pins: the keyring sequence and the pin, no floor, epoch 0.
        let pins = pins_file(&dir);
        assert!(pins.floor.is_none(), "{label}: import records no floor");
        assert_eq!(pins.pins.max_epoch, 0, "{label}");
        assert_eq!(pins.pins.volume_uuid, w.uuid(), "{label}");
        assert_eq!(pins.pins.family_id, w.family(), "{label}");
        let want_seq = match w.mode {
            CryptoMode::Plain => 0,
            _ => 1,
        };
        assert_eq!(pins.pins.max_keyring_seq, want_seq, "{label}");

        // The volume: the bucket's descriptor bytes, a cache-tier volume.json,
        // the window verbatim and ascending.
        let vol = open_volume(&w, &dir);
        assert_eq!(
            VolumeDir::volume_bytes(&vol).expect("volume"),
            w.volume_bytes,
            "{label}"
        );
        let json = build::volume_json(&vol);
        assert_eq!(json.tier, Tier::Cache, "{label}");
        assert_eq!(json.name, "vol", "{label}");
        assert_eq!(json.directory, dir.to_str().expect("utf-8"), "{label}");
        assert_eq!(
            commit_seqs(&vol),
            (0..tip as u64).collect::<Vec<_>>(),
            "{label}"
        );
        assert!(vol.rollback_floor().expect("floor").is_none(), "{label}");

        // The first attach records the floor: the store accepts one on top of
        // what import left (the chain-side raise is the attach's, E4).
        let floor = lunix_format::local::RollbackFloor {
            max_commit_seq: lunix_format::CommitSeq(3),
            tip_hash: [7; 32],
        };
        vol.raise_rollback_floor(&floor)
            .expect("the first attach raises the floor");
        assert_eq!(vol.rollback_floor().expect("floor"), Some(floor), "{label}");

        // The index is lazy: pending runs and the absorb list, no run file.
        assert!(dir.join("index/manifest").exists(), "{label}");
        assert!(!dir.join("index/manifest.prev").exists(), "{label}");
    }
}

fn real() -> Arc<RealFs> {
    Arc::new(RealFs)
}

fn refused(w: &World, reg: &MemRegistry) -> ImportError {
    match run_import(w, &Quiet, real(), reg) {
        Ok(done) => panic!("{}: the import was admitted: {done:?}", w.label()),
        Err(e) => e,
    }
}

fn imported(w: &World, reg: &MemRegistry) {
    run_import(w, &Quiet, real(), reg).unwrap_or_else(|e| panic!("{}: {e}", w.label()));
}

fn is_exists(e: &ImportError) -> bool {
    matches!(e, ImportError::VolumeExists { .. })
}

fn other_uuid() -> VolumeUuid {
    VolumeUuid([0x77; 16])
}

fn floor() -> RollbackFloor {
    RollbackFloor {
        max_commit_seq: CommitSeq(3),
        tip_hash: [7; 32],
    }
}

#[test]
fn import_existing_volume_refused() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);

        // A registered name or uuid: refused before the bucket is read and
        // before any volume or scratch directory exists.
        for (name, uuid) in [("vol", other_uuid()), ("other", w.uuid())] {
            let reg = MemRegistry::new();
            reg.add(name, uuid, Path::new("/elsewhere"));
            let before = w.ops_len();
            let e = refused(&w, &reg);
            assert!(is_exists(&e), "{label}: {e:?}");
            assert_eq!(w.ops_len(), before, "{label}: the bucket was read");
            assert!(
                !final_dir(&w).exists() && !scratch_dir(&w).exists(),
                "{label}"
            );
            assert_eq!(reg.len(), 1, "{label}");
        }

        // A volume that has been attached (a rollback floor): nothing touched.
        imported(&w, &MemRegistry::new());
        {
            let vol = open_volume(&w, &final_dir(&w));
            vol.raise_rollback_floor(&floor()).expect("raise");
        }
        let digest = tree_digest(w.dir.path());
        let reg = MemRegistry::new();
        let e = refused(&w, &reg);
        assert!(is_exists(&e), "{label}: {e:?}");
        assert_eq!(
            tree_digest(w.dir.path()),
            digest,
            "{label}: a floor volume was touched"
        );
        assert_eq!(reg.len(), 0, "{label}");

        // A finished and registered volume: the registry says so.
        let reg = MemRegistry::new();
        let w2 = World::new(w.mode, w.chunk);
        seed_indexed(&w2);
        imported(&w2, &reg);
        assert!(is_exists(&refused(&w2, &reg)), "{label}: registered twice");
        assert_eq!(reg.len(), 1, "{label}");
    }
}

/// Something at `D/<uuid>` that is not a finished import of the request.
#[derive(Clone, Copy, Debug)]
enum Stranger {
    EmptyDirectory,
    OtherDescriptor,
    File,
    Symlink,
}

impl Stranger {
    fn make(self, dir: &Path, root: &Path) {
        match self {
            Self::EmptyDirectory => std::fs::create_dir_all(dir).expect("mkdir"),
            Self::OtherDescriptor => {
                std::fs::create_dir_all(dir).expect("mkdir");
                std::fs::write(dir.join("volume"), b"not this volume").expect("write");
            }
            Self::File => std::fs::write(dir, b"a file").expect("write"),
            Self::Symlink => {
                let target = root.join("elsewhere");
                std::fs::create_dir_all(&target).expect("mkdir");
                std::fs::write(target.join("keep"), b"keep").expect("write");
                std::os::unix::fs::symlink(&target, dir).expect("symlink");
            }
        }
    }
}

#[test]
fn import_existing_stranger_refused_and_untouched() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        let dir = final_dir(&w);

        // A directory with no `volume`, one with another descriptor, a file,
        // and a symlink: each is `VolumeExists` and stays as it was.
        let cases = [
            Stranger::EmptyDirectory,
            Stranger::OtherDescriptor,
            Stranger::File,
            Stranger::Symlink,
        ];
        for what in cases {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(&dir);
            what.make(&dir, w.dir.path());
            let digest = tree_digest(w.dir.path());
            let reg = MemRegistry::new();
            let e = refused(&w, &reg);
            assert!(is_exists(&e), "{label}: {what:?}: {e:?}");
            assert_eq!(
                tree_digest(w.dir.path()),
                digest,
                "{label}: {what:?}: touched"
            );
            assert_eq!(reg.len(), 0, "{label}: {what:?}");
        }
    }
}

#[test]
fn import_rejected_pins_of_an_existing_volume_is_an_error() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        imported(&w, &MemRegistry::new());
        // A rejected pins file is never "no floor": not resumed, not exists.
        std::fs::write(final_dir(&w).join("state/pins"), [0xa5u8; 136]).expect("corrupt");
        let reg = MemRegistry::new();
        let e = refused(&w, &reg);
        assert!(matches!(e, ImportError::Store { .. }), "{label}: {e:?}");
        assert_eq!(reg.len(), 0, "{label}");
    }
}

#[test]
fn import_large_window() {
    for w in worlds() {
        let label = w.label();
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, false, Some(&w.url));
        for _ in 3..50 {
            b.epoch(1);
        }
        assert_eq!(b.items.len(), 50);
        w.put_commits(&b, 0..50);
        imported(&w, &MemRegistry::new());
        let vol = open_volume(&w, &final_dir(&w));
        assert_eq!(commit_seqs(&vol), (0..50).collect::<Vec<_>>(), "{label}");
        for seq in 0..50u64 {
            assert_eq!(
                vol.get(CommitSeq(seq)).expect("commit"),
                b.get(seq).bytes,
                "{label}: commit {seq} verbatim"
            );
        }
    }
}

#[test]
fn import_op_budget() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        let before = w.ops_len();
        imported(&w, &MemRegistry::new());
        let ops = w.ops_since(before);
        let t = traffic(&ops);
        assert_eq!(t.mutations, 0, "{label}: import wrote to the bucket");
        assert_eq!(t.get_volume, 1, "{label}");
        assert_eq!(t.get_keyring, usize::from(w.keyed()), "{label}");
        assert!(t.get_head <= 1, "{label}: {t:?}");
        // The chain walk reads the tip's ancestors and the window fetch reads
        // them again (the shared cache holds only the newest): at most two
        // GETs per window commit, none below it but the CONFIG search.
        assert!(t.get_commits <= 2 * 4, "{label}: {t:?}");
        assert!(t.list_commits <= 2, "{label}: {t:?}");
        assert_eq!(
            t.head_index,
            run_ids().len(),
            "{label}: one HEAD per pending run"
        );
        assert!(
            t.other.is_empty(),
            "{label}: unexpected requests {:?}",
            t.other
        );
    }
}

#[test]
fn import_copies_newest_config_below_floor() {
    for w in worlds() {
        let label = w.label();
        // Genesis is gone, as GC leaves it: the CONFIG is commit 1, the window
        // is [2 .. 4].
        let mut b = w.builder();
        config(&mut b, 0, false, Some(&w.url));
        b.epoch(1);
        b.full(1, 2);
        b.epoch(1);
        w.put_commits(&b, 1..=4);
        imported(&w, &MemRegistry::new());
        let vol = open_volume(&w, &final_dir(&w));
        assert_eq!(commit_seqs(&vol), vec![1, 2, 3, 4], "{label}");
        assert_eq!(
            vol.get(CommitSeq(1)).expect("config"),
            b.get(1).bytes,
            "{label}"
        );
    }
}

#[test]
fn import_leftover_importing_removed() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);

        // A real leftover: the import died at each step before the rename.
        for point in [
            "import.after_volume",
            "import.after_keyring",
            "import.after_commits",
            "import.after_pins",
            "import.after_index",
        ] {
            let reg = MemRegistry::new();
            let died = run_import(&w, &crash_at(point), real(), &reg);
            assert!(
                matches!(died, Err(ImportError::Point(_))),
                "{label} {point}"
            );
            assert!(scratch_dir(&w).is_dir(), "{label} {point}: no leftover");
            assert_eq!(reg.len(), 0, "{label} {point}");
            if point == "import.after_index" {
                imported(&w, &reg);
                assert!(!scratch_dir(&w).exists(), "{label}: the leftover stays");
                assert_eq!(reg.len(), 1, "{label}");
                let vol = open_volume(&w, &final_dir(&w));
                assert_eq!(commit_seqs(&vol), vec![0, 1, 2, 3], "{label}");
            } else {
                // The next run removes it and builds from nothing; clear the
                // finished volume afterwards so every point starts alike.
                imported(&w, &reg);
                let _ = std::fs::remove_dir_all(final_dir(&w));
            }
        }

        // A symlink or a file at the scratch name is refused and not followed.
        let w = World::new(w.mode, w.chunk);
        seed_indexed(&w);
        let target = w.dir.path().join("target");
        std::fs::create_dir_all(&target).expect("mkdir");
        std::fs::write(target.join("keep"), b"keep").expect("write");
        std::os::unix::fs::symlink(&target, scratch_dir(&w)).expect("symlink");
        let e = refused(&w, &MemRegistry::new());
        assert!(
            matches!(e, ImportError::ScratchNotDirectory),
            "{label}: {e:?}"
        );
        assert_eq!(
            std::fs::read(target.join("keep")).expect("kept"),
            b"keep",
            "{label}"
        );
    }
}

#[test]
fn import_concurrent_scratch_refused() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);

        // Another holder of the scratch lock (a running import of this uuid).
        let mut lock_path = scratch_dir(&w).into_os_string();
        lock_path.push(".lock");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .expect("lock file");
        held.try_lock().expect("take the lock");
        let reg = MemRegistry::new();
        let e = refused(&w, &reg);
        assert!(matches!(e, ImportError::Busy { .. }), "{label}: {e:?}");
        assert!(
            !scratch_dir(&w).exists() && !final_dir(&w).exists(),
            "{label}"
        );
        drop(held);

        // And while an import runs: a second one of the same uuid is `Busy` at
        // every point from the first write to the registry, the rename
        // included, and the first import is not disturbed.
        let busy = AtomicUsize::new(0);
        let hits = AtomicUsize::new(0);
        let hook = Hook(|_name: &'static str| {
            hits.fetch_add(1, Ordering::SeqCst);
            let other = MemRegistry::new();
            match run_import(&w, &Quiet, real(), &other) {
                Err(ImportError::Busy { .. }) => {
                    busy.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
                _ => Err(died()),
            }
        });
        let reg = MemRegistry::new();
        run_import(&w, &hook, real(), &reg).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            7,
            "{label}: every point was hit"
        );
        assert_eq!(
            busy.load(Ordering::SeqCst),
            7,
            "{label}: the lock was held at each"
        );
        assert_eq!(reg.len(), 1, "{label}");
    }
}

#[test]
fn import_finishes_unregistered_volume() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);

        // The process died right after the rename: complete, unregistered.
        let reg = MemRegistry::new();
        let died = run_import(&w, &crash_at("import.after_rename"), real(), &reg);
        assert!(matches!(died, Err(ImportError::Point(_))), "{label}");
        assert!(
            final_dir(&w).is_dir() && !scratch_dir(&w).exists(),
            "{label}"
        );
        assert_eq!(reg.len(), 0, "{label}");
        let digest = tree_digest(&final_dir(&w));

        // Something else holds the volume `LOCK`: not finished under it.
        {
            let _vol = open_volume(&w, &final_dir(&w));
            let e = refused(&w, &reg);
            assert!(matches!(e, ImportError::Busy { .. }), "{label}: {e:?}");
            assert_eq!(reg.len(), 0, "{label}");
        }

        // Another name: not this request's volume.
        let mut other = w.request();
        other.name = "another";
        let ports = ImportPorts {
            backend: &w.root,
            points: &Quiet,
            registrar: reg.as_ref(),
            store: store_options(real()),
        };
        let e = lunix_sync::import::import(&other, &ports).expect_err("another name");
        assert!(is_exists(&e), "{label}: {e:?}");
        assert_eq!(reg.len(), 0, "{label}");
        assert_eq!(tree_digest(&final_dir(&w)), digest, "{label}: touched");

        // Another directory recorded in volume.json: not this request's.
        {
            let vol = open_volume(&w, &final_dir(&w));
            let mut json = build::volume_json(&vol);
            json.directory = "/somewhere/else".to_owned();
            vol.store_volume_json(&json).expect("store json");
        }
        let e = refused(&w, &reg);
        assert!(is_exists(&e), "{label}: {e:?}");
        assert_eq!(reg.len(), 0, "{label}");
        {
            let vol = open_volume(&w, &final_dir(&w));
            let mut json = build::volume_json(&vol);
            json.directory = final_dir(&w).to_str().expect("utf-8").to_owned();
            vol.store_volume_json(&json).expect("restore json");
        }

        // The name is taken by another volume: exists, not registered twice.
        let busy_name = MemRegistry::new();
        busy_name.add("vol", other_uuid(), Path::new("/x"));
        assert!(is_exists(&refused(&w, &busy_name)), "{label}");

        // The same command finishes: registers, nothing rebuilt.
        let done = run_import(&w, &Quiet, real(), &reg).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(done.resumed, "{label}");
        assert_eq!(reg.len(), 1, "{label}");
        assert_eq!(done.dir, final_dir(&w), "{label}");
        assert!(
            is_exists(&refused(&w, &reg)),
            "{label}: terminal once registered"
        );
    }
}

#[test]
fn import_plain_takes_no_family_lock() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        let families = w.dir.path().join("families");
        let seen = AtomicUsize::new(0);
        let hook = Hook(|name: &'static str| {
            if name == "import.after_volume" {
                if w.keyed() {
                    // The family directory is locked by the import.
                    let dir =
                        std::fs::File::open(w.local_keyring_path().parent().expect("family dir"))
                            .expect("family dir exists");
                    if dir.try_lock().is_ok() {
                        return Err(died());
                    }
                    seen.fetch_add(1, Ordering::SeqCst);
                } else if families.exists() {
                    return Err(died());
                } else {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            }
            Ok(())
        });
        run_import(&w, &hook, real(), &MemRegistry::new())
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(seen.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(
            families.exists(),
            w.keyed(),
            "{label}: a plain volume leaves no families/"
        );
        if w.keyed() {
            // The keyring is the bucket's bytes.
            assert_eq!(
                std::fs::read(w.local_keyring_path()).expect("keyring"),
                w.keyring.clone().expect("keyed"),
                "{label}"
            );
        }
    }

    // A keyed import is refused while a key change holds the family lock, and
    // writes nothing of the volume.
    for w in worlds().into_iter().filter(World::keyed) {
        let label = w.label();
        seed_indexed(&w);
        std::fs::create_dir_all(w.local_keyring_path().parent().expect("dir")).expect("mkdir");
        let fam = std::fs::File::open(w.local_keyring_path().parent().expect("dir")).expect("open");
        fam.try_lock().expect("lock");
        let e = refused(&w, &MemRegistry::new());
        assert!(matches!(e, ImportError::Busy { .. }), "{label}: {e:?}");
        assert!(
            !scratch_dir(&w).exists() && !final_dir(&w).exists(),
            "{label}"
        );
    }
}

#[test]
fn import_keyring_below_the_buckets_is_replaced_never_lowered() {
    for w in worlds().into_iter().filter(World::keyed) {
        let label = w.label();
        seed_indexed(&w);
        // The local keyring is the bucket's own (equal sequence, equal bytes):
        // it stays as it is.
        w.put_local_keyring(w.keyring.as_deref().expect("keyed"));
        imported(&w, &MemRegistry::new());
        assert_eq!(
            std::fs::read(w.local_keyring_path()).expect("keyring"),
            w.keyring.clone().expect("keyed"),
            "{label}"
        );
    }
}

#[test]
fn import_fsyncs_the_scratch_directory_before_the_rename() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        let rec = Rec::new(w.dir.path());
        run_import(&w, &Quiet, rec.clone(), &MemRegistry::new())
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let events = rec.take();
        let uuid = w.uuid().to_string();
        let scratch = format!("{uuid}.importing");
        let rename = events
            .iter()
            .position(|e| {
                *e == Ev::Rename {
                    from: scratch.clone(),
                    to: uuid.clone(),
                }
            })
            .unwrap_or_else(|| panic!("{label}: no rename of the scratch directory: {events:?}"));
        let fsync_scratch = events[..rename]
            .iter()
            .rposition(|e| *e == Ev::FsyncDir(scratch.clone()))
            .unwrap_or_else(|| {
                panic!("{label}: the scratch directory is not fsynced before the rename")
            });
        // Nothing but that fsync lies between the last file written and the
        // rename: the rename is the next durability call.
        assert_eq!(fsync_scratch + 1, rename, "{label}: {events:?}");
        assert!(
            events[rename + 1..].contains(&Ev::FsyncDir(".".to_owned())),
            "{label}: D/ is not fsynced after the rename: {events:?}"
        );
        // No file inside the scratch directory is renamed after the rename.
        assert!(
            events[rename + 1..]
                .iter()
                .all(|e| !matches!(e, Ev::Rename { .. })),
            "{label}"
        );
    }
}

#[test]
fn import_registers_only_after_the_rename() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        let reg = MemRegistry::new();
        run_import(&w, &Quiet, real(), &reg).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(
            reg.complete_at_register(),
            vec![true],
            "{label}: the entry was made before D/<uuid> was whole"
        );
    }
}

#[test]
fn import_writes_no_key_material() {
    for w in worlds().into_iter().filter(World::keyed) {
        let label = w.label();
        seed_indexed(&w);
        // The key file's bytes, through the one API that writes them.
        let key_copy = tempfile::tempdir().expect("tempdir");
        let key_path = key_copy.path().join("key");
        w.key_file.write_new(&key_path).expect("key file");
        let key = std::fs::read(&key_path).expect("key bytes");
        assert_eq!(key.len(), 32, "{label}");

        imported(&w, &MemRegistry::new());
        let mut files = 0;
        let mut stack = vec![w.dir.path().to_path_buf()];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).expect("read dir") {
                let path = e.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                files += 1;
                let bytes = std::fs::read(&path).expect("read");
                assert!(
                    !bytes.windows(key.len()).any(|win| win == key.as_slice()),
                    "{label}: {} holds the key file",
                    path.display()
                );
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                assert!(
                    !name.contains("key") || name == "keyring",
                    "{label}: {name}"
                );
            }
        }
        assert!(files > 6, "{label}: the scan saw {files} files");
        // The only key-bearing file is the bucket's keyring, byte for byte.
        assert_eq!(
            std::fs::read(w.local_keyring_path()).expect("keyring"),
            w.keyring.clone().expect("keyed"),
            "{label}"
        );
    }
}

#[test]
fn import_index_is_lazy_with_the_pending_runs() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        imported(&w, &MemRegistry::new());
        let ids: Arc<dyn IdAllocator> = Arc::new(IdCounter::default());
        let idx = LsmIndex::open(&final_dir(&w), ids, w.desc.id_len).expect("open the index");
        assert_eq!(idx.mode(), IndexMode::Lazy, "{label}");
        assert_eq!(idx.pending_runs().expect("pending"), run_ids(), "{label}");
        assert!(
            !final_dir(&w).join("index/manifest.prev").exists(),
            "{label}"
        );
    }
}

/// The path of `p` relative to the data directory, as `Rec` records it.
fn rel(w: &World, p: &Path) -> String {
    p.strip_prefix(w.dir.path())
        .expect("under the data directory")
        .display()
        .to_string()
}

fn scratch_rename(w: &World) -> Ev {
    Ev::Rename {
        from: format!("{}.importing", w.uuid()),
        to: w.uuid().to_string(),
    }
}

#[test]
fn import_keyring_below_the_buckets_is_replaced() {
    use std::os::unix::fs::PermissionsExt;
    for w in worlds().into_iter().filter(World::keyed) {
        let label = w.label();
        seed_indexed(&w);
        // The host holds sequence 1 (mode 0640); the bucket moved on to 2.
        let newer = newer_keyring(&w);
        w.put_local_keyring(w.keyring.as_deref().expect("keyed"));
        let path = w.local_keyring_path();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        w.put_keyring(&newer);
        let rec = Rec::new(w.dir.path());
        run_import(&w, &Quiet, rec.clone(), &MemRegistry::new())
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(std::fs::read(&path).expect("keyring"), newer, "{label}");
        // The mode of the file replaced is kept, and no temporary is left.
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "{label}");
        let left: Vec<_> = std::fs::read_dir(path.parent().expect("dir"))
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left.len(), 1, "{label}: {left:?}");
        // fdatasync, rename over, directory fsync, all before the rename of the
        // scratch directory.
        let events = rec.take();
        let target = rel(&w, &path);
        let parent = rel(&w, path.parent().expect("dir"));
        let at = events
            .iter()
            .position(|e| matches!(e, Ev::Rename { to, .. } if *to == target))
            .unwrap_or_else(|| panic!("{label}: no rename of the keyring: {events:?}"));
        assert!(
            matches!(events[at - 1], Ev::Fdatasync),
            "{label}: {events:?}"
        );
        let last = events
            .iter()
            .position(|e| *e == scratch_rename(&w))
            .expect("scratch rename");
        assert!(
            events[at + 1..last].contains(&Ev::FsyncDir(parent)),
            "{label}: the family directory is not fsynced: {events:?}"
        );
    }
}

#[test]
fn import_keyring_new_file_is_private_and_a_stale_temp_is_not_followed() {
    use std::os::unix::fs::PermissionsExt;
    for w in worlds().into_iter().filter(World::keyed) {
        let label = w.label();
        seed_indexed(&w);
        // A symlink left at the temporary name by an earlier import.
        let path = w.local_keyring_path();
        std::fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
        let victim = w.dir.path().join("victim");
        std::fs::write(&victim, b"keep").expect("write");
        let tmp = path.with_file_name(format!("keyring.tmp.{}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &tmp).expect("symlink");
        imported(&w, &MemRegistry::new());
        assert_eq!(std::fs::read(&victim).expect("victim"), b"keep", "{label}");
        assert!(
            !tmp.exists() && std::fs::symlink_metadata(&tmp).is_err(),
            "{label}"
        );
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{label}: a new keyring is private");
    }
}

/// Runs an import that, between its admission and its family lock, finds that
/// another process wrote the local family keyring `raced`.
fn raced_import(w: &World, raced: Vec<u8>) -> (ImportError, std::path::PathBuf) {
    let path = w.local_keyring_path();
    let rec = Rec::new(w.dir.path());
    let at = path.clone();
    rec.on_fsync_dir("families", move || {
        std::fs::create_dir_all(at.parent().expect("dir")).expect("mkdir");
        std::fs::write(&at, &raced).expect("race");
    });
    let reg = MemRegistry::new();
    let e = run_import(w, &Quiet, rec, &reg).expect_err("the race is refused");
    assert_eq!(reg.len(), 0, "{}", w.label());
    assert!(!final_dir(w).exists(), "{}: a volume was made", w.label());
    (e, path)
}

#[test]
fn import_keyring_raised_under_the_lock_is_a_rollback() {
    for w in worlds().into_iter().filter(World::keyed) {
        let label = w.label();
        seed_indexed(&w);
        // The bucket holds sequence 1; a key change wrote 2 after admission.
        let newer = newer_keyring(&w);
        let (e, path) = raced_import(&w, newer.clone());
        assert!(
            matches!(
                e,
                ImportError::Attach(lunix_crypto::AttachError::KeyringRollback)
            ),
            "{label}: {e:?}"
        );
        assert_eq!(
            std::fs::read(&path).expect("keyring"),
            newer,
            "{label}: lowered"
        );
    }
}

#[test]
fn import_keyring_forked_under_the_lock_is_refused() {
    for w in worlds().into_iter().filter(World::keyed) {
        let label = w.label();
        seed_indexed(&w);
        let other = other_keyring(&w);
        let (e, path) = raced_import(&w, other.clone());
        assert!(matches!(e, ImportError::KeyringFork), "{label}: {e:?}");
        assert_eq!(
            std::fs::read(&path).expect("keyring"),
            other,
            "{label}: replaced"
        );
    }
}

#[test]
fn import_syncs_every_entry_before_the_scratch_rename() {
    for w in worlds() {
        let label = w.label();
        let tip = seed_indexed(&w);
        let rec = Rec::new(w.dir.path());
        imported_with(&w, &rec);
        let events = rec.take();
        let last = events
            .iter()
            .position(|e| *e == scratch_rename(&w))
            .unwrap_or_else(|| panic!("{label}: {events:?}"));
        let uuid = w.uuid().to_string();
        let mut renames = 0;
        let mut commit_renames = 0;
        for (k, e) in events[..last].iter().enumerate() {
            let Ev::Rename { to, .. } = e else { continue };
            renames += 1;
            if to.contains("state/commits/") {
                commit_renames += 1;
            }
            let parent = Path::new(to).parent().map_or(".".to_owned(), |p| {
                if p.as_os_str().is_empty() {
                    ".".to_owned()
                } else {
                    p.display().to_string()
                }
            });
            assert!(
                events[k + 1..last].contains(&Ev::FsyncDir(parent.clone())),
                "{label}: {to} is renamed and {parent} is not fsynced before the scratch rename"
            );
        }
        assert_eq!(commit_renames, tip, "{label}: one rename per window commit");
        assert!(
            renames >= tip + 3,
            "{label}: volume.json, volume, pins and the commits"
        );
        // Each directory the import creates is fsynced in its parent.
        assert!(
            events[..last].contains(&Ev::FsyncDir(".".to_owned())),
            "{label}"
        );
        let _ = &uuid;
        if w.keyed() {
            assert!(
                events[..last].contains(&Ev::FsyncDir("families".to_owned())),
                "{label}: families/ is not fsynced"
            );
            let fid = rel(&w, w.local_keyring_path().parent().expect("dir"));
            assert!(
                events[..last].contains(&Ev::FsyncDir(fid)),
                "{label}: families/<fid> is not fsynced after the keyring"
            );
        }
    }
}

fn imported_with(w: &World, rec: &Arc<Rec>) {
    run_import(w, &Quiet, rec.clone(), &MemRegistry::new())
        .unwrap_or_else(|e| panic!("{}: {e}", w.label()));
}

#[test]
fn import_name_taken_after_the_rename_names_the_directory() {
    for w in worlds() {
        let label = w.label();
        seed_indexed(&w);
        let reg = MemRegistry::new();
        reg.steal_after_name_check("vol", other_uuid());
        let e = refused(&w, &reg);
        let ImportError::RegisteredMeanwhile { dir } = &e else {
            panic!("{label}: {e:?}");
        };
        assert_eq!(*dir, final_dir(&w), "{label}");
        assert!(
            e.to_string().contains(dir.to_str().expect("utf-8")),
            "{label}: {e}"
        );
        // The directory is whole and unregistered; volume.json is untouched.
        let vol = open_volume(&w, dir);
        assert_eq!(build::volume_json(&vol).name, "vol", "{label}");
        assert_eq!(reg.len(), 1, "{label}: only the other volume");
    }
}
