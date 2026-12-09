//! Shared parts of the slab tests: deterministic keys and payloads, the gates,
//! and `MemDisk`, a file system that loses what was not synced.
//!
//! Each test target compiles this file and uses a part of it.
#![allow(dead_code, reason = "every test target uses a different part")]

pub mod real;
pub mod tier;

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::slab::io::{OpenMode, SlabFile, SlabIo};
use lunix_cache::slab::{Slab, SlabConfig};
use lunix_format::local::{FreeFloor, OnFull, SpaceSettings};
use lunix_format::TimeMs;
use lunix_iface::clock::ManualClock;
use lunix_iface::space::SpaceGate;
use lunix_space::{LunixSpace, SimFs, SpaceConfig};
use lunix_testkit::space::{MemSpace, MemSpaceConfig};

/// `OVH` of an unencrypted volume.
pub const OVH: u32 = 68;
/// Bytes of an entry header, a file header.
pub const EH: u64 = 36;
pub const FH: u64 = 16;

/// The i-th data key: variable `clen`, spread over segments and offsets.
pub fn dkey(i: u32) -> Key {
    Key {
        kind: Kind::Data,
        seg: u64::from(1 + i / 16),
        off: (i % 16) * 4096,
        clen: 100 + (i % 7) * 13,
    }
}

/// The i-th node key (the whole extent length is the `clen`).
pub fn nkey(i: u32) -> Key {
    Key::node(u64::from(1 + i / 16), (i % 16) * 8192, 150 + (i % 5) * 31)
}

/// The payload a key always has in these tests: a pseudo-random stream seeded
/// by the key, so that a served byte string can be checked for exactly this
/// key.
pub fn payload(key: &Key) -> Vec<u8> {
    let len = key.payload_len(OVH).expect("len");
    let mut x = key.seg.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (u64::from(key.off) << 17)
        ^ u64::from(key.clen)
        ^ u64::from(key.kind == Kind::Node);
    x |= 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[3]
        })
        .collect()
}

/// A tiny deterministic generator for the model tests.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

pub fn cfg(file_len: u64) -> SlabConfig {
    SlabConfig::new(OVH).with_file_len(file_len)
}

/// A gate with room for everything.
pub fn roomy() -> Arc<MemSpace> {
    MemSpace::new(
        MemSpaceConfig::new(1 << 40),
        Arc::new(ManualClock::new(TimeMs(0))),
    )
}

pub fn settings(on_full: OnFull, timeout: Option<Duration>) -> SpaceSettings {
    SpaceSettings {
        free_floor: FreeFloor::Bytes(0),
        on_full,
        full_timeout_ms: timeout.map(|t| u64::try_from(t.as_millis()).expect("ms")),
        cache_max: None,
        cache_max_percent: None,
        headroom: 0,
    }
}

/// A real gate over a simulated file system of `limit` bytes, the band on, a
/// manual clock, no background timers; `headroom` bytes are left free by
/// charging the rest to `Segments`.
pub fn lunix_gate(
    limit: u64,
    headroom: u64,
    on_full: OnFull,
    timeout: Option<Duration>,
) -> (Arc<LunixSpace>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    let mut c = SpaceConfig::new(settings(on_full, timeout));
    c.segment_size = 0;
    c.background_timers = false;
    let fs = Arc::new(SimFs::new(limit, 0));
    let g = LunixSpace::new(c, fs.clone(), clock.clone()).expect("gate");
    fs.attach(&g);
    g.charge(lunix_iface::space::SpaceKind::Segments, limit - headroom)
        .expect("charge");
    (g, clock)
}

pub fn open_os(dir: &Path, file_len: u64, gate: Arc<dyn SpaceGate>) -> Slab {
    Slab::open(
        Arc::new(lunix_cache::slab::io::OsIo),
        dir,
        cfg(file_len),
        gate,
    )
    .expect("open")
}

/// Reads `key`.
pub fn get(s: &Slab, key: &Key) -> Option<Vec<u8>> {
    let mut out = vec![0xEE];
    s.get(key, &mut out).then_some(out)
}

/// A hit must be exactly the key's payload.
pub fn served_is_exact(s: &Slab, key: &Key) -> bool {
    get(s, key).is_none_or(|b| b == payload(key))
}

#[derive(Debug, Default)]
struct Inode {
    live: Vec<u8>,
    durable: Vec<u8>,
}

