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
fn rebuild_refused_while_lost_and_catch_up_repairs() {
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
    let e = ix.rebuild(&[seg(1)], &f).expect_err("lost refuses");
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    assert!(ix.lost_state(), "and nothing changed");
    // A whole local index repairs itself from the footers it is given.
    ix.catch_up(&[seg(1)], &f).expect("catch up");
    assert!(!ix.lost_state(), "a whole index lost nothing any more");
    ix.rebuild(&[seg(1)], &f).expect("now a rebuild is allowed");
}

/// Whether a run is staged (`<id>.tmp`) in the index directory.
fn staged_file(root: &Path) -> bool {
    std::fs::read_dir(index_dir(root))
        .expect("read_dir")
        .any(|e| {
            e.expect("entry")
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        })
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

// ---- adopt_run (A3)

/// The bytes of run `id` holding `entries` (id, segment, offset), covering
/// `covered`, as the bucket would serve them.
fn run_bytes(id: u64, entries: &[(u64, u64, u32)], covered: &[u64]) -> Vec<u8> {
    use lunix_format::index_run::IndexEntry;
    let mut es: Vec<IndexEntry> = entries
        .iter()
        .map(|(c, s, off)| IndexEntry {
            chunk_id: cid(*c),
            seg: seg(*s),
            off: *off,
            clen: 500,
        })
        .collect();
    es.sort_by_key(|e| e.chunk_id);
    let covered: Vec<SegId> = covered.iter().map(|s| seg(*s)).collect();
    let run = lunix_format::index_run::IndexRun::seal(self::run(id), es, covered, |b| {
        *blake3::hash(b).as_bytes()
    })
    .expect("seal");
    let mut out = Vec::new();
    run.encode(&mut out).expect("encode");
    out
}

/// Ranged reads over bytes in memory; `calls` counts them.
struct Bytes {
    bytes: Vec<u8>,
    calls: usize,
}

impl Bytes {
    fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, calls: 0 }
    }
}

impl lunix_iface::index::RunSource for Bytes {
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        self.calls += 1;
        let (o, l) = (offset as usize, len as usize);
        match self.bytes.get(o..o + l) {
            Some(b) => {
                out.extend_from_slice(b);
                Ok(())
            }
            None => Err(lunix_iface::Error::Corrupt {
                what: "test run source",
                detail: "range past the end",
            }),
        }
    }
}

fn adopt(ix: &LsmIndex, id: u64, bytes: &[u8]) -> lunix_iface::Result<lunix_iface::index::RunRef> {
    ix.adopt_run(run(id), bytes.len() as u64, &mut Bytes::new(bytes.to_vec()))
}

#[test]
fn adopt_run_installs_and_clears_pending() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[3, 5], &[]);
    let bytes = run_bytes(3, &[(1, 9, 0), (2, 9, 600)], &[9]);
    assert!(
        ix.get(&cid(1)).expect("get").is_none(),
        "a lazy index misses before the run is here"
    );
    let r = adopt(&ix, 3, &bytes).expect("adopt");
    assert_eq!(
        (r.id, r.entries, r.size_bytes),
        (run(3), 2, bytes.len() as u64)
    );
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(5)]);
    let hit = ix.get_for_dedup(&cid(1)).expect("dedup").expect("a hit");
    assert_eq!(hit.confirm, lunix_iface::index::Confirm::Hinted);
    assert_eq!(hit.hint, hint(9, 0));
    assert_eq!(
        run_ids(&ix),
        vec![3, 5],
        "installed 3 and pending 5, ascending"
    );
    assert!(index_dir(dir.path()).join(run(3).to_string()).exists());
    assert!(!index_dir(dir.path())
        .join(format!("{}.tmp", run(3)))
        .exists());
    assert!(!staged_file(dir.path()), "nothing is left staged");
    // Adopting again is a no-op that reports the run.
    assert_eq!(adopt(&ix, 3, &bytes).expect("again").entries, 2);
    drop(ix);
    let ix = open(dir.path(), &ids);
    assert_eq!(ix.pending_runs().expect("pending"), vec![run(5)]);
    assert!(ix.get(&cid(2)).expect("get").is_some(), "durable");
    assert_eq!(ix.mode(), IndexMode::Lazy, "5 is still to come");
}

