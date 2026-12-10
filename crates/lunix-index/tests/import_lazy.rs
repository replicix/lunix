//! The lazy index of an imported volume (M13 runs A1 to A5): the manifest
//! state, the doors that could lose it, the order of `runs()`, adopting runs,
//! absorbing footers and finishing.

mod common;

use std::path::Path;

use common::{cid, hint, open, seg, Footers, Ids};
use lunix_format::{ObjId, RunId, SegId};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::SegmentFooters;
use lunix_iface::ErrorKind;
use lunix_index::LsmIndex;

fn run(n: u64) -> RunId {
    ObjId::new(0, n).expect("run id")
}

fn index_dir(root: &Path) -> std::path::PathBuf {
    root.join("index")
}

/// A lazy index of `pending` runs and `absorb` segments, reopened.
fn seeded(root: &Path, ids: &std::sync::Arc<Ids>, pending: &[u64], absorb: &[u64]) -> LsmIndex {
    let p: Vec<RunId> = pending.iter().map(|n| run(*n)).collect();
    let a: Vec<SegId> = absorb.iter().map(|n| seg(*n)).collect();
    LsmIndex::seed_pending(root, &p, &a).expect("seed");
    open(root, ids)
}

/// Flips one byte of `path`.
fn damage(path: &Path) {
    let mut b = std::fs::read(path).expect("read");
    let mid = b.len() / 2;
    b[mid] ^= 0xff;
    std::fs::write(path, b).expect("write");
}

/// A footer source that says its segments live in a bucket too.
struct Remote(Footers);

impl SegmentFooters for Remote {
    fn has_remote_tier(&self) -> bool {
        true
    }
    fn segment_footer(&self, s: SegId) -> lunix_iface::Result<lunix_format::segment::FooterBody> {
        self.0.segment_footer(s)
    }
}

#[test]
fn lazy_manifest_roundtrip() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[3, 5, 8], &[1, 2]);
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert_eq!(
        ix.pending_runs().expect("pending"),
        vec![run(3), run(5), run(8)]
    );
    assert!(!ix.lost_state(), "a seeded manifest is a known state");
    assert!(
        !index_dir(dir.path()).join("manifest.prev").exists(),
        "seeding leaves no older generation"
    );
    drop(ix);
    let ix = open(dir.path(), &ids);
    assert_eq!(ix.mode(), IndexMode::Lazy, "durable across a reopen");
    assert_eq!(ix.pending_runs().expect("pending").len(), 3);
    // Seeding twice refuses: an import starts from nothing.
    let again = LsmIndex::seed_pending(dir.path(), &[run(1)], &[]);
    assert!(again.is_err(), "no second seed over a manifest");
    // Lists out of order are refused before anything is written.
    let other = tempfile::tempdir().expect("tmp");
    assert!(LsmIndex::seed_pending(other.path(), &[run(5), run(3)], &[]).is_err());
    assert!(LsmIndex::seed_pending(other.path(), &[], &[seg(2), seg(2)]).is_err());
    assert!(!index_dir(other.path()).join("manifest").exists());
}

#[test]
fn a_whole_index_is_complete() {
    let dir = tempfile::tempdir().expect("tmp");
    let ix = open(dir.path(), &Ids::new());
    assert_eq!(ix.mode(), IndexMode::Complete);
    assert!(ix.pending_runs().expect("pending").is_empty());
    assert!(!ix.open_report().lazy_unknown);
}

#[test]
fn lazy_survives_manifest_fallback() {
    // Door 1: a run the newest manifest names is damaged; the fallback keeps
    // pending, absorb and the mode of the newest manifest.
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[3, 5], &[1]);
    ix.insert(cid(1), hint(9, 0)).expect("insert");
    let made = ix.persist(seg(9)).expect("persist");
    assert_eq!(made.len(), 1);
    let victim = made[0].id;
    drop(ix);
    damage(&index_dir(dir.path()).join(victim.to_string()));
    let ix = open(dir.path(), &ids);
    assert!(ix.open_report().fell_back, "the damaged run is a fallback");
    assert_eq!(ix.open_report().discarded_runs, vec![victim]);
    assert_eq!(ix.mode(), IndexMode::Lazy, "the fallback kept the mode");
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(3), run(5)]);
    assert!(ix.lost_state(), "the loss of a run is remembered");
    drop(ix);
    // ...and remembered across the next open, which sees a clean manifest.
    let ix = open(dir.path(), &ids);
    assert!(!ix.open_report().fell_back);
    assert!(
        ix.lost_state(),
        "durable: a crash before the repair forgets nothing"
    );
    assert_eq!(ix.mode(), IndexMode::Lazy);
}

