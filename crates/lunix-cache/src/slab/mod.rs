//! The slab: the local cache of remote bytes (M10).
//!
//! Append-only files of checksummed entries (`cache/slab-<n>`), keyed by the
//! hint of the extent. Everything in it is a hint: it can be deleted and
//! rebuilt, and no entry is trusted without its crc, its key and the engine's
//! own tag and R1 checks. Nothing the cut, the journal or GC needs exists only
//! here (insertion is a clean-data operation).
//!
//! # Durability order
//!
//! * Append: the entry is written (no `fdatasync` per entry: a lost tail is a
//!   cold miss) and then put in the RAM index, in that order, so an index
//!   entry never names bytes that were not written.
//! * Checkpoint (`cache/slab.idx`): the index and each file's length are
//!   snapshotted under the lock, then (outside it) every file touched since
//!   the last checkpoint is `fdatasync`ed, then `slab.idx.tmp` is written,
//!   `fdatasync`ed, renamed over `slab.idx`, and the directory is `fsync`ed.
//!   The data comes first so that a checkpoint never names bytes that a crash
//!   can take away; a crash at any point leaves the old checkpoint or the new
//!   one, and either only costs misses.
//! * Open: a good checkpoint is trusted for the entries below each file's
//!   `valid_len` (a shorter file drops the entries beyond it); the header-only
//!   scan covers the bytes after it. A bad or missing checkpoint means a
//!   header-only scan of every file. A scan that stops short of the end of a
//!   file truncates it to the stop offset before anything is appended.
//!
//! # Locks
//!
//! `append` then `state`; `cp` then `state`; the space gate is never called
//! with a slab lock held (the ladder's `EvictCache` step takes the slab locks
//! from the gate's thread). No lock is held across a file write except
//! `append`, which only other writers wait for. Every method blocks on file
//! I/O: call them from a blocking thread, never from a runtime worker.

pub mod entry;
pub mod file;
pub mod index;
pub mod io;
pub mod scan;

use std::collections::{btree_map, BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use lunix_iface::crashpoint;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::{Error, Result};

use entry::{EntryHeader, Key, ENTRY_HEADER_LEN};
use file::{
    file_name, is_file_header, parse_file_name, AppendError, Appender, DEFAULT_FILE_LEN,
    FILE_HEADER_LEN,
};
use index::{Index, Loc};
use io::{OpenMode, SlabFile, SlabIo};

/// The directory of the cache files, under the volume directory.
pub const CACHE_DIR: &str = "cache";
/// The checkpoint.
pub const INDEX_FILE: &str = "slab.idx";
const INDEX_TMP: &str = "slab.idx.tmp";
/// A checkpoint file larger than this is not read (1 M entries are 30 MB).
const INDEX_MAX_BYTES: u64 = 4 << 30;

/// How a slab is laid out.
#[derive(Clone, Copy, Debug)]
pub struct SlabConfig {
    file_len: u64,
    ovh: u32,
}

impl SlabConfig {
    /// 64 MiB files; `ovh` is `CryptoMode::extent_ovh()` of the volume.
    pub fn new(ovh: u32) -> Self {
        Self {
            file_len: DEFAULT_FILE_LEN,
            ovh,
        }
    }

    /// Another file length (tests use 1 MiB files).
    #[must_use]
    pub fn with_file_len(mut self, file_len: u64) -> Self {
        self.file_len = file_len;
        self
    }
}

/// What one [`Slab::maintain_step`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Maintained {
    /// Nothing is below the threshold.
    Idle,
    /// A file no entry names was deleted and its bytes released.
    Deleted {
        /// The file.
        file: u32,
    },
    /// A sparse file was copied to a new one and deleted.
    Rewritten {
        /// The old file.
        file: u32,
        /// The copy.
        new_file: u32,
        /// Entries copied.
        kept: u64,
        /// Entries that failed their checks while being copied and were
        /// dropped.
        dropped: u64,
    },
}

/// Who asked for the bytes of an insert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A guest read (or anything but a prefetch).
    Demand,
    /// Readahead (M11): the entry is tagged in memory for M12.
    Prefetch,
}

/// What [`Slab::insert`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum InsertOutcome {
    /// The entry was appended and indexed.
    Stored,
    /// The key is already indexed; nothing was written.
    AlreadyThere,
    /// The entry cannot be stored: wrong payload length for its key, larger
    /// than a file, or the slab is shut down.
    Rejected,
    /// The space gate did not grant the bytes (`try_charge` was false); the
    /// read goes on without a cached copy.
    NoSpace,
    /// The host failed to write it; counted, never an error to the caller.
    Failed,
}