#[test]
fn adopt_run_goes_below_newer_runs() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[3], &[]);
    // Written here, newer than the bucket's run: id above 3.
    ix.insert(cid(1), hint(20, 0)).expect("insert");
    let own = ix.persist(seg(20)).expect("persist")[0].id.raw();
    assert!(own > 3);
    adopt(&ix, 3, &run_bytes(3, &[(1, 9, 0), (2, 9, 600)], &[9])).expect("adopt");
    assert_eq!(run_ids(&ix), vec![3, own], "by id, not pushed");
    assert_eq!(
        ix.get(&cid(1)).expect("get").expect("hit").hint,
        hint(20, 0),
        "the newer run wins over the older one"
    );
    assert_eq!(
        ix.get(&cid(2)).expect("get").expect("hit").hint,
        hint(9, 600)
    );
}

#[test]
fn adopt_run_refuses_bad_crc_hash_id_len() {
    let good = run_bytes(3, &[(1, 9, 0), (2, 9, 600)], &[9]);
    let nblocks = 1usize;
    let trailer_at = good.len() - 64;
    let mut bad_crc = good.clone();
    bad_crc[10] ^= 0xff; // inside block 0's entries
    let mut bad_hash = good.clone();
    bad_hash[trailer_at + 24] ^= 0xff; // the run_hash field of the trailer
    let other_id = run_bytes(4, &[(1, 9, 0), (2, 9, 600)], &[9]);
    let cases: Vec<(&str, Vec<u8>, u64)> = vec![
        ("block checksum", bad_crc, good.len() as u64),
        ("run hash", bad_hash, good.len() as u64),
        (
            "run id of the trailer",
            other_id.clone(),
            other_id.len() as u64,
        ),
        (
            "length longer than the object",
            good.clone(),
            good.len() as u64 + 4096,
        ),
        (
            "length shorter than the object",
            good.clone(),
            good.len() as u64 - 8,
        ),
        ("shorter than a trailer", good[..40].to_vec(), 40),
    ];
    assert_eq!(nblocks, 1);
    for (what, bytes, len) in cases {
        let dir = tempfile::tempdir().expect("tmp");
        let ids = Ids::new();
        let ix = seeded(dir.path(), &ids, &[3, 5], &[]);
        let e = ix
            .adopt_run(run(3), len, &mut Bytes::new(bytes))
            .expect_err(what);
        assert_eq!(e.kind(), ErrorKind::Corrupt, "{what}: {e}");
        assert_eq!(
            ix.pending_runs().expect("pending"),
            vec![run(3), run(5)],
            "{what}"
        );
        assert!(
            !staged_file(dir.path()),
            "{what}: the staged file is removed"
        );
        assert!(
            !index_dir(dir.path()).join(run(3).to_string()).exists(),
            "{what}"
        );
        assert!(
            ix.get(&cid(1)).expect("get").is_none(),
            "{what}: nothing installed"
        );
    }
    // A run that is not pending is not taken.
    let dir = tempfile::tempdir().expect("tmp");
    let ix = seeded(dir.path(), &Ids::new(), &[5], &[]);
    let e = adopt(&ix, 3, &good).expect_err("not pending");
    assert_eq!(e.kind(), ErrorKind::Refused);
}

#[test]
fn adopt_run_reads_in_windows() {
    // 25 000 entries make a 295-block run: more than one 1 MiB window.
    let entries: Vec<(u64, u64, u32)> = (0..25_000).map(|n| (n, 9, 0)).collect();
    let bytes = run_bytes(3, &entries, &[9]);
    let dir = tempfile::tempdir().expect("tmp");
    let ix = seeded(dir.path(), &Ids::new(), &[3], &[]);
    let mut src = Bytes::new(bytes.clone());
    let r = ix
        .adopt_run(run(3), bytes.len() as u64, &mut src)
        .expect("adopt");
    assert_eq!(r.entries, 25_000);
    assert_eq!(src.calls, 2, "two windows of at most 256 blocks");
}

// ---- absorb (A4)

