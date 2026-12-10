//! Process-kill tests of the warm crash points (M13, run F). A child process
//! warms the index of an imported volume and is SIGKILLed at a named
//! `crashpoint!`, in the warmer (`warm.*`) or in the index calls it makes
//! (`index.adopt.*`, `index.absorb.*`, `index.finish.*`); the parent warms the
//! same directory again: the index must end complete and hold exactly what an
//! uninterrupted warm holds. Every point must fire: a child that survives
//! fails the test. Needs `--features crashpoints`.
//!
//! Plain mode only: its bucket is a pure function of the fixtures, so the
//! parent's own bucket holds the same bytes as the child's.
#![cfg(feature = "crashpoints")]

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/warm.rs"]
mod warm;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use lunix_format::CryptoMode;
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_sync::import::{NoWarmPoints, WarmPhase, Warmer, WARM_POINTS};

use warm::{copy_dir, entries, expected_entries, sorted, Fixture};

const CHUNK: u32 = 16_384;

/// The index's own points a warm passes, in the order it passes them.
const INDEX_POINTS: &[&str] = &[
    "index.adopt.after_stage",
    "index.adopt.after_rename",
    "index.adopt.after_swap",
    "index.adopt_local.after_swap",
    "index.absorb.after_swap",
    "index.finish.before_swap",
    "index.finish.after_swap",
];

/// The child: warms the volume directory `LUNIX_KILL_DIR`; `LUNIX_CRASH_AT`
/// kills it.
#[test]
fn child_body() {
    let Some(dir) = std::env::var_os("LUNIX_KILL_DIR") else {
        return;
    };
    let fx = Fixture::at(CryptoMode::Plain, CHUNK, Path::new(&dir));
    let ix = fx.open_index();
    let w = Warmer::start(fx.deps(ix, Arc::new(NoWarmPoints))).expect("start");
    let s = w.wait();
    println!("child done {s}");
}

fn child(dir: &Path, point: &str) -> std::process::Output {
    Command::new(std::env::current_exe().expect("test binary"))
        .args(["child_body", "--exact", "--nocapture", "--test-threads=1"])
        .env("LUNIX_KILL_DIR", dir)
        .env("LUNIX_CRASH_AT", point)
        .output()
        .expect("spawn the child")
}

#[test]
fn warm_points_kill_and_the_rerun_converges() {
    lunix_iface::crashpoint::check_registry().expect("a well formed registry");
    let points: Vec<&str> = WARM_POINTS.iter().chain(INDEX_POINTS).copied().collect();
    for point in &points {
        assert!(
            lunix_iface::crashpoint::registered().contains(point),
            "{point} is not a crashpoint! site of this build"
        );
    }
    let imported = Fixture::new(CryptoMode::Plain, CHUNK);
    let scratch = tempfile::tempdir().expect("tempdir");
    for point in points {
        let work = scratch.path().join("vol");
        if work.exists() {
            std::fs::remove_dir_all(&work).expect("clear");
        }
        copy_dir(&imported.dir, &work);
        if point == "index.adopt_local.after_swap" {
            // A run an earlier pass renamed and died before the swap.
            let (id, e, c) = warm::runs_in_bucket().remove(0);
            let name = lunix_format::paths::index_run(id);
            let file = name.rsplit('/').next().expect("file name");
            std::fs::write(work.join("index").join(file), warm::run_bytes(id, &e, &c))
                .expect("leftover run");
        }
        let out = child(&work, point);
        assert_eq!(
            out.status.signal(),
            Some(9),
            "{point}: the child was not killed at the point: {:?} {}",
            out.status,
            String::from_utf8_lossy(&out.stdout)
        );
        let fx = Fixture::at(CryptoMode::Plain, CHUNK, &work);
        let ix = fx.open_index();
        let w = Warmer::start(fx.deps(ix.clone(), Arc::new(NoWarmPoints))).expect("start");
        let s = w.wait();
        assert_eq!(s.phase, WarmPhase::Done, "{point}: {s}");
        assert_eq!(ix.mode(), IndexMode::Complete, "{point}");
        assert_eq!(entries(&*ix), sorted(expected_entries()), "{point}");
        let staged: Vec<_> = std::fs::read_dir(fx.index_dir())
            .expect("index dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(
            staged.is_empty(),
            "{point}: a staged run is left: {staged:?}"
        );
    }
}
