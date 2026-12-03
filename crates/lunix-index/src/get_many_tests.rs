//! `get_many` against `get` (B2 review M2, M5): the batched lookup must equal
//! the per-id answer **exactly**, a wrong older `Some` above all. Histories are
//! built from a fixed pseudo-random stream (several runs, a memtable, dropped
//! segments, condemned flags, merged runs); the probes include the ids at the
//! edges of every block and run, absent ids and neighbours of present ones.
//! Every mutant of `IndexMutant` must make `same` fail on them.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lunix_format::{ChunkId, Hint, IdLen, ObjId, SegId};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::IdAllocator;
use lunix_iface::{ErrorKind, Result};

use crate::{IndexMutant, IndexOptions, LsmIndex, MUTANT, TEAR};

#[derive(Debug)]
struct Ids(AtomicU64);

impl IdAllocator for Ids {
    fn allocate(&self) -> Result<ObjId> {
        Ok(ObjId::new(0, self.0.fetch_add(1, Ordering::SeqCst) + 1)?)
    }
    fn high_water(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn observe(&self, raw: u64) {
        self.0.fetch_max(raw & ObjId::MAX_COUNTER, Ordering::SeqCst);
    }
}

fn seg(n: u64) -> SegId {
    ObjId::new(0, n).expect("id")
}

fn cid(n: u64) -> ChunkId {
    ChunkId(*blake3::hash(&n.to_le_bytes()).as_bytes())
}

fn hint(s: u64, off: u32) -> Hint {
    Hint {
        seg: seg(s),
        off,
        clen: 500,
    }
}

fn open(dir: &Path, max_runs: usize) -> LsmIndex {
    LsmIndex::open_with(
        dir,
        Arc::new(Ids(AtomicU64::new(1_000_000))),
        IdLen::Sixteen,
        IndexOptions {
            max_runs_per_level: max_runs,
        },
    )
    .expect("open")
}

/// The id one above or below `id` as a 256-bit number (wrapping).
fn step(id: &ChunkId, up: bool) -> ChunkId {
    let mut b = id.0;
    for byte in b.iter_mut().rev() {
        let (v, carry) = if up {
            byte.overflowing_add(1)
        } else {
            byte.overflowing_sub(1)
        };
        *byte = v;
        if !carry {
            break;
        }
    }
    ChunkId(b)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
}

/// The ids to probe: the pool, the edges of every block and run, their
/// neighbours, and ids nothing holds; strictly ascending.
fn probes(idx: &LsmIndex, pool: &[ChunkId]) -> Vec<ChunkId> {
    let mut v: Vec<ChunkId> = pool.to_vec();
    let edges: Vec<ChunkId> = {
        let g = idx.rd();
        g.runs.iter().flat_map(|r| r.edge_ids()).collect()
    };
    for e in edges {
        v.push(e);
        v.push(step(&e, true));
        v.push(step(&e, false));
    }
    v.push(ChunkId([0; 32]));
    v.push(ChunkId([0xff; 32]));
    for n in 0..200u64 {
        v.push(cid(1_000_000 + n));
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// `get_many == map(get)`, or what differs.
fn same(idx: &LsmIndex, ids: &[ChunkId]) -> std::result::Result<(), String> {
    let got = idx.get_many(ids).map_err(|e| format!("get_many: {e}"))?;
    if got.len() != ids.len() {
        return Err(format!("{} answers for {} ids", got.len(), ids.len()));
    }
    for (id, g) in ids.iter().zip(&got) {
        let want = idx.get(id).map_err(|e| format!("get: {e}"))?;
        if *g != want {
            return Err(format!("{id:?}: get_many {g:?}, get {want:?}"));
        }
    }
    Ok(())
}

/// A history: `rounds` rounds of inserts (ids drawn from a pool smaller than
/// the inserts, so newer copies shadow older ones in older runs), each but the
/// last persisted into its own run; the segments of the last persisted round
/// are dropped, one more segment is condemned; the last round stays in the
/// memtable. Returns the pool.
fn history(idx: &LsmIndex, seed: u64, rounds: u64, per_round: u64, pool_n: u64) -> Vec<ChunkId> {
    let mut rng = Rng(seed);
    let pool: Vec<ChunkId> = (0..pool_n).map(cid).collect();
    for round in 1..=rounds {
        for j in 0..per_round {
            let id = pool[(rng.next() % pool_n) as usize];
            idx.insert(id, hint(round * 10 + j % 3, (j * 700) as u32))
                .expect("insert");
        }
        if round < rounds {
            idx.persist(seg(round * 10 + 9)).expect("persist");
        }
    }
    idx.drop_segment(seg((rounds - 1) * 10 + 1)).expect("drop");
    idx.mark_condemned(seg(10 + 2)).expect("condemn");
    pool
}

#[test]
fn get_many_equals_get_on_random_histories() {
    for (seed, max_runs) in [(1u64, 100usize), (2, 100), (3, 2), (4, 3)] {
        let dir = tempfile::tempdir().expect("dir");
        let idx = open(dir.path(), max_runs);
        let pool = history(&idx, seed, 6, 600, 900);
        let ids = probes(&idx, &pool);
        if max_runs == 100 {
            assert!(idx.rd().runs.len() >= 2, "several runs");
        }
        assert!(idx.memtable_len() > 0, "a memtable");
        same(&idx, &ids).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        // Sub-slices too (a batch is any ascending slice).
        for w in [&ids[..1], &ids[3..40], &ids[ids.len() / 2..], &ids[..0]] {
            same(&idx, w).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        }
    }
}

/// Every mutant must make the equality fail on a history that has the data
/// the mutant is about (the controls of M2, mostly the dangerous direction:
/// an older copy where `get` answers a newer one or `None`).
#[test]
fn every_mutant_of_the_lookup_is_caught() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    let pool = history(&idx, 7, 6, 600, 900);
    let ids = probes(&idx, &pool);
    same(&idx, &ids).expect("the real lookup equals get");
    assert!(idx.rd().runs.len() >= 3);
    for m in [
        IndexMutant::SkipNewestRun,
        IndexMutant::SkipMiddleRun,
        IndexMutant::OlderAfterNewer,
        IndexMutant::FallThroughDropped,
        IndexMutant::IgnoreMem,
        IndexMutant::BoundaryLt,
        IndexMutant::ShortWindow,
    ] {
        MUTANT.with(|c| c.set(m));
        let r = same(&idx, &ids);
        MUTANT.with(|c| c.set(IndexMutant::None));
        assert!(r.is_err(), "the mutant {m:?} was not caught");
    }
}

/// The torn snapshot: the runs cloned under one guard, the memtable probed
/// under a later one, with a `persist` in the gap. The id then sits in the new
/// run (missing from the clone) and no longer in the memtable: the older run's
/// copy would be answered. With one guard the answer is right whatever runs
/// concurrently, and the mutant is caught.
#[test]
fn a_torn_snapshot_answers_an_older_copy_and_one_guard_cannot() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = Arc::new(open(dir.path(), 100));
    let x = cid(1);
    idx.insert(x, hint(1, 0)).expect("insert");
    idx.persist(seg(5)).expect("persist");
    // The newer copy arrives (a cut) after the snapshot of the torn call.
    let tear = {
        let idx = Arc::clone(&idx);
        move || {
            idx.insert(cid(1), hint(7, 64)).expect("insert");
            idx.persist(seg(9)).expect("persist");
        }
    };
    TEAR.with(|t| *t.borrow_mut() = Some(Box::new(tear)));
    MUTANT.with(|c| c.set(IndexMutant::Torn));
    let got = idx.get_many(&[x]).expect("get_many");
    MUTANT.with(|c| c.set(IndexMutant::None));
    TEAR.with(|t| *t.borrow_mut() = None);
    let want = idx.get(&x).expect("get");
    assert_eq!(want.map(|c| c.hint), Some(hint(7, 64)));
    assert_ne!(
        got[0], want,
        "the torn snapshot answered the older copy: the mutant is caught"
    );
    // The real lookup: one guard.
    assert_eq!(idx.get_many(&[x]).expect("get_many")[0], want);
}

#[test]
fn input_that_is_not_strictly_ascending_is_refused() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    let (a, b) = (cid(1), cid(2));
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    for bad in [vec![hi, lo], vec![lo, lo]] {
        let e = idx.get_many(&bad).expect_err("refused");
        assert_eq!(e.kind(), ErrorKind::Invalid);
    }
    assert!(idx.get_many(&[]).expect("empty").is_empty());
    assert!(idx.get_many(&[lo, hi]).is_ok());
}

