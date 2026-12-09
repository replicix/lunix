//! A kill (`SIGKILL`) at each crash point of the slab, in turn and at the
//! first, a middle and the last hit of it: append, checkpoint, rewrite, and a
//! removal. The parent reopens what the child left. Whatever the point, the
//! reopen succeeds, nothing but an entry's own bytes is ever served, an entry
//! the child had stored and not removed is served (a process kill loses no
//! page-cache byte), and a removed one is not. Needs `--features crashpoints`.
#![cfg(feature = "crashpoints")]

mod miss_common;

use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use lunix_cache::slab::entry::Key;
use lunix_cache::slab::{InsertOutcome, Maintained, Slab};
use miss_common::*;

const E: u64 = EH + OVH as u64 + 100;
/// Six entries a file.
const FILE_LEN: u64 = 6 * E + FH;

const POINTS: [&str; 7] = [
    "slab.before_append",
    "slab.after_append",
    "slab.checkpoint.before_rename",
    "slab.after_checkpoint",
    "slab.rewrite.after_copy",
    "slab.rewrite.after_swap",
    "slab_test.after_remove",
];

fn ckey(i: u32) -> Key {
    Key {
        seg: u64::from(1 + i / 6),
        off: i * 4096,
        clen: 100,
        ..dkey(0)
    }
}

fn log(path: &Path, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("progress");
    // One write: it is in the page cache when the process dies.
    f.write_all(format!("{line}\n").as_bytes()).expect("log");
}

/// The child: a workload that rolls files, removes, rewrites and shuts down,
/// logging each acknowledged step.
#[test]
fn child_body() {
    let (Some(dir), Some(progress)) = (
        std::env::var_os("MISS_SLAB_CHILD_DIR"),
        std::env::var_os("MISS_SLAB_PROGRESS"),
    ) else {
        return;
    };
    let (dir, progress) = (Path::new(&dir), Path::new(&progress));
    let s = open_os(dir, FILE_LEN, roomy());
    for i in 0..30 {
        let k = ckey(i);
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored);
        log(progress, &format!("I {i}"));
    }
    // File 1 empty, file 2 one entry live (rewritten), file 3 half.
    for i in (0..11).chain([12, 13, 14]) {
        assert!(s.remove(&ckey(i)));
        log(progress, &format!("R {i}"));
    }
    lunix_iface::crashpoint!("slab_test.after_remove");
    while s.maintain_step().expect("step") != Maintained::Idle {}
    for i in 30..36 {
        let k = ckey(i);
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored);
        log(progress, &format!("I {i}"));
    }
    s.flush().expect("flush");
    assert_eq!(s.remove_segment(6), 6);
    for i in 30..36 {
        log(progress, &format!("R {i}"));
    }
    s.shutdown().expect("shutdown");
    log(progress, "S");
    println!("survived");
    lunix_iface::crashpoint::dump_counts().expect("counts");
}

fn spawn(dir: &Path, progress: &Path, envs: &[(&str, &str)]) -> std::process::Output {
    let mut c = Command::new(std::env::current_exe().expect("exe"));
    c.args(["--exact", "child_body", "--nocapture", "--test-threads=1"])
        .env("MISS_SLAB_CHILD_DIR", dir)
        .env("MISS_SLAB_PROGRESS", progress);
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().expect("spawn child")
}

/// How often a whole run passes each point.
fn hit_counts() -> Vec<(String, u64)> {
    let dir = tempfile::tempdir().expect("tmp");
    let counts = dir.path().join("counts");
    let out = spawn(
        &dir.path().join("vol"),
        &dir.path().join("progress"),
        &[
            ("LUNIX_CRASH_AT", "none.never:1"),
            ("LUNIX_CRASH_COUNT", counts.to_str().expect("utf8")),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    std::fs::read_to_string(&counts)
        .expect("counts")
        .lines()
        .filter_map(|l| {
            let (name, n) = l.split_once(' ')?;
            Some((name.to_owned(), n.trim().parse().ok()?))
        })
        .collect()
}

fn hits_to_kill(total: u64) -> Vec<u64> {
    let mut v: BTreeSet<u64> = BTreeSet::new();
    if total <= 14 {
        v.extend(1..=total);
    } else {
        v.extend([1, 2, total / 2, total - 1, total]);
    }
    v.into_iter().collect()
}

#[test]
fn a_kill_at_any_crash_point_leaves_a_slab_that_serves_only_what_is_right() {
    let counts = hit_counts();
    let mut kills = 0;
    for point in POINTS {
        let total = counts
            .iter()
            .find(|(n, _)| n == point)
            .map_or(0, |(_, n)| *n);
        assert!(total > 0, "the workload never reaches {point}");
        for hit in hits_to_kill(total) {
            let dir = tempfile::tempdir().expect("tmp");
            let vol = dir.path().join("vol");
            let progress = dir.path().join("progress");
            let at = format!("{point}:{hit}");
            let out = spawn(&vol, &progress, &[("LUNIX_CRASH_AT", &at)]);
            assert_eq!(
                out.status.signal(),
                Some(9),
                "killed at {at}: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            kills += 1;
            let text = std::fs::read_to_string(&progress).unwrap_or_default();
            let mut present = BTreeSet::new();
            for l in text.lines() {
                match l.split_once(' ') {
                    Some(("I", i)) => {
                        present.insert(ckey(i.parse().expect("n")));
                    }
                    Some(("R", i)) => {
                        present.remove(&ckey(i.parse().expect("n")));
                    }
                    _ => {}
                }
            }
            let s = open_os(&vol, FILE_LEN, roomy());
            for i in 0..36 {
                let k = ckey(i);
                let got = get(&s, &k);
                assert!(
                    got.as_ref().is_none_or(|b| *b == payload(&k)),
                    "{at}: {k:?} served wrong bytes"
                );
                if present.contains(&k) {
                    assert!(got.is_some(), "{at}: {k:?} was stored and is gone");
                }
            }
            // Removals the child logged hold; only keys it had not yet
            // started to remove may be served.
            let removed: BTreeSet<Key> = text
                .lines()
                .filter_map(|l| l.strip_prefix("R "))
                .map(|i| ckey(i.parse().expect("n")))
                .collect();
            for k in &removed {
                assert!(
                    get(&s, k).is_none(),
                    "{at}: {k:?} was removed and came back"
                );
            }
            // The slab goes on from whatever the kill left.
            let fresh = ckey(100);
            assert_eq!(
                s.insert(fresh, &payload(&fresh)),
                InsertOutcome::Stored,
                "{at}"
            );
            while s.maintain_step().expect("step") != Maintained::Idle {}
            s.shutdown().expect("shutdown");
            let again: Slab = open_os(&vol, FILE_LEN, roomy());
            assert_eq!(get(&again, &fresh), Some(payload(&fresh)), "{at}");
            assert_eq!(again.stats().bad_checkpoints, 0, "{at}");
        }
    }
    assert!(kills >= 30, "{kills} kills");
}