fn footer(
    f: &Footers,
    s: u64,
    entries: &[(u64, u32)],
) -> (SegId, lunix_format::segment::FooterBody) {
    let es: Vec<_> = entries
        .iter()
        .map(|(c, off)| (cid(*c), hint(s, *off)))
        .collect();
    f.add(seg(s), &es);
    (seg(s), f.segment_footer(seg(s)).expect("footer"))
}

#[test]
fn absorbed_entry_is_hinted_and_remote_hit_is_a_miss() {
    use lunix_iface::index::Confirm;
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[], &[7]);
    let f = Footers::default();
    let n = ix
        .absorb(&[footer(&f, 7, &[(1, 0), (2, 600)])])
        .expect("absorb");
    assert_eq!(n, 2);
    assert_eq!(
        ix.memtable_len(),
        0,
        "an absorbed entry never enters the memtable"
    );
    let hit = ix.get_for_dedup(&cid(1)).expect("dedup").expect("a hit");
    assert_eq!(
        hit.confirm,
        Confirm::Hinted,
        "nobody read the extent: the caller must confirm it, an unconfirmed hit is a miss"
    );
    assert_eq!(hit.hint, hint(7, 0));
    // It is a run, so it is named, durable and not Verified after a reopen.
    assert_eq!(ix.runs().expect("runs").len(), 1);
    drop(ix);
    let ix = open(dir.path(), &ids);
    let hit = ix.get_for_dedup(&cid(2)).expect("dedup").expect("a hit");
    assert_eq!((hit.confirm, hit.hint), (Confirm::Hinted, hint(7, 600)));
}

#[test]
fn absorb_bad_extent_good_footer_write_is_stored() {
    use lunix_iface::index::Confirm;
    // The footer is intact and the extent it names is not (a bucket writer
    // in plain mode). The index answers a hint; a new write of the same chunk
    // lands in the memtable at its own segment and is the answer from then
    // on, and a persist keeps it ahead of the absorbed copy.
    let dir = tempfile::tempdir().expect("tmp");
    let ix = seeded(dir.path(), &Ids::new(), &[], &[7]);
    let f = Footers::default();
    ix.absorb(&[footer(&f, 7, &[(1, 0)])]).expect("absorb");
    let before = ix.get_for_dedup(&cid(1)).expect("dedup").expect("hit");
    assert_eq!(
        before.confirm,
        Confirm::Hinted,
        "to be confirmed, and it fails"
    );
    ix.insert(cid(1), hint(20, 0)).expect("the write is stored");
    let after = ix.get_for_dedup(&cid(1)).expect("dedup").expect("hit");
    assert_eq!(
        (after.confirm, after.hint),
        (Confirm::Verified, hint(20, 0))
    );
    ix.persist(seg(20)).expect("persist");
    let after = ix.get_for_dedup(&cid(1)).expect("dedup").expect("hit");
    assert_eq!(
        after.hint,
        hint(20, 0),
        "the newer run wins over the absorbed one"
    );
}

#[test]
fn absorb_newest_segment_wins() {
    let dir = tempfile::tempdir().expect("tmp");
    let ix = seeded(dir.path(), &Ids::new(), &[], &[3, 5, 8]);
    let f = Footers::default();
    // Both name chunk 1; the batch order does not matter, the segment id does.
    let n = ix
        .absorb(&[
            footer(&f, 8, &[(1, 80)]),
            footer(&f, 5, &[(1, 50), (2, 51)]),
        ])
        .expect("absorb");
    assert_eq!(n, 2, "chunk 1 once, chunk 2");
    assert_eq!(
        ix.get(&cid(1)).expect("get").expect("hit").hint,
        hint(8, 80)
    );
    // An older segment absorbed later is skipped for chunk 1 and adds chunk 3.
    let n = ix
        .absorb(&[footer(&f, 3, &[(1, 30), (3, 31)])])
        .expect("absorb");
    assert_eq!(n, 1);
    assert_eq!(
        ix.get(&cid(1)).expect("get").expect("hit").hint,
        hint(8, 80)
    );
    assert_eq!(
        ix.get(&cid(3)).expect("get").expect("hit").hint,
        hint(3, 31)
    );
    // Nothing left to write: no run, and the segments leave the absorb list.
    let runs_before = ix.runs().expect("runs").len();
    let n = ix.absorb(&[footer(&f, 3, &[(1, 30)])]).expect("absorb");
    assert_eq!(n, 0);
    assert_eq!(ix.runs().expect("runs").len(), runs_before, "no empty run");
}

