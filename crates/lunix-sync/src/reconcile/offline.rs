//! Cases (d) and (e): the six destructive steps, in this order, always.
//!
//! The decision is made from the commit stores alone, before any engine is
//! open, so an interrupted run is decided again without opening an engine on
//! a half state. [`apply_offline`] takes the volume `LOCK` itself and derives
//! the decision again under it: the `LOCK` is the proof that every user of the
//! tier and the store (the engine, the publisher, the M12 evictor, the
//! readahead pump, a warmer of an earlier pass) has been joined, and `Busy` is
//! a driver bug, never a normal result. An evictor that unlinks on evidence
//! from before a foreign tenure cannot exist once the `LOCK` is ours.
//!
//! `KeepStoreStale` is decided **before step 1**, for (d) and (e) alike: a
//! `store`-tier volume that needs offline work changes nothing and is refused.
//!
//! | # | step | how | crash point |
//! |---|---|---|---|
//! | 1 | the journal, the checkpoint and the stale GC flags | scan the journal for the audit line, zero the checkpoint (the old timeline's checkpoint would be accepted by `recover`: its `last_commit_seq` is below the new tip), unlink `journal/*.j`, unlink `state/gc/condemned`, fsync. `state/sync` is left to `Publisher::begin` | `reconcile.after_journal` |
//! | 2 | the cache | remove every entry under `cache/` (never following links), the inventory first, fsync. No live `reset()` (D7) | `reconcile.after_cache_wipe` |
//! | 3 | the index | `replace_pending(index_packs of the newest window FULL, the segments the window's FULLs name)` | `reconcile.after_index` |
//! | 4 | the segments | keep a local segment only if a window FULL names it and its footer opens with its own id; else delete it. Map packs are left to GC (D13) | `reconcile.after_segments` |
//! | 5 | the asides | `set_aside` each local commit above `k`, tip first (with `k` none: every one but the CONFIG that is byte-equal to the bucket's below the floor) | `reconcile.after_aside` (each) |
//! | 6 | the window | every commit of `[chain_floor .. tip]` and the CONFIG below the floor that is not local yet, ascending, create-only; one that exists must be byte-equal or the run is `Fork` | `reconcile.after_window` (once; the fence is read once for the whole window) |
//!
//! # Why this order
//!
//! - The journal and the checkpoint go first and unconditionally: a journal
//!   kept past an aside would replay later writes onto a map that lacks the
//!   earlier ones (a state that is not a prefix).
//! - The cache, the index and the segments are cleaned before the asides and
//!   the window: no index entry can name a segment the bucket lacks before
//!   dedup can run (FZ9), and the cache holds nothing from the old timeline.
//! - A crash in steps 1 to 4 leaves the commit stores as they were: the next
//!   attach decides offline again. A crash in step 5 leaves fewer local
//!   commits above `k`: the same decision (or, once none is left and `S` has no
//!   FULL, case (c), which adopts what the six steps already prepared). A
//!   crash in step 6 leaves a prefix of the bucket's window: the next `k` is
//!   the highest commit written, a prefix that ends before the newest FULL
//!   still has a FULL in `S`, and one that includes it opens.
//!
//! Everything deleted is local only (an unpublished segment, a journal, a
//! cache, stale flags) or a copy of a published object. The set-aside commits
//! are kept as `state/commits/<seq>.aside[.n]` and never deleted; their
//! segments are deleted, so they cannot be replayed (the audit says so).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use lunix_format::local::{RollbackFloor, Tier};
use lunix_format::paths::local as lpath;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::{CommitSeq, SegId};
use lunix_iface::crypto::{CommitCodec, MetaCodec};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{CheckpointStore, CommitStore, SegmentStore, VolumeDir};
use lunix_iface::sync::AuthorityState;
use lunix_iface::ErrorKind;
use lunix_index::LsmIndex;
use lunix_store::{FsOps, LocalVolume, StoreOptions};

use super::audit::{self, AsideCommit, Audit};
use super::plan::{decide, BelowConfig, Decision};
use super::{point, require_held, ReconcileError, ReconcilePoints};
use crate::chain::Verified;
use crate::import::chain::index_lists;

