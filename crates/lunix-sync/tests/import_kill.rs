//! Process-kill tests of the `import.*` crash points (M13, run D). A child
//! process runs an import and is SIGKILLed at a named `crashpoint!`; the
//! parent looks at the directory and runs the import again. Every point must
//! fire: a child that survives fails the test. Needs `--features crashpoints`.
//!
//! The bucket and the registry are in the child's memory, so the parent cannot
//! rerun against the child's bucket. In plain mode the bucket is a pure
//! function of the fixtures: the parent's own world holds the same bytes, and
//! the rerun and the comparison with a clean run are real. In the keyed modes
//! the key material is random per process; there the parent checks the state
//! the kill left, and the in-process hook test (`import_crash.rs`) holds the
//! convergence.
#![cfg(feature = "crashpoints")]

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use lunix_format::CryptoMode;
use lunix_store::RealFs;
use lunix_sync::import::{import, ImportPorts, POINTS};

use build::{final_dir_of, seed_indexed, store_options, tree_digest, MemRegistry, Quiet};
use policy::World;

const CHUNK: u32 = 16_384;

fn mode_name(m: CryptoMode) -> &'static str {
    match m {
        CryptoMode::Plain => "plain",
        CryptoMode::Integrity => "integrity",
        CryptoMode::Encrypted => "encrypted",
    }
}

fn mode_of(s: &str) -> CryptoMode {
    match s {
        "plain" => CryptoMode::Plain,
        "integrity" => CryptoMode::Integrity,
        _ => CryptoMode::Encrypted,
    }
}

/// Imports into `dir` (not the world's own tempdir, so that the path, which
/// `volume.json` records, is the same in every process).
fn run(
    w: &World,
    dir: &Path,
) -> Result<lunix_sync::import::Imported, lunix_sync::import::ImportError> {
    let mut req = w.request();
    req.dir = dir;
    import(
        &req,
        &ImportPorts {
            backend: &w.root,
            points: &Quiet,
            registrar: &MemRegistry::default(),
            store: store_options(Arc::new(RealFs)),
        },
    )
}

/// The child: `LUNIX_KILL_DIR` and `LUNIX_KILL_MODE`; `LUNIX_CRASH_AT` kills it.
#[test]
fn child_body() {
    let (Some(dir), Ok(mode)) = (
        std::env::var_os("LUNIX_KILL_DIR"),
        std::env::var("LUNIX_KILL_MODE"),
    ) else {
        return;
    };
    let w = World::new(mode_of(&mode), CHUNK);
    seed_indexed(&w);
    let done = run(&w, Path::new(&dir)).expect("the child's import");
    println!("child done resumed={}", done.resumed);
}

fn child(dir: &Path, mode: CryptoMode, point: Option<&str>) -> std::process::Output {
    let mut cmd = Command::new(std::env::current_exe().expect("test binary"));
    cmd.args(["child_body", "--exact", "--nocapture", "--test-threads=1"])
        .env("LUNIX_KILL_DIR", dir)
        .env("LUNIX_KILL_MODE", mode_name(mode));
    if let Some(p) = point {
        cmd.env("LUNIX_CRASH_AT", p);
    }
    cmd.output().expect("spawn the child")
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
fn import_points_kill_leaves_nothing_usable_and_reruns_converge() {
    lunix_iface::crashpoint::check_registry().expect("a well formed registry");
    for point in POINTS {
        assert!(
            lunix_iface::crashpoint::registered().contains(point),
            "{point} is not a crashpoint! site of this build"
        );
    }
    let scratch = tempfile::tempdir().expect("tempdir");
    let dir: PathBuf = scratch.path().to_path_buf();

    for mode in [
        CryptoMode::Plain,
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
    ] {
        // The reference: a clean run in this process (plain mode only).
        let w = World::new(mode, CHUNK);
        seed_indexed(&w);
        let mut reference = None;
        if mode == CryptoMode::Plain {
            run(&w, &dir).expect("the clean run");
            reference = Some(tree_digest(&dir));
            clear(&dir);
        }
        for (i, point) in POINTS.iter().enumerate() {
            let tag = format!("{mode:?} {point}");
            clear(&dir);
            let out = child(&dir, mode, Some(point));
            assert_eq!(
                out.status.signal(),
                Some(9),
                "{tag}: the child was not killed at the point: {:?} {}",
                out.status,
                String::from_utf8_lossy(&out.stdout)
            );
            let renamed = i
                >= POINTS
                    .iter()
                    .position(|p| *p == "import.after_rename")
                    .expect("listed");
            let uuid_dir = final_dir_of(&dir, &w.uuid());
            assert_eq!(uuid_dir.exists(), renamed, "{tag}: D/<uuid>");
            let mut scratch_name = uuid_dir.clone().into_os_string();
            scratch_name.push(".importing");
            assert_eq!(
                PathBuf::from(scratch_name).exists(),
                !renamed,
                "{tag}: scratch"
            );
            assert_eq!(
                std::fs::read_dir(&dir)
                    .expect("read dir")
                    .filter(|e| e
                        .as_ref()
                        .is_ok_and(|e| e.file_name().to_string_lossy() == w.uuid().to_string()))
                    .count(),
                usize::from(renamed),
                "{tag}: volumes a scan would find"
            );
            if let Some(reference) = &reference {
                // Same bucket bytes in this process: finish it here.
                let done = run(&w, &dir).unwrap_or_else(|e| panic!("{tag}: rerun: {e}"));
                // At `import.after_registry` the registry lives in the child's
                // memory, so the rerun finds it empty and resumes: this point
                // tests the resume, not the state after the registry. The real
                // case, a registry that holds the volume, is `import_crash`'s
                // (in process).
                let resumed_point =
                    *point == "import.after_rename" || *point == "import.after_registry";
                assert_eq!(done.resumed, resumed_point, "{tag}");
                assert_eq!(&tree_digest(&dir), reference, "{tag}: converged state");
            }
        }
    }
}