macro_rules! counters {
    ($($(#[$m:meta])* $name:ident),* $(,)?) => {
        #[derive(Debug, Default)]
        struct Counters { $($name: AtomicU64),* }

        /// The slab's figures at one moment.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct SlabStats {
            /// Entries in the index.
            pub entries: u64,
            /// Bytes of the indexed entries (headers included).
            pub live_bytes: u64,
            /// Bytes of the slab files (what the space gate is charged).
            pub file_bytes: u64,
            /// Slab files.
            pub files: u64,
            $($(#[$m])* pub $name: u64),*
        }

        impl Counters {
            fn fill(&self, s: &mut SlabStats) {
                $(s.$name = self.$name.load(Ordering::Relaxed);)*
            }
        }
    };
}

counters! {
    /// Entries appended.
    inserts,
    /// Inserts refused: wrong length, too large, or shut down.
    inserts_rejected,
    /// Appends the host failed.
    insert_failures,
    /// Checkpoints written.
    checkpoints,
    /// Checkpoints that failed (the old one stays).
    checkpoint_failures,
    /// Checkpoints found unreadable at open.
    bad_checkpoints,
    /// Slab files removed at open because their header was wrong.
    bad_files,
    /// Files truncated at open because the scan stopped short of their end.
    truncations,
    /// Checkpoint records dropped at open (file missing or short, or out of
    /// bounds).
    dropped_records,
    /// Tombstones the open skipped.
    tombstones_seen,
    /// Slab files removed at open because no entry named them.
    files_removed_at_open,
    /// Header reads: recovery scans and the tombstone writes.
    header_reads,
    /// Preads of a whole entry for a lookup (the payload reads).
    payload_reads,
    /// Lookups that served an entry.
    hits,
    /// Lookups the index could not answer.
    misses,
    /// Entries that failed their checks on a read and were dropped.
    bad_entries,
    /// Lookups that failed on the host's read error (a miss; the entry stays).
    read_errors,
    /// Entries removed by `remove`, `remove_segment` or a bad read.
    removed,
    /// Tombstones written.
    tombstones_written,
    /// Tombstones that could not be written (the removal holds until restart).
    tombstone_failures,
    /// Inserts the space gate refused.
    insert_skipped_space,
    /// Files rewritten.
    rewrites,
    /// Entries copied by rewrites.
    rewrite_kept,
    /// Entries a rewrite found bad and did not copy.
    rewrite_dropped,
    /// Files deleted because no entry named them.
    files_deleted,
}

/// A file is rewritten when less than a quarter of its bytes are live.
const SPARSE_DIVISOR: u64 = 4;
/// Bytes the rewrite buffers before it writes.
const COPY_BATCH: usize = 1 << 20;

#[derive(Debug)]
struct FileInfo {
    handle: Arc<dyn SlabFile>,
    /// End of the last registered entry; what a checkpoint calls `valid_len`.
    len: u64,
    /// Bytes of the indexed entries of this file.
    live: u64,
}

#[derive(Debug, Default)]
struct State {
    files: BTreeMap<u32, FileInfo>,
    index: Index,
    /// Files written since the last checkpoint took them.
    dirty: BTreeSet<u32>,
    /// Keys whose entry a prefetch inserted (M11, for M12's admission to the
    /// small queue). Memory only: the file formats and the checkpoint do not
    /// carry it, so a restart forgets it and every entry reads as a demand
    /// entry (the safe side for the policy). Always a subset of `index`.
    prefetched: BTreeSet<Key>,
}

/// The slab. See the module documentation for the durability order and the
/// locks.
pub struct Slab {
    io: Arc<dyn SlabIo>,
    dir: PathBuf,
    cfg: SlabConfig,
    space: Arc<dyn SpaceGate>,
    append: Mutex<Appender>,
    state: Mutex<State>,
    cp: Mutex<()>,
    maint: Mutex<()>,
    closed: AtomicBool,
    counters: Counters,
}

impl std::fmt::Debug for Slab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slab")
            .field("dir", &self.dir)
            .field("config", &self.cfg)
            .finish_non_exhaustive()
    }
}

impl Drop for Slab {
    /// Gives the files' bytes back to the gate: the charge has no other owner,
    /// so a slab that goes away without a `reset` (a tier that failed to build
    /// part-way, one that was dropped, a second tier on the same gate) would
    /// leave it charged for good (review 30 S5).
    fn drop(&mut self) {
        let st = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let held = st
            .files
            .values()
            .fold(0u64, |sum, f| sum.saturating_add(f.len));
        if held > 0 {
            self.space.release(SpaceKind::Cache, held);
        }
    }
}

/// A slab lock. State edits are short and leave the maps consistent at every
/// point they can panic, so a poisoned lock is taken over, not propagated.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// Length of the entry a key implies, header included.
pub(crate) fn entry_len(key: &Key, ovh: u32) -> Option<u64> {
    key.payload_len(ovh)
        .map(|p| ENTRY_HEADER_LEN as u64 + u64::from(p))
}

/// Checks the bytes read for `key`: header crc and fields, not dead, the
/// key's own, `len` as the key implies, payload crc.
fn check_entry(key: &Key, ovh: u32, buf: &[u8]) -> std::result::Result<(), entry::EntryError> {
    let hb = buf
        .first_chunk::<ENTRY_HEADER_LEN>()
        .ok_or(entry::EntryError::Length)?;
    let h = EntryHeader::decode(hb)?;
    if h.is_dead() {
        return Err(entry::EntryError::Dead);
    }
    if h.key() != *key {
        return Err(entry::EntryError::WrongKey);
    }
    h.check_len(ovh)?;
    h.check_payload(buf.get(ENTRY_HEADER_LEN..).unwrap_or(&[]))
}

/// What a maintenance step will do.
#[derive(Clone, Copy, Debug)]
enum Plan {
    Idle,
    Delete(u32),
    Rewrite(u32),
}

/// A finished copy: the new file and where each entry went.
struct Copied {
    number: u32,
    handle: Arc<dyn SlabFile>,
    len: u64,
    /// `(key, old offset, new offset)`.
    moved: Vec<(Key, u64, u64)>,
    /// `(key, old offset)` of entries that failed their checks.
    bad: Vec<(Key, u64)>,
}

/// What open learned about one file.
struct Opened {
    handle: Arc<dyn SlabFile>,
    size: u64,
}

impl Slab {
    /// Opens (and recovers) the slab of the volume directory `volume_dir`; the
    /// slab owns `cache/slab-*` and `cache/slab.idx` there.
    ///
    /// The bytes of the files that are left are charged to `Cache` with
    /// `charge` (startup accounting: no limit check).
    ///
    /// # Errors
    /// `Invalid` for a file length too small for one entry; the host error
    /// when the directory cannot be listed, a file cannot be opened, read or
    /// truncated; the gate's error from the charge.
    pub fn open(
        io: Arc<dyn SlabIo>,
        volume_dir: &Path,
        cfg: SlabConfig,
        space: Arc<dyn SpaceGate>,
    ) -> Result<Self> {
        if cfg.file_len <= FILE_HEADER_LEN + ENTRY_HEADER_LEN as u64 {
            return Err(Error::Invalid {
                why: "slab file length leaves no room for an entry",
            });
        }
        let dir = volume_dir.join(CACHE_DIR);
        io.create_dir_all(&dir)?;
        let names = io.list(&dir)?;
        let counters = Counters::default();
        if names.iter().any(|n| n == INDEX_TMP) {
            // A checkpoint that never got renamed (F11).
            if let Err(e) = io.remove(&dir.join(INDEX_TMP)) {
                tracing::warn!(error = %e, "slab: cannot remove a stale checkpoint temp file");
            }
        }
        let mut numbers: Vec<u32> = names.iter().filter_map(|n| parse_file_name(n)).collect();
        numbers.sort_unstable();
        let mut max_seen = 0u32;
        let mut opened: BTreeMap<u32, Opened> = BTreeMap::new();
        for n in numbers {
            max_seen = max_seen.max(n);
            let path = dir.join(file_name(n));
            let handle = io.open(&path, OpenMode::Existing)?;
            let size = handle.size()?;
            let mut head = [0u8; FILE_HEADER_LEN as usize];
            let good = size >= FILE_HEADER_LEN
                && handle.read_at(0, &mut head).is_ok()
                && is_file_header(&head, n);
            if !good {
                tracing::warn!(file = n, size, "slab: removing a file with a bad header");
                bump(&counters.bad_files);
                if let Err(e) = io.remove(&path) {
                    tracing::warn!(file = n, error = %e, "slab: cannot remove a bad file");
                }
                continue;
            }
            opened.insert(n, Opened { handle, size });
        }
        let checkpoint = read_checkpoint(io.as_ref(), &dir, &counters, !opened.is_empty());
        if let Some(cp) = &checkpoint {
            if let Some(last) = cp.files.last() {
                max_seen = max_seen.max(last.0);
            }
        }
        let mut needs_checkpoint = checkpoint.is_none() && !opened.is_empty();

        // Per file: the bound below which checkpoint records are trusted, the
        // entries the scan found after it, and the length the file keeps.
        let mut bound: BTreeMap<u32, u64> = BTreeMap::new();
        let mut tails: Vec<(u32, Vec<(Key, u64)>)> = Vec::new();
        let mut strangers: Vec<(u32, Vec<(Key, u64)>)> = Vec::new();
        let mut lens: BTreeMap<u32, u64> = BTreeMap::new();
        // Files shorter than the checkpoint says: nothing is scanned, so the
        // last whole entry is the end of the last record that still fits.
        let mut short: Vec<u32> = Vec::new();
        for (n, o) in &opened {
            let listed = checkpoint.as_ref().and_then(|cp| {
                cp.files
                    .binary_search_by_key(n, |f| f.0)
                    .ok()
                    .map(|i| cp.files[i].1)
            });
            let (start, trusted) = match listed {
                Some(valid) if valid <= o.size => (valid, valid),
                // The file lost bytes the checkpoint counted on.
                Some(_) => (o.size, o.size),
                None => (FILE_HEADER_LEN, 0),
            };
            if listed.is_some_and(|valid| valid > o.size) {
                needs_checkpoint = true;
                short.push(*n);
            }
            let found = scan::scan(o.handle.as_ref(), start, o.size, cfg.ovh)?;
            counters
                .header_reads
                .fetch_add(found.header_reads, Ordering::Relaxed);
            counters
                .tombstones_seen
                .fetch_add(found.dead, Ordering::Relaxed);
            let mut keep = o.size;
            if found.stop < o.size {
                tracing::warn!(
                    file = n,
                    stop = found.stop,
                    size = o.size,
                    "slab: scan stopped short of the end; truncating before any append"
                );
                o.handle.set_len(found.stop)?;
                bump(&counters.truncations);
                keep = found.stop;
                needs_checkpoint = true;
            }
            if !found.live.is_empty() {
                needs_checkpoint = true;
            }
            bound.insert(*n, trusted);
            lens.insert(*n, keep);
            if listed.is_some() {
                tails.push((*n, found.live));
            } else {
                strangers.push((*n, found.live));
            }
        }

        let mut index = Index::new();
        if let Some(cp) = checkpoint {
            let total = cp.records.len();
            for (key, loc) in cp.records {
                let fits = bound.get(&loc.file).is_some_and(|b| {
                    entry_len(&key, cfg.ovh)
                        .and_then(|len| loc.off.checked_add(len))
                        .is_some_and(|end| loc.off >= FILE_HEADER_LEN && end <= *b)
                });
                if fits {
                    index.insert(key, loc);
                }
            }
            let dropped = total.saturating_sub(index.len());
            if dropped > 0 {
                counters.dropped_records.fetch_add(
                    u64::try_from(dropped).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
                needs_checkpoint = true;
            }
        }
        for n in short {
            let Some(o) = opened.get(&n) else { continue };
            let end = index
                .iter()
                .filter(|(_, loc)| loc.file == n)
                .filter_map(|(k, loc)| entry_len(k, cfg.ovh).and_then(|l| loc.off.checked_add(l)))
                .max()
                .unwrap_or(FILE_HEADER_LEN);
            if end < o.size {
                tracing::warn!(
                    file = n,
                    end,
                    size = o.size,
                    "slab: truncating a file that lost bytes"
                );
                o.handle.set_len(end)?;
                bump(&counters.truncations);
            }
            lens.insert(n, end.min(o.size));
        }
        // Entries after a checkpoint are newer than it: they win.
        for (file, found) in tails {
            for (key, off) in found {
                index.insert(key, Loc { file, off });
            }
        }
        // A file no checkpoint knows (a rewrite's copy or its source after a
        // crash, or every file when there is no checkpoint): what the index
        // has already is kept.
        for (file, found) in strangers {
            for (key, off) in found {
                index.entry(key).or_insert(Loc { file, off });
            }
        }

        let mut live: BTreeMap<u32, u64> = BTreeMap::new();
        for (key, loc) in &index {
            if let Some(len) = entry_len(key, cfg.ovh) {
                *live.entry(loc.file).or_insert(0) += len;
            }
        }
        // A file no entry names is dropped, unless it is the newest: the
        // newest number must stay so that numbers are never reused (N5).
        let newest = opened.keys().next_back().copied();
        let mut files: BTreeMap<u32, FileInfo> = BTreeMap::new();
        for (n, o) in opened {
            let live_bytes = live.get(&n).copied().unwrap_or(0);
            if live_bytes == 0 && Some(n) != newest {
                tracing::info!(file = n, "slab: removing a file no entry names");
                match io.remove(&dir.join(file_name(n))) {
                    Ok(()) => {
                        bump(&counters.files_removed_at_open);
                        needs_checkpoint = true;
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(file = n, error = %e, "slab: cannot remove an unused file");
                    }
                }
            }
            let len = lens.get(&n).copied().unwrap_or(o.size);
            files.insert(
                n,
                FileInfo {
                    handle: o.handle,
                    len,
                    live: live_bytes,
                },
            );
        }
        let active = files
            .iter()
            .next_back()
            .filter(|(_, f)| f.len < cfg.file_len)
            .map(|(n, f)| (*n, Arc::clone(&f.handle), f.len));
        let next = max_seen.checked_add(1).ok_or(Error::Invalid {
            why: "slab file numbers are exhausted",
        })?;
        let charged = files
            .values()
            .fold(0u64, |sum, f| sum.saturating_add(f.len));
        space.charge(SpaceKind::Cache, charged)?;
        let dirty: BTreeSet<u32> = if needs_checkpoint {
            files.keys().copied().collect()
        } else {
            BTreeSet::new()
        };
        let slab = Self {
            space,
            append: Mutex::new(Appender::new(
                Arc::clone(&io),
                dir.clone(),
                cfg.file_len,
                next,
                active,
            )),
            io,
            dir,
            cfg,
            state: Mutex::new(State {
                files,
                index,
                dirty,
                prefetched: BTreeSet::new(),
            }),
            cp: Mutex::new(()),
            maint: Mutex::new(()),
            closed: AtomicBool::new(false),
            counters,
        };
        if needs_checkpoint {
            // The next start would otherwise repeat the scan; failing is only
            // slow.
            if let Err(e) = slab.checkpoint() {
                tracing::warn!(error = %e, "slab: no checkpoint after recovery");
                // The old checkpoint stays on disk, and it may name bytes the
                // recovery just cut off. Later appends would then put entries
                // where it says an entry ends, and the next open would start
                // its tail scan inside one (review 30 N6). With no checkpoint
                // the next open scans every file from its start.
                slab.drop_stale_checkpoint();
            }
        }
        Ok(slab)
    }

    /// Appends `payload` (the sealed extent exactly as the bucket returned it)
    /// under `key` and indexes it. Best effort: a refusal of the space gate or
    /// a host failure is counted and reported in the outcome, never as an
    /// error, because a cache that cannot store loses only speed.
    pub fn insert(&self, key: Key, payload: &[u8]) -> InsertOutcome {
        self.insert_as(key, payload, Origin::Demand)
    }

    /// [`insert`](Self::insert) saying who asked for the bytes. An entry a
    /// prefetch inserted is remembered in memory (see
    /// [`is_prefetched`](Self::is_prefetched)); nothing on disk differs.
    pub fn insert_as(&self, key: Key, payload: &[u8], origin: Origin) -> InsertOutcome {
        if self.closed.load(Ordering::Acquire)
            || key
                .payload_len(self.cfg.ovh)
                .and_then(|n| usize::try_from(n).ok())
                != Some(payload.len())
        {
            bump(&self.counters.inserts_rejected);
            return InsertOutcome::Rejected;
        }
        if lock(&self.state).index.contains_key(&key) {
            return InsertOutcome::AlreadyThere;
        }
        // The gate first, with no slab lock held. A file header is asked for
        // when this entry looks like it starts a file; the figure is settled
        // after the append (the other way round is a racing insert's roll).
        let entry = u64::try_from(ENTRY_HEADER_LEN)
            .unwrap_or(u64::MAX)
            .saturating_add(u64::try_from(payload.len()).unwrap_or(u64::MAX));
        let new_file = lock(&self.append).needs_new_file(entry);
        let want = if new_file {
            entry.saturating_add(FILE_HEADER_LEN)
        } else {
            entry
        };
        match self.space.try_charge(SpaceKind::Cache, want) {
            Ok(true) => {}
            Ok(false) => {
                bump(&self.counters.insert_skipped_space);
                return InsertOutcome::NoSpace;
            }
            // The volume went read-only (`fatal_io`): the cache stops filling,
            // as it does at the soft mark, instead of a warning and a failure
            // per miss (review 30 N9).
            Err(Error::ReadOnly) => {
                bump(&self.counters.insert_skipped_space);
                return InsertOutcome::NoSpace;
            }
            Err(e) => {
                tracing::warn!(error = %e, "slab: the space gate refused a charge");
                bump(&self.counters.insert_failures);
                return InsertOutcome::Failed;
            }
        }
        let (outcome, kept) = self.append_entry(key, payload, origin);
        if kept < want {
            self.space.release(SpaceKind::Cache, want - kept);
        } else if kept > want {
            // A file was rolled that this insert did not expect: its header.
            if let Err(e) = self.space.charge(SpaceKind::Cache, kept - want) {
                tracing::warn!(error = %e, "slab: cannot charge a file header");
            }
        }
        outcome
    }

    /// Appends and indexes under the locks. Returns the outcome and the bytes
    /// of the charge that the files now hold.
    fn append_entry(&self, key: Key, payload: &[u8], origin: Origin) -> (InsertOutcome, u64) {
        let mut app = lock(&self.append);
        let placed = match app.append(key, payload) {
            Ok(p) => p,
            Err(AppendError::Io(e)) => {
                tracing::warn!(error = %e, "slab: append failed");
                bump(&self.counters.insert_failures);
                return (InsertOutcome::Failed, 0);
            }
            Err(AppendError::TooLarge | AppendError::Entry(_)) => {
                bump(&self.counters.inserts_rejected);
                return (InsertOutcome::Rejected, 0);
            }
        };
        let len = placed.end.saturating_sub(placed.off);
        {
            let mut st = lock(&self.state);
            let info = st.files.entry(placed.file).or_insert_with(|| FileInfo {
                handle: Arc::clone(&placed.handle),
                len: 0,
                live: 0,
            });
            info.len = placed.end;
            // A racing insert of the same key keeps the first entry; this one
            // is dead bytes until a rewrite.
            if let btree_map::Entry::Vacant(slot) = st.index.entry(key) {
                slot.insert(Loc {
                    file: placed.file,
                    off: placed.off,
                });
                if let Some(info) = st.files.get_mut(&placed.file) {
                    info.live = info.live.saturating_add(len);
                }
                if origin == Origin::Prefetch {
                    st.prefetched.insert(key);
                }
            }
            st.dirty.insert(placed.file);
        }
        drop(app);
        bump(&self.counters.inserts);
        if placed.created {
            // A roll checkpoints (design note 4): the files before this one
            // are final now.
            if let Err(e) = self.checkpoint() {
                tracing::warn!(error = %e, "slab: checkpoint after a roll failed");
            }
        }
        let held = if placed.created {
            len.saturating_add(FILE_HEADER_LEN)
        } else {
            len
        };
        (InsertOutcome::Stored, held)
    }

    /// Looks `key` up. On a hit, `out` is replaced by the payload (the sealed
    /// extent) and the result is true. A miss leaves `out` alone. Never an
    /// error: an entry that fails a check (crc, key, length) is removed and
    /// counted, and a host read error is a counted miss.
    ///
    /// The entry is read once and checked in full (N6: `len` must follow from
    /// the key before the pread). The caller still verifies tag and R1: the
    /// slab is untrusted disk.
    #[must_use]
    pub fn get(&self, key: &Key, out: &mut Vec<u8>) -> bool {
        let Some(plen) = key
            .payload_len(self.cfg.ovh)
            .and_then(|n| usize::try_from(n).ok())
        else {
            bump(&self.counters.misses);
            return false;
        };
        let found = {
            let st = lock(&self.state);
            st.index.get(key).and_then(|loc| {
                st.files
                    .get(&loc.file)
                    .map(|f| (Arc::clone(&f.handle), *loc))
            })
        };
        let Some((handle, loc)) = found else {
            bump(&self.counters.misses);
            return false;
        };
        let mut buf = vec![0u8; ENTRY_HEADER_LEN.saturating_add(plen)];
        bump(&self.counters.payload_reads);
        if let Err(e) = handle.read_at(loc.off, &mut buf) {
            tracing::warn!(file = loc.file, error = %e, "slab: read failed; serving a miss");
            bump(&self.counters.read_errors);
            bump(&self.counters.misses);
            return false;
        }
        match check_entry(key, self.cfg.ovh, &buf) {
            Ok(()) => {
                buf.drain(..ENTRY_HEADER_LEN);
                *out = buf;
                bump(&self.counters.hits);
                true
            }
            Err(why) => {
                tracing::warn!(file = loc.file, reason = %why, "slab: dropping an entry that failed its checks");
                bump(&self.counters.bad_entries);
                bump(&self.counters.misses);
                if self.unindex(key, loc) {
                    // The header is already in hand: a tombstone needs no
                    // extra read, and only for the key's own entry (another
                    // key's entry at a stale offset is not ours to kill).
                    let own = buf
                        .first_chunk::<ENTRY_HEADER_LEN>()
                        .and_then(|hb| EntryHeader::decode(hb).ok())
                        .filter(|h| h.key() == *key && !h.is_dead());
                    if let Some(h) = own {
                        self.write_tombstone(&handle, loc, h);
                    }
                }
                false
            }
        }
    }

    /// Removes `key` (the engine refused its bytes, or its segment is gone).
    /// Returns true when it was indexed. The removal survives a restart on a
    /// best-effort basis: a tombstone is written over the entry's kind
    /// (S5); the space stays charged until a rewrite gives the file back.
    pub fn remove(&self, key: &Key) -> bool {
        let found = {
            let mut st = lock(&self.state);
            self.take(&mut st, key)
        };
        let Some((handle, loc)) = found else {
            return false;
        };
        bump(&self.counters.removed);
        self.tombstone_by_key(&handle, loc, key);
        true
    }

    /// Removes every entry of segment or pack `seg`. Returns how many.
    pub fn remove_segment(&self, seg: u64) -> u64 {
        let taken: Vec<(Key, Arc<dyn SlabFile>, Loc)> = {
            let mut st = lock(&self.state);
            let mut keys = Vec::new();
            for kind in [entry::Kind::Data, entry::Kind::Node] {
                let lo = Key {
                    kind,
                    seg,
                    off: 0,
                    clen: 0,
                };
                let hi = Key {
                    kind,
                    seg,
                    off: u32::MAX,
                    clen: u32::MAX,
                };
                keys.extend(st.index.range(lo..=hi).map(|(k, _)| *k));
            }
            keys.into_iter()
                .filter_map(|k| self.take(&mut st, &k).map(|(h, l)| (k, h, l)))
                .collect()
        };
        for (key, handle, loc) in &taken {
            bump(&self.counters.removed);
            self.tombstone_by_key(handle, *loc, key);
        }
        u64::try_from(taken.len()).unwrap_or(u64::MAX)
    }

    /// Drops `key` from the index under the lock and settles its file's live
    /// bytes.
    fn take(&self, st: &mut State, key: &Key) -> Option<(Arc<dyn SlabFile>, Loc)> {
        let loc = st.index.remove(key)?;
        st.prefetched.remove(key);
        let len = entry_len(key, self.cfg.ovh).unwrap_or(0);
        let file = st.files.get_mut(&loc.file)?;
        file.live = file.live.saturating_sub(len);
        Some((Arc::clone(&file.handle), loc))
    }

    /// Removes `key` from the index if it still names `loc` (a concurrent
    /// insert or rewrite may have moved it).
    fn unindex(&self, key: &Key, loc: Loc) -> bool {
        let mut st = lock(&self.state);
        if st.index.get(key) != Some(&loc) {
            return false;
        }
        let removed = self.take(&mut st, key).is_some();
        if removed {
            bump(&self.counters.removed);
        }
        removed
    }

    /// Writes the tombstone of the entry at `loc`: reads its header (the
    /// payload crc in it is needed to seal the new one) and writes it back
    /// dead. Skipped when the bytes there are not this key's entry.
    fn tombstone_by_key(&self, handle: &Arc<dyn SlabFile>, loc: Loc, key: &Key) {
        let mut b = [0u8; ENTRY_HEADER_LEN];
        bump(&self.counters.header_reads);
        if let Err(e) = handle.read_at(loc.off, &mut b) {
            tracing::warn!(file = loc.file, error = %e, "slab: cannot read a header to tombstone it");
            bump(&self.counters.tombstone_failures);
            return;
        }
        // Not this entry's header (a stale pointer, damage): nothing to kill,
        // and another key's entry must not be.
        let own = EntryHeader::decode(&b)
            .ok()
            .filter(|h| h.key() == *key && !h.is_dead());
        if let Some(h) = own {
            self.write_tombstone(handle, loc, h);
        }
    }

    fn write_tombstone(&self, handle: &Arc<dyn SlabFile>, loc: Loc, h: EntryHeader) {
        match handle.write_at(loc.off, &h.into_dead().encode()) {
            Ok(()) => {
                bump(&self.counters.tombstones_written);
                // The next checkpoint syncs the file, so the tombstone is
                // durable with it.
                lock(&self.state).dirty.insert(loc.file);
            }
            Err(e) => {
                tracing::warn!(file = loc.file, error = %e, "slab: cannot write a tombstone");
                bump(&self.counters.tombstone_failures);
            }
        }
    }

    /// True when the index names `key` (no file is read).
    pub fn contains(&self, key: &Key) -> bool {
        lock(&self.state).index.contains_key(key)
    }

    /// Whether the entry of `key` was inserted by a prefetch (M12 admits such
    /// entries to the small queue only). False for a key that is not indexed,
    /// and for every entry after a restart: the tag lives in memory only.
    pub fn is_prefetched(&self, key: &Key) -> bool {
        lock(&self.state).prefetched.contains(key)
    }

    /// How many indexed entries carry the prefetch tag.
    pub fn prefetched_len(&self) -> usize {
        lock(&self.state).prefetched.len()
    }

    /// The slab file numbers, ascending.
    pub fn file_numbers(&self) -> Vec<u32> {
        lock(&self.state).files.keys().copied().collect()
    }

    /// The path of slab file `n` (tests damage files through it).
    pub fn file_path(&self, n: u32) -> PathBuf {
        self.dir.join(file_name(n))
    }

    /// Every indexed entry with the bytes it takes in its file (header
    /// included), oldest first: by file number, then by offset. File numbers
    /// are never reused and appends go to the newest file, so this is the order
    /// of insertion; a rewrite gives the entries it keeps the age of the copy.
    /// Eviction rebuilds its policy from it at start (M12).
    pub fn entries_by_age(&self) -> Vec<(Key, u64)> {
        let ovh = self.cfg.ovh;
        let mut rows: Vec<(u32, u64, Key, u64)> = {
            let st = lock(&self.state);
            // The index holds only keys whose length was valid when they were
            // inserted, so `entry_len` always answers.
            st.index
                .iter()
                .filter_map(|(k, loc)| entry_len(k, ovh).map(|len| (loc.file, loc.off, *k, len)))
                .collect()
        };
        rows.sort_unstable_by_key(|(file, off, _, _)| (*file, *off));
        rows.into_iter().map(|(_, _, k, len)| (k, len)).collect()
    }

    /// The figures.
    pub fn stats(&self) -> SlabStats {
        let mut s = SlabStats::default();
        {
            let st = lock(&self.state);
            s.entries = u64::try_from(st.index.len()).unwrap_or(u64::MAX);
            s.files = u64::try_from(st.files.len()).unwrap_or(u64::MAX);
            for f in st.files.values() {
                s.live_bytes = s.live_bytes.saturating_add(f.live);
                s.file_bytes = s.file_bytes.saturating_add(f.len);
            }
        }
        self.counters.fill(&mut s);
        s
    }

    /// Reclaims the space of at most one file: deletes a file no entry names,
    /// or copies the live entries of the sparsest file below 25 % live (the
    /// newest file, which takes appends, is never touched) to a new file,
    /// checkpoints, deletes the old file and releases its bytes. The copy is
    /// charged with `charge` first and the old file is released after; it never
    /// calls `reserve`. It runs on the ladder's thread (M12): the state lock is
    /// held for index edits only, the copy and the checkpoint run outside it.
    /// A crash anywhere leaves both files or one, and open sorts it out: the
    /// checkpoint names the entries' files, and a file it does not know is
    /// scanned for entries the index lacks.
    ///
    /// # Errors
    /// The host error or the gate's; the slab stays consistent (the old file
    /// stays and is retried).
    pub fn maintain_step(&self) -> Result<Maintained> {
        let _one = lock(&self.maint);
        let plan = {
            let app = lock(&self.append);
            let active = app.active_file();
            let st = lock(&self.state);
            self.plan(&st, active)
        };
        self.run_plan(plan)
    }

    /// Reclaims the space of at most one file even when it is above the 25 %
    /// line, for eviction (M12): the eviction step removes entries by policy
    /// order, and a file that still holds a quarter or more live entries is
    /// never rewritten by [`maintain_step`](Self::maintain_step), so the bytes
    /// of the entries removed from it do not come back.
    ///
    /// Call it when the removed bytes reached `need` and the bytes released
    /// stayed below it, not before: the plain step already deletes every file
    /// with no live entry. `need` is the bytes still wanted; `max_copy` bounds the
    /// live bytes of the file to copy (a file above it is skipped, Opus S3). The
    /// step deletes a file no entry names (as `maintain_step` does), else it copies the file
    /// with the lowest share of live bytes (the most freed per byte copied),
    /// and a file is a candidate only when its dead part is at least the
    /// smallest entry (the entry header and the extent overhead): a file that
    /// frees less is not copied at all. Nothing is copied for `need == 0`. The
    /// caller repeats while it needs more, so the copying stops when `need` is
    /// reached. Everything else is as for `maintain_step`: the newest file that
    /// takes appends is never touched, and a crash leaves both files or one.
    ///
    /// # Errors
    /// The host error or the gate's; the slab stays consistent.
    pub fn maintain_step_forced(&self, need: u64, max_copy: u64) -> Result<Maintained> {
        if need == 0 {
            return Ok(Maintained::Idle);
        }
        let _one = lock(&self.maint);
        let plan = {
            let app = lock(&self.append);
            let active = app.active_file();
            let st = lock(&self.state);
            self.plan_forced(&st, active, max_copy)
        };
        self.run_plan(plan)
    }

    /// The forced plan: a file no entry names goes first (it costs nothing),
    /// then the file with the lowest live share among those whose dead part
    /// is at least one entry and whose live part is at most `max_copy`.
    fn plan_forced(&self, st: &State, active: Option<u32>, max_copy: u64) -> Plan {
        let first = self.plan(st, active);
        if matches!(first, Plan::Delete(_)) {
            return first;
        }
        let smallest = u64::try_from(ENTRY_HEADER_LEN)
            .unwrap_or(u64::MAX)
            .saturating_add(u64::from(self.cfg.ovh));
        let mut sparsest: Option<(u32, u64, u64)> = None;
        for (n, f) in &st.files {
            if Some(*n) == active {
                continue;
            }
            let kept = f.live.saturating_add(FILE_HEADER_LEN);
            // A file whose live part is above the copy bound is not worth
            // its copy now: its dead part grows with the next removals.
            if f.len.saturating_sub(kept) < smallest || f.live > max_copy {
                continue;
            }
            let sparser = sparsest.is_none_or(|(_, live, len)| {
                u128::from(f.live) * u128::from(len) < u128::from(live) * u128::from(f.len)
            });
            if sparser {
                sparsest = Some((*n, f.live, f.len));
            }
        }
        sparsest.map_or(Plan::Idle, |(n, _, _)| Plan::Rewrite(n))
    }

    /// Removes the checkpoint file after a recovery whose own checkpoint could
    /// not be written. Best effort: a removal that fails is logged, and the
    /// next open then finds the old checkpoint as before.
    fn drop_stale_checkpoint(&self) {
        match self.io.remove(&self.dir.join(INDEX_FILE)) {
            Ok(()) => {
                if let Err(e) = self.io.sync_dir(&self.dir) {
                    tracing::warn!(error = %e, "slab: cannot sync the directory after removing a stale checkpoint");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(error = %e, "slab: cannot remove a stale checkpoint");
            }
        }
    }

    fn run_plan(&self, plan: Plan) -> Result<Maintained> {
        match plan {
            Plan::Idle => Ok(Maintained::Idle),
            Plan::Delete(file) => {
                self.delete_file(file)?;
                Ok(Maintained::Deleted { file })
            }
            Plan::Rewrite(file) => self.rewrite(file),
        }
    }

    fn plan(&self, st: &State, active: Option<u32>) -> Plan {
        let newest = st.files.keys().next_back().copied();
        let mut sparsest: Option<(u32, u64, u64)> = None;
        for (n, f) in &st.files {
            if Some(*n) == active {
                continue;
            }
            if f.live == 0 {
                if Some(*n) != newest {
                    return Plan::Delete(*n);
                }
                // The newest number stays (never reused); an empty file of it
                // is only worth a copy when it holds more than its header.
                if f.len > FILE_HEADER_LEN && sparsest.is_none() {
                    sparsest = Some((*n, 0, f.len));
                }
                continue;
            }
            if f.live.saturating_mul(SPARSE_DIVISOR) < f.len {
                let sparser = sparsest.is_none_or(|(_, live, len)| {
                    u128::from(f.live) * u128::from(len) < u128::from(live) * u128::from(f.len)
                });
                if sparser {
                    sparsest = Some((*n, f.live, f.len));
                }
            }
        }
        sparsest.map_or(Plan::Idle, |(n, _, _)| Plan::Rewrite(n))
    }

    /// Deletes a file no entry names.
    fn delete_file(&self, file: u32) -> Result<()> {
        let path = self.dir.join(file_name(file));
        let len = {
            let st = lock(&self.state);
            match st.files.get(&file) {
                Some(f) if f.live == 0 => f.len,
                // Something indexed it meanwhile: leave it.
                _ => return Ok(()),
            }
        };
        self.io.remove(&path)?;
        {
            let mut st = lock(&self.state);
            st.files.remove(&file);
            st.dirty.remove(&file);
        }
        self.space.release(SpaceKind::Cache, len);
        bump(&self.counters.files_deleted);
        Ok(())
    }

    fn rewrite(&self, file: u32) -> Result<Maintained> {
        let (src, src_len, mut wanted) = {
            let st = lock(&self.state);
            let Some(f) = st.files.get(&file) else {
                return Ok(Maintained::Idle);
            };
            let wanted: Vec<(Key, u64)> = st
                .index
                .iter()
                .filter(|(_, loc)| loc.file == file)
                .map(|(k, loc)| (*k, loc.off))
                .collect();
            (Arc::clone(&f.handle), f.len, wanted)
        };
        wanted.sort_unstable_by_key(|(_, off)| *off);
        let ovh = self.cfg.ovh;
        let planned = wanted.iter().fold(FILE_HEADER_LEN, |sum, (k, _)| {
            sum.saturating_add(entry_len(k, ovh).unwrap_or(0))
        });
        self.space.charge(SpaceKind::Cache, planned)?;
        let copy = self.copy_entries(file, &src, &wanted);
        let copied = match copy {
            Ok(c) => c,
            Err(e) => {
                self.space.release(SpaceKind::Cache, planned);
                return Err(e);
            }
        };
        if copied.len < planned {
            self.space.release(SpaceKind::Cache, planned - copied.len);
        }
        crashpoint!("slab.rewrite.after_copy");
        // The swap: entries still where the snapshot saw them move to the
        // copy; any other changed meanwhile (removed, replaced) and its copy
        // is dead.
        let mut stale: Vec<(Key, u64)> = Vec::new();
        {
            let mut st = lock(&self.state);
            let mut live = 0u64;
            for (key, old, new) in &copied.moved {
                let still = st
                    .index
                    .get(key)
                    .is_some_and(|l| l.file == file && l.off == *old);
                if still {
                    st.index.insert(
                        *key,
                        Loc {
                            file: copied.number,
                            off: *new,
                        },
                    );
                    live = live.saturating_add(entry_len(key, ovh).unwrap_or(0));
                } else {
                    stale.push((*key, *new));
                }
            }
            for (key, old) in &copied.bad {
                if st
                    .index
                    .get(key)
                    .is_some_and(|l| l.file == file && l.off == *old)
                {
                    st.index.remove(key);
                    st.prefetched.remove(key);
                }
            }
            st.files.insert(
                copied.number,
                FileInfo {
                    handle: Arc::clone(&copied.handle),
                    len: copied.len,
                    live,
                },
            );
            if let Some(f) = st.files.get_mut(&file) {
                // Nothing names it now; a failed checkpoint leaves it for the
                // zero-live deletion of a later step.
                f.live = 0;
            }
            st.dirty.insert(copied.number);
        }
        let new_handle: Arc<dyn SlabFile> = Arc::clone(&copied.handle);
        for (key, off) in &stale {
            self.tombstone_by_key(
                &new_handle,
                Loc {
                    file: copied.number,
                    off: *off,
                },
                key,
            );
        }
        let kept = u64::try_from(copied.moved.len()).unwrap_or(u64::MAX);
        let dropped = u64::try_from(copied.bad.len()).unwrap_or(u64::MAX);
        self.counters
            .rewrite_kept
            .fetch_add(kept, Ordering::Relaxed);
        self.counters
            .rewrite_dropped
            .fetch_add(dropped, Ordering::Relaxed);
        // The checkpoint names the copy; it still lists the old file, with no
        // records, and `open` removes it (review 30 N7).
        self.checkpoint()?;
        crashpoint!("slab.rewrite.after_swap");
        self.delete_file(file)?;
        bump(&self.counters.rewrites);
        tracing::info!(
            file,
            new_file = copied.number,
            kept,
            dropped,
            src_len,
            "slab: rewrote a sparse file"
        );
        Ok(Maintained::Rewritten {
            file,
            new_file: copied.number,
            kept,
            dropped,
        })
    }

    /// Copies the entries of `file` listed in `wanted` (sorted by offset) to a
    /// new file, checking each as it is read (the bytes are read anyway; a bad
    /// one is not carried over), and syncs the copy.
    fn copy_entries(
        &self,
        file: u32,
        src: &Arc<dyn SlabFile>,
        wanted: &[(Key, u64)],
    ) -> Result<Copied> {
        let number = lock(&self.append).take_number()?;
        let path = self.dir.join(file_name(number));
        let handle = self.io.open(&path, OpenMode::CreateNew)?;
        let done = self.copy_into(file, src, wanted, number, &handle);
        match done {
            Ok(c) => Ok(c),
            Err(e) => {
                if let Err(rm) = self.io.remove(&path) {
                    tracing::warn!(file = number, error = %rm, "slab: cannot remove a failed copy");
                }
                Err(e)
            }
        }
    }

    fn copy_into(
        &self,
        file: u32,
        src: &Arc<dyn SlabFile>,
        wanted: &[(Key, u64)],
        number: u32,
        handle: &Arc<dyn SlabFile>,
    ) -> Result<Copied> {
        let ovh = self.cfg.ovh;
        let mut out = Copied {
            number,
            handle: Arc::clone(handle),
            len: FILE_HEADER_LEN,
            moved: Vec::new(),
            bad: Vec::new(),
        };
        let mut batch: Vec<u8> = Vec::with_capacity(COPY_BATCH);
        batch.extend_from_slice(&file::encode_file_header(number));
        let mut batch_at = 0u64;
        for (key, off) in wanted {
            let Some(len) = entry_len(key, ovh).and_then(|l| usize::try_from(l).ok()) else {
                out.bad.push((*key, *off));
                continue;
            };
            let mut buf = vec![0u8; len];
            bump(&self.counters.payload_reads);
            src.read_at(*off, &mut buf)?;
            if let Err(why) = check_entry(key, ovh, &buf) {
                tracing::warn!(file, reason = %why, "slab: a rewrite found a bad entry and drops it");
                bump(&self.counters.bad_entries);
                out.bad.push((*key, *off));
                continue;
            }
            if !batch.is_empty() && batch.len().saturating_add(buf.len()) > COPY_BATCH {
                handle.write_at(batch_at, &batch)?;
                batch_at = out.len;
                batch.clear();
            }
            out.moved.push((*key, *off, out.len));
            out.len = out
                .len
                .saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
            batch.extend_from_slice(&buf);
        }
        handle.write_at(batch_at, &batch)?;
        handle.sync_data()?;
        Ok(out)
    }

    /// Drops everything the slab holds: every entry, every file and the
    /// checkpoint, and releases the files' bytes to the gate (`reset` of the
    /// tier, M13's reconcile). File numbers are not reused. A file that cannot
    /// be removed stays, with its entries indexed, and the error is returned
    /// (the next call removes it).
    ///
    /// # Errors
    /// The host error of the first removal that failed.
    pub fn reset(&self) -> Result<()> {
        let mut released = 0u64;
        let mut failure: Option<std::io::Error> = None;
        {
            // `state` is taken for the short edits only, never across an
            // unlink or a sync: a reader of `contains` (the flight map, under
            // its own lock) and every request task that releases a key wait
            // on it (review 30 S6). `maint`, `cp` and `append` stay, so no
            // file appears or goes meanwhile.
            let _maint = lock(&self.maint);
            let _cp = lock(&self.cp);
            let mut app = lock(&self.append);
            let numbers: Vec<u32> = lock(&self.state).files.keys().copied().collect();
            for n in numbers {
                match self.io.remove(&self.dir.join(file_name(n))) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        failure.get_or_insert(e);
                        continue;
                    }
                }
                let mut st = lock(&self.state);
                if let Some(f) = st.files.remove(&n) {
                    released = released.saturating_add(f.len);
                }
                st.dirty.remove(&n);
                st.index.retain(|_, loc| loc.file != n);
                let State {
                    index, prefetched, ..
                } = &mut *st;
                prefetched.retain(|k| index.contains_key(k));
            }
            app.forget_active();
            if failure.is_none() {
                match self.io.remove(&self.dir.join(INDEX_FILE)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => failure = Some(e),
                }
            }
            if failure.is_none() {
                if let Err(e) = self.io.sync_dir(&self.dir) {
                    failure = Some(e);
                }
            }
        }
        if released > 0 {
            self.space.release(SpaceKind::Cache, released);
        }
        failure.map_or(Ok(()), |e| Err(e.into()))
    }

    /// Writes a checkpoint now.
    ///
    /// # Errors
    /// The host error; the old checkpoint stays.
    pub fn flush(&self) -> Result<()> {
        self.checkpoint()
    }

    /// Checkpoints and refuses further inserts.
    ///
    /// # Errors
    /// The host error of the checkpoint.
    pub fn shutdown(&self) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        self.checkpoint()
    }

    fn checkpoint(&self) -> Result<()> {
        let _one = lock(&self.cp);
        let (files, records, dirty) = {
            let mut st = lock(&self.state);
            let files: Vec<(u32, u64)> = st.files.iter().map(|(n, f)| (*n, f.len)).collect();
            let records: Vec<(Key, Loc)> = st.index.iter().map(|(k, l)| (*k, *l)).collect();
            let taken = std::mem::take(&mut st.dirty);
            let handles: Vec<(u32, Arc<dyn SlabFile>)> = taken
                .into_iter()
                .filter_map(|n| st.files.get(&n).map(|f| (n, Arc::clone(&f.handle))))
                .collect();
            (files, records, handles)
        };
        match self.write_checkpoint(&files, &records, &dirty) {
            Ok(()) => {
                bump(&self.counters.checkpoints);
                Ok(())
            }
            Err(e) => {
                bump(&self.counters.checkpoint_failures);
                let mut st = lock(&self.state);
                st.dirty.extend(dirty.iter().map(|(n, _)| *n));
                Err(e.into())
            }
        }
    }

    fn write_checkpoint(
        &self,
        files: &[(u32, u64)],
        records: &[(Key, Loc)],
        dirty: &[(u32, Arc<dyn SlabFile>)],
    ) -> std::io::Result<()> {
        // The data first: the checkpoint must not name bytes a crash can take.
        for (_, handle) in dirty {
            handle.sync_data()?;
        }
        let bytes = index::encode(files, records);
        let tmp = self.dir.join(INDEX_TMP);
        let f = self.io.open(&tmp, OpenMode::Truncate)?;
        f.write_at(0, &bytes)?;
        f.sync_data()?;
        crashpoint!("slab.checkpoint.before_rename");
        self.io.rename(&tmp, &self.dir.join(INDEX_FILE))?;
        self.io.sync_dir(&self.dir)?;
        crashpoint!("slab.after_checkpoint");
        Ok(())
    }
}

