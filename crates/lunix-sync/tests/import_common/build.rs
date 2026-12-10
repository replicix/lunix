//! Fixtures of the import build and crash tests (M13, run D): a chain whose
//! newest FULL names index runs and segments, the instrumented file system
//! that records the durability calls in order, and the ports of a build.
//! Included by path after `chain_common` and `policy`.
#![allow(dead_code)] // each test binary uses a part of the fixtures

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lunix_format::commit::{Commit, CommitKind, Full};
use lunix_format::local::{LocalPinsFile, VolumeJson};
use lunix_format::{paths, CommitSeq, ObjId, VolumeUuid, WriteSeq};
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::Error;
use lunix_store::{FsOps, LocalVolume, RealFs, StoreOptions};
use lunix_sync::import::{
    import, ImportError, ImportPoints, ImportPorts, Imported, Registrar, Registration,
};

use crate::chain_common::Builder;
use crate::policy::{push, World};

/// One durability call, with paths relative to the data directory.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Ev {
    Fdatasync,
    Rename { from: String, to: String },
    FsyncDir(String),
    Unlink(String),
}

/// Records the durability calls the import makes, then does them for real.
#[derive(Debug)]
pub struct Rec {
    root: PathBuf,
    events: Mutex<Vec<Ev>>,
}

impl Rec {
    pub fn new(root: &Path) -> Arc<Self> {
        Arc::new(Self {
            root: root.to_path_buf(),
            events: Mutex::new(Vec::new()),
        })
    }

    pub fn take(&self) -> Vec<Ev> {
        std::mem::take(&mut *self.events.lock().expect("events"))
    }

    fn rel(&self, p: &Path) -> String {
        match p.strip_prefix(&self.root) {
            Ok(r) if r.as_os_str().is_empty() => ".".to_owned(),
            Ok(r) => r.display().to_string(),
            Err(_) => p.display().to_string(),
        }
    }

    fn push(&self, e: Ev) {
        self.events.lock().expect("events").push(e);
    }
}

impl FsOps for Rec {
    fn fdatasync(&self, file: &std::fs::File) -> std::io::Result<()> {
        self.push(Ev::Fdatasync);
        RealFs.fdatasync(file)
    }
    fn rename(&self, from: &Path, to: &Path, noreplace: bool) -> std::io::Result<()> {
        self.push(Ev::Rename {
            from: self.rel(from),
            to: self.rel(to),
        });
        RealFs.rename(from, to, noreplace)
    }
    fn fsync_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.push(Ev::FsyncDir(self.rel(dir)));
        RealFs.fsync_dir(dir)
    }
    fn unlink(&self, path: &Path) -> std::io::Result<()> {
        self.push(Ev::Unlink(self.rel(path)));
        RealFs.unlink(path)
    }
}

/// The options a test volume is created with: any file system (the test host
/// may keep `/tmp` on tmpfs), the durability calls through `fs`.
pub fn store_options(fs: Arc<dyn FsOps>) -> StoreOptions {
    StoreOptions {
        fs,
        allow_tmpfs: true,
        ..StoreOptions::default()
    }
}

/// A hook that never fails.
pub struct Quiet;

impl ImportPoints for Quiet {
    fn hit(&self, _name: &'static str) -> Result<(), Error> {
        Ok(())
    }
}

/// The registry of a test: names and uuids, in order of registration.
#[derive(Default, Debug)]
pub struct MemRegistry {
    entries: Mutex<Vec<(String, VolumeUuid, PathBuf)>>,
    /// At each `register`: was `entry.dir` a whole volume (its `volume` file
    /// there) and the scratch directory gone?
    whole: Mutex<Vec<bool>>,
}

impl MemRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn complete_at_register(&self) -> Vec<bool> {
        self.whole.lock().expect("whole").clone()
    }

    pub fn len(&self) -> usize {
        self.entries.lock().expect("entries").len()
    }

    pub fn entries(&self) -> Vec<(String, VolumeUuid, PathBuf)> {
        self.entries.lock().expect("entries").clone()
    }

    /// Registers a volume as another import would have.
    pub fn add(&self, name: &str, volume: VolumeUuid, dir: &Path) {
        self.entries
            .lock()
            .expect("entries")
            .push((name.to_owned(), volume, dir.to_path_buf()));
    }
}

