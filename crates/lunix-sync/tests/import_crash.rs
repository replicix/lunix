//! Crash tests of the local half of an import (M13, run D, §5.2).
//!
//! The hook of each `import.*` point returns `Err` at the point, which ends the
//! import there with nothing cleaned up, as a kill would (the process-level
//! `crashpoint!` of the same name is compiled out unless `crashpoints` is on).
//! For every mode, chunk size and point, the state on disk is asserted exactly
//! and the next run must converge to what a clean run makes.

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;

use std::collections::BTreeSet;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use lunix_format::local::LocalPinsFile;
use lunix_format::VolumeUuid;
use lunix_store::RealFs;
use lunix_sync::import::{ImportError, POINTS};

use build::{
    commit_seqs, final_dir, open_volume, run_import, scratch_dir, seed_indexed, tree_digest, Hook,
    MemRegistry, Quiet, Rec,
};
use policy::{World, CHUNKS, MODES};

fn real() -> Arc<RealFs> {
    Arc::new(RealFs)
}

/// What a scan for volumes finds: the entries of `D` whose name is a bare
/// uuid (the registry scan parses nothing else).
fn volumes_in(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .expect("read dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|n| VolumeUuid::from_str(n).is_ok())
        .collect()
}

fn position(point: &str) -> usize {
    POINTS
        .iter()
        .position(|p| *p == point)
        .expect("a listed point")
}

fn clear(dir: &Path) {
    for e in std::fs::read_dir(dir).expect("read dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            std::fs::remove_dir_all(&p).expect("remove dir");
        } else {
            std::fs::remove_file(&p).expect("remove file");
        }
    }
}

#[test]
fn import_points_are_the_list_of_the_sources() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/import");
    let mut found = BTreeSet::new();
    for e in std::fs::read_dir(&dir).expect("dir") {
        let p = e.expect("entry").path();
        if p.extension().is_some_and(|x| x == "rs") {
            let text = std::fs::read_to_string(&p).expect("read");
            for part in text.split("point!(").skip(1) {
                if let Some(q) = part.split('"').nth(1) {
                    if q.starts_with("import.") {
                        found.insert(q.to_owned());
                    }
                }
            }
        }
    }
    let listed: BTreeSet<String> = POINTS.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(found, listed, "POINTS and the point! sites differ");
    assert_eq!(listed.len(), POINTS.len(), "a name is listed twice");
}

