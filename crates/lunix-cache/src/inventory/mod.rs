//! The inventory of what the local store does not hold (M10).
//!
//! `cache/inventory` names the segments that exist in the bucket and not on
//! the local disk (D2: a segment that is local is known from the local
//! directory, so it cannot go stale here), with the size the bucket reported
//! and a state: `Evicted` (this volume had it and dropped it) or `Remote`
//! (seen in a LIST). Everything in it is an unauthenticated hint: a size is a
//! bound for a planner decision, a name only says where to look, and every
//! byte read from the bucket is checked on its own. A lying inventory costs
//! requests, never correctness.
//!
//! # Durability
//!
//! Every change is a whole-file rewrite (temp, `fdatasync`, rename, directory
//! `fsync`), and the method returns only after it. The in-memory state moves
//! only after the rewrite succeeded, so a failed write changes nothing and
//! the caller's error means "not recorded". That is what the callers need:
//! M12 unlinks a local segment only after `mark_evicted` returned, and M14
//! deletes a remote object only after `forget` returned, so a `forget` that
//! returned is never undone by a crash (S8c). A crash during a rewrite leaves
//! the old file or the new one.
//!
//! A file that is missing, torn or otherwise does not decode is an empty
//! inventory that needs a rebuild; it is never an error that stops a mark.
//!
//! # Rebuild
//!
//! [`Inventory::rebuild`] replaces the contents with one paged LIST of
//! `segments/`. A LIST that fails, or that is cut short, changes nothing:
//! nothing is persisted and `listed` stays false (S6c).
//!
//! # Locks
//!
//! `write` (one rewrite at a time; a rebuild holds it across its LIST, so a
//! mark made meanwhile waits for the rebuild) then `state` (short, never held
//! across I/O).

pub mod sidecar;

mod atomic;
mod codec;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use lunix_format::ObjId;
use lunix_iface::crashpoint;
use lunix_iface::{Error, Result};
use lunix_s3::ListPage;

use crate::slab::io::SlabIo;
use crate::slab::CACHE_DIR;

/// The file.
pub const INVENTORY_FILE: &str = "inventory";
const INVENTORY_TMP: &str = "inventory.tmp";
/// A file longer than this is not read: 17 bytes a record is about 60 million
/// segments, far above what one volume's bucket holds.
const MAX_FILE_BYTES: u64 = 1 << 30;
/// The listing prefix of a rebuild.
const SEGMENTS_PREFIX: &str = "segments/";

/// What the inventory knows about a segment that is not local.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// This volume had the segment and dropped it from the local disk.
    Evicted,
    /// The bucket has it (from a LIST); this volume never held it.
    Remote,
}

/// One inventory record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The object's size as the bucket reported it (a hint).
    pub size: u64,
    /// How it came to be here.
    pub state: State,
}

#[derive(Clone, Debug, Default)]
struct Inner {
    entries: BTreeMap<ObjId, Entry>,
    listed: bool,
}

/// What [`load`] found in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Loaded {
    /// There is no file.
    Missing,
    /// The file is there and does not decode (or is over its limit); the
    /// text names why.
    Bad(String),
    /// The file decodes.
    Good {
        /// The rebuild LIST had completed when it was written.
        listed: bool,
        /// The records.
        entries: BTreeMap<ObjId, Entry>,
    },
}

/// Reads `cache/inventory` of `volume_dir` and changes nothing: no directory
/// is created and no temp file is removed. For tests and for a checker that
/// must not disturb a volume.
///
/// # Errors
/// The host error of the read; an unreadable file is not a bad one.
pub fn load(io: &dyn SlabIo, volume_dir: &Path) -> Result<Loaded> {
    let path = volume_dir.join(CACHE_DIR).join(INVENTORY_FILE);
    match atomic::read_all(io, &path, MAX_FILE_BYTES) {
        Ok(None) => Ok(Loaded::Missing),
        Ok(Some(bytes)) => Ok(match codec::decode(&bytes) {
            Ok((listed, entries)) => Loaded::Good { listed, entries },
            Err(e) => Loaded::Bad(e.to_string()),
        }),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(Loaded::Bad(e.to_string())),
        Err(e) => Err(e.into()),
    }
}

