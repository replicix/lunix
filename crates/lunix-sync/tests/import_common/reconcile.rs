//! Fixtures of the offline reconcile tests (M13, run E): a bucket on the fault
//! store, an import of it (the real `import`), then the bucket moves on or the
//! local side diverges. Included by path after `chain_common`, `policy` and
//! `build` (as modules of the test crate root).
#![allow(dead_code, reason = "each test binary uses a part of the fixtures")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::local::CheckpointSlot;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::{CommitSeq, RunId};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::{CheckpointStore, CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, Result};
use lunix_index::LsmIndex;
use lunix_store::RealFs;
use lunix_sync::chain::{discover_and_verify, RemoteCommitStore, Verified};
use lunix_sync::import::{import, ImportPorts};
use lunix_sync::reconcile::{
    apply_offline, decide, BelowConfig, Offline, OfflineOutcome, ReconcileError, ReconcilePoints,
};

use crate::chain_common::Builder;
use crate::{build, policy};

/// A lease that is held and not yet confirmed: what reconcile runs under.
pub struct Claiming;

impl AuthorityState for Claiming {
    fn epoch(&self) -> lunix_format::Epoch {
        lunix_format::Epoch(2)
    }
    fn fence(&self) -> FenceState {
        FenceState::Claiming
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }
    fn published_cut_seq(&self) -> Option<lunix_format::WriteSeq> {
        None
    }
}

pub type Bucket = policy::World;

pub const CHUNK: u32 = 16_384;

pub fn vol_hash(w: &Bucket) -> [u8; 32] {
    w.codec().object_hash(&w.volume_bytes)
}

pub fn window(w: &Bucket) -> Verified {
    discover_and_verify(
        &RemoteCommitStore::new(w.vol.clone()),
        w.codec(),
        &vol_hash(w),
    )
    .map(|(_, v)| v)
    .expect("the bucket chain verifies")
}

/// Genesis, EPOCH, CONFIG, FULL naming the standard segments and runs: the
/// bucket holds `0..=3`.
pub fn standard(w: &Bucket) -> Builder<'_> {
    let mut b = w.builder();
    b.epoch(1);
    policy::config(&mut b, 1, false, Some(&w.url));
    build::full_naming(&mut b, 1, 0, &build::seg_ids(), &build::run_ids());
    w.put_commits(&b, 0..=3);
    b
}

pub fn full(b: &mut Builder<'_>, epoch: u64, chain_floor: u64) {
    build::full_naming(b, epoch, chain_floor, &build::seg_ids(), &build::run_ids());
}

pub fn import_into(w: &Bucket, at: &Path) -> PathBuf {
    let mut req = w.request();
    req.dir = at;
    import(
        &req,
        &ImportPorts {
            backend: &w.root,
            points: &build::Quiet,
            registrar: &build::MemRegistry::default(),
            store: build::store_options(Arc::new(RealFs)),
        },
    )
    .expect("import");
    build::final_dir_of(at, &w.uuid())
}

/// Writes commits of `b` into the local store of `dir`.
pub fn put_local(w: &Bucket, dir: &Path, b: &Builder<'_>, seqs: impl IntoIterator<Item = u64>) {
    let vol = build::open_volume(w, dir);
    for s in seqs {
        CommitStore::put(&vol, CommitSeq(s), &b.get(s).bytes).expect("put a local commit");
    }
}

/// What a host that was attached leaves: ring files, GC flags, a checkpoint
/// of the old timeline, a cache.
pub fn seed_state(w: &Bucket, dir: &Path) {
    let put = |rel: &str, len: usize| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(&p, vec![0x5au8; len]).expect("write");
    };
    put("journal/q00-00000000.j", 4096);
    put("journal/q01-00000000.j", 4096);
    put("journal/m00-00000000.j", 512);
    put("state/gc/condemned", 64);
    put("cache/slab-0", 8192);
    put("cache/foot/0000000000000001", 300);
    put("cache/inventory", 40);
    let vol = build::open_volume(w, dir);
    CheckpointStore::store(
        &vol,
        &CheckpointSlot {
            slot_seq: 1,
            volume_uuid: w.uuid(),
            last_commit_seq: 3,
            id_high: 9,
            lane_tail_ordinals: vec![1, 1],
            stats: Vec::new(),
        },
    )
    .expect("a checkpoint of the old timeline");
}

pub fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for e in std::fs::read_dir(from).expect("read dir") {
        let e = e.expect("entry");
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().expect("type").is_dir() {
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).expect("copy");
        }
    }
}

/// A fresh copy of `dir` (the same bucket, the same keys).
pub fn clone_dir(dir: &Path) -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().expect("tempdir");
    let to = t.path().join("vol");
    copy_tree(dir, &to);
    (t, to)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snap {
    pub journal: usize,
    pub condemned: bool,
    pub checkpoint_live: bool,
    pub cache: usize,
    pub asides: Vec<String>,
    pub commits: Vec<u64>,
}

