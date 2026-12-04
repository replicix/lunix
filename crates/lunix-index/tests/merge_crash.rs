//! A kill in or around a merge leaves an index whose next persist, of
//! another size level, must not put a merged run out of id order: the FULL
//! commit lists the ids of the runs oldest first, strictly ascending, and one
//! that does not ascend fails every cut at C6, durably (P2 slicecap review M1).
//! A child process persists three runs of 3 000 entries and one of 5 200 in
//! turn (level 0 and level 1) with `max_runs_per_level` 2, so same-level and cross-level
//! merges are due often; the parent kills it at the n-th manifest swap
//! (before it, and after it), reopens, and persists on. Needs
//! `--features crashpoints`.
#![cfg(feature = "crashpoints")]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use common::{cid, hint, open_with, Ids};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::IdAllocator;

const ROUNDS: u64 = 12;
const REWRITTEN: u64 = 50;
const MAX_RUNS: usize = 2;

/// One round: `REWRITTEN` ids that every round rewrites (the newest copy is the
/// round's), and fresh ids up to 3 000 or 5 200 entries, then a persist.
fn round(ix: &lunix_index::LsmIndex, r: u64) {
    // Three persists of level 0 (a same-level window is due with `max` 2),
    // then one of level 1.
    let n = if r.is_multiple_of(4) { 5_200 } else { 3_000 };
    for k in 0..REWRITTEN {
        ix.insert(cid(k), hint(r, k as u32)).expect("insert");
    }
    for k in REWRITTEN..n {
        ix.insert(cid(r * 100_000 + k), hint(r, k as u32))
            .expect("insert");
    }
    ix.persist(common::seg(r)).expect("persist");
}

fn ascending(ix: &lunix_index::LsmIndex, what: &str) {
    let runs = ix.runs().expect("runs");
    assert!(
        runs.windows(2).all(|w| w[0].id < w[1].id),
        "{what}: the run ids do not ascend: {:?}",
        runs.iter().map(|r| r.id).collect::<Vec<_>>()
    );
}

#[test]
fn child_body() {
    let Some(dir) = std::env::var_os("LUNIX_MERGE_CHILD_DIR") else {
        return;
    };
    let ids = Ids::new();
    ids.observe(2_000_000);
    let ix = open_with(Path::new(&dir), &ids, MAX_RUNS);
    println!("merge start");
    for r in 1..=ROUNDS {
        round(&ix, r);
    }
    println!("survived");
    lunix_iface::crashpoint::dump_counts().expect("counts");
}

fn spawn(dir: &Path, envs: &[(&str, &str)]) -> std::process::Output {
    let mut c = Command::new(std::env::current_exe().expect("exe"));
    c.args(["--exact", "child_body", "--nocapture", "--test-threads=1"])
        .env("LUNIX_MERGE_CHILD_DIR", dir);
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().expect("spawn child")
}

/// The swaps a whole run of the child makes.
fn swaps() -> u64 {
    let dir = tempfile::tempdir().expect("tmp");
    let counts = dir.path().join("counts");
    let out = spawn(
        dir.path(),
        &[
            ("LUNIX_CRASH_AT", "none.never:1"),
            ("LUNIX_CRASH_COUNT", counts.to_str().expect("utf8")),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let text = std::fs::read_to_string(&counts).expect("counts");
    text.lines()
        .find_map(|l| {
            l.strip_prefix("index.before_manifest_swap")?
                .trim()
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no count in {text}"))
}

#[test]
fn a_kill_at_any_swap_leaves_an_index_that_persists_on_in_id_order() {
    let total = swaps();
    // More swaps than persists: merges happened, same-level and cross-level.
    assert!(total > ROUNDS, "{total} swaps for {ROUNDS} persists");
    for point in ["index.before_manifest_swap", "index.after_manifest_swap"] {
        for hit in 1..=total {
            let dir = tempfile::tempdir().expect("tmp");
            let at = format!("{point}:{hit}");
            let out = spawn(dir.path(), &[("LUNIX_CRASH_AT", &at)]);
            let text = String::from_utf8_lossy(&out.stdout);
            assert_eq!(out.status.signal(), Some(9), "killed at {at}: {text}");
            let ids = Ids::new();
            ids.observe(3_000_000);
            let ix = open_with(dir.path(), &ids, MAX_RUNS);
            ascending(&ix, &format!("{at}: after the reopen"));
            // Persists are atomic: every rewritten id has one copy, a round's.
            let seen = ix.get(&cid(0)).expect("get").map(|c| c.hint.seg);
            for k in 0..REWRITTEN {
                let got = ix.get(&cid(k)).expect("get").map(|c| c.hint.seg);
                assert_eq!(got, seen, "{at}: id {k}");
            }
            let done = seen.map_or(0, |s| s.raw());
            // The next persists, of both levels, in whatever state the kill left.
            for r in done + 1..=done + 4 {
                round(&ix, r);
                ascending(&ix, &format!("{at}: after round {r}"));
            }
            for k in 0..REWRITTEN {
                let c = ix.get(&cid(k)).expect("get").expect("entry");
                assert_eq!(
                    c.hint.seg,
                    common::seg(done + 4),
                    "{at}: newest copy of {k}"
                );
            }
        }
    }
}