/// What one [`Inventory::rebuild`] saw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rebuilt {
    /// Listed objects, whatever their names.
    pub listed: u64,
    /// Names that are not `segments/<16 lowercase hex>` of a valid id: ignored.
    pub junk: u64,
    /// Segments that are local and stay local.
    pub local: u64,
    /// Records the inventory holds now.
    pub kept: u64,
    /// Listed segments left out because the caller's `skip` named them
    /// (a delete is under way or finished since the LIST began).
    pub skipped: u64,
}

/// The inventory's figures at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InventoryStats {
    /// Records.
    pub entries: u64,
    /// The rebuild LIST has completed (and been persisted).
    pub listed: bool,
    /// Rewrites that completed.
    pub writes: u64,
    /// Rewrites that failed (nothing changed).
    pub write_failures: u64,
    /// The file was found missing or bad at open (this process started empty).
    pub bad_at_open: bool,
    /// Opens that found no file (0 or 1: it counts this handle's open).
    pub open_missing: u64,
    /// Opens that found a file that does not decode or is over its limit
    /// (0 or 1).
    pub open_undecodable: u64,
}

#[derive(Debug, Default)]
struct Counters {
    writes: AtomicU64,
    write_failures: AtomicU64,
}

/// The inventory. See the module documentation.
pub struct Inventory {
    io: Arc<dyn SlabIo>,
    dir: PathBuf,
    state: Mutex<Inner>,
    write: Mutex<()>,
    /// A rewrite or a reset failed part-way: the file on disk may hold a state
    /// the memory does not (the rename went through and the directory sync
    /// failed). The next change writes whatever it says, so the disk is
    /// brought back in line (review 30 N4). Read and set under `write`; the
    /// accessor is advisory, so `Relaxed` is enough.
    disk_unknown: AtomicBool,
    bad_at_open: bool,
    open_missing: u64,
    open_undecodable: u64,
    counters: Counters,
}

impl std::fmt::Debug for Inventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inventory")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The id of a listed key, `None` for any name that is not exactly
/// `segments/<16 lowercase hex>` of a valid id.
fn parse_key(key: &str) -> Option<ObjId> {
    let hex = key.strip_prefix(SEGMENTS_PREFIX)?;
    ObjId::from_str(hex).ok()
}