/// What [`apply_offline`] works with.
pub struct Offline<'a> {
    /// The volume directory `D/<uuid>`.
    pub dir: &'a Path,
    /// Opens the volume (`LocalVolume::open`).
    pub meta: Arc<dyn MetaCodec>,
    /// The store's options (its file-system port).
    pub store: StoreOptions,
    /// Opens and hashes commits.
    pub codec: &'a dyn CommitCodec,
    /// The verified bucket window.
    pub remote: &'a Verified,
    /// The bucket's newest CONFIG when the window does not hold one.
    pub below_config: Option<BelowConfig<'a>>,
    /// The rollback floor as it was **before** this attach raised it: `None`
    /// for a volume that was never attached (an import). It names the case
    /// and decides whether a journal is worth a loss line; it never changes
    /// what is set aside. One source for the driver and this call (the floor
    /// on disk is always present by now).
    pub floor_before: Option<RollbackFloor>,
    /// The lease: read before each destructive step (I12).
    pub auth: &'a dyn AuthorityState,
    /// The crash hook.
    pub points: &'a dyn ReconcilePoints,
}

/// What an offline run did.
#[derive(Debug)]
pub enum OfflineOutcome {
    /// The commit stores decided online under the `LOCK`: nothing was
    /// changed. (An earlier run finished, or the caller's decision was
    /// stale.)
    NotNeeded(Decision),
    /// The six steps ran.
    Done {
        /// What was decided.
        decision: Decision,
        /// What was discarded.
        audit: Audit,
    },
}

fn local<T>(op: &'static str, r: lunix_iface::Result<T>) -> Result<T, ReconcileError> {
    r.map_err(ReconcileError::local(op))
}

fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> ReconcileError {
    move |source| ReconcileError::Local {
        op,
        source: lunix_iface::Error::Io(source),
    }
}

/// Runs the six steps on `on.dir` if the commit stores decide offline.
///
/// # Errors
/// [`ReconcileError::Busy`] when another user holds the volume's `LOCK`;
/// [`ReconcileError::KeepStoreStale`] (nothing changed);
/// [`ReconcileError::Fenced`]; [`ReconcileError::Fork`] when a local commit at
/// a height of the window differs from the bucket's; [`ReconcileError::Local`]
/// and the errors of [`decide`]; [`ReconcileError::Point`].
pub fn apply_offline(on: &Offline<'_>) -> Result<OfflineOutcome, ReconcileError> {
    apply_offline_audited(on, &mut Audit::default())
}

/// As [`apply_offline`], and `audit` holds what the steps had discarded when
/// the run ended in an error (kfix SHOULD 6): the driver hands it to the host
/// (`AttachHost::offline_failed`), which writes the durable line. On success
/// the audit moves into the outcome and `audit` is left empty.
///
/// # Errors
/// As [`apply_offline`].
pub(super) fn apply_offline_audited(
    on: &Offline<'_>,
    audit: &mut Audit,
) -> Result<OfflineOutcome, ReconcileError> {
    *audit = Audit::default();
    require_held(on.auth)?;
    let vol = LocalVolume::open(on.dir, on.meta.clone(), on.store.clone()).map_err(|e| {
        if e.kind() == ErrorKind::Busy {
            ReconcileError::Busy(e)
        } else {
            ReconcileError::Local {
                op: "open the volume directory",
                source: e,
            }
        }
    })?;
    let fs = on.store.fs.as_ref();
    let decision = decide(
        &vol,
        on.remote,
        on.codec,
        on.floor_before.as_ref(),
        on.below_config.as_ref(),
    )?;
    if !decision.is_offline() {
        return Ok(OfflineOutcome::NotNeeded(decision));
    }
    if let Some(base) = decision.lost_base() {
        // A backlog whose base is lost, not a divergence: `repair_local_chain`
        // puts the base back. Nothing is discarded here.
        return Err(ReconcileError::LocalChainDamaged {
            seq: base,
            why: "the base of a local backlog is missing; repair it first",
        });
    }
    // Before step 1: a `store` volume that needs this work changes nothing.
    let json = local("read volume.json", vol.volume_json())?;
    if json.tier == Tier::Store {
        return Err(ReconcileError::KeepStoreStale);
    }
    let (pending, absorb) = index_lists(on.codec, on.remote)?;
    audit.compared = decision.k().is_some();
    audit.attached_before = on.floor_before.is_some();

    let ran = (|| {
        step_journal(&vol, on, fs, audit)?;
        step_cache(on, fs, audit)?;
        step_index(&vol, on, &pending, &absorb)?;
        step_segments(&vol, on, &absorb, audit)?;
        step_aside(&vol, on, &decision, audit)?;
        step_window(&vol, on, audit)
    })();
    // A run that fails after it discarded something still tells what it had
    // discarded (kfix SHOULD 8): the log here, and the audit to the driver
    // (kfix SHOULD 6), because the next attach decides again from what is
    // left. Each step puts into `audit` before it destroys (the journal, a
    // segment, a commit set aside) or, for the cache, right after each single
    // removal, so a failure in the middle of a step still reports what went.
    // The figures of a failed run are therefore upper bounds: a destroy that
    // failed was still counted (the retry counts it again if it is still
    // there), so a `failed` line must not be summed with the `done` line of a
    // later run; the `done` line is exact for its own run. The window step
    // (step 6) destroys nothing.
    let what = if ran.is_ok() {
        "attach reconcile discarded local state"
    } else {
        "attach reconcile discarded local state and then failed"
    };
    for line in audit.lines() {
        tracing::warn!(line = %line, "{what}");
    }
    ran?;
    Ok(OfflineOutcome::Done {
        decision,
        audit: std::mem::take(audit),
    })
}