impl Registrar for MemRegistry {
    fn name_taken(&self, name: &str) -> Result<bool, Error> {
        Ok(self
            .entries
            .lock()
            .expect("entries")
            .iter()
            .any(|e| e.0 == name))
    }
    fn uuid_registered(&self, volume: &VolumeUuid) -> Result<bool, Error> {
        Ok(self
            .entries
            .lock()
            .expect("entries")
            .iter()
            .any(|e| e.1 == *volume))
    }
    fn register(&self, entry: &Registration<'_>) -> Result<(), Error> {
        let mut scratch = entry.dir.as_os_str().to_owned();
        scratch.push(".importing");
        self.whole
            .lock()
            .expect("whole")
            .push(entry.dir.join("volume").is_file() && !PathBuf::from(scratch).exists());
        let mut all = self.entries.lock().expect("entries");
        if all.iter().any(|e| e.0 == entry.name || e.1 == entry.volume) {
            return Err(Error::AlreadyExists { what: "volume" });
        }
        all.push((entry.name.to_owned(), entry.volume, entry.dir.to_path_buf()));
        Ok(())
    }
}

/// Runs `import` of `w`'s volume with `points`, the recorded `fs` and `reg`.
pub fn run_import(
    w: &World,
    points: &dyn ImportPoints,
    fs: Arc<dyn FsOps>,
    reg: &MemRegistry,
) -> Result<Imported, ImportError> {
    import(
        &w.request(),
        &ImportPorts {
            backend: &w.root,
            points,
            registrar: reg,
            store: store_options(fs),
        },
    )
}

/// The two runs and the two segments the newest FULL names.
pub fn run_ids() -> Vec<ObjId> {
    vec![obj(0, 7), obj(0, 9)]
}

pub fn seg_ids() -> Vec<ObjId> {
    vec![obj(0, 2), obj(0, 4)]
}

pub fn obj(epoch: u64, counter: u64) -> ObjId {
    ObjId::new(epoch, counter).expect("object id")
}

/// Appends a FULL naming `segments` and `runs`, with `chain_floor`.
pub fn full_naming(
    b: &mut Builder<'_>,
    epoch: u64,
    chain_floor: u64,
    segments: &[ObjId],
    runs: &[ObjId],
) -> usize {
    let common = b.header(CommitKind::Full, epoch);
    let seq = common.commit_seq.0;
    push(
        b,
        Commit::Full(Full {
            common,
            cut_seq: WriteSeq(seq),
            size: 1 << 30,
            chain_floor: CommitSeq(chain_floor),
            map_root: lunix_format::commit::MapRoot::empty([9; 32]),
            heat: None,
            map_packs: Vec::new(),
            new_segments: segments.to_vec(),
            index_packs: runs.to_vec(),
        }),
    )
}

/// Genesis, EPOCH, CONFIG (as `seed_standard`), then a FULL naming
/// [`seg_ids`] and [`run_ids`]: the window is `[0 ..= 3]`.
pub fn seed_indexed(w: &World) -> usize {
    let mut b = w.builder();
    b.epoch(1);
    crate::policy::config(&mut b, 1, false, Some(&w.url));
    full_naming(&mut b, 1, 0, &seg_ids(), &run_ids());
    w.put_commits(&b, 0..=3);
    4
}

/// `D/<uuid>`.
pub fn final_dir(w: &World) -> PathBuf {
    PathBuf::from(paths::local_volume_dir(
        w.dir.path().to_str().expect("utf-8"),
        &w.uuid(),
    ))
}

/// `D/<uuid>.importing`.
pub fn scratch_dir(w: &World) -> PathBuf {
    let mut p = final_dir(w).into_os_string();
    p.push(".importing");
    PathBuf::from(p)
}

/// Opens the volume directory `dir` (taking its `LOCK`).
pub fn open_volume(w: &World, dir: &Path) -> LocalVolume {
    LocalVolume::open(
        dir,
        w.crypto.meta().clone(),
        store_options(Arc::new(RealFs)),
    )
    .expect("open the imported volume")
}