/// Every id resolved by the memtable reads no run.
#[test]
fn ids_held_by_the_memtable_read_no_run() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    for n in 0..300 {
        idx.insert(cid(n), hint(1, n as u32)).expect("insert");
    }
    idx.persist(seg(1)).expect("persist");
    let mut ids: Vec<ChunkId> = (0..100).map(cid).collect();
    for n in 0..100 {
        idx.insert(cid(n), hint(2, n as u32)).expect("insert");
    }
    ids.sort_unstable();
    let before = idx.read_stats();
    same(&idx, &ids).expect("equal");
    let after = idx.read_stats();
    assert_eq!(after.bytes - before.bytes, 0, "no block was read");
    assert_eq!(after.batches - before.batches, 1);
}

/// A run of one block, and a run whose last block is partial, edge ids included.
#[test]
fn one_block_and_partial_last_blocks() {
    for n in [1u64, 84, 85, 86, 170, 171] {
        let dir = tempfile::tempdir().expect("dir");
        let idx = open(dir.path(), 100);
        for i in 0..n {
            idx.insert(cid(i), hint(1, i as u32)).expect("insert");
        }
        idx.persist(seg(1)).expect("persist");
        let pool: Vec<ChunkId> = (0..n).map(cid).collect();
        let ids = probes(&idx, &pool);
        same(&idx, &ids).unwrap_or_else(|e| panic!("{n} entries: {e}"));
    }
}