#[derive(Default)]
struct Fs {
    inodes: Vec<Inode>,
    live_dir: BTreeMap<String, usize>,
    durable_dir: BTreeMap<String, usize>,
    fail_writes: bool,
    fail_reads: bool,
    sync_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    syncs: u64,
    /// Mutating calls so far.
    ops: u64,
    /// The call that finds the power gone: it and every later call fail.
    die_at: Option<u64>,
    dead: bool,
}

impl Fs {
    fn crash(&mut self) {
        self.live_dir = self.durable_dir.clone();
        for i in &mut self.inodes {
            i.live = i.durable.clone();
        }
    }

    /// Counts a call; it fails when the power is (or goes) off.
    fn tick(&mut self) -> io::Result<()> {
        if self.dead {
            return Err(io::Error::other("the power is off"));
        }
        self.ops += 1;
        if self.die_at == Some(self.ops) {
            self.crash();
            self.dead = true;
            return Err(io::Error::other("the power went off"));
        }
        Ok(())
    }
}

/// A file system in memory where `sync_data` makes a file's bytes durable and
/// `sync_dir` makes the names durable, and `crash` throws away everything
/// else: the model of a power loss that keeps exactly what was synced.
#[derive(Clone, Default)]
pub struct MemDisk(Arc<Mutex<Fs>>);

impl std::fmt::Debug for MemDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MemDisk")
    }
}

fn fs(m: &Mutex<Fs>) -> MutexGuard<'_, Fs> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .expect("a utf-8 file name")
        .to_owned()
}

impl MemDisk {
    pub fn new() -> Self {
        Self::default()
    }

    /// The power goes: unsynced bytes and unsynced names are gone.
    pub fn crash(&self) {
        fs(&self.0).crash();
    }

    /// The power goes off at the `n`-th mutating call from now on counting
    /// from the start (1-based): that call and all after it fail, and the disk
    /// holds what was synced. `revive` brings it back.
    pub fn die_after(&self, n: u64) {
        fs(&self.0).die_at = Some(n);
    }

    /// Power back on (the next boot).
    pub fn revive(&self) {
        let mut f = fs(&self.0);
        f.dead = false;
        f.die_at = None;
    }

    /// Mutating calls so far (writes, syncs, truncates, creates, renames,
    /// unlinks, directory syncs).
    pub fn ops(&self) -> u64 {
        fs(&self.0).ops
    }

    pub fn is_dead(&self) -> bool {
        fs(&self.0).dead
    }

    /// Writes fail from now on (or work again).
    pub fn fail_writes(&self, on: bool) {
        fs(&self.0).fail_writes = on;
    }

    /// Reads fail from now on (or work again).
    pub fn fail_reads(&self, on: bool) {
        fs(&self.0).fail_reads = on;
    }

    /// Runs `f` after every `sync_data`, with no lock held.
    pub fn on_sync(&self, f: impl Fn() + Send + Sync + 'static) {
        fs(&self.0).sync_hook = Some(Arc::new(f));
    }

    pub fn clear_sync_hook(&self) {
        fs(&self.0).sync_hook = None;
    }

    /// `sync_data` calls so far.
    pub fn syncs(&self) -> u64 {
        fs(&self.0).syncs
    }

    /// The live bytes of a file.
    pub fn read(&self, name: &str) -> Option<Vec<u8>> {
        let f = fs(&self.0);
        f.live_dir.get(name).map(|i| f.inodes[*i].live.clone())
    }

    /// Replaces the live bytes of a file (and its durable copy: a damage done
    /// to the disk itself).
    pub fn damage(&self, name: &str, f: impl FnOnce(&mut Vec<u8>)) {
        let mut g = fs(&self.0);
        let i = *g.live_dir.get(name).expect("file");
        f(&mut g.inodes[i].live);
        g.inodes[i].durable = g.inodes[i].live.clone();
    }

    pub fn names(&self) -> Vec<String> {
        fs(&self.0).live_dir.keys().cloned().collect()
    }
}

struct MemFile {
    disk: MemDisk,
    inode: usize,
}

impl std::fmt::Debug for MemFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MemFile({})", self.inode)
    }
}