#[test]
fn lazy_survives_a_damaged_newest_manifest() {
    // Door 2: `manifest` does not decode; `manifest.prev` does. The older
    // generation is lazy too, and its state is what the open keeps.
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[3, 5], &[1]);
    ix.mark_condemned(seg(1))
        .expect("swap: manifest.prev is now the seed");
    drop(ix);
    assert!(index_dir(dir.path()).join("manifest.prev").exists());
    damage(&index_dir(dir.path()).join("manifest"));
    let ix = open(dir.path(), &ids);
    assert!(ix.open_report().lazy_unknown);
    assert!(ix.lost_state());
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(3), run(5)]);
}

#[test]
fn no_manifest_decodes_is_reported_not_guessed() {
    // Door 3: nothing decodes. The mode cannot be known, so the report says
    // so and `lost_state` stays true until the engine re-derives it.
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    drop(seeded(dir.path(), &ids, &[3], &[1]));
    damage(&index_dir(dir.path()).join("manifest"));
    let ix = open(dir.path(), &ids);
    assert!(ix.open_report().lazy_unknown, "the newest is damaged");
    assert!(ix.lost_state());
    drop(ix);
    let ix = open(dir.path(), &ids);
    assert!(ix.lost_state(), "durable: the clean manifest says lost");
}

#[test]
fn replace_pending_leaves_no_old_generation() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = open(dir.path(), &ids);
    ix.insert(cid(1), hint(1, 0)).expect("insert");
    let old = ix.persist(seg(1)).expect("persist")[0].id;
    ix.mark_condemned(seg(1)).expect("condemn");
    ix.drop_segment(seg(2)).expect("drop");
    assert!(index_dir(dir.path()).join("manifest.prev").exists());
    ix.replace_pending(&[run(4), run(6)], &[seg(7)])
        .expect("replace");
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(4), run(6)]);
    assert!(
        ix.condemned().expect("condemned").is_empty(),
        "flags cleared"
    );
    assert!(ix.get(&cid(1)).expect("get").is_none(), "old entries gone");
    assert!(
        !index_dir(dir.path()).join("manifest.prev").exists(),
        "no older generation to fall back to"
    );
    assert!(
        !index_dir(dir.path()).join(old.to_string()).exists(),
        "the old timeline's run file is removed"
    );
    drop(ix);
    // Even a damaged newest manifest cannot bring the old timeline back.
    damage(&index_dir(dir.path()).join("manifest"));
    let ix = open(dir.path(), &ids);
    assert!(ix.runs().expect("runs").is_empty());
    assert!(ix.get(&cid(1)).expect("get").is_none());
    assert!(ix.lost_state());
    assert!(ix.condemned().expect("condemned").is_empty());
    // Out-of-order lists are refused.
    assert!(ix.replace_pending(&[run(6), run(4)], &[]).is_err());
}

#[test]
fn rebuild_refused_while_lazy() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[3], &[]);
    let f = Footers::default();
    f.add(seg(1), &[(cid(1), hint(1, 0))]);
    let e = ix.rebuild(&[seg(1)], &f).expect_err("lazy refuses");
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    assert_eq!(ix.mode(), IndexMode::Lazy, "and nothing changed");
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(3)]);
    assert!(ix.get(&cid(1)).expect("get").is_none());
}