#[test]
fn absorb_refuses_what_it_must() {
    let dir = tempfile::tempdir().expect("tmp");
    let ix = seeded(dir.path(), &Ids::new(), &[], &[]);
    let f = Footers::default();
    let many: Vec<_> = (1..=33).map(|s| footer(&f, s, &[(s, 0)])).collect();
    let e = ix.absorb(&many).expect_err("33 footers");
    assert_eq!(e.kind(), ErrorKind::Invalid, "{e}");
    assert_eq!(ix.absorb(&many[..32]).expect("32 are fine"), 32);
    let twice = [footer(&f, 40, &[(40, 0)]), footer(&f, 40, &[(41, 0)])];
    assert!(ix.absorb(&twice).is_err(), "one segment twice");
    // A footer that is not its segment's.
    let (_, fb) = footer(&f, 50, &[(50, 0)]);
    let e = ix.absorb(&[(seg(51), fb)]).expect_err("wrong object id");
    assert_eq!(e.kind(), ErrorKind::Corrupt, "{e}");
    assert_eq!(ix.absorb(&[]).expect("empty"), 0);
}

#[test]
fn absorb_many_small_footers_bounds_the_run_count() {
    // 100 batches of 32 one-entry footers: one run per batch, then merged by
    // the level policy of `persist`. Never one run per footer, never a run
    // count anywhere near the format's limit.
    let dir = tempfile::tempdir().expect("tmp");
    let ix = seeded(dir.path(), &Ids::new(), &[], &[]);
    let f = Footers::default();
    for b in 0..100u64 {
        let batch: Vec<_> = (0..32u64)
            .map(|i| {
                let s = b * 32 + i + 1;
                footer(&f, s, &[(s, 0)])
            })
            .collect();
        assert_eq!(ix.absorb(&batch).expect("absorb"), 32);
    }
    let runs = ix.runs().expect("runs");
    let entries: u64 = runs.iter().map(|r| r.entries).sum();
    assert_eq!(entries, 3_200, "every entry is in some run");
    assert!(
        runs.len() <= 16,
        "{} runs after 100 batches ({} footers)",
        runs.len(),
        3_200
    );
    assert!(runs.windows(2).all(|w| w[0].id < w[1].id));
}

// ---- ensure_pending, finish, staged bytes, catch_up_local (A5)

#[test]
fn finish_requires_pending_and_absorb_covered() {
    use lunix_iface::ErrorKind;
    // A run still to fetch alone keeps the index lazy: nothing is left to
    // absorb, so only the pending list can refuse.
    let only = tempfile::tempdir().expect("tmp");
    let ix = seeded(only.path(), &Ids::new(), &[3], &[]);
    let e = ix.finish_lazy().expect_err("a run is pending");
    assert_eq!(e.kind(), ErrorKind::Refused, "{e}");
    assert_eq!(ix.mode(), IndexMode::Lazy);
    drop(ix);
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[3], &[7]);
    let refused = |ix: &LsmIndex, why: &str| {
        let e = ix.finish_lazy().expect_err(why);
        assert_eq!(e.kind(), ErrorKind::Refused, "{why}: {e}");
        assert_eq!(ix.mode(), IndexMode::Lazy, "{why}");
    };
    refused(&ix, "a run is pending");
    adopt(&ix, 3, &run_bytes(3, &[(1, 9, 0)], &[9])).expect("adopt");
    refused(
        &ix,
        "segment 7 is not indexed: the adopted run does not cover it",
    );
    let f = Footers::default();
    ix.absorb(&[footer(&f, 7, &[(2, 0)])]).expect("absorb");
    ix.finish_lazy().expect("everything is done");
    assert_eq!(ix.mode(), IndexMode::Complete);
    drop(ix);
    let ix = open(dir.path(), &ids);
    assert_eq!(ix.mode(), IndexMode::Complete, "durable");
    ix.finish_lazy()
        .expect("finishing a whole index is a no-op");
    assert!(ix.pending_runs().expect("pending").is_empty());
}

