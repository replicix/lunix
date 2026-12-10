//! Kill tests of the lazy index (M13 runs A1 to A5). A child process runs one
//! operation and is killed (SIGKILL) at a named crash point; the parent
//! reopens the directory. Every point named here must fire: a child that
//! survives fails the test. Needs `--features crashpoints`.
#![cfg(feature = "crashpoints")]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use common::{cid, hint, open, seg, Footers, Ids};
use lunix_format::{ObjId, RunId};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::{IdAllocator, SegmentFooters};
use lunix_index::LsmIndex;

fn run(n: u64) -> RunId {
    ObjId::new(0, n).expect("run id")
}

/// The bytes of run 3, holding two entries of segment 9.
fn run3_bytes() -> Vec<u8> {
    use lunix_format::index_run::{IndexEntry, IndexRun};
    let mut es: Vec<IndexEntry> = (1..=2u64)
        .map(|c| IndexEntry {
            chunk_id: cid(c),
            seg: seg(9),
            off: 0,
            clen: 500,
        })
        .collect();
    es.sort_by_key(|e| e.chunk_id);
    let run =
        IndexRun::seal(run(3), es, vec![seg(9)], |b| *blake3::hash(b).as_bytes()).expect("seal");
    let mut out = Vec::new();
    run.encode(&mut out).expect("encode");
    out
}

struct Bytes(Vec<u8>);

impl lunix_iface::index::RunSource for Bytes {
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        let (o, l) = (offset as usize, len as usize);
        out.extend_from_slice(self.0.get(o..o + l).expect("in range"));
        Ok(())
    }
}

/// The child: the operation named by `LUNIX_IMPORT_OP` on the directory
/// `LUNIX_IMPORT_DIR`.
#[test]
fn child_body() {
    let (Some(dir), Some(op)) = (
        std::env::var_os("LUNIX_IMPORT_DIR"),
        std::env::var("LUNIX_IMPORT_OP").ok(),
    ) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let ids = Ids::new();
    ids.observe(2_000_000);
    println!("op start");
    match op.as_str() {
        "seed" => LsmIndex::seed_pending(&dir, &[run(3), run(5)], &[seg(1)]).expect("seed"),
        "replace" => {
            let ix = open(&dir, &ids);
            ix.replace_pending(&[run(4), run(6)], &[seg(7)])
                .expect("replace");
        }
        "absorb" => {
            let ix = open(&dir, &ids);
            let f = Footers::default();
            f.add(seg(7), &[(cid(1), hint(7, 0))]);
            let fb = f.segment_footer(seg(7)).expect("footer");
            ix.absorb(&[(seg(7), fb)]).expect("absorb");
        }
        "finish" => open(&dir, &ids).finish_lazy().expect("finish"),
        "adopt" => {
            let ix = open(&dir, &ids);
            let bytes = run3_bytes();
            let len = bytes.len() as u64;
            ix.adopt_run(run(3), len, &mut Bytes(bytes)).expect("adopt");
        }
        other => panic!("unknown op {other}"),
    }
    println!("survived");
}

fn kill_at(dir: &Path, op: &str, point: &str) {
    let exe = std::env::current_exe().expect("exe");
    let out = Command::new(exe)
        .args(["--exact", "child_body", "--nocapture", "--test-threads=1"])
        .env("LUNIX_IMPORT_DIR", dir)
        .env("LUNIX_IMPORT_OP", op)
        .env("LUNIX_CRASH_AT", point)
        .output()
        .expect("spawn child");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.signal(),
        Some(9),
        "{op} killed at {point}: {text}"
    );
    assert!(text.contains("op start"), "killed inside {op}: {text}");
    assert!(!text.contains("survived"), "{op} passed {point}: {text}");
}

/// An index with one persisted run, condemned segment 1.
fn old_index(dir: &Path) -> RunId {
    let ids = Ids::new();
    let ix = open(dir, &ids);
    ix.insert(cid(1), hint(1, 0)).expect("insert");
    let id = ix.persist(seg(1)).expect("persist")[0].id;
    ix.mark_condemned(seg(1)).expect("condemn");
    id
}

#[test]
fn seed_killed_before_the_swap_leaves_nothing() {
    let dir = tempfile::tempdir().expect("tmp");
    kill_at(dir.path(), "seed", "index.before_manifest_swap");
    let ids = Ids::new();
    let ix = open(dir.path(), &ids);
    assert_eq!(ix.mode(), IndexMode::Complete, "no manifest: a fresh start");
    assert!(ix.pending_runs().expect("pending").is_empty());
    drop(ix);
    // The seed can be run again.
    LsmIndex::seed_pending(dir.path(), &[run(3)], &[]).expect("seed after a kill");
}

#[test]
fn seed_killed_after_the_swap_is_lazy() {
    let dir = tempfile::tempdir().expect("tmp");
    kill_at(dir.path(), "seed", "index.after_manifest_swap");
    let ix = open(dir.path(), &Ids::new());
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(3), run(5)]);
    assert!(!dir.path().join("index/manifest.prev").exists());
}

#[test]
fn replace_killed_before_the_swap_keeps_the_old_timeline() {
    let dir = tempfile::tempdir().expect("tmp");
    let old = old_index(dir.path());
    kill_at(dir.path(), "replace", "index.before_manifest_swap");
    let ix = open(dir.path(), &Ids::new());
    assert_eq!(ix.mode(), IndexMode::Complete, "still the old index");
    assert!(ix.get(&cid(1)).expect("get").is_some());
    assert_eq!(ix.runs().expect("runs")[0].id, old);
    assert!(!ix.lost_state());
}