/// Reads `cache/slab.idx`: `None` when it is missing or does not decode.
fn read_checkpoint(
    io: &dyn SlabIo,
    dir: &Path,
    counters: &Counters,
    have_files: bool,
) -> Option<index::Checkpoint> {
    let path = dir.join(INDEX_FILE);
    let f = match io.open(&path, OpenMode::Existing) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(error = %e, "slab: cannot open the checkpoint");
            bump(&counters.bad_checkpoints);
            return None;
        }
    };
    let bytes = f.size().and_then(|size| {
        if size > INDEX_MAX_BYTES {
            return Err(std::io::Error::other("slab checkpoint is too large"));
        }
        let len = usize::try_from(size).map_err(std::io::Error::other)?;
        let mut buf = vec![0u8; len];
        f.read_at(0, &mut buf)?;
        Ok(buf)
    });
    match bytes {
        Ok(b) => match index::decode(&b) {
            Ok(cp) => Some(cp),
            Err(e) => {
                tracing::warn!(error = %e, "slab: the checkpoint is bad; scanning every file");
                bump(&counters.bad_checkpoints);
                None
            }
        },
        Err(e) => {
            tracing::warn!(error = %e, have_files, "slab: cannot read the checkpoint");
            bump(&counters.bad_checkpoints);
            None
        }
    }
}

#[cfg(test)]
mod tests;