/// The shape of the coalesced reads, by construction: needed blocks 32 apart
/// share a window, 33 apart do not; a window spans at most 256 blocks (needed
/// blocks 0 and 255 are one, 0 and 256 are two). The bytes read say which.
#[test]
fn windows_coalesce_at_32_blocks_and_span_at_most_256() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    let n = 300 * 85;
    for i in 0..n {
        idx.insert(cid(i), hint(1, i as u32)).expect("insert");
    }
    idx.persist(seg(1)).expect("persist");
    let run = idx.rd().runs[0].clone();
    assert!(run.nblocks() >= 300);
    // The first id of block `b` (the run's entries ascend by id).
    let mut all: Vec<ChunkId> = (0..n).map(cid).collect();
    all.sort_unstable();
    let first_of = |b: usize| all[b * 85];
    let bytes_of = |blocks: &[usize]| -> u64 {
        let mut ids: Vec<ChunkId> = blocks.iter().map(|&b| first_of(b)).collect();
        ids.sort_unstable();
        let before = idx.read_stats();
        same(&idx, &ids).expect("equal");
        // `same` ran get_many once and `get` per id (which reads no stats).
        idx.read_stats().bytes - before.bytes
    };
    let blk = 4096u64;
    assert_eq!(bytes_of(&[0, 32]), 33 * blk, "32 apart: one window");
    assert_eq!(bytes_of(&[0, 33]), 2 * blk, "33 apart: two reads");
    let spread: Vec<usize> = (0..=224).step_by(32).chain([255]).collect();
    assert_eq!(
        bytes_of(&spread),
        256 * blk,
        "a window of exactly 256 blocks"
    );
    let mut over = spread.clone();
    over.push(256);
    assert_eq!(
        bytes_of(&over),
        257 * blk,
        "block 256 starts a second window"
    );
    // Empty list, and an id below the run's first and above its last.
    same(&idx, &[]).expect("empty");
    same(&idx, &[ChunkId([0; 32]), ChunkId([0xff; 32])]).expect("outside");
}

/// A damaged block that holds a needed id fails the call, as `get` fails; one
/// the window only bridges is read and never judged.
#[test]
fn a_damaged_block_fails_only_when_it_holds_a_needed_id() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    let n = 40 * 85;
    for i in 0..n {
        idx.insert(cid(i), hint(1, i as u32)).expect("insert");
    }
    idx.persist(seg(1)).expect("persist");
    let mut all: Vec<ChunkId> = (0..n).map(cid).collect();
    all.sort_unstable();
    let run_path = std::fs::read_dir(dir.path().join("index"))
        .expect("dir")
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().chars().all(|c| c.is_ascii_hexdigit()))
        })
        .expect("a run file");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&run_path)
        .expect("open");
    // Damage block 10 (a byte inside its entries: the CRC no longer holds).
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, 10 * 4096 + 100).expect("read");
    f.write_all_at(&[b[0] ^ 0xff], 10 * 4096 + 100)
        .expect("write");
    let mut with = vec![all[5 * 85], all[10 * 85 + 3], all[20 * 85]];
    with.sort_unstable();
    assert!(idx.get_many(&with).is_err(), "a needed id sits in block 10");
    let mut bridged = vec![all[5 * 85], all[20 * 85]];
    bridged.sort_unstable();
    // Blocks 5 and 20 are 15 apart: one window over block 10, never judged.
    same(&idx, &bridged).expect("the bridged block is not judged");
}