#[test]
fn import_crash_points_leave_nothing_usable_or_complete() {
    for mode in MODES {
        for chunk in CHUNKS {
            let w = World::new(mode, chunk);
            let tip = seed_indexed(&w);
            let window: Vec<u64> = (0..u64::try_from(tip).expect("small")).collect();
            let label = w.label();

            // A clean run: every point is hit once, in protocol order; its
            // directory is what every crashed run must converge to.
            let order = Mutex::new(Vec::new());
            let hook = Hook(|name: &'static str| {
                order.lock().expect("order").push(name);
                Ok(())
            });
            let reg = MemRegistry::new();
            run_import(&w, &hook, real(), &reg).unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(*order.lock().expect("order"), POINTS, "{label}: points hit");
            let reference = tree_digest(w.dir.path());
            assert!(
                reference.len() > 12,
                "{label}: the reference holds {} entries",
                reference.len()
            );

            for (i, point) in POINTS.iter().enumerate() {
                let tag = format!("{label} {point}");
                clear(w.dir.path());
                let reg = MemRegistry::new();

                // The kill: at the first and only hit of the point.
                let hits = AtomicUsize::new(0);
                let hook = Hook(|name: &'static str| {
                    if name == *point {
                        hits.fetch_add(1, Ordering::SeqCst);
                        return Err(build::died());
                    }
                    Ok(())
                });
                let died = run_import(&w, &hook, real(), &reg);
                assert!(matches!(died, Err(ImportError::Point(_))), "{tag}");
                assert_eq!(hits.load(Ordering::SeqCst), 1, "{tag}");

                // Exact state. Before the rename (points 0 to 4) the volume
                // exists only as `<uuid>.importing`: no entry of `D` is a
                // volume to a scan, and the registry is empty.
                let renamed = i >= position("import.after_rename");
                let registered = i >= position("import.after_registry");
                assert_eq!(
                    volumes_in(w.dir.path()).len(),
                    usize::from(renamed),
                    "{tag}: volumes"
                );
                assert_eq!(final_dir(&w).exists(), renamed, "{tag}: D/<uuid>");
                assert_eq!(
                    scratch_dir(&w).exists(),
                    !renamed,
                    "{tag}: the scratch directory"
                );
                assert_eq!(reg.len(), usize::from(registered), "{tag}: registry");
                let root = if renamed {
                    final_dir(&w)
                } else {
                    scratch_dir(&w)
                };

                // Step 1 is in every state; the rest only from its point on.
                assert!(
                    root.join("volume").is_file() && root.join("volume.json").is_file(),
                    "{tag}"
                );
                let keyring = w.local_keyring_path();
                let has_keyring = w.keyed() && i >= position("import.after_keyring");
                assert_eq!(keyring.exists(), has_keyring, "{tag}: the family keyring");
                if has_keyring {
                    assert_eq!(
                        std::fs::read(&keyring).expect("keyring"),
                        w.keyring.clone().expect("keyed"),
                        "{tag}"
                    );
                }
                // The family directory is made before the volume (step 0) and
                // a plain volume has none.
                assert_eq!(
                    w.dir.path().join("families").exists(),
                    w.keyed(),
                    "{tag}: families/"
                );
                let commits = std::fs::read_dir(root.join("state/commits"))
                    .expect("commits dir")
                    .count();
                assert_eq!(
                    commits,
                    if i >= position("import.after_commits") {
                        window.len()
                    } else {
                        0
                    },
                    "{tag}: commits"
                );
                let pins = root.join("state/pins");
                assert_eq!(
                    pins.exists(),
                    i >= position("import.after_pins"),
                    "{tag}: state/pins"
                );
                if i >= position("import.after_pins") {
                    let file = LocalPinsFile::decode(&std::fs::read(&pins).expect("pins"))
                        .expect("decode pins");
                    assert!(file.floor.is_none(), "{tag}: a floor was recorded");
                }
                assert_eq!(
                    root.join("index/manifest").exists(),
                    i >= position("import.after_index"),
                    "{tag}: index manifest"
                );
                assert!(
                    !root.join("index/manifest.prev").exists(),
                    "{tag}: an older generation"
                );

                if renamed {
                    // Whole: it opens, with the window and no floor.
                    let vol = open_volume(&w, &root);
                    assert_eq!(commit_seqs(&vol), window, "{tag}");
                }

                // Convergence: the same command, run again.
                let again = run_import(&w, &Quiet, real(), &reg);
                if registered {
                    let e = again.expect_err("registered volume");
                    assert!(
                        matches!(e, ImportError::VolumeExists { .. }),
                        "{tag}: {e:?}"
                    );
                } else {
                    let done = again.unwrap_or_else(|e| panic!("{tag}: {e}"));
                    assert_eq!(
                        done.resumed,
                        i == position("import.after_rename"),
                        "{tag}: finishing a renamed volume"
                    );
                }
                assert_eq!(reg.len(), 1, "{tag}: registered once");
                assert_eq!(
                    tree_digest(w.dir.path()),
                    reference,
                    "{tag}: converged state"
                );
            }
        }
    }
}

/// Death between the rename and the fsync of `D/`: the rename may be only in
/// memory, so the next run must fsync `D/` before it makes the registry entry.
#[test]
fn import_crash_between_rename_and_data_directory_fsync_converges() {
    use build::Ev;
    for mode in MODES {
        for chunk in CHUNKS {
            let w = World::new(mode, chunk);
            seed_indexed(&w);
            let label = w.label();
            let rec = Rec::new(w.dir.path());
            rec.fail_data_dir_fsync_after_rename();
            let reg = MemRegistry::new();
            reg.with_rec(&rec);
            let failed = run_import(&w, &Quiet, rec.clone(), &reg);
            assert!(
                matches!(failed, Err(ImportError::Io { .. })),
                "{label}: {failed:?}"
            );
            assert!(
                final_dir(&w).is_dir() && !scratch_dir(&w).exists(),
                "{label}"
            );
            assert_eq!(reg.len(), 0, "{label}: registered before the fsync");
            rec.take();

            let done = run_import(&w, &Quiet, rec.clone(), &reg)
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert!(done.resumed, "{label}");
            let events = rec.take();
            let sync = events
                .iter()
                .position(|e| *e == Ev::FsyncDir(".".to_owned()))
                .unwrap_or_else(|| panic!("{label}: D/ is not fsynced: {events:?}"));
            let register = events
                .iter()
                .position(|e| *e == Ev::Mark("register".to_owned()))
                .unwrap_or_else(|| panic!("{label}: not registered: {events:?}"));
            assert!(sync < register, "{label}: the entry came before the fsync");
            assert_eq!(reg.len(), 1, "{label}");
        }
    }
}