#[test]
fn rebuild_refused_with_a_remote_tier() {
    let dir = tempfile::tempdir().expect("tmp");
    let ix = open(dir.path(), &Ids::new());
    let f = Remote(Footers::default());
    f.0.add(seg(1), &[(cid(1), hint(1, 0))]);
    let e = ix.rebuild(&[seg(1)], &f).expect_err("tier refuses");
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    // The same footers without the tier rebuild.
    ix.rebuild(&[seg(1)], &f.0).expect("local rebuild");
    assert!(ix.get(&cid(1)).expect("get").is_some());
}

#[test]
fn rebuild_clears_a_remembered_loss() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let first = open(dir.path(), &ids);
    first.insert(cid(2), hint(2, 0)).expect("insert");
    first.persist(seg(2)).expect("persist");
    drop(first);
    damage(&index_dir(dir.path()).join("manifest"));
    let ix = open(dir.path(), &ids);
    assert!(ix.lost_state());
    let f = Footers::default();
    f.add(seg(1), &[(cid(1), hint(1, 0))]);
    ix.rebuild(&[seg(1)], &f).expect("fsck repair still works");
    assert!(!ix.lost_state(), "a rebuilt index lost nothing");
}

/// Ids of `runs()` as raw numbers.
fn run_ids(ix: &LsmIndex) -> Vec<u64> {
    ix.runs()
        .expect("runs")
        .iter()
        .map(|r| r.id.raw())
        .collect()
}

#[test]
fn runs_are_strictly_ascending_with_pending() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    // Bucket runs have small ids; the runs written here are above them,
    // and one pending id is above an installed one (a bucket from a later
    // tenure is possible too).
    let ix = seeded(dir.path(), &ids, &[3, 5, 2_000_000], &[]);
    ix.insert(cid(1), hint(1, 0)).expect("insert");
    ix.persist(seg(1)).expect("persist");
    ix.insert(cid(2), hint(2, 0)).expect("insert");
    ix.persist(seg(2)).expect("persist");
    let got = run_ids(&ix);
    assert_eq!(got.len(), 5, "installed and pending: {got:?}");
    assert!(
        got.windows(2).all(|w| w[0] < w[1]),
        "strictly ascending: {got:?}"
    );
    assert_eq!(&got[..2], &[3, 5], "pending first by id");
    assert_eq!(got[4], 2_000_000, "and last by id");
    let listed = ix.runs().expect("runs");
    assert!(
        listed[0].size_bytes == 0 && listed[0].entries == 0,
        "pending has no size"
    );
    assert!(listed[2].size_bytes > 0, "an installed run has one");
    // Durable: the same after a reopen.
    drop(ix);
    assert_eq!(run_ids(&open(dir.path(), &ids)), got);
}

#[test]
fn no_purge_while_pending() {
    // Three runs over the merge threshold of two make one merge of all of
    // them (window from the oldest), which purges dropped entries and clears
    // `dropped`: unless a run is still to be fetched.
    let entries_after_merge = |pending: &[u64]| {
        let dir = tempfile::tempdir().expect("tmp");
        let ids = Ids::new();
        let p: Vec<RunId> = pending.iter().map(|n| run(*n)).collect();
        if !p.is_empty() {
            LsmIndex::seed_pending(dir.path(), &p, &[]).expect("seed");
        }
        let ix = common::open_with(dir.path(), &ids, 2);
        ix.insert(cid(1), hint(1, 0)).expect("insert");
        ix.persist(seg(1)).expect("persist");
        ix.insert(cid(2), hint(2, 0)).expect("insert");
        ix.persist(seg(2)).expect("persist");
        ix.drop_segment(seg(1)).expect("drop");
        ix.insert(cid(3), hint(3, 0)).expect("insert");
        let made = ix.persist(seg(3)).expect("persist");
        let merged = made.last().expect("a merged run");
        assert_eq!(ix.runs().expect("runs").len(), 1 + p.len(), "merged to one");
        merged.entries
    };
    assert_eq!(
        entries_after_merge(&[]),
        2,
        "control: the dropped entry is purged"
    );
    assert_eq!(
        entries_after_merge(&[3]),
        3,
        "a pending run keeps the dropped entry: an older copy may come"
    );
}