/// Runs that hold none of the ids: equal to `get`, and the filter keeps the
/// blocks unread (a group of up to four ids per block is probed first).
#[test]
fn runs_with_no_matching_ids_read_next_to_no_blocks() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    for r in 0..4u64 {
        for i in 0..2_000u64 {
            idx.insert(cid(r * 10_000 + i), hint(r + 1, i as u32))
                .expect("insert");
        }
        idx.persist(seg(r * 10 + 9)).expect("persist");
    }
    assert!(idx.rd().runs.len() >= 4);
    let mut absent: Vec<ChunkId> = (0..20u64).map(|n| cid(900_000 + n)).collect();
    absent.sort_unstable();
    let before = idx.read_stats();
    same(&idx, &absent).expect("equal");
    let blocks = idx.read_stats().blocks - before.blocks;
    // 20 ids over 24 blocks of each of 4 runs (at most four to a block), each filter's false-positive rate about 0.05 %.
    assert!(blocks <= 3, "{blocks} blocks read for ids no run holds");
}

/// Ids outside a run's fence range (below its first id, above its last) and
/// groups of more than four ids in one block, which skip the filter.
#[test]
fn ids_outside_the_fence_range_and_dense_groups_equal_get() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    for i in 0..1_000u64 {
        idx.insert(cid(i), hint(1, i as u32)).expect("insert");
    }
    idx.persist(seg(1)).expect("persist");
    let mut all: Vec<ChunkId> = (0..1_000u64).map(cid).collect();
    all.sort_unstable();
    let (lo, hi) = (all[0], all[all.len() - 1]);
    // Below the first, above the last, and both ends' neighbours.
    let outside = [
        ChunkId([0; 32]),
        step(&lo, false),
        lo,
        hi,
        step(&hi, true),
        ChunkId([0xff; 32]),
    ];
    let mut v = outside.to_vec();
    v.sort_unstable();
    v.dedup();
    same(&idx, &v).expect("outside the fence range");
    let before = idx.read_stats();
    same(&idx, &[ChunkId([0; 32])]).expect("below");
    assert_eq!(
        idx.read_stats().bytes,
        before.bytes,
        "nothing below the first id is read"
    );
    // A dense group: 40 consecutive entries (one or two blocks), present and
    // their neighbours, more than four per block.
    let mut dense: Vec<ChunkId> = all[100..140].to_vec();
    dense.extend(all[100..140].iter().map(|id| step(id, true)));
    dense.sort_unstable();
    dense.dedup();
    same(&idx, &dense).expect("dense groups");
}

/// Many runs, ids shadowed across them: equal to `get`, newest first.
#[test]
fn many_runs_equal_get() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 1000);
    let pool = history(&idx, 77, 40, 300, 700);
    assert!(
        idx.rd().runs.len() >= 20,
        "many runs: {}",
        idx.rd().runs.len()
    );
    let ids = probes(&idx, &pool);
    same(&idx, &ids).expect("many runs");
    for w in [&ids[..7], &ids[ids.len() / 3..ids.len() / 3 + 50]] {
        same(&idx, w).expect("slice");
    }
}

// ----------------------------------------------------------------------
// `get_by_prefixes` against `get_by_prefix` (the stale pass of the mark).

use lunix_format::IdPrefix;

fn pref(id: &ChunkId) -> IdPrefix {
    IdPrefix::of(id, IdLen::Sixteen)
}

/// Another id with the same 16-byte prefix.
fn sibling(id: &ChunkId, k: u8) -> ChunkId {
    let mut b = id.0;
    b[31] ^= k;
    ChunkId(b)
}

