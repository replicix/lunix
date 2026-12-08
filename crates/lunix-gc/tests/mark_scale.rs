//! Phase 2, GC mark scaling: one real mark over a real `LsmIndex` on disk at
//! 10 M, 30 M and 70 M ids, without writing the volume through ublk.
//!
//! What is real: the mark (`lunix_gc::liveness` with the daemon's settings),
//! the radix map walk (`lunix-map`, fanout 512), the footer cache and the
//! batched lookup (`LsmIndex::get_many`) over index run files built by the
//! index's own persist and size-tiered compaction. What is not: the segment
//! store and the map nodes are the testkit's in-memory ones (their reads are
//! memory copies, not file reads, so footer and node loads are cheaper here
//! than on a disk), and the extents are 8 byte payloads in segments of
//! `LUNIX_MS_EXT_PER_SEG` extents (1024: the extent count of a 16 MiB segment
//! of 16 KiB chunks).
//!
//! Environment:
//! - `LUNIX_MS_IDS`: ids (chunks) in the volume (default 1 000 000).
//! - `LUNIX_MS_DIR`: directory for the index (required; removed at the end).
//! - `LUNIX_MS_CUT`: entries the memtable holds before it is persisted
//!   (default 262 144, a cut of 4 GiB at 16 KiB).
//! - `LUNIX_MS_STALE`: dead index entries per live id (ids no map entry
//!   names: overwritten chunks whose segments are not yet dropped), default 0.
//! - `LUNIX_MS_MAXRUNS`: runs of one size level the index tolerates before it
//!   merges them (default 8, the documented value; 1 keeps few runs).
//! - `LUNIX_MS_FOOTER_MIB`: the footer cache the mark gets (default 32, the
//!   mark's floor; the segments here are too small for the mark's own sizing
//!   from the listing, so the bench states it).
//! - `LUNIX_MS_STORE`: `mem` (default) or `file`: with `file` the segments, map
//!   packs and commits are real files of a `lunix-store` volume under
//!   `LUNIX_MS_DIR` (plain mode), so footers and map nodes are read from the
//!   disk with the store's own checks (P2 review M6).
//! - `LUNIX_MS_RELOC`: percent of the segments whose extents get a second,
//!   newer copy in other segments (as a compaction writes them) after the
//!   map entries were written (the map still hints
//!   the old copy): the entries of older retained FULLs after a compaction
//!   and the duplicate copies (P2 review M2).
//! - `LUNIX_MS_RELOC_DELETE`: `1` deletes the segments the relocation moved
//!   away from once the map is written, so their entries are stale hints
//!   (resolved through `get_by_prefix`, one lookup each).
//! - `LUNIX_MS_MEM_MIB`: `GcConfig::mark_mem_bytes` in MiB (default 1024;
//!   `unbounded`).
//! - `LUNIX_MS_LAYOUT`: `seq` (extents in chunk order) or `rand` (a fixed
//!   permutation: random writes), default `seq`.
//! - `LUNIX_MS_PERF`: a directory; each mark is sampled with
//!   `sudo -n perf record -g -F 199` (sampling only) into `<dir>/<phase>.data`.
//! - `LUNIX_MS_PHASES`: comma list, `cold,warm` by default. A mark phase is
//!   `cold`, `warm`, or either with `@<resolve_batch>[@<mem MiB>]`; `cold` drops the page cache of the run files first
//!   (`sync`, then `dd iflag=nocache`, which is `posix_fadvise(DONTNEED)`).
//!   `drop` drops the cache. Index-only phases (no map walk): `scan` (one merged pass over every run
//!   through `iter_entries`), `join` (the same pass joined with all ids
//!   sorted: a one-pass merge-join prototype on the public API) and
//!   `lookup@<batch>@<threads>` (`get_many` of strided id batches, as the
//!   mark's pending lists are, on that many threads, over about
//!   `LUNIX_MS_MICRO_IDS` ids, default 4 M) and `lookupc@...` (the same with
//!   contiguous slices of the sorted ids, as a global sort would hand them).
//!
//! Ignored by default; `bench/phase1/gc/markscale.sh` runs it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::commit::{Commit, CommitKind, CommonHeader, Full};
use lunix_format::node::DataEntry;
use lunix_format::{
    ChunkId, Codec, CommitSeq, Epoch, ExtentKind, Hint, IdLen, IdPrefix, Level, LineageIdx, SegId,
    WriteSeq,
};
use lunix_gc::GcConfig;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::crypto::{CommitCodec, EncodingDesc, ExtentCodec};
use lunix_iface::gc::{GcParams, GcView, TipInfo};
use lunix_iface::index::ChunkIndex;
use lunix_iface::map::{BlockMap, ChunkNo, NodeSource};
use lunix_iface::store::{CommitStore, PackStore, SegmentStore};
use lunix_index::LsmIndex;
use lunix_testkit::{MemSpace, MemSpaceConfig, MemStore, MemStoreConfig, PlainCodec};