pub fn names(dir: &Path, sub: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join(sub))
        .map(|rd| {
            rd.map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub fn snap(dir: &Path) -> Snap {
    let commits = names(dir, "state/commits");
    Snap {
        journal: names(dir, "journal")
            .iter()
            .filter(|n| n.ends_with(".j"))
            .count(),
        condemned: dir.join("state/gc/condemned").exists(),
        checkpoint_live: std::fs::read(dir.join("state/checkpoint"))
            .map(|b| b.iter().any(|x| *x != 0))
            .unwrap_or(false),
        cache: names(dir, "cache").len(),
        asides: commits
            .iter()
            .filter(|n| n.contains(".aside"))
            .cloned()
            .collect(),
        commits: commits
            .iter()
            .filter(|n| n.len() == 16)
            .map(|n| u64::from_str_radix(n, 16).expect("hex"))
            .collect(),
    }
}

/// What a finished reconcile leaves, comparable between runs.
#[derive(Debug, PartialEq, Eq)]
pub struct Final {
    pub snap: Snap,
    pub segments: Vec<String>,
    pub index: (IndexMode, Vec<RunId>),
}

pub fn index_of(w: &Bucket, dir: &Path) -> (IndexMode, Vec<RunId>) {
    let vol = build::open_volume(w, dir);
    let desc = VolumeDescriptor::decode(&VolumeDir::volume_bytes(&vol).expect("descriptor"))
        .expect("decodes");
    let idx = LsmIndex::open(dir, VolumeDir::ids(&vol), desc.id_len).expect("opens");
    (idx.mode(), idx.pending_runs().expect("pending"))
}

pub fn finals(w: &Bucket, dir: &Path) -> Final {
    Final {
        snap: snap(dir),
        segments: names(dir, "segments"),
        index: index_of(w, dir),
    }
}

/// Records the directory at every point and ends the run at the `nth` hit of
/// one of them.
pub struct Watch {
    pub dir: PathBuf,
    pub kill: Option<(&'static str, u64)>,
    pub log: Mutex<Vec<(&'static str, Snap)>>,
    pub hits: Mutex<BTreeMap<&'static str, u64>>,
}

impl Watch {
    pub fn new(dir: &Path, kill: Option<(&'static str, u64)>) -> Self {
        Self {
            dir: dir.to_path_buf(),
            kill,
            log: Mutex::new(Vec::new()),
            hits: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn log(&self) -> Vec<(&'static str, Snap)> {
        self.log.lock().expect("lock").clone()
    }

    pub fn hits(&self, name: &str) -> u64 {
        self.hits
            .lock()
            .expect("lock")
            .get(name)
            .copied()
            .unwrap_or(0)
    }
}

impl ReconcilePoints for Watch {
    fn hit(&self, name: &'static str) -> Result<()> {
        self.log.lock().expect("lock").push((name, snap(&self.dir)));
        let n = {
            let mut h = self.hits.lock().expect("lock");
            let e = h.entry(name).or_insert(0);
            *e += 1;
            *e
        };
        if self.kill == Some((name, n)) {
            return Err(Error::Refused { why: "killed" });
        }
        Ok(())
    }
}

/// A bucket CONFIG below the window, as the driver finds it.
pub type Below = Option<(CommitSeq, Vec<u8>)>;

pub fn run_offline(
    w: &Bucket,
    dir: &Path,
    v: &Verified,
    below: &Below,
    points: &dyn ReconcilePoints,
) -> std::result::Result<OfflineOutcome, ReconcileError> {
    let b = below
        .as_ref()
        .map(|(seq, bytes)| BelowConfig { seq: *seq, bytes });
    apply_offline(&Offline {
        dir,
        meta: w.crypto.meta().clone(),
        store: build::store_options(Arc::new(RealFs)),
        codec: w.codec(),
        remote: v,
        below_config: b,
        // A host that attached before: its journal may hold records.
        floor_before: Some(lunix_format::local::RollbackFloor {
            max_commit_seq: CommitSeq(0),
            tip_hash: [0; 32],
        }),
        auth: &Claiming,
        points,
    })
}

/// The decision the next attach would make on `dir` now.
pub fn redecide(
    w: &Bucket,
    dir: &Path,
    v: &Verified,
    below: &Below,
) -> lunix_sync::reconcile::Decision {
    let vol = build::open_volume(w, dir);
    let b = below
        .as_ref()
        .map(|(seq, bytes)| BelowConfig { seq: *seq, bytes });
    decide(&vol, v, w.codec(), None, b.as_ref()).expect("decides")
}

#[derive(Clone, Copy, Debug)]
pub enum Scene {
    /// The bucket moved on past a FULL; this host has nothing of its own.
    StaleFull,
    /// Both sides have commits above `k`; the bucket's include a FULL.
    DivergedFull,
    /// Both sides have commits above `k`; the bucket's are control commits.
    DivergedControl,
    /// The bucket's window starts above the local tip: no common commit.
    NoCommon,
    /// As `NoCommon`, with the CONFIG below the floor local and lowest.
    NoCommonKeep,
}

pub const SCENES: [Scene; 5] = [
    Scene::StaleFull,
    Scene::DivergedFull,
    Scene::DivergedControl,
    Scene::NoCommon,
    Scene::NoCommonKeep,
];

pub struct Setup {
    pub dir: PathBuf,
    pub below: Below,
    /// The local commits the plan sets aside, tip first.
    pub aside: Vec<u64>,
    /// What the local commit store holds after a finished reconcile.
    pub commits: Vec<u64>,
}

pub fn setup(w: &Bucket, at: &Path, scene: Scene) -> Setup {
    match scene {
        Scene::StaleFull => {
            let mut b = standard(w);
            let dir = import_into(w, at);
            b.epoch(2);
            full(&mut b, 2, 0);
            w.put_commits(&b, 4..=5);
            Setup {
                dir,
                below: None,
                aside: vec![],
                commits: (0..=5).collect(),
            }
        }
        Scene::DivergedFull | Scene::DivergedControl => {
            let mut b = standard(w);
            let dir = import_into(w, at);
            let mut f = b.clone();
            f.epoch(9);
            f.epoch(9);
            put_local(w, &dir, &f, 4..=5);
            b.epoch(2);
            if matches!(scene, Scene::DivergedFull) {
                full(&mut b, 2, 0);
            } else {
                b.epoch(2);
            }
            w.put_commits(&b, 4..=5);
            Setup {
                dir,
                below: None,
                aside: vec![5, 4],
                commits: (0..=5).collect(),
            }
        }
        Scene::NoCommon => {
            let mut b = standard(w);
            let dir = import_into(w, at);
            // 4..=6 are gone from the bucket (retention); the window is
            // [7, 8, 9] with a FULL at 8 whose floor is 7.
            for _ in 0..4 {
                b.epoch(2);
            }
            full(&mut b, 2, 7);
            b.epoch(2);
            w.put_commits(&b, 7..=9);
            let below = Some((CommitSeq(2), b.get(2).bytes.clone()));
            Setup {
                dir,
                below,
                aside: vec![3, 2, 1, 0],
                commits: vec![2, 7, 8, 9],
            }
        }
        Scene::NoCommonKeep => {
            // The CONFIG (2) lies below the floor (3) of the FULL at 4: the
            // import copies it, and it is the lowest local commit.
            let mut b = w.builder();
            b.epoch(1);
            policy::config(&mut b, 1, false, Some(&w.url));
            b.epoch(1);
            full(&mut b, 1, 3);
            w.put_commits(&b, 0..=4);
            let dir = import_into(w, at);
            assert_eq!(snap(&dir).commits, [2, 3, 4], "the CONFIG below the floor");
            for _ in 0..2 {
                b.epoch(2);
            }
            b.epoch(2);
            full(&mut b, 2, 7);
            b.epoch(2);
            w.put_commits(&b, 7..=9);
            let below = Some((CommitSeq(2), b.get(2).bytes.clone()));
            Setup {
                dir,
                below,
                aside: vec![4, 3],
                commits: vec![2, 7, 8, 9],
            }
        }
    }
}

/// Everything a reconcile discards exists before it runs.
pub fn assert_seeded(dir: &Path) {
    let s = snap(dir);
    assert!(
        s.journal == 3 && s.condemned && s.checkpoint_live && s.cache >= 3,
        "{s:?}"
    );
}

/// The bucket's commits `0..` as a builder (to continue or fork the chain);
/// stops at the first hole, so it needs a bucket with no gap.
pub fn chain_from_bucket(w: &Bucket) -> Builder<'_> {
    let codec = w.codec();
    let mut b = Builder {
        codec,
        items: Vec::new(),
    };
    for s in 0u64.. {
        let key = w
            .vol
            .volume_key(&lunix_format::paths::commit(CommitSeq(s)))
            .expect("key");
        let bytes = match w.vol.get(&key, 1 << 22) {
            Ok(g) => g.body.to_vec(),
            Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => break,
            Err(e) => panic!("reading commit {s}: {e}"),
        };
        let commit = codec
            .open_commit(CommitSeq(s), &bytes)
            .expect("a bucket commit opens");
        let hash = codec.object_hash(&bytes);
        b.items.push(crate::chain_common::Item {
            commit,
            bytes,
            hash,
        });
    }
    b
}