/// `history` with siblings: every seventh insert also inserts an id of the
/// same prefix (at another hint), so prefixes hold two or three candidates in
/// different runs and the memtable.
fn history_with_siblings(idx: &LsmIndex, seed: u64, rounds: u64, pool_n: u64) -> Vec<ChunkId> {
    let mut rng = Rng(seed);
    let pool: Vec<ChunkId> = (0..pool_n).map(cid).collect();
    for round in 1..=rounds {
        for j in 0..600u64 {
            let id = pool[(rng.next() % pool_n) as usize];
            idx.insert(id, hint(round * 10 + j % 3, (j * 700) as u32))
                .expect("insert");
            if j % 7 == 0 {
                idx.insert(
                    sibling(&id, 1 + (j % 3) as u8),
                    hint(round * 10 + 5, j as u32),
                )
                .expect("insert");
            }
        }
        if round < rounds {
            idx.persist(seg(round * 10 + 9)).expect("persist");
        }
    }
    idx.drop_segment(seg((rounds - 1) * 10 + 1)).expect("drop");
    idx.mark_condemned(seg(10 + 2)).expect("condemn");
    pool
}

/// Prefixes to probe: those of the pool, the edges of every block and run and
/// their neighbours, and ones nothing holds; strictly ascending.
fn prefix_probes(idx: &LsmIndex, pool: &[ChunkId]) -> Vec<IdPrefix> {
    let mut v: Vec<IdPrefix> = probes(idx, pool).iter().map(pref).collect();
    v.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    v.dedup();
    v
}

/// `get_by_prefixes == map(get_by_prefix)`, or what differs.
fn same_prefixes(idx: &LsmIndex, ps: &[IdPrefix]) -> std::result::Result<(), String> {
    let got = idx
        .get_by_prefixes(ps)
        .map_err(|e| format!("get_by_prefixes: {e}"))?;
    if got.len() != ps.len() {
        return Err(format!("{} answers for {} prefixes", got.len(), ps.len()));
    }
    for (p, g) in ps.iter().zip(&got) {
        let want = idx
            .get_by_prefix(p)
            .map_err(|e| format!("get_by_prefix: {e}"))?;
        if *g != want {
            return Err(format!("{p:?}: batched {g:?}, per prefix {want:?}"));
        }
    }
    Ok(())
}

#[test]
fn get_by_prefixes_equals_get_by_prefix_on_random_histories() {
    for (seed, max_runs) in [(1u64, 100usize), (2, 100), (3, 2), (4, 3)] {
        let dir = tempfile::tempdir().expect("dir");
        let idx = open(dir.path(), max_runs);
        let pool = history_with_siblings(&idx, seed, 6, 900);
        let ps = prefix_probes(&idx, &pool);
        if max_runs == 100 {
            assert!(idx.rd().runs.len() >= 2, "several runs");
        }
        assert!(idx.memtable_len() > 0, "a memtable");
        same_prefixes(&idx, &ps).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let got = idx.get_by_prefixes(&ps).expect("batched");
        assert!(
            got.iter().any(|c| c.is_empty()),
            "prefixes with no candidate"
        );
        assert!(got.iter().any(|c| c.len() == 1), "prefixes with one");
        assert!(got.iter().any(|c| c.len() >= 2), "prefixes that collide");
        for w in [&ps[..1], &ps[3..40], &ps[ps.len() / 2..], &ps[..0]] {
            same_prefixes(&idx, w).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        }
        // One prefix at a time too.
        for p in ps.iter().step_by(37) {
            same_prefixes(&idx, std::slice::from_ref(p)).unwrap_or_else(|e| panic!("{e}"));
        }
    }
}

#[test]
fn every_mutant_of_the_prefix_lookup_is_caught() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    let pool = history_with_siblings(&idx, 7, 6, 900);
    let ps = prefix_probes(&idx, &pool);
    same_prefixes(&idx, &ps).expect("the real lookup equals get_by_prefix");
    for m in [IndexMutant::PrefixSkipRun, IndexMutant::PrefixIgnoreMem] {
        MUTANT.with(|c| c.set(m));
        let r = same_prefixes(&idx, &ps);
        MUTANT.with(|c| c.set(IndexMutant::None));
        assert!(r.is_err(), "the mutant {m:?} was not caught");
    }
}

#[test]
fn prefixes_that_are_not_ascending_or_not_of_one_length_are_refused() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    let (a, b) = (pref(&cid(1)), pref(&cid(2)));
    let (lo, hi) = if a.as_bytes() < b.as_bytes() {
        (a, b)
    } else {
        (b, a)
    };
    for bad in [vec![hi, lo], vec![lo, lo]] {
        let e = idx.get_by_prefixes(&bad).expect_err("refused");
        assert_eq!(e.kind(), ErrorKind::Invalid);
    }
    let long = IdPrefix::of(&cid(3), IdLen::ThirtyTwo);
    let e = idx.get_by_prefixes(&[lo, long]).expect_err("mixed lengths");
    assert_eq!(e.kind(), ErrorKind::Invalid);
    assert!(idx.get_by_prefixes(&[]).expect("empty").is_empty());
    assert!(idx.get_by_prefixes(&[lo, hi]).is_ok());
}