/// Counts the live heap bytes and their peak, so a mark's peak heap is
/// measured, not guessed from the RSS (which the allocator's free lists
/// blur). Two relaxed atomic updates per allocation.
struct Counting;

static CUR: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded unchanged to `System`, which upholds the
// `GlobalAlloc` contract; the counters are only bookkeeping.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller's `Layout` contract is passed through.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let c = CUR.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(c, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        CUR.fetch_sub(l.size(), Ordering::Relaxed);
        // SAFETY: `p` and `l` come from a matching `alloc` of this allocator.
        unsafe { System.dealloc(p, l) }
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller's `Layout` contract is passed through.
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            let c = CUR.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(c, Ordering::Relaxed);
        }
        p
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        // SAFETY: `p` and `l` come from a matching `alloc` of this allocator,
        // and `new` is the caller's own non-zero, non-overflowing size.
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            CUR.fetch_sub(l.size(), Ordering::Relaxed);
            let c = CUR.fetch_add(new, Ordering::Relaxed) + new;
            PEAK.fetch_max(c, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const CS: u32 = 16 << 10;
/// Chunks per map cut: below the map's dirty-leaf cap (20 000 leaves).
const BATCH: u64 = 8 << 20;

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k)
        .ok()
        .and_then(|v| v.replace('_', "").parse().ok())
        .unwrap_or(d)
}

/// A uniform chunk id (four rounds of splitmix64 over `(i, dead)`; the
/// workspace pins no hash for the dev-dependencies of this crate); `dead`
/// picks the id space of the dead (stale) entries.
fn id(i: u64, dead: u64) -> ChunkId {
    let mut z = i ^ dead.wrapping_mul(0xd6e8_feb8_6659_fd93);
    let mut b = [0u8; 32];
    for part in b.chunks_mut(8) {
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = z;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        part.copy_from_slice(&(x ^ (x >> 31)).to_le_bytes());
    }
    ChunkId(b)
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// `k -> k * p mod n`, a permutation of `0..n` (`p` coprime to `n`).
fn perm(k: u64, p: u64, n: u64) -> u64 {
    u64::try_from(u128::from(k) * u128::from(p) % u128::from(n)).expect("below n")
}

fn proc_kib(file: &str, key: &str) -> u64 {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
        })
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// `read_bytes` of this process: bytes that went to the block layer.
fn io_read_bytes() -> u64 {
    proc_kib("/proc/self/io", "read_bytes:")
}

fn sh(cmd: &str, args: &[&str]) {
    let st = Command::new(cmd).args(args).status().expect("spawn");
    assert!(st.success(), "{cmd} {args:?} failed");
}

/// Drops the page cache of every file under `dir` (the index runs, and with
/// the file store the segments and packs). No root: one `python3` process
/// calls `posix_fadvise(DONTNEED)` on each file, after a `sync`.
fn drop_index_cache(dir: &Path) {
    sh("sync", &[]);
    sh(
        "python3",
        &[
            "-I",
            "-c",
            "import os,sys\nfor r,_,fs in os.walk(sys.argv[1]):\n for f in fs:\n  try:\n   fd=os.open(os.path.join(r,f),os.O_RDONLY)\n   os.posix_fadvise(fd,0,0,os.POSIX_FADV_DONTNEED)\n   os.close(fd)\n  except OSError:\n   pass\n",
            dir.to_str().expect("utf-8 dir"),
        ],
    );
}

/// `perf record -g` of this process (sampling only), stopped through its
/// control fifo.
struct Perf {
    child: Child,
    ctl: std::fs::File,
}

