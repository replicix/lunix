//! Process-kill tests of the `reconcile.*` crash points (M13, run E). A child
//! process imports a plain volume into a directory the parent names, moves the
//! bucket on, and runs the offline reconcile; it is SIGKILLed at the `n`th hit
//! of a named `crashpoint!`. The parent decides again on what the kill left,
//! reruns the reconcile and compares the end state with a clean run. Every
//! hit of every point is killed once; a child that survives a hit that must
//! exist fails the test. Needs `--features crashpoints`.
//!
//! Plain mode only: the bucket is then a pure function of the fixtures, so the
//! parent's own world holds the child's bytes. (The keyed modes are covered by
//! the in-process hook test of `import_reconcile.rs`.)
#![cfg(feature = "crashpoints")]

mod chain_common;
#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/reconcile.rs"]
mod fx;

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use lunix_format::CryptoMode;
use lunix_iface::store::CommitStore;
use lunix_sync::reconcile::{Case, NoReconcilePoints, OfflineOutcome, POINTS};

use fx::*;

const CHUNK: u32 = 16_384;

/// The child: `LUNIX_KILL_DIR` and `LUNIX_KILL_SCENE`; `LUNIX_CRASH_AT` kills it.
#[test]
fn child_body() {
    let (Some(dir), Ok(scene)) = (
        std::env::var_os("LUNIX_KILL_DIR"),
        std::env::var("LUNIX_KILL_SCENE"),
    ) else {
        return;
    };
    let scene = SCENES[scene.parse::<usize>().expect("a scene number")];
    let w = Bucket::new(CryptoMode::Plain, CHUNK);
    let s = setup(&w, Path::new(&dir), scene);
    seed_state(&w, &s.dir);
    let v = window(&w);
    run_offline(&w, &s.dir, &v, &s.below, &NoReconcilePoints).expect("the child's reconcile");
    println!("child done");
}

fn child(dir: &Path, scene: usize, kill: &str) -> std::process::Output {
    Command::new(std::env::current_exe().expect("test binary"))
        .args(["child_body", "--exact", "--nocapture", "--test-threads=1"])
        .env("LUNIX_KILL_DIR", dir)
        .env("LUNIX_KILL_SCENE", scene.to_string())
        .env("LUNIX_CRASH_AT", kill)
        .output()
        .expect("spawn the child")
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
fn reconcile_points_kill_and_reruns_converge() {
    lunix_iface::crashpoint::check_registry().expect("a well formed registry");
    let offline: Vec<&'static str> = POINTS
        .iter()
        .copied()
        .filter(|p| *p != "reconcile.after_adopt")
        .collect();
    for p in &offline {
        assert!(
            lunix_iface::crashpoint::registered().contains(p),
            "{p} is not a crashpoint! site of this build"
        );
    }
    let kill_root = tempfile::tempdir().expect("tempdir");
    let kill_dir: PathBuf = kill_root.path().to_path_buf();
    let mut kills = 0u64;
    let mut expected = 0u64;
    for (i, scene) in SCENES.into_iter().enumerate() {
        // The reference: the same world, a clean run on a scratch copy.
        let w = Bucket::new(CryptoMode::Plain, CHUNK);
        let s = setup(&w, w.dir.path(), scene);
        seed_state(&w, &s.dir);
        let v = window(&w);
        run_offline(&w, &s.dir, &v, &s.below, &NoReconcilePoints).expect("the clean run");
        let reference = finals(&w, &s.dir);
        assert_eq!(reference.snap.commits, s.commits, "{scene:?}");
        // One hit per step, one per aside.
        expected += 5 + s.aside.len() as u64;

        for point in &offline {
            let must = *point != "reconcile.after_aside" || !s.aside.is_empty();
            for nth in 1u64.. {
                clear(&kill_dir);
                let tag = format!("{scene:?} {point}:{nth}");
                let out = child(&kill_dir, i, &format!("{point}:{nth}"));
                if out.status.success() {
                    assert!(nth > 1 || !must, "{tag}: the point never fired");
                    break;
                }
                assert_eq!(
                    out.status.signal(),
                    Some(9),
                    "{tag}: the child did not die at the point: {:?} {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                );
                kills += 1;
                // The next attach: decide again from the commit stores, rerun.
                let dir = build::final_dir_of(&kill_dir, &w.uuid());
                for round in 0..3 {
                    match run_offline(&w, &dir, &v, &s.below, &NoReconcilePoints)
                        .unwrap_or_else(|e| panic!("{tag}: rerun {round}: {e}"))
                    {
                        OfflineOutcome::Done { .. } => {}
                        OfflineOutcome::NotNeeded(d) => {
                            if d.case() == Case::Adopt {
                                let vol = build::open_volume(&w, &dir);
                                for seq in d.bucket_above() {
                                    CommitStore::put(&vol, *seq, &v.window[seq]).expect("adopt");
                                }
                            }
                            break;
                        }
                    }
                }
                assert_eq!(finals(&w, &dir), reference, "{tag}: converged");
            }
        }
    }
    assert_eq!(kills, expected, "every hit of every point was killed once");
}