/// Step 1.
fn step_journal(
    vol: &LocalVolume,
    on: &Offline<'_>,
    fs: &dyn FsOps,
    audit: &mut Audit,
) -> Result<(), ReconcileError> {
    require_held(on.auth)?;
    let scan = audit::scan_journal(on.dir)?;
    // Before the first destructive act: "up to" is what the line says.
    audit.journal = scan;
    local("zero the checkpoint", vol.zero())?;
    audit::remove_journal(on.dir, fs)?;
    remove_condemned(on.dir, fs)?;
    audit.stray_journal = audit::stray_journal(on.dir)?;
    point!(on.points, "reconcile.after_journal")
}

/// `state/gc/condemned` belongs to the old timeline.
fn remove_condemned(dir: &Path, fs: &dyn FsOps) -> Result<(), ReconcileError> {
    let path = dir.join(lpath::state_gc_condemned());
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io("remove the condemned list")(e)),
    }
    match path.parent().map(|p| fs.fsync_dir(p)) {
        Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(io("sync the GC state directory")(e))
        }
        _ => Ok(()),
    }
}

/// Step 2.
fn step_cache(on: &Offline<'_>, fs: &dyn FsOps, audit: &mut Audit) -> Result<(), ReconcileError> {
    require_held(on.auth)?;
    wipe_cache(on.dir, fs, audit)?;
    point!(on.points, "reconcile.after_cache_wipe")
}