impl SlabFile for MemFile {
    fn size(&self) -> io::Result<u64> {
        let f = fs(&self.disk.0);
        Ok(u64::try_from(f.inodes[self.inode].live.len()).expect("len"))
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let f = fs(&self.disk.0);
        if f.fail_reads || f.dead {
            return Err(io::Error::other("injected read failure"));
        }
        let live = &f.inodes[self.inode].live;
        let start = usize::try_from(off).expect("off");
        let end = start
            .checked_add(buf.len())
            .filter(|e| *e <= live.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        buf.copy_from_slice(&live[start..end]);
        Ok(())
    }

    fn write_at(&self, off: u64, data: &[u8]) -> io::Result<()> {
        let mut f = fs(&self.disk.0);
        f.tick()?;
        if f.fail_writes {
            return Err(io::Error::other("injected write failure"));
        }
        let live = &mut f.inodes[self.inode].live;
        let start = usize::try_from(off).expect("off");
        let end = start + data.len();
        if live.len() < end {
            live.resize(end, 0);
        }
        live[start..end].copy_from_slice(data);
        Ok(())
    }

    fn sync_data(&self) -> io::Result<()> {
        let hook = {
            let mut f = fs(&self.disk.0);
            f.tick()?;
            if f.fail_writes {
                return Err(io::Error::other("injected sync failure"));
            }
            let i = &mut f.inodes[self.inode];
            i.durable = i.live.clone();
            f.syncs += 1;
            f.sync_hook.clone()
        };
        if let Some(h) = hook {
            h();
        }
        Ok(())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let mut f = fs(&self.disk.0);
        f.tick()?;
        f.inodes[self.inode]
            .live
            .resize(usize::try_from(len).expect("len"), 0);
        Ok(())
    }
}

impl SlabIo for MemDisk {
    fn create_dir_all(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn list(&self, _dir: &Path) -> io::Result<Vec<String>> {
        Ok(self.names())
    }

    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Arc<dyn SlabFile>> {
        let name = name_of(path);
        let mut f = fs(&self.0);
        if f.dead {
            return Err(io::Error::other("the power is off"));
        }
        let existing = f.live_dir.get(&name).copied();
        let inode = match (mode, existing) {
            (OpenMode::Existing, Some(i)) => i,
            (OpenMode::Existing, None) => return Err(io::ErrorKind::NotFound.into()),
            (OpenMode::CreateNew, Some(_)) => return Err(io::ErrorKind::AlreadyExists.into()),
            (OpenMode::Truncate, Some(i)) => {
                f.tick()?;
                f.inodes[i].live.clear();
                i
            }
            (OpenMode::CreateNew | OpenMode::Truncate, None) => {
                f.tick()?;
                f.inodes.push(Inode::default());
                let i = f.inodes.len() - 1;
                f.live_dir.insert(name, i);
                i
            }
        };
        Ok(Arc::new(MemFile {
            disk: self.clone(),
            inode,
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut f = fs(&self.0);
        f.tick()?;
        let i = f
            .live_dir
            .remove(&name_of(from))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        f.live_dir.insert(name_of(to), i);
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let mut f = fs(&self.0);
        f.tick()?;
        f.live_dir
            .remove(&name_of(path))
            .map(|_| ())
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        let mut f = fs(&self.0);
        f.tick()?;
        f.durable_dir = f.live_dir.clone();
        Ok(())
    }
}

/// Where the power went off in a [`power_loss_at_every_call`] run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// During the `n`-th mutating call (1-based); that call and the rest of the
    /// run failed.
    During(u64),
    /// Right after the run returned: everything it acknowledged must be there.
    After,
}

/// Runs `run` on a fresh disk once to count its mutating calls, then once per
/// call with the power going off in that call, then once more with a power
/// loss right after it returns. After each, the disk is back up (`revive`d,
/// holding only what was synced) and `check` sees it with what `run` reported.
/// Returns the number of calls `run` makes.
pub fn power_loss_at_every_call<T>(
    run: impl Fn(&MemDisk) -> T,
    check: impl Fn(&MemDisk, &T, Cut),
) -> u64 {
    let counting = MemDisk::new();
    let _ = run(&counting);
    let total = counting.ops();
    assert!(total > 0, "the run makes no mutating call");
    for n in 1..=total {
        let disk = MemDisk::new();
        disk.die_after(n);
        let out = run(&disk);
        assert!(disk.is_dead(), "the power did not go off at call {n}");
        disk.revive();
        check(&disk, &out, Cut::During(n));
    }
    let disk = MemDisk::new();
    let out = run(&disk);
    assert!(!disk.is_dead());
    disk.crash();
    check(&disk, &out, Cut::After);
    total
}