#[test]
fn finish_refuses_while_the_state_may_be_lost() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[], &[]);
    ix.mark_condemned(seg(1)).expect("swap");
    drop(ix);
    damage(&index_dir(dir.path()).join("manifest"));
    let ix = open(dir.path(), &ids);
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert!(ix.lost_state());
    assert!(
        ix.finish_lazy().is_err(),
        "an empty list proves nothing here"
    );
    // Re-deriving the state clears the doubt.
    ix.ensure_pending(&[], &[]).expect("ensure");
    assert!(!ix.lost_state());
    ix.finish_lazy().expect("now it may finish");
}

#[test]
fn ensure_pending_adds_only_what_is_missing() {
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = open(dir.path(), &ids);
    ix.insert(cid(1), hint(1, 0)).expect("insert");
    let own = ix.persist(seg(1)).expect("persist")[0].id.raw();
    assert_eq!(ix.mode(), IndexMode::Complete);
    // The chain names run 3, the installed run and run 5.
    let named = [run(3), run(5), ObjId::from_raw(own).expect("own")];
    let mut named = named.to_vec();
    named.sort();
    ix.ensure_pending(&named, &[seg(2)]).expect("ensure");
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert_eq!(
        ix.pending_runs().expect("pending"),
        vec![run(3), run(5)],
        "the installed run is not pending"
    );
    assert!(
        !index_dir(dir.path()).join("manifest.prev").exists(),
        "no older generation"
    );
    assert!(
        ix.get(&cid(1)).expect("get").is_some(),
        "installed state untouched"
    );
    // A superset is safe, a repeat is a no-op, and a subset never shrinks it.
    ix.ensure_pending(&[run(7)], &[seg(1)]).expect("more");
    assert_eq!(
        ix.pending_runs().expect("pending"),
        vec![run(3), run(5), run(7)]
    );
    ix.ensure_pending(&[run(3)], &[]).expect("subset");
    assert_eq!(
        ix.pending_runs().expect("pending"),
        vec![run(3), run(5), run(7)]
    );
    assert!(
        ix.ensure_pending(&[run(5), run(3)], &[]).is_err(),
        "out of order"
    );
    drop(ix);
    let ix = open(dir.path(), &ids);
    assert_eq!(ix.mode(), IndexMode::Lazy, "durable");
    assert_eq!(ix.pending_runs().expect("pending").len(), 3);
}

#[test]
fn staged_bytes_counts_a_run_being_staged() {
    // 25 000 entries need two windows: between them the first is on disk in
    // `<id>.tmp`, which `all_runs` does not list.
    let entries: Vec<(u64, u64, u32)> = (0..25_000).map(|n| (n, 9, 0)).collect();
    let bytes = run_bytes(3, &entries, &[9]);
    let dir = tempfile::tempdir().expect("tmp");
    let ix = std::sync::Arc::new(seeded(dir.path(), &Ids::new(), &[3], &[]));
    assert_eq!(ix.staged_bytes().expect("staged"), 0);
    struct Spy {
        ix: std::sync::Arc<LsmIndex>,
        inner: Bytes,
        seen: Vec<u64>,
        listed: Vec<usize>,
    }
    impl lunix_iface::index::RunSource for Spy {
        fn read_range(&mut self, o: u64, l: u64, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
            self.seen.push(self.ix.staged_bytes().expect("staged"));
            self.listed.push(self.ix.all_runs()?.len());
            self.inner.read_range(o, l, out)
        }
    }
    let mut spy = Spy {
        ix: ix.clone(),
        inner: Bytes::new(bytes.clone()),
        seen: Vec::new(),
        listed: Vec::new(),
    };
    ix.adopt_run(run(3), bytes.len() as u64, &mut spy)
        .expect("adopt");
    let whole = bytes.len() as u64;
    assert_eq!(
        spy.seen,
        vec![whole, whole],
        "the whole run is reserved from the first byte, counted"
    );
    assert_eq!(spy.listed, vec![0, 0], "and all_runs does not list it");
    assert_eq!(
        ix.staged_bytes().expect("staged"),
        0,
        "renamed: counted as a run now"
    );
    assert_eq!(ix.all_runs().expect("all_runs").len(), 1);
}