/// Removes every entry under `cache/`, never following a link. The inventory
/// goes first: a kill in the middle of the wipe then leaves no `Evicted`
/// record for files that are already gone (the evictor's restart reconcile
/// forgets a record only when its segment is still local), and the slab and
/// sidecars heal themselves. A missing `cache/` is nothing to wipe; a link or
/// a file in its place is refused.
fn wipe_cache(dir: &Path, fs: &dyn FsOps, audit: &mut Audit) -> Result<(), ReconcileError> {
    let cache = dir.join("cache");
    match std::fs::symlink_metadata(&cache) {
        Ok(m) if m.file_type().is_dir() => {}
        Ok(_) => {
            return Err(ReconcileError::Local {
                op: "wipe the cache",
                source: lunix_iface::Error::Refused {
                    why: "cache/ is not a directory",
                },
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io("look at cache/")(e)),
    }
    let mut names = Vec::new();
    for ent in std::fs::read_dir(&cache).map_err(io("list cache/"))? {
        let ent = ent.map_err(io("list cache/"))?;
        names.push(ent.file_name());
    }
    // The inventory (and its temporary) first, then the rest in name order.
    names.sort_by_key(|n| (!n.to_string_lossy().starts_with("inventory"), n.clone()));
    for name in names {
        let path = cache.join(&name);
        let meta = std::fs::symlink_metadata(&path).map_err(io("look at a cache entry"))?;
        let bytes = tree_bytes(&path, &meta);
        let r = if meta.file_type().is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match r {
            Ok(()) => {
                audit.cache_entries = audit.cache_entries.saturating_add(1);
                audit.cache_bytes = audit.cache_bytes.saturating_add(bytes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io("remove a cache entry")(e)),
        }
    }
    fs.fsync_dir(&cache).map_err(io("sync cache/"))
}

/// The bytes of a file, or of the files under a directory; links count for
/// themselves and are never followed. For the audit line only: a failed look
/// counts nothing.
fn tree_bytes(path: &Path, meta: &std::fs::Metadata) -> u64 {
    if !meta.file_type().is_dir() {
        return meta.len();
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    rd.flatten()
        .filter_map(|e| {
            let m = std::fs::symlink_metadata(e.path()).ok()?;
            Some(tree_bytes(&e.path(), &m))
        })
        .fold(0u64, u64::saturating_add)
}

/// Step 3.
fn step_index(
    vol: &LocalVolume,
    on: &Offline<'_>,
    pending: &[lunix_format::RunId],
    absorb: &[SegId],
) -> Result<(), ReconcileError> {
    require_held(on.auth)?;
    let desc_bytes = local("read the volume descriptor", vol.volume_bytes())?;
    let desc = VolumeDescriptor::decode(&desc_bytes).map_err(|e| ReconcileError::Local {
        op: "decode the volume descriptor",
        source: e.into(),
    })?;
    let index = local(
        "open the index",
        LsmIndex::open(on.dir, vol.ids(), desc.id_len),
    )?;
    local("replace the index", index.replace_pending(pending, absorb))?;
    drop(index);
    point!(on.points, "reconcile.after_index")
}

/// Step 4.
fn step_segments(
    vol: &LocalVolume,
    on: &Offline<'_>,
    named: &[SegId],
    audit: &mut Audit,
) -> Result<(), ReconcileError> {
    require_held(on.auth)?;
    let named: BTreeSet<SegId> = named.iter().copied().collect();
    for info in local("list the local segments", vol.list_local())? {
        let seg = info.seg;
        if named.contains(&seg) && footer_opens(vol, seg)? {
            audit.segments_kept.push(seg);
            continue;
        }
        // Recorded before the delete: a failure in it still reports the
        // segment (an upper bound, see `apply_offline_audited`).
        audit.segments_deleted.push(seg);
        local("delete a local segment", SegmentStore::delete(vol, seg))?;
    }
    point!(on.points, "reconcile.after_segments")
}

/// R3: the footer opens under the volume's keys and names this segment. A
/// footer that is bad is `false` (the bucket has a good copy); a read that
/// failed says nothing about the bytes and stops the run.
fn footer_opens(vol: &LocalVolume, seg: SegId) -> Result<bool, ReconcileError> {
    match vol.footer(seg) {
        Ok(body) => Ok(body.object_id == seg),
        Err(e) if matches!(e.kind(), ErrorKind::Corrupt | ErrorKind::Auth) => Ok(false),
        Err(e) => Err(ReconcileError::Local {
            op: "read a local segment footer",
            source: e,
        }),
    }
}

/// Step 5.
fn step_aside(
    vol: &LocalVolume,
    on: &Offline<'_>,
    decision: &Decision,
    audit: &mut Audit,
) -> Result<(), ReconcileError> {
    let sizes: std::collections::BTreeMap<CommitSeq, u64> =
        local("list the local commits", CommitStore::list(vol))?
            .into_iter()
            .map(|c| (c.seq, c.size_bytes))
            .collect();
    for seq in decision.aside() {
        require_held(on.auth)?;
        // Recorded before the move: a failure between the rename and the
        // sync still reports the commit (an upper bound, see
        // `apply_offline_audited`).
        audit.aside.push(AsideCommit {
            seq,
            bytes: sizes.get(&seq).copied().unwrap_or(0),
        });
        local("set a local commit aside", vol.set_aside(seq))?;
        point!(on.points, "reconcile.after_aside")?;
    }
    Ok(())
}

/// Step 6: the CONFIG below the floor, then the window, ascending.
fn step_window(
    vol: &LocalVolume,
    on: &Offline<'_>,
    audit: &mut Audit,
) -> Result<(), ReconcileError> {
    require_held(on.auth)?;
    let mut put = |seq: CommitSeq, bytes: &[u8]| -> Result<(), ReconcileError> {
        match vol.get(seq) {
            Ok(have) => {
                if on.codec.object_hash(&have) == on.codec.object_hash(bytes) {
                    Ok(())
                } else {
                    Err(ReconcileError::Fork { seq })
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                local("write a window commit", vol.put(seq, bytes))?;
                audit.written.push(seq);
                Ok(())
            }
            Err(e) => local("read a local commit", Err(e)),
        }
    };
    if let Some(c) = &on.below_config {
        put(c.seq, c.bytes)?;
    }
    for (seq, bytes) in &on.remote.window {
        put(*seq, bytes)?;
    }
    point!(on.points, "reconcile.after_window")
}