#[test]
fn replace_killed_after_the_swap_is_lazy_with_orphans_at_most() {
    let dir = tempfile::tempdir().expect("tmp");
    let old = old_index(dir.path());
    kill_at(dir.path(), "replace", "index.after_manifest_swap");
    let ix = open(dir.path(), &Ids::new());
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(4), run(6)]);
    assert!(ix.runs().expect("runs").iter().all(|r| r.size_bytes == 0));
    assert!(ix.get(&cid(1)).expect("get").is_none(), "old entries gone");
    assert!(ix.condemned().expect("condemned").is_empty());
    // The old run file may still be on disk: no manifest names it.
    let listed = ix.all_runs().expect("all_runs");
    assert!(listed.iter().all(|r| r.id == old), "{listed:?}");
}

fn seeded_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tmp");
    LsmIndex::seed_pending(dir.path(), &[run(3), run(5)], &[]).expect("seed");
    dir
}

/// The staged file or the renamed one may be left, never a half-installed
/// run: the manifest decides.
fn adopt_state(dir: &Path) -> (LsmIndex, bool, bool) {
    let ix = open(dir, &Ids::new());
    let named = ix
        .runs()
        .expect("runs")
        .iter()
        .any(|r| r.id == run(3) && r.size_bytes > 0);
    let file = dir.join("index").join(run(3).to_string()).exists();
    (ix, named, file)
}

#[test]
fn adopt_run_after_crash_after_stage() {
    let dir = seeded_dir();
    kill_at(dir.path(), "adopt", "index.adopt.after_stage");
    let (ix, named, file) = adopt_state(dir.path());
    assert!(!named && !file, "only a staged file existed, now swept");
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(3), run(5)]);
    assert!(!dir.path().join("index/0000000000000003.tmp").exists());
    // And the run can be adopted after the kill.
    let bytes = run3_bytes();
    let len = bytes.len() as u64;
    ix.adopt_run(run(3), len, &mut Bytes(bytes))
        .expect("adopt again");
}

#[test]
fn adopt_run_after_crash_between_rename_and_swap() {
    let dir = seeded_dir();
    kill_at(dir.path(), "adopt", "index.adopt.after_rename");
    let (ix, named, file) = adopt_state(dir.path());
    assert!(file, "the renamed file is on disk");
    assert!(!named, "but no manifest names it: still pending");
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(3), run(5)]);
    assert_eq!(ix.mode(), IndexMode::Lazy);
    let bytes = run3_bytes();
    let len = bytes.len() as u64;
    ix.adopt_run(run(3), len, &mut Bytes(bytes))
        .expect("adopt over the file");
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(5)]);
}

#[test]
fn adopt_run_after_crash_after_swap() {
    let dir = seeded_dir();
    kill_at(dir.path(), "adopt", "index.adopt.after_swap");
    let (ix, named, file) = adopt_state(dir.path());
    assert!(named && file);
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(5)]);
    assert!(ix.get(&cid(1)).expect("get").is_some());
}

#[test]
fn absorb_killed_after_the_swap_keeps_the_run() {
    let dir = tempfile::tempdir().expect("tmp");
    LsmIndex::seed_pending(dir.path(), &[], &[seg(7)]).expect("seed");
    kill_at(dir.path(), "absorb", "index.absorb.after_swap");
    let ix = open(dir.path(), &Ids::new());
    assert_eq!(ix.mode(), IndexMode::Lazy);
    let hit = ix.get_for_dedup(&cid(1)).expect("dedup").expect("durable");
    assert_eq!(hit.confirm, lunix_iface::index::Confirm::Hinted);
    assert_eq!(ix.runs().expect("runs").len(), 1);
}

#[test]
fn absorb_killed_before_the_swap_keeps_nothing() {
    let dir = tempfile::tempdir().expect("tmp");
    LsmIndex::seed_pending(dir.path(), &[], &[seg(7)]).expect("seed");
    kill_at(dir.path(), "absorb", "index.before_manifest_swap");
    let ix = open(dir.path(), &Ids::new());
    assert!(
        ix.get(&cid(1)).expect("get").is_none(),
        "not named, not served"
    );
    assert!(ix.runs().expect("runs").is_empty());
    assert_eq!(ix.mode(), IndexMode::Lazy);
}

fn finish_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tmp");
    LsmIndex::seed_pending(dir.path(), &[], &[]).expect("seed: nothing to fetch");
    dir
}

#[test]
fn crash_in_finish_stays_lazy() {
    let dir = finish_dir();
    kill_at(dir.path(), "finish", "index.finish.before_swap");
    let ix = open(dir.path(), &Ids::new());
    assert_eq!(ix.mode(), IndexMode::Lazy, "the swap never happened");
    ix.finish_lazy().expect("finish after the kill");
    assert_eq!(ix.mode(), IndexMode::Complete);
}

#[test]
fn crash_after_finish_swap_is_complete() {
    let dir = finish_dir();
    kill_at(dir.path(), "finish", "index.finish.after_swap");
    let ix = open(dir.path(), &Ids::new());
    assert_eq!(ix.mode(), IndexMode::Complete, "the swap is durable");
}