impl Inventory {
    /// Opens the inventory of the volume directory `volume_dir`
    /// (`cache/inventory` there), removing a temp file a crash left (F11).
    ///
    /// A missing file, or one that does not decode, is an empty inventory
    /// that needs a rebuild (the file is a hint). Any other host error of the
    /// read is returned: starting empty over a file that was not read would
    /// make the next rewrite replace it with the new records only.
    ///
    /// # Errors
    /// The host error when `cache/` cannot be created, synced or listed, or
    /// when the file exists and cannot be read.
    pub fn open(io: Arc<dyn SlabIo>, volume_dir: &Path) -> Result<Self> {
        let dir = volume_dir.join(CACHE_DIR);
        io.create_dir_all(&dir)?;
        // So that the name `cache` itself survives a power loss before the
        // first rewrite relies on it.
        io.sync_dir(volume_dir)?;
        let names = io.list(&dir)?;
        if names.iter().any(|n| n == INVENTORY_TMP) {
            if let Err(e) = io.remove(&dir.join(INVENTORY_TMP)) {
                tracing::warn!(error = %e, "inventory: cannot remove a stale temp file");
            }
        }
        let path = dir.join(INVENTORY_FILE);
        let (mut open_missing, mut open_undecodable) = (0, 0);
        let inner = match atomic::read_all(&*io, &path, MAX_FILE_BYTES) {
            Ok(None) => {
                open_missing = 1;
                // Another name in `cache/` means it existed before this open.
                if !names.is_empty() {
                    tracing::info!(path = %path.display(), "inventory: no file; starting empty");
                }
                Inner::default()
            }
            Ok(Some(bytes)) => match codec::decode(&bytes) {
                Ok((listed, entries)) => Inner { entries, listed },
                Err(e) => {
                    tracing::warn!(error = %e, "inventory: the file is bad; starting empty");
                    open_undecodable = 1;
                    Inner::default()
                }
            },
            // Over the length limit: the file cannot be a good one.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                tracing::warn!(error = %e, "inventory: the file is bad; starting empty");
                open_undecodable = 1;
                Inner::default()
            }
            Err(e) => return Err(e.into()),
        };
        let bad_at_open = open_missing + open_undecodable > 0;
        Ok(Self {
            io,
            dir,
            state: Mutex::new(inner),
            write: Mutex::new(()),
            disk_unknown: AtomicBool::new(false),
            bad_at_open,
            open_missing,
            open_undecodable,
            counters: Counters::default(),
        })
    }

    /// True until a rebuild LIST has completed: the contents may be missing
    /// segments the bucket has.
    pub fn needs_rebuild(&self) -> bool {
        !lock(&self.state).listed
    }

    /// The rebuild LIST has completed.
    pub fn listed(&self) -> bool {
        lock(&self.state).listed
    }

    /// The record of `seg`.
    pub fn get(&self, seg: ObjId) -> Option<Entry> {
        lock(&self.state).entries.get(&seg).copied()
    }

    /// The size the bucket reported for `seg` (a hint).
    pub fn size(&self, seg: ObjId) -> Option<u64> {
        self.get(seg).map(|e| e.size)
    }

    /// Every record, ascending by segment.
    pub fn entries(&self) -> Vec<(ObjId, Entry)> {
        lock(&self.state)
            .entries
            .iter()
            .map(|(k, v)| (*k, *v))
            .collect()
    }

    /// True after a failed rewrite or reset, until the next write succeeds:
    /// the file on disk may differ from what [`entries`](Self::entries) says.
    pub fn disk_unknown(&self) -> bool {
        self.disk_unknown.load(Ordering::Relaxed)
    }

    /// The figures.
    pub fn stats(&self) -> InventoryStats {
        let st = lock(&self.state);
        InventoryStats {
            entries: u64::try_from(st.entries.len()).unwrap_or(u64::MAX),
            listed: st.listed,
            writes: self.counters.writes.load(Ordering::Relaxed),
            write_failures: self.counters.write_failures.load(Ordering::Relaxed),
            bad_at_open: self.bad_at_open,
            open_missing: self.open_missing,
            open_undecodable: self.open_undecodable,
        }
    }

    /// Records that `seg` is in the bucket and is being dropped from the local
    /// disk. Returns after the durable rewrite: the caller unlinks the local
    /// segment only after it.
    ///
    /// # Errors
    /// The host error; nothing was recorded.
    pub fn mark_evicted(&self, seg: ObjId, size: u64) -> Result<()> {
        self.change(|st| {
            let new = Entry {
                size,
                state: State::Evicted,
            };
            st.entries.insert(seg, new) != Some(new)
        })
        .map(|_| ())
    }

    /// [`mark_evicted`](Self::mark_evicted) for a batch with one rewrite of
    /// the file (M12: with 600 000 records a rewrite is about 10 MB, so one per
    /// segment would write far more than it frees). Returns after the durable
    /// rewrite; the caller unlinks the segments only after it. All records
    /// are recorded or none is. A segment that appears twice takes its last
    /// size. An empty batch, or one that changes nothing, writes nothing.
    ///
    /// # Errors
    /// The host error; nothing was recorded.
    pub fn mark_evicted_many(&self, segs: &[(ObjId, u64)]) -> Result<()> {
        self.change(|st| {
            let mut changed = false;
            for (seg, size) in segs {
                let new = Entry {
                    size: *size,
                    state: State::Evicted,
                };
                changed |= st.entries.insert(*seg, new) != Some(new);
            }
            changed
        })
        .map(|_| ())
    }

    /// Records that the bucket has `seg`. A record that exists keeps its state
    /// and takes the new size.
    ///
    /// # Errors
    /// The host error; nothing was recorded.
    pub fn mark_remote(&self, seg: ObjId, size: u64) -> Result<()> {
        self.change(|st| match st.entries.get_mut(&seg) {
            Some(e) if e.size == size => false,
            Some(e) => {
                e.size = size;
                true
            }
            None => {
                st.entries.insert(
                    seg,
                    Entry {
                        size,
                        state: State::Remote,
                    },
                );
                true
            }
        })
        .map(|_| ())
    }

    /// Changes the size of the record `seg` has, keeping its state. It never
    /// creates a record: a size learned from the bucket that arrives after the
    /// record was forgotten must not name the segment again (review 30 S2; M14
    /// forgets a record before it deletes the object). `Ok(true)`: the record
    /// was rewritten; `Ok(false)`: there is none, or it already has `size`,
    /// and nothing was written.
    ///
    /// # Errors
    /// The host error; the record keeps its size.
    pub fn update_size(&self, seg: ObjId, size: u64) -> Result<bool> {
        self.change(|st| match st.entries.get_mut(&seg) {
            Some(e) if e.size != size => {
                e.size = size;
                true
            }
            _ => false,
        })
    }

    /// Drops the record of `seg` (it is gone from the bucket, or about to be
    /// deleted from it). Returns after the durable rewrite, so a crash never
    /// brings the record back (M14 calls it before the remote DELETE).
    /// `Ok(false)`: there was no record and nothing was written.
    ///
    /// # Errors
    /// The host error; the record stays.
    pub fn forget(&self, seg: ObjId) -> Result<bool> {
        self.change(|st| st.entries.remove(&seg).is_some())
    }

    /// Forgets everything: removes the file, syncs the directory and empties
    /// the memory (`listed` is false again). Returns after the removal is
    /// durable; on a host error nothing changed.
    ///
    /// # Errors
    /// The host error.
    pub fn reset(&self) -> Result<()> {
        let _w = lock(&self.write);
        match self.io.remove(&self.dir.join(INVENTORY_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                self.disk_unknown.store(true, Ordering::Relaxed);
                return Err(e.into());
            }
        }
        if let Err(e) = self.io.sync_dir(&self.dir) {
            // The file is gone for now, and the memory still has its records.
            self.disk_unknown.store(true, Ordering::Relaxed);
            return Err(e.into());
        }
        *lock(&self.state) = Inner::default();
        self.disk_unknown.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Replaces the contents with one paged LIST of `segments/`.
    ///
    /// `list(start_after)` returns the next page (`start_after` is the `next`
    /// of the page before; `None` for the first). Names that are not
    /// `segments/<16 lowercase hex>` of a valid id are ignored, never trusted;
    /// ids in `local` stay local and get no record, unless the old contents
    /// hold them as `Evicted`, which keep their record (a segment evicted
    /// while the caller's `local` snapshot was being taken is not lost); a
    /// record that already existed keeps its state. A page that fails, or a
    /// listing whose `next` does not advance, fails the whole rebuild: nothing
    /// is persisted, the old contents and `listed` stay.
    ///
    /// # Errors
    /// The lister's error, `Corrupt` for a listing that does not advance, or
    /// the host error of the rewrite.
    pub fn rebuild(
        &self,
        local: &BTreeSet<ObjId>,
        list: &mut dyn FnMut(Option<&str>) -> Result<ListPage>,
    ) -> Result<Rebuilt> {
        self.rebuild_skipping(local, list, &|_| false, &|| false)
    }

    /// [`rebuild`](Self::rebuild) that leaves out every listed segment `skip`
    /// names. `skip` is asked once per record, after the last page was read and
    /// with the write lock held, so the answer is at least as new as the LIST:
    /// a segment whose delete began (or finished) while the pages were read is
    /// not recorded from a page that may predate the DELETE (M14).
    ///
    /// `cancelled` is asked before every page: once it says yes the rebuild
    /// ends with `Closed` and changes nothing, so a stopped caller overhangs
    /// at most the one page request that was already on the wire.
    ///
    /// # Errors
    /// As `rebuild`, and `Closed` when `cancelled` answered yes.
    pub fn rebuild_skipping(
        &self,
        local: &BTreeSet<ObjId>,
        list: &mut dyn FnMut(Option<&str>) -> Result<ListPage>,
        skip: &dyn Fn(ObjId) -> bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Rebuilt> {
        let w = lock(&self.write);
        let old = lock(&self.state).clone();
        let mut report = Rebuilt::default();
        let mut entries: BTreeMap<ObjId, Entry> = BTreeMap::new();
        let mut after: Option<String> = None;
        loop {
            if cancelled() {
                return Err(Error::Closed);
            }
            let page = list(after.as_deref())?;
            for obj in page.entries {
                report.listed = report.listed.saturating_add(1);
                match parse_key(&obj.key) {
                    None => report.junk = report.junk.saturating_add(1),
                    // A record that says `Evicted` stays whatever `local` says:
                    // the caller's snapshot of `local` may predate a
                    // `mark_evicted` that returned and an unlink, and the
                    // segment would be neither local nor named (review 30 S4).
                    Some(id)
                        if local.contains(&id)
                            && old
                                .entries
                                .get(&id)
                                .is_none_or(|e| e.state != State::Evicted) =>
                    {
                        report.local = report.local.saturating_add(1);
                    }
                    Some(id) => {
                        let state = old.entries.get(&id).map_or(State::Remote, |e| e.state);
                        entries.insert(
                            id,
                            Entry {
                                size: obj.size,
                                state,
                            },
                        );
                    }
                }
            }
            let Some(next) = page.next else { break };
            if after.as_deref().is_some_and(|a| next.as_str() <= a) {
                return Err(Error::Corrupt {
                    what: "listing",
                    detail: "listing does not advance",
                });
            }
            after = Some(next);
        }
        let before = entries.len();
        entries.retain(|id, _| !skip(*id));
        report.skipped = u64::try_from(before.saturating_sub(entries.len())).unwrap_or(u64::MAX);
        report.kept = u64::try_from(entries.len()).unwrap_or(u64::MAX);
        self.persist(
            Inner {
                entries,
                listed: true,
            },
            &w,
        )?;
        Ok(report)
    }

    /// Applies `mutate` to a copy, persists it when `mutate` says it changed
    /// something, and only then makes it the state. After a failed write the
    /// copy is persisted even when `mutate` changed nothing: the disk may hold
    /// a state the memory lacks, and a no-op would leave it there (`forget` of
    /// a record only the disk has). The result is still whether `mutate`
    /// changed the memory.
    fn change(&self, mutate: impl FnOnce(&mut Inner) -> bool) -> Result<bool> {
        let w = lock(&self.write);
        let mut next = lock(&self.state).clone();
        let changed = mutate(&mut next);
        if !changed && !self.disk_unknown.load(Ordering::Relaxed) {
            return Ok(false);
        }
        self.persist(next, &w)?;
        Ok(changed)
    }

    /// Writes `next` and, when the write succeeded, makes it the state. The
    /// caller holds the `write` lock (the guard is the proof).
    fn persist(&self, next: Inner, _write: &MutexGuard<'_, ()>) -> Result<()> {
        let bytes = codec::encode(next.listed, &next.entries).map_err(|_| Error::Invalid {
            why: "inventory has too many records",
        })?;
        let wrote = atomic::write_atomic(
            &*self.io,
            &self.dir,
            INVENTORY_TMP,
            INVENTORY_FILE,
            &bytes,
            &|| crashpoint!("inventory.before_rename"),
            &|| crashpoint!("inventory.after_write"),
        );
        match wrote {
            Ok(()) => {
                self.counters.writes.fetch_add(1, Ordering::Relaxed);
                *lock(&self.state) = next;
                self.disk_unknown.store(false, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                self.counters.write_failures.fetch_add(1, Ordering::Relaxed);
                self.disk_unknown.store(true, Ordering::Relaxed);
                Err(e.into())
            }
        }
    }
}