/// A lean index (no prefix) refuses, as `get_by_prefix` does.
#[test]
fn a_lean_index_has_no_prefix_lookup() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = LsmIndex::open_with(
        dir.path(),
        Arc::new(Ids(AtomicU64::new(1_000_000))),
        IdLen::Zero,
        IndexOptions::default(),
    )
    .expect("open");
    let p = IdPrefix::of(&cid(1), IdLen::Zero);
    let e = idx.get_by_prefixes(&[p]).expect_err("unsupported");
    assert_eq!(e.kind(), ErrorKind::Unsupported);
}

/// A block is read once for every prefix that lands in it: the prefixes of
/// every id of a run read about as many blocks as the run has, where one
/// `get_by_prefix` per prefix reads one per prefix and run.
#[test]
fn prefixes_in_one_block_read_it_once() {
    let dir = tempfile::tempdir().expect("dir");
    let idx = open(dir.path(), 100);
    let n = 4000u64;
    let ids: Vec<ChunkId> = (0..n).map(cid).collect();
    for (i, id) in ids.iter().enumerate() {
        idx.insert(*id, hint(1, i as u32)).expect("insert");
    }
    idx.persist(seg(1)).expect("persist");
    let nblocks = idx.rd().runs[0].nblocks() as u64;
    let mut ps: Vec<IdPrefix> = ids.iter().map(pref).collect();
    ps.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let before = idx.read_stats();
    let got = idx.get_by_prefixes(&ps).expect("batched");
    let after = idx.read_stats();
    assert!(got.iter().all(|c| c.len() == 1), "one id per prefix");
    let blocks = after.blocks - before.blocks;
    assert!(
        blocks >= nblocks && blocks <= 2 * nblocks && blocks < n / 4,
        "{blocks} blocks read for {n} prefixes of a {nblocks}-block run"
    );
    same_prefixes(&idx, &ps).expect("equal");
}

/// An index whose manifest lists runs out of id order (an earlier build's
/// merge in the middle of the list) is put right by the next persist: the
/// FULL commit lists the run ids strictly ascending and cannot encode these.
#[test]
fn an_index_with_runs_out_of_id_order_is_repaired_by_the_next_persist() {
    let dir = tempfile::tempdir().expect("dir");
    let ids = Arc::new(Ids(AtomicU64::new(1_000_000)));
    {
        let idx = LsmIndex::open_with(
            dir.path(),
            ids.clone(),
            IdLen::Sixteen,
            IndexOptions {
                max_runs_per_level: 100,
            },
        )
        .expect("open");
        for r in 1..=3u64 {
            for k in 0..20u64 {
                idx.insert(cid(r * 100 + k), hint(r, k as u32))
                    .expect("insert");
            }
            idx.persist(seg(r)).expect("persist");
        }
    }
    let path = dir.path().join("index").join("manifest");
    let mut m =
        crate::manifest::Manifest::decode(&std::fs::read(&path).expect("read")).expect("decode");
    m.runs.reverse();
    std::fs::write(&path, m.encode()).expect("write");
    let idx = LsmIndex::open_with(
        dir.path(),
        ids,
        IdLen::Sixteen,
        IndexOptions {
            max_runs_per_level: 100,
        },
    )
    .expect("reopen");
    let order =
        |idx: &LsmIndex| -> Vec<ObjId> { idx.runs().expect("runs").iter().map(|r| r.id).collect() };
    let before = order(&idx);
    assert_eq!(before.len(), 3);
    assert!(
        before.windows(2).all(|w| w[0] > w[1]),
        "out of order: {before:?}"
    );
    idx.insert(cid(9_000), hint(9, 0)).expect("insert");
    idx.persist(seg(9)).expect("persist");
    let after = order(&idx);
    assert!(after.windows(2).all(|w| w[0] < w[1]), "repaired: {after:?}");
    for r in 1..=3u64 {
        for k in 0..20u64 {
            let c = idx.get(&cid(r * 100 + k)).expect("get").expect("entry");
            assert_eq!(c.hint, hint(r, k as u32));
        }
    }
}