impl Perf {
    fn start(dir: &Path, phase: &str) -> Self {
        std::fs::create_dir_all(dir).expect("perf dir");
        let ctl = dir.join(format!("{phase}.ctl"));
        let _ = std::fs::remove_file(&ctl);
        sh("mkfifo", &[ctl.to_str().expect("path")]);
        let out = dir.join(format!("{phase}.data"));
        let child = Command::new("sudo")
            .args(["-n", "perf", "record", "-g", "-F", "199", "-p"])
            .arg(std::process::id().to_string())
            .arg("-o")
            .arg(&out)
            .arg(format!("--control=fifo:{}", ctl.display()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("perf");
        std::thread::sleep(Duration::from_secs(2));
        // `open` of a fifo for writing blocks until a reader exists: a perf
        // that failed to start must not hang the run.
        let mut child = child;
        if let Ok(Some(st)) = child.try_wait() {
            panic!("perf record exited at once: {st}");
        }
        let ctl = std::fs::OpenOptions::new()
            .write(true)
            .open(&ctl)
            .expect("ctl fifo");
        Self { child, ctl }
    }

    fn stop(mut self) {
        writeln!(self.ctl, "stop").expect("stop");
        self.child.wait().expect("perf exit");
    }
}

/// What a run needs, from the environment.
struct Params {
    n: u64,
    cut: u64,
    stale: u64,
    eps: u64,
    rand: bool,
    reloc: u64,
    /// Delete the segments the relocation moved away from, after the map
    /// was written: their entries are stale hints.
    reloc_delete: bool,
    root: PathBuf,
    perf_dir: Option<PathBuf>,
    perf_only: Option<String>,
    phases: String,
    mem: usize,
    file: bool,
}

/// What the bench needs of a store: the testkit's memory store and a real
/// `lunix-store` volume both are.
trait Store:
    SegmentStore
    + PackStore
    + CommitStore
    + lunix_iface::store::PinSource
    + lunix_iface::store::GcStateStore
    + lunix_iface::store::VolumeDir
    + Clone
    + Send
    + Sync
    + 'static
{
}

impl<T> Store for T where
    T: SegmentStore
        + PackStore
        + CommitStore
        + lunix_iface::store::PinSource
        + lunix_iface::store::GcStateStore
        + lunix_iface::store::VolumeDir
        + Clone
        + Send
        + Sync
        + 'static
{
}

/// A plain-mode volume of `lunix-store` under `dir`.
fn file_volume(dir: &Path) -> lunix_store::LocalVolume {
    use lunix_format::local::VolumeJson;
    use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
    use lunix_format::{CryptoMode, FamilyId, Profile, TimeMs, VolumeUuid};
    let d = VolumeDescriptor {
        crypto_mode: CryptoMode::Plain,
        profile: Profile::Default,
        block_size: 4096,
        chunk_size: CS,
        map_fanout: 512,
        id_len: IdLen::new(16).expect("id len"),
        codec_policy: CodecPolicy::Auto,
        codec_level: 3,
        volume_uuid: VolumeUuid([7; 16]),
        family_id: FamilyId([9; 16]),
        kmk_fingerprint: [0; 16],
        created_at: TimeMs(1_700_000_000_000),
        lineage: Vec::new(),
        mac: [0; 32],
    };
    let mut bytes = Vec::new();
    d.encode(&mut bytes).expect("descriptor");
    let json = VolumeJson::new("markscale", dir.to_str().expect("utf-8 dir"));
    lunix_store::LocalVolume::create(
        dir,
        &bytes,
        &json,
        Arc::new(PlainCodec::unkeyed()),
        lunix_store::StoreOptions {
            segment_target: u64::MAX,
            max_open_files: 4096,
            ..lunix_store::StoreOptions::default()
        },
    )
    .expect("create volume")
}

#[test]
#[ignore = "a benchmark: bench/phase1/gc/markscale.sh"]
fn mark_scale() {
    // Everything lives in a directory of its own below `LUNIX_MS_DIR`: only
    // that one is ever removed.
    let root = PathBuf::from(std::env::var("LUNIX_MS_DIR").expect("LUNIX_MS_DIR"))
        .join(format!("markscale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("dir");
    let mem = match std::env::var("LUNIX_MS_MEM_MIB").as_deref() {
        Ok("unbounded") => usize::MAX,
        _ => usize::try_from(env_u64("LUNIX_MS_MEM_MIB", 1024)).expect("mib") << 20,
    };
    let p = Params {
        n: env_u64("LUNIX_MS_IDS", 1_000_000),
        cut: env_u64("LUNIX_MS_CUT", 262_144),
        stale: env_u64("LUNIX_MS_STALE", 0),
        eps: env_u64("LUNIX_MS_EXT_PER_SEG", 1024),
        rand: std::env::var("LUNIX_MS_LAYOUT").is_ok_and(|v| v == "rand"),
        reloc: env_u64("LUNIX_MS_RELOC", 0),
        reloc_delete: std::env::var("LUNIX_MS_RELOC_DELETE").is_ok_and(|v| v == "1"),
        perf_dir: std::env::var("LUNIX_MS_PERF").ok().map(PathBuf::from),
        perf_only: std::env::var("LUNIX_MS_PERF_ONLY").ok(),
        phases: std::env::var("LUNIX_MS_PHASES").unwrap_or_else(|_| "cold,warm".into()),
        file: std::env::var("LUNIX_MS_STORE").is_ok_and(|v| v == "file"),
        mem,
        root,
    };
    if p.file {
        let vol = file_volume(&p.root.join("vol"));
        bench(vol, Arc::new(PlainCodec::unkeyed()), &p);
    } else {
        let store = MemStore::with_config(MemStoreConfig {
            segment_target: u64::MAX,
            ..MemStoreConfig::default()
        });
        bench(store, Arc::new(PlainCodec::new()), &p);
    }
    let _ = std::fs::remove_dir_all(&p.root);
}

#[allow(clippy::too_many_lines)]
fn bench<S: Store>(store: S, codec: Arc<PlainCodec>, p: &Params) {
    let Params {
        n,
        cut,
        stale,
        eps,
        rand,
        reloc,
        reloc_delete,
        ref root,
        ref perf_dir,
        ref perf_only,
        ref phases,
        ..
    } = *p;
    let sampled = |ph: &str| {
        perf_only
            .as_deref()
            .is_none_or(|l| l.split(',').any(|x| x == ph))
    };
    let built = Instant::now();
    let index = LsmIndex::open_with(
        root,
        store.ids(),
        IdLen::Sixteen,
        lunix_index::IndexOptions {
            max_runs_per_level: usize::try_from(env_u64("LUNIX_MS_MAXRUNS", 8)).expect("maxruns"),
        },
    )
    .expect("index");
    let step = if rand {
        let mut p = (n as f64 * 0.618) as u64 | 1;
        while gcd(p, n) != 1 {
            p += 2;
        }
        p
    } else {
        1
    };
    // Pass A: the writes, in write order `k` (chunk `perm(k)`): segments of
    // `eps` extents, the index inserted and persisted every `cut` entries.
    let mut hints: Vec<Hint> = vec![
        Hint {
            seg: lunix_format::ObjId::from_raw(1).expect("id"),
            off: 0,
            clen: 0
        };
        usize::try_from(n).expect("n")
    ];
    let mut segs: Vec<SegId> = Vec::new();
    let mut w = store.open_segment().expect("segment");
    let mut in_seg = 0u64;
    let mut ext = Vec::new();
    let mut in_mem = 0u64;
    for k in 0..n {
        let ci = if rand { perm(k, step, n) } else { k };
        let cid = id(ci, 0);
        ext.clear();
        codec
            .seal(
                ExtentKind::Data,
                &cid,
                &EncodingDesc {
                    codec: Codec::Lz4,
                    level: Level(0),
                    ulen: CS,
                    dict_id: None,
                },
                &ci.to_le_bytes(),
                &mut ext,
            )
            .expect("extent");
        if in_seg == eps {
            segs.push(w.seal(None).expect("seal").seg);
            w = store.open_segment().expect("segment");
            in_seg = 0;
        }
        let h = w.append_extent(&cid, None, &ext).expect("append");
        in_seg += 1;
        hints[usize::try_from(ci).expect("ci")] = h;
        index.insert(cid, h).expect("insert");
        in_mem += 1;
        for d in 0..stale {
            // Dead copies share the segment of the live one.
            index.insert(id(k, d + 1), h).expect("insert dead");
            in_mem += 1;
        }
        if in_mem >= cut {
            if let Some(&upto) = segs.last() {
                index.persist(upto).expect("persist");
                in_mem = 0;
                // Superseded runs go as the daemon's GC would delete them,
                // so the build stays inside the disk budget.
                let live: Vec<_> = index.runs().expect("runs").iter().map(|r| r.id).collect();
                for r in index.all_runs().expect("all runs") {
                    if !live.contains(&r.id) {
                        index.delete_run(r).expect("delete run");
                    }
                }
            }
        }
    }
    segs.push(w.seal(None).expect("seal").seg);
    let orig_segs = segs.len();
    let mut moved: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    if reloc > 0 {
        // A second, newer copy of `reloc` percent of the ids in other
        // segments, in chunk order as a compaction writes them; the map
        // keeps hinting the old copy.
        let mut w = store.open_segment().expect("segment");
        let mut in_seg = 0u64;
        for k in 0..n {
            // Whole segments move, as a compaction moves them (a copy per
            // id scattered over all segments would give every old segment
            // a dependency on every new one).
            if ((k / eps).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 33) % 100 >= reloc {
                continue;
            }
            let ci = if rand { perm(k, step, n) } else { k };
            moved.insert(usize::try_from(k / eps).expect("seg"));
            let cid = id(ci, 0);
            ext.clear();
            codec
                .seal(
                    ExtentKind::Data,
                    &cid,
                    &EncodingDesc {
                        codec: Codec::Lz4,
                        level: Level(0),
                        ulen: CS,
                        dict_id: None,
                    },
                    &ci.to_le_bytes(),
                    &mut ext,
                )
                .expect("extent");
            if in_seg == eps {
                segs.push(w.seal(None).expect("seal").seg);
                w = store.open_segment().expect("segment");
                in_seg = 0;
            }
            let h = w.append_extent(&cid, None, &ext).expect("append");
            in_seg += 1;
            index.insert(cid, h).expect("insert copy");
            in_mem += 1;
            if in_mem >= cut {
                if let Some(&upto) = segs.last() {
                    index.persist(upto).expect("persist");
                    in_mem = 0;
                    let live: Vec<_> = index.runs().expect("runs").iter().map(|r| r.id).collect();
                    for r in index.all_runs().expect("all runs") {
                        if !live.contains(&r.id) {
                            index.delete_run(r).expect("delete run");
                        }
                    }
                }
            }
        }
        segs.push(w.seal(None).expect("seal").seg);
    }
    let index_build = built.elapsed();

    // Pass B: the map, in chunk order, in cuts of `BATCH` chunks.
    let source: Arc<dyn NodeSource> = Arc::new(store.clone());
    let map = lunix_map::RadixMap::new(
        codec.clone(),
        source,
        n,
        lunix_map::MapConfig::new(512, IdLen::Sixteen).with_cache_max(64 << 20),
    )
    .expect("map");
    let clock = SystemClock;
    let genesis = Full::genesis([1; 32], n * u64::from(CS), map.root().hash, clock.now());
    let sealed = codec
        .seal_commit(&Commit::Full(genesis.clone()))
        .expect("seal");
    store.put(CommitSeq(0), &sealed.bytes).expect("put");
    let mut retained = vec![Commit::Full(genesis.clone())];
    let mut tip = genesis;
    let ncuts = n.div_ceil(BATCH).max(1);
    let per_cut = segs.len().div_ceil(usize::try_from(ncuts).expect("cuts"));
    let mut start = 0;
    let mut cut_no = 0usize;
    while start < n {
        let end = (start + BATCH).min(n);
        let mut txn = map.begin_update().expect("txn");
        for ci in start..end {
            let h = hints[usize::try_from(ci).expect("ci")];
            txn.set(
                ChunkNo(ci),
                DataEntry {
                    lineage: LineageIdx(0),
                    seg: h.seg,
                    off: h.off,
                    clen: h.clen,
                    prefix: IdPrefix::of(&id(ci, 0), IdLen::Sixteen),
                },
            )
            .expect("set");
        }
        txn.commit().expect("commit txn");
        let mut pack = store.open_pack().expect("pack");
        let res = map.seal(&mut *pack).expect("map seal");
        let map_packs = if pack.is_empty() {
            Vec::new()
        } else {
            vec![pack.seal().expect("pack seal").pack]
        };
        let lo = (cut_no * per_cut).min(segs.len());
        let hi = ((cut_no + 1) * per_cut).min(segs.len());
        cut_no += 1;
        let seq = CommitSeq(tip.common.commit_seq.0 + 1);
        let full = Full {
            common: CommonHeader {
                kind: CommitKind::Full,
                commit_seq: seq,
                epoch: Epoch(0),
                parent_hash: codec.object_hash(&store.get(tip.common.commit_seq).expect("get")),
                created_at: clock.now(),
            },
            cut_seq: WriteSeq(seq.0),
            size: tip.size,
            chain_floor: CommitSeq(seq.0.saturating_sub(1)),
            map_root: res.root,
            heat: None,
            map_packs,
            new_segments: segs[lo..hi].to_vec(),
            index_packs: Vec::new(),
        };
        let sealed = codec
            .seal_commit(&Commit::Full(full.clone()))
            .expect("seal");
        store.put(seq, &sealed.bytes).expect("put");
        tip = full.clone();
        retained.push(Commit::Full(full));
        retained.retain(|c| c.common().commit_seq.0 + 1 >= seq.0);
        start = end;
    }
    drop(hints);
    for _ in 0..2 {
        let seq = CommitSeq(tip.common.commit_seq.0 + 1);
        let mut full = tip.clone();
        full.common.commit_seq = seq;
        full.common.parent_hash =
            codec.object_hash(&store.get(tip.common.commit_seq).expect("get"));
        full.chain_floor = CommitSeq(seq.0 - 1);
        full.map_packs = Vec::new();
        full.new_segments = Vec::new();
        let sealed = codec
            .seal_commit(&Commit::Full(full.clone()))
            .expect("seal");
        store.put(seq, &sealed.bytes).expect("put");
        tip = full.clone();
        retained.push(Commit::Full(full));
        retained.retain(|c| c.common().commit_seq.0 + 1 >= seq.0);
    }
    if reloc_delete {
        for &i in moved.iter().filter(|&&i| i < orig_segs) {
            SegmentStore::delete(&store, segs[i]).expect("delete moved segment");
        }
    }
    let build = built.elapsed();
    let space = MemSpace::new(
        MemSpaceConfig::new(1 << 50),
        Arc::new(SystemClock) as Arc<dyn Clock>,
    );
    let params = GcParams {
        retain_last: 2,
        grace: Duration::from_secs(60),
        read_timeout: Duration::from_secs(10),
        rate_bytes_per_s: 64 << 20,
        live_threshold: 0.5,
        chunk_size: CS,
        id_len: IdLen::Sixteen,
    };
    let high = retained
        .iter()
        .filter_map(|c| match c {
            Commit::Full(f) => Some(f),
            _ => None,
        })
        .flat_map(|f| {
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(f.map_root.pack.iter())
                .map(|x| x.raw())
                .collect::<Vec<_>>()
        })
        .max()
        .unwrap_or(0);
    let view = GcView {
        retained: &retained,
        tip: TipInfo {
            commit_seq: tip.common.commit_seq,
            map_root: tip.map_root,
            chain_floor: tip.chain_floor,
            high_water_mark: high,
            newest_config: None,
        },
        pins: &store,
        map: &map,
        index: &index,
        segments: &store,
        packs: &store,
        commits: &store,
        commit_codec: &*codec,
        extents: &*codec,
        state: &store,
        space: &*space,
        clock: &clock,
        params,
    };
    // The daemon's settings; the footer cache floor is the daemon's cap
    // because the 8 byte extents here make the mark's size estimate (from the
    // segment sizes) far too small.
    let fcap = usize::try_from(env_u64("LUNIX_MS_FOOTER_MIB", 32)).expect("mib") << 20;
    let cfg = GcConfig {
        footer_cache_bytes: fcap,
        footer_cache_cap_bytes: fcap,
        mark_mem_bytes: p.mem,
        ..GcConfig::daemon()
    };
    let runs = index.runs().expect("runs");
    let run_bytes: u64 = runs.iter().map(|r| r.size_bytes).sum();
    let run_entries: u64 = runs.iter().map(|r| r.entries).sum();
    let mut sizes: Vec<u64> = runs.iter().map(|r| r.entries).collect();
    sizes.sort_unstable();
    eprintln!(
        "RUNS ids={n} cut={cut} stale={stale} layout={} runs={} run_entries={run_entries} \
         run_bytes={run_bytes} memtable={} segments={} sizes={sizes:?} index_build_s={:.0} build_s={:.0}",
        if rand { "rand" } else { "seq" },
        runs.len(),
        index.memtable_len(),
        segs.len(),
        index_build.as_secs_f64(),
        build.as_secs_f64(),
    );
    let mut sorted: Option<Vec<ChunkId>> = None;
    for phase in phases.split(',') {
        let mut parts = phase.split('@');
        let kind = parts.next().unwrap_or("");
        let arg1 = parts.next();
        let arg2 = parts.next();
        if matches!(kind, "sortp" | "sortk") {
            // The pending list of a whole mark: (id, hint, ci), 56 bytes,
            // in chunk order, sorted by id (full compare) or by its first
            // eight bytes (a radix sort would do about as well or better).
            let mut v: Vec<(ChunkId, Hint, u64)> = (0..n)
                .map(|ci| {
                    let h = Hint {
                        seg: lunix_format::ObjId::from_raw(1).expect("id"),
                        off: 0,
                        clen: 1,
                    };
                    (id(ci, 0), h, ci)
                })
                .collect();
            let t = Instant::now();
            if kind == "sortp" {
                v.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));
            } else {
                v.sort_unstable_by_key(|p| {
                    let mut h = [0u8; 8];
                    h.copy_from_slice(&p.0 .0[..8]);
                    u64::from_be_bytes(h)
                });
            }
            eprintln!(
                "SORTP ids={n} phase={kind} sort_ms={:.0} bytes_mib={}",
                t0_ms(t.elapsed()),
                (v.len() * std::mem::size_of::<(ChunkId, Hint, u64)>()) >> 20
            );
            continue;
        }
        if matches!(kind, "scan" | "join" | "lookup" | "lookupc") {
            let sorted = sorted.get_or_insert_with(|| {
                let t = Instant::now();
                let mut v: Vec<ChunkId> = (0..n).map(|ci| id(ci, 0)).collect();
                v.sort_unstable();
                eprintln!("SORT ids={n} sort_ms={:.0}", t0_ms(t.elapsed()));
                v
            });
            micro(
                &index,
                sorted,
                phase,
                kind,
                arg1,
                arg2,
                perf_dir.as_deref().filter(|_| sampled(phase)),
            );
            continue;
        }
        if kind == "drop" {
            drop_index_cache(root);
            continue;
        }
        let mut cfg = cfg;
        if let Some(b) = arg1 {
            cfg.resolve_batch = b.parse().expect("batch");
        }
        if let Some(m) = arg2 {
            cfg.mark_mem_bytes = if m == "unbounded" {
                usize::MAX
            } else {
                usize::try_from(m.parse::<u64>().expect("mem MiB")).expect("mib") << 20
            };
        }
        if kind == "cold" {
            drop_index_cache(root);
        }
        let perf = perf_dir
            .as_deref()
            .filter(|_| sampled(phase))
            .map(|d| Perf::start(d, &phase.replace('@', "_")));
        let heap0 = CUR.load(Ordering::Relaxed);
        PEAK.store(heap0, Ordering::Relaxed);
        let io0 = io_read_bytes();
        let st0 = index.read_stats();
        let t0 = Instant::now();
        let l = lunix_gc::liveness(&view, cfg).expect("mark");
        let mark = t0.elapsed();
        let peak = PEAK.load(Ordering::Relaxed).saturating_sub(heap0);
        let io = io_read_bytes() - io0;
        let st = index.read_stats();
        if let Some(p) = perf {
            p.stop();
        }
        let c = l.costs;
        assert_eq!(l.live_count, n, "every chunk is live exactly once");
        assert!(l.unindexed.is_empty(), "every id found in the index");
        let ms = |us: u64| us as f64 / 1000.0;
        eprintln!(
            "MARK ids={n} phase={phase} batch={} mem_mib={} mark_ms={:.0} init_ms={:.0} nodes_ms={:.0} leaves_ms={:.0} \
             finish_ms={:.0} index_get_ms={:.0} us_per_id={:.2} footer_load_ms={:.0} footer_loads={} \
             footer_hits={} footer_cap_mib={} footer_peak_mib={} entries={} batches={} ids={} blocks={} \
             index_bytes={} device_read_bytes={io} runs={} peak_heap_mib={} live_set_mib={} \
             stats_ids={} drains={} confirms={} max_unit_ms={:.1} max_unit_stage={} buffer_peak_mib={} \
             footers_ms={:.0} resolve_ms={:.0} confirm_ms={:.0} units={} prefix_lookups={} prefix_ms={:.0} store={}",
            cfg.resolve_batch,
            cfg.mark_mem_bytes >> 20,
            t0_ms(mark),
            ms(c.init_us),
            ms(c.nodes_us),
            ms(c.leaves_us),
            ms(c.finish_us),
            ms(c.index_get_us),
            c.index_get_us as f64 / c.index_ids.max(1) as f64,
            ms(c.footer_load_us),
            c.footer_loads,
            c.footer_hits,
            c.footer_cap_bytes >> 20,
            c.footer_peak_bytes >> 20,
            c.entries,
            c.index_batches,
            c.index_ids,
            c.index_blocks,
            c.index_bytes,
            runs.len(),
            peak >> 20,
            l.live_set_bytes() >> 20,
            st.ids - st0.ids,
            c.drain_passes,
            c.confirm_records,
            c.max_unit_us as f64 / 1000.0,
            c.max_unit_stage,
            c.buffer_peak_bytes >> 20,
            ms(c.footers_us),
            ms(c.resolve_us),
            ms(c.confirm_us),
            c.units,
            c.prefix_lookups,
            ms(c.prefix_us),
            if p.file { "file" } else { "mem" },
        );
        sample_check(&l, &index, n);
        drop(l);
    }
}

/// The index-only phases (see the module docs).
fn micro(
    index: &LsmIndex,
    sorted: &[ChunkId],
    phase: &str,
    kind: &str,
    arg1: Option<&str>,
    arg2: Option<&str>,
    perf_dir: Option<&Path>,
) {
    let n = sorted.len();
    let perf = perf_dir.map(|d| Perf::start(d, &phase.replace('@', "_")));
    let io0 = io_read_bytes();
    let st0 = index.read_stats();
    let heap0 = CUR.load(Ordering::Relaxed);
    PEAK.store(heap0, Ordering::Relaxed);
    let t0 = Instant::now();
    let (mut done, mut hits) = (0u64, 0u64);
    let mut threads = 1u64;
    let mut batch = 0u64;
    match kind {
        "scan" | "join" => {
            let join = kind == "join";
            let mut at = 0usize;
            index
                .iter_entries(&mut |e| {
                    done += 1;
                    if join {
                        while at < n && sorted[at] < e.id {
                            at += 1;
                        }
                        if at < n && sorted[at] == e.id {
                            hits += 1;
                            at += 1;
                        }
                    }
                })
                .expect("scan");
        }
        _ => {
            batch = arg1.and_then(|v| v.parse().ok()).expect("batch");
            threads = arg2.and_then(|v| v.parse().ok()).expect("threads");
            let want = env_u64("LUNIX_MS_MICRO_IDS", 4 << 20);
            let nb = (n as u64).div_ceil(batch).max(1);
            // Batch `b` is every `nb`-th id from `b`: ascending, spread over
            // the whole id space like the ids of a mark's pending list.
            let take = (want / batch).clamp(1, nb);
            let next = std::sync::atomic::AtomicU64::new(0);
            let tot = std::sync::atomic::AtomicU64::new(0);
            let hit = std::sync::atomic::AtomicU64::new(0);
            std::thread::scope(|sc| {
                for _ in 0..threads {
                    sc.spawn(|| loop {
                        let b = next.fetch_add(1, Ordering::Relaxed);
                        if b >= take {
                            break;
                        }
                        let ids: Vec<ChunkId> = if kind == "lookupc" {
                            // Contiguous slices, spread evenly over the id
                            // space: what a globally sorted pending list
                            // hands the index, slice by slice.
                            let at = (b * (nb / take)) * batch;
                            (at..(at + batch).min(n as u64))
                                .map(|i| sorted[usize::try_from(i).expect("i")])
                                .collect()
                        } else {
                            (0..batch)
                                .map(|j| b + nb * j)
                                .take_while(|&i| i < n as u64)
                                .map(|i| sorted[usize::try_from(i).expect("i")])
                                .collect()
                        };
                        let got = index.get_many(&ids).expect("get_many");
                        tot.fetch_add(ids.len() as u64, Ordering::Relaxed);
                        hit.fetch_add(
                            got.iter().filter(|g| g.is_some()).count() as u64,
                            Ordering::Relaxed,
                        );
                    });
                }
            });
            done = tot.load(Ordering::Relaxed);
            hits = hit.load(Ordering::Relaxed);
        }
    }
    let el = t0.elapsed();
    if let Some(p) = perf {
        p.stop();
    }
    let st = index.read_stats();
    eprintln!(
        "MICRO ids={n} phase={phase} batch={batch} threads={threads} items={done} hits={hits} \
         ms={:.0} us_per_item={:.3} index_bytes={} device_read_bytes={} peak_heap_mib={}",
        t0_ms(el),
        el.as_secs_f64() * 1e6 / done.max(1) as f64,
        st.bytes - st0.bytes,
        io_read_bytes() - io0,
        PEAK.load(Ordering::Relaxed).saturating_sub(heap0) >> 20,
    );
}

/// The sampled equality with per-id `get` at scale: for every 1 024th chunk
/// the index's current copy (`get`) is a live extent of the mark.
fn sample_check(l: &lunix_gc::Liveness, index: &LsmIndex, n: u64) {
    let mut checked = 0u64;
    for ci in (0..n).step_by(1024) {
        let got = index.get(&id(ci, 0)).expect("get").expect("indexed");
        let live = l.live_in(got.hint.seg);
        assert!(
            live.binary_search_by_key(&(got.hint.off, got.hint.clen), |x| (
                x.hint.off,
                x.hint.clen
            ))
            .is_ok(),
            "chunk {ci}: the index copy {:?} is not live",
            got.hint
        );
        checked += 1;
    }
    eprintln!("SAMPLE ids={n} checked={checked} ok");
}

fn t0_ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