/// The commit numbers a volume directory holds, ascending.
pub fn commit_seqs(vol: &LocalVolume) -> Vec<u64> {
    CommitStore::list(vol)
        .expect("list")
        .iter()
        .map(|c| c.seq.0)
        .collect()
}

pub fn pins_file(dir: &Path) -> LocalPinsFile {
    let bytes = std::fs::read(dir.join("state/pins")).expect("state/pins");
    LocalPinsFile::decode(&bytes).expect("decode state/pins")
}

pub fn volume_json(vol: &LocalVolume) -> VolumeJson {
    VolumeDir::volume_json(vol).expect("volume.json")
}

/// A hook that runs `f` at every point; its `Err` is the process death.
pub struct Hook<F>(pub F);

impl<F: Fn(&'static str) -> Result<(), Error> + Send + Sync> ImportPoints for Hook<F> {
    fn hit(&self, name: &'static str) -> Result<(), Error> {
        (self.0)(name)
    }
}

/// The error an injected crash returns.
pub fn died() -> Error {
    Error::Refused {
        why: "injected crash",
    }
}

/// Dies at the first hit of `point`.
pub fn crash_at(point: &'static str) -> impl ImportPoints {
    Hook(move |name| if name == point { Err(died()) } else { Ok(()) })
}

/// Every file under `dir` (relative path) with its length and hash; a symlink
/// is listed by its target text, never followed.
pub fn tree_digest(dir: &Path) -> std::collections::BTreeMap<String, (u64, [u8; 32])> {
    fn walk(root: &Path, at: &Path, out: &mut std::collections::BTreeMap<String, (u64, [u8; 32])>) {
        for e in std::fs::read_dir(at).expect("read dir") {
            let e = e.expect("entry");
            let path = e.path();
            let rel = path
                .strip_prefix(root)
                .expect("under root")
                .display()
                .to_string();
            let ty = e.file_type().expect("file type");
            // The scratch lock file is created by any import, even a refused one.
            if rel.ends_with(".importing.lock") {
                continue;
            }
            if ty.is_dir() {
                out.insert(format!("{rel}/"), (0, [0; 32]));
                walk(root, &path, out);
            } else if ty.is_symlink() {
                let t = std::fs::read_link(&path).expect("link");
                out.insert(
                    rel,
                    (
                        0,
                        *blake3::hash(t.as_os_str().as_encoded_bytes()).as_bytes(),
                    ),
                );
            } else {
                let b = std::fs::read(&path).expect("read");
                out.insert(rel, (b.len() as u64, *blake3::hash(&b).as_bytes()));
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// What the import sent to the bucket, by object.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    pub mutations: usize,
    pub get_volume: usize,
    pub get_keyring: usize,
    pub get_head: usize,
    pub get_commits: usize,
    pub head_commits: usize,
    pub list_commits: usize,
    pub head_index: usize,
    /// Anything else: a GET or HEAD of an index run, any request to
    /// `segments/`, `map/` or `lease`, any other LIST.
    pub other: Vec<String>,
}

pub fn traffic(ops: &[lunix_s3fault::OpRecord]) -> Traffic {
    use lunix_s3fault::OpKind;
    let mut t = Traffic::default();
    for op in ops {
        if op.kind.is_mutation() {
            t.mutations += 1;
            continue;
        }
        let parts: Vec<&str> = op.key.split('/').collect();
        let last = parts.last().copied().unwrap_or("");
        let under = |name: &str| parts.contains(&name);
        match op.kind {
            OpKind::Get if last == "volume" => t.get_volume += 1,
            OpKind::Get if last == "keyring" => t.get_keyring += 1,
            OpKind::Get if last == "head" => t.get_head += 1,
            OpKind::Get if under("commits") => t.get_commits += 1,
            OpKind::Head if under("commits") => t.head_commits += 1,
            OpKind::List if last == "commits" => t.list_commits += 1,
            OpKind::Head if under("index") => t.head_index += 1,
            kind => t.other.push(format!("{kind:?} {}", op.key)),
        }
    }
    t
}