#[test]
fn catch_up_local_inserts_uncovered_and_never_drops() {
    let dir = tempfile::tempdir().expect("tmp");
    let ix = open(dir.path(), &Ids::new());
    // Segment 1 is in a persisted run, referenced by no footer source.
    ix.insert(cid(1), hint(1, 0)).expect("insert");
    ix.persist(seg(1)).expect("persist");
    let f = Footers::default();
    f.add(seg(2), &[(cid(2), hint(2, 0))]);
    // Segment 3 is named and its footer is not found (a bucket's, not here).
    let e = ix
        .catch_up_local(&[seg(1), seg(2), seg(3)], &Remote(Footers::default()))
        .expect_err("a footer that is not found is the caller's error");
    assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
    assert!(
        ix.get(&cid(1)).expect("get").is_some(),
        "nothing was retired"
    );
    let r = ix
        .catch_up_local(&[seg(1), seg(2)], &Remote(f))
        .expect("local");
    assert_eq!(r.inserted, 1, "only the uncovered segment 2");
    assert_eq!(r.dropped, 0);
    assert!(ix.get(&cid(2)).expect("get").is_some());
    assert!(
        ix.get(&cid(1)).expect("get").is_some(),
        "the run's entry stays"
    );
}

// ---- review round

#[test]
fn absorb_is_not_skipped_for_a_memtable_hit() {
    // The guest wrote chunk 1 into segment 20 while lazy: a memtable entry no
    // durable FULL names yet. Absorbing old segment 7 must still write its
    // location: after a crash the memtable is gone and the orphan sweep takes
    // segment 20.
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    let ix = seeded(dir.path(), &ids, &[], &[7]);
    ix.insert(cid(1), hint(20, 0)).expect("insert");
    let f = Footers::default();
    assert_eq!(ix.absorb(&[footer(&f, 7, &[(1, 0)])]).expect("absorb"), 1);
    assert_eq!(
        ix.get(&cid(1)).expect("get").expect("hit").hint,
        hint(20, 0),
        "the memtable still wins at lookup"
    );
    drop(ix);
    let ix = open(dir.path(), &ids);
    assert_eq!(
        ix.get(&cid(1)).expect("get").expect("durable").hint,
        hint(7, 0),
        "the old location survives the crash"
    );
}

#[test]
fn a_merge_never_shadows_a_pending_run() {
    // Installed foreign runs 3 and 5, pending 6, local runs above: a merge may
    // take only runs above the highest pending id, so run 6, once adopted,
    // stays newer than 3 and 5.
    let dir = tempfile::tempdir().expect("tmp");
    let ids = Ids::new();
    LsmIndex::seed_pending(dir.path(), &[run(3), run(5), run(6)], &[]).expect("seed");
    let ix = common::open_with(dir.path(), &ids, 2);
    adopt(&ix, 3, &run_bytes(3, &[(1, 8, 0)], &[8])).expect("adopt 3");
    adopt(&ix, 5, &run_bytes(5, &[(2, 8, 0)], &[8])).expect("adopt 5");
    for n in 0..6u64 {
        ix.insert(cid(100 + n), hint(30 + n, 0)).expect("insert");
        ix.persist(seg(30 + n)).expect("persist");
    }
    let got = run_ids(&ix);
    assert!(
        got.contains(&3) && got.contains(&5) && got.contains(&6),
        "{got:?}"
    );
    assert!(got.len() < 9, "local runs were merged: {got:?}");
    // Run 6 arrives: its entry for chunk 1 is newer than run 3's.
    adopt(&ix, 6, &run_bytes(6, &[(1, 9, 5)], &[9])).expect("adopt 6");
    assert_eq!(ix.get(&cid(1)).expect("get").expect("hit").hint, hint(9, 5));
    let got = run_ids(&ix);
    assert!(got.windows(2).all(|w| w[0] < w[1]), "{got:?}");
}

#[test]
fn adopt_refuses_a_length_no_run_can_have() {
    let dir = tempfile::tempdir().expect("tmp");
    let ix = seeded(dir.path(), &Ids::new(), &[3], &[]);
    let e = ix
        .adopt_run(run(3), u64::MAX, &mut Bytes::new(Vec::new()))
        .expect_err("absurd length");
    assert_eq!(e.kind(), ErrorKind::Corrupt, "{e}");
    assert!(!staged_file(dir.path()), "nothing was reserved");
}
