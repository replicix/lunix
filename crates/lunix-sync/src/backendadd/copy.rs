//! Step 4: the bulk copy. Objects go to the bucket in rounds while the volume
//! keeps writing; the barrier (a later commit) carries what is left.
//!
//! # The live set
//!
//! [`LiveSetSource`] is the add's own seam (the engine has no API that names
//! its live objects, F-4): the stack builds a `GcView` from the handles it has
//! and runs `lunix_gc::liveness`, which gives the segments with live extents,
//! the packs a root needs and the sizes. The set is **a superset by
//! construction**: the copy adds every object a FULL of the window
//! `[floor ..= tip]` (the two-level window floor) names (`new_segments`,
//! `map_packs`, the map root's pack, `index_packs`; N-3), because those are
//! what an import of the published
//! chain fetches. A live object the local store no longer has (a compaction
//! removed it since the mark) is a **re-mark** (S-7): the round ends as "not
//! converged" and the next one marks again; an object a window FULL names that
//! is gone is damage ([`AddError::LocalObjectMissing`]), which the holds make
//! impossible.
//!
//! # A round
//!
//! `live_set(with_pins)` and `live_set(without_pins)` give the held figure
//! (peak of the difference). The objects of the first set that this process has
//! not uploaded go up on the bulk lane, ascending by kind (segments, packs,
//! runs), on workers bounded by the client's window and by its in-flight byte
//! budget. Every object is **HEADed first** (a resume, a large object that
//! `put_large` would overwrite, an ambiguous earlier PUT): not found goes up
//! (`put_create`, or `put_large` over the multipart threshold); found with the
//! local size is **proved by content** ([`prove_existing`]) and then counts as
//! done; found with another size is [`AddError::SizeMismatch`]. Size alone is
//! never a proof (M-4b): a clone of the volume has the same uuid, `volume`
//! bytes and id counter. Objects are never read back to verify an upload this
//! process made (the PUT's own answer is the proof).
//!
//! The copy stops when a round uploads less than `barrier_bytes` (64 MiB) or
//! after [`ROUNDS_MAX`] rounds; after the eighth the barrier simply carries a
//! larger delta.
//!
//! # Fence
//!
//! The session polls the authority before every object; a `Fenced` lease ends
//! the round at once (nothing partial is a problem: the PUTs are create-only)
//! and the session re-acquires (N-7) or stops typed.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

use lunix_format::commit::Commit;
use lunix_format::index_run;
use lunix_format::segment::Trailer;
use lunix_format::{CommitSeq, PackId, RunId, SegId};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::Error;
use lunix_s3::{Backend, Created, Lane, LargeBody, ObjectKey, ReadClass};

use super::error::AddError;
use super::points::AddPoints;
use crate::publish::{Local, LocalObjects, ObjRef, MAX_UPLOAD_WORKERS};

/// A round that uploads less than this ends the copy (the plan's number).
pub const BARRIER_BYTES: u64 = 64 << 20;

/// The copy ends after this many rounds whatever they uploaded (the plan's
/// number).
pub const ROUNDS_MAX: u32 = 8;

/// An object up to this size is compared whole by [`prove_existing`]; a larger
/// one by its trailer and footer.
pub const WHOLE_MAX: u64 = 1 << 20;

/// What the volume needs on the bucket, with sizes, as one mark saw it.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct LiveSet {
    /// Segments with live extents, with their file sizes.
    pub segments: BTreeMap<SegId, u64>,
    /// Map packs a root needs.
    pub packs: BTreeMap<PackId, u64>,
    /// Index runs.
    pub runs: BTreeMap<RunId, u64>,
    /// The local tip at the mark.
    pub tip: CommitSeq,
    /// The tip's `chain_floor`.
    pub chain_floor: CommitSeq,
    /// The commits the mark walked as roots (retained FULLs and pins).
    pub roots: BTreeSet<CommitSeq>,
    /// Segments holding the live copy of an entry whose hinted segment no
    /// longer exists and that a durable FULL names (they are in `segments`).
    /// Such a root is published: the bucket's index names the copy. They are
    /// counted and logged by the barrier.
    pub durable_orphans: BTreeSet<SegId>,
    /// What the mark could not settle (see [`Unsettled`]).
    pub unsettled: Unsettled,
}

/// Facts of a mark that forbid publishing the roots it walked: a pending
/// orphan copy (the live copy of an entry whose hinted segment is gone sits in
/// a segment no durable FULL names yet, so a restore to the root could find no
/// named copy) or an entry that resolves to no extent. Either keeps the copy
/// from converging and, at the barrier, refuses the add (retryable: a later
/// FULL names the copy, a later mark resolves the entry).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Unsettled {
    /// Segments the mark holds for a pending orphan copy
    /// (`Liveness::orphan_holds`), or 1 when it ran its hold stage
    /// (`Liveness::hold_ran`) with none recorded.
    pub pending_orphans: u64,
    /// Entries that resolved to no extent (`Liveness::unresolved`).
    pub unresolved: u64,
}

impl Unsettled {
    /// True when the mark settled everything.
    pub fn is_clear(&self) -> bool {
        self.pending_orphans == 0 && self.unresolved == 0
    }
}

impl LiveSet {
    /// The sum of the sizes.
    pub fn total(&self) -> u64 {
        self.segments
            .values()
            .chain(self.packs.values())
            .chain(self.runs.values())
            .fold(0u64, |a, &b| a.saturating_add(b))
    }

    /// Objects in the set.
    pub fn len(&self) -> usize {
        self.segments.len() + self.packs.len() + self.runs.len()
    }

    /// True when the set names nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every object, ascending by kind (segments, packs, runs) and id.
    pub fn objects(&self) -> Vec<ObjRef> {
        let mut v = Vec::with_capacity(self.len());
        v.extend(self.segments.keys().map(|&s| ObjRef::Segment(s)));
        v.extend(self.packs.keys().map(|&p| ObjRef::MapPack(p)));
        v.extend(self.runs.keys().map(|&r| ObjRef::IndexRun(r)));
        v
    }
}

/// The add's view of what is live. The stack implements it with the
/// collector's mark over its own handles.
pub trait LiveSetSource: Send + Sync {
    /// Marks the volume. `with_pins` includes the pin roots (the copy's holds
    /// among them), `false` marks the retained roots alone.
    ///
    /// # Errors
    /// Whatever the mark answers (an unreadable pin or commit fails it).
    fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet>;
}

/// Every object a local FULL of `[from ..= to]` names (the superset of the
/// live set): segments, map packs, the map root's pack, index runs.
///
/// # Errors
/// `Local` for a store or authentication failure.
pub fn named_by_window(
    commits: &dyn CommitStore,
    codec: &dyn CommitCodec,
    from: CommitSeq,
    to: CommitSeq,
) -> Result<BTreeSet<ObjRef>, AddError> {
    let mut out = BTreeSet::new();
    for info in commits.list().map_err(AddError::Local)? {
        if info.seq < from || info.seq > to {
            continue;
        }
        // Deleted between the list and the read: below the chain floor, so no
        // longer part of the chain.
        let bytes = match commits.get(info.seq) {
            Ok(b) => b,
            Err(Error::NotFound { .. }) => continue,
            Err(e) => return Err(AddError::Local(e)),
        };
        let commit = codec
            .open_commit(info.seq, &bytes)
            .map_err(AddError::Local)?;
        if let Commit::Full(f) = commit {
            out.extend(f.new_segments.iter().map(|&s| ObjRef::Segment(s)));
            out.extend(f.map_packs.iter().map(|&p| ObjRef::MapPack(p)));
            out.extend(f.map_root.pack.map(ObjRef::MapPack));
            out.extend(f.index_packs.iter().map(|&r| ObjRef::IndexRun(r)));
        }
    }
    Ok(out)
}

/// The commit numbers of the FULLs of `[from ..= to]` in the local store.
///
/// # Errors
/// `Local` for a store or authentication failure.
pub fn window_fulls(
    commits: &dyn CommitStore,
    codec: &dyn CommitCodec,
    from: CommitSeq,
    to: CommitSeq,
) -> Result<BTreeSet<CommitSeq>, AddError> {
    let mut out = BTreeSet::new();
    for info in commits.list().map_err(AddError::Local)? {
        if info.seq < from || info.seq > to {
            continue;
        }
        let bytes = commits
            .get(info.seq)
            .map_err(|e| window_missing(e, info.seq))?;
        if let Commit::Full(_) = codec
            .open_commit(info.seq, &bytes)
            .map_err(AddError::Local)?
        {
            out.insert(info.seq);
        }
    }
    Ok(out)
}

/// The local tip and the add's window floor: the same two-level floor that
/// `reap::window::PublishRoots` reads (and GC's `keep_floor`). `c1` is the
/// `chain_floor` of the newest FULL at or below the tip; the floor is the least
/// `chain_floor` any FULL of `[c1 ..= tip]` records (R9: the bucket keeps every
/// commit at or above it). The add publishes `[floor ..= tip]`, so a reader of
/// the window finds every commit it reads. A copy of the window's rule (the
/// code is not shared while `reap/window.rs` is outside this milestone's
/// grant), kept equal by `add_window_floor_matches_the_roots_window_and_keep_floor`:
/// the same commits answer the same way, a missing commit is damage, and a
/// DELTA fails the window as `Unsupported`.
///
/// # Errors
/// `Local` (`Corrupt` for a commit of the range that is gone locally;
/// `Unsupported` for a DELTA), `EmptyLocalChain`.
pub fn local_window(
    commits: &dyn CommitStore,
    codec: &dyn CommitCodec,
) -> Result<(CommitSeq, CommitSeq), AddError> {
    let tip = commits
        .tip()
        .map_err(AddError::Local)?
        .ok_or(AddError::EmptyLocalChain)?;
    let mut seq = tip;
    let c1 = loop {
        // The format refuses a FULL whose floor is above itself, so the range
        // `[c1, tip]` below is never empty.
        if let Commit::Full(f) = window_commit(commits, codec, seq)? {
            break f.chain_floor;
        }
        seq = match seq.0.checked_sub(1) {
            Some(prev) => CommitSeq(prev),
            None => return Err(AddError::EmptyLocalChain),
        };
    };
    let mut floor = c1;
    for n in c1.0..=tip.0 {
        if let Commit::Full(f) = window_commit(commits, codec, CommitSeq(n))? {
            floor = floor.min(f.chain_floor);
        }
    }
    Ok((tip, floor))
}

/// One commit of the window from the local store.
fn window_commit(
    commits: &dyn CommitStore,
    codec: &dyn CommitCodec,
    seq: CommitSeq,
) -> Result<Commit, AddError> {
    let bytes = commits.get(seq).map_err(|e| window_missing(e, seq))?;
    match codec.open_commit(seq, &bytes).map_err(AddError::Local)? {
        Commit::Delta(_) => Err(AddError::Local(Error::Unsupported {
            what: "a DELTA commit in the add window",
        })),
        other => Ok(other),
    }
}

/// The error of a read of window commit `seq`. The window floor is two-level
/// (R9): a commit of `[floor, tip]` that is gone locally is damage, whatever
/// part of the window it is in, never a smaller window. Every read of a window
/// commit of the add goes through this one mapping.
pub(super) fn window_missing(e: Error, seq: CommitSeq) -> AddError {
    match e {
        Error::NotFound { .. } => {
            tracing::warn!(
                seq = seq.0,
                "an add window commit is missing from the local store"
            );
            AddError::Local(Error::Corrupt {
                what: "add commit window",
                detail: "a commit of the window is missing from the local store",
            })
        }
        other => AddError::Local(other),
    }
}

fn key_of(obj: ObjRef) -> Result<String, AddError> {
    obj.key().map_err(AddError::Local)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The last `n` bytes of a sealed local object.
fn local_range(local: &Local, range: Range<u64>) -> Result<Vec<u8>, Error> {
    match local {
        Local::Bytes(b) => {
            let (s, e) = (usize::try_from(range.start), usize::try_from(range.end));
            match (s, e) {
                (Ok(s), Ok(e)) => b
                    .get(s..e)
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| Error::invalid("a range past the end of a local object")),
                _ => Err(Error::invalid("a range does not fit")),
            }
        }
        Local::File { path, .. } => {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = std::fs::File::open(path)?;
            f.seek(SeekFrom::Start(range.start))?;
            let n = usize::try_from(range.end.saturating_sub(range.start))
                .map_err(|_| Error::invalid("a range does not fit"))?;
            let mut buf = vec![0u8; n];
            f.read_exact(&mut buf)?;
            Ok(buf)
        }
    }
}

/// Proves that the bucket's object `obj` of size `len` **is** the local one:
/// compared whole up to [`WHOLE_MAX`], else by its tail. The tail of a segment
/// or map pack is the footer envelope and the 64-byte trailer (the footer lists
/// every extent; the trailer carries the id and the extent count), the tail of
/// an index run is its trailer (`run_hash` is BLAKE3 of everything before it).
/// The caller has compared the sizes already.
///
/// # Errors
/// [`AddError::ForeignObject`] when the bytes differ, `Local` for a local read
/// or a local object whose trailer does not parse (the local object is
/// damaged: nothing is proved against it), `Store` for the bucket's answer.
pub fn prove_existing(
    backend: &Backend,
    key: &ObjectKey,
    obj: ObjRef,
    local: &Local,
) -> Result<(), AddError> {
    let len = local.len();
    let differs = || AddError::ForeignObject {
        key: key.rel().to_owned(),
    };
    if len <= WHOLE_MAX {
        let got = backend.get(key, len).map_err(AddError::Store)?;
        let mine = local_range(local, 0..len).map_err(AddError::Local)?;
        return if got.body.as_ref() == mine.as_slice() {
            Ok(())
        } else {
            Err(differs())
        };
    }
    let trailer_len =
        u64::try_from(index_run::TRAILER_LEN).expect("a trailer's length is a few dozen bytes");
    let tail = match obj {
        ObjRef::IndexRun(_) => trailer_len,
        ObjRef::Segment(_) | ObjRef::MapPack(_) | ObjRef::Evidence(_) => {
            let t = local_range(local, len.saturating_sub(trailer_len)..len)
                .map_err(AddError::Local)?;
            let trailer = Trailer::decode(&t).map_err(|e| AddError::Local(e.into()))?;
            u64::from(trailer.footer_len).saturating_add(trailer_len)
        }
    };
    let start = len.saturating_sub(tail);
    let mine = local_range(local, start..len).map_err(AddError::Local)?;
    let theirs = backend
        .get_range(key, start..len, ReadClass::Gc)
        .map_err(AddError::Store)?;
    if theirs.as_ref() == mine.as_slice() {
        Ok(())
    } else {
        Err(differs())
    }
}

/// What a round needs besides the copier's own state.
pub(crate) struct RoundEnv<'a> {
    pub(crate) data: &'a Backend,
    pub(crate) local: &'a dyn LocalObjects,
    pub(crate) points: &'a dyn AddPoints,
    /// True once the lease is fenced: polled before every object.
    pub(crate) fenced: &'a (dyn Fn() -> bool + Sync),
}

/// How a round ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RoundEnd {
    /// Every object is on the bucket. `remark`: an object of the mark was gone
    /// locally, so the round does not count as converged.
    Complete {
        /// A mark is stale.
        remark: bool,
    },
    /// The lease was fenced: the round stopped, the objects done stay done.
    Fenced,
}

/// One round's numbers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RoundReport {
    pub(crate) end: RoundEnd,
    /// Bytes this process PUT (objects it only proved are not counted).
    pub(crate) uploaded: u64,
    /// The first object of the mark that the local store no longer has (the
    /// round's re-mark; at the barrier it is damage).
    pub(crate) gone: Option<ObjRef>,
}

/// Bytes read and in flight at once (the client's `upload_inflight_max`): a
/// worker waits for room, but one object always goes alone.
struct Budget {
    max: u64,
    used: Mutex<u64>,
    room: Condvar,
}

impl Budget {
    fn take(&self, n: u64) -> u64 {
        let want = n.min(self.max);
        let mut used = lock(&self.used);
        while *used != 0 && used.saturating_add(want) > self.max {
            used = self.room.wait(used).unwrap_or_else(|p| p.into_inner());
        }
        *used = used.saturating_add(want);
        want
    }

    fn give(&self, n: u64) {
        let mut used = lock(&self.used);
        *used = used.saturating_sub(n);
        self.room.notify_all();
    }
}

/// An object of a round: where it came from decides what its absence means.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Item {
    obj: ObjRef,
    /// A FULL of the window names it: absent is damage, not a re-mark.
    named: bool,
}

/// What one object came to.
enum Done {
    /// PUT by this process.
    Uploaded(u64),
    /// Already there and proved by content.
    Proved,
    /// Not in the local store any more (outside the window's names).
    Gone,
}

/// The copier of one session: the objects this process has put on the bucket
/// (never verified by reading back) and the rounds so far.
#[derive(Debug, Default)]
pub(crate) struct Copier {
    done: HashSet<ObjRef>,
    rounds: u32,
}

impl Copier {
    /// Rounds that completed (a fenced or failed one does not count; the
    /// barrier's delta is not one).
    pub(crate) fn rounds(&self) -> u32 {
        self.rounds
    }

    /// The first object of the upload set (`live` and `named`) this process
    /// has not put on the bucket or proved there, if any.
    pub(crate) fn first_missing(&self, live: &LiveSet, named: &BTreeSet<ObjRef>) -> Option<ObjRef> {
        live.objects()
            .into_iter()
            .chain(named.iter().copied())
            .filter(|o| !self.done.contains(o))
            .min()
    }

    /// Runs one round over `live` and `named`.
    ///
    /// # Errors
    /// The first error of any object, typed; objects completed before it stay
    /// done, so the retry continues where this stopped.
    pub(crate) fn round(
        &mut self,
        env: &RoundEnv<'_>,
        live: &LiveSet,
        named: &BTreeSet<ObjRef>,
    ) -> Result<RoundReport, AddError> {
        let report = self.upload(env, live, named)?;
        if matches!(report.end, RoundEnd::Complete { .. }) {
            self.rounds = self.rounds.saturating_add(1);
        }
        Ok(report)
    }

    /// The barrier's last delta: the same upload as a round, which does not
    /// count as one (the eight-round rule is about the copy).
    ///
    /// # Errors
    /// As [`round`](Self::round).
    pub(crate) fn delta(
        &mut self,
        env: &RoundEnv<'_>,
        live: &LiveSet,
        named: &BTreeSet<ObjRef>,
    ) -> Result<RoundReport, AddError> {
        self.upload(env, live, named)
    }

    fn upload(
        &mut self,
        env: &RoundEnv<'_>,
        live: &LiveSet,
        named: &BTreeSet<ObjRef>,
    ) -> Result<RoundReport, AddError> {
        let mut items: Vec<Item> = Vec::new();
        let mut seen = HashSet::new();
        for obj in live.objects() {
            if seen.insert(obj) {
                items.push(Item {
                    obj,
                    named: named.contains(&obj),
                });
            }
        }
        for &obj in named {
            if seen.insert(obj) {
                items.push(Item { obj, named: true });
            }
        }
        // Ascending by kind: segments, packs, runs (ObjRef's order), then id.
        items.sort_by_key(|i| i.obj);
        items.retain(|i| !self.done.contains(&i.obj));

        let cfg = env.data.asynch().config();
        let workers = cfg
            .window_max
            .clamp(1, MAX_UPLOAD_WORKERS)
            .min(items.len().max(1));
        let budget = Budget {
            max: cfg.upload_inflight_max.max(1),
            used: Mutex::new(0),
            room: Condvar::new(),
        };
        let threshold = cfg.multipart_threshold;
        let queue = Mutex::new(VecDeque::from(items));
        let finished: Mutex<Vec<(ObjRef, Done)>> = Mutex::new(Vec::new());
        let first_error: Mutex<Option<AddError>> = Mutex::new(None);
        let stop = AtomicBool::new(false);
        let fenced = AtomicBool::new(false);
        let uploaded = AtomicU64::new(0);

        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    if (env.fenced)() {
                        fenced.store(true, Ordering::SeqCst);
                        stop.store(true, Ordering::SeqCst);
                        return;
                    }
                    let Some(item) = lock(&queue).pop_front() else {
                        return;
                    };
                    match one(env, &budget, threshold, item) {
                        Ok(done) => {
                            if let Done::Uploaded(n) = &done {
                                uploaded.fetch_add(*n, Ordering::SeqCst);
                            }
                            lock(&finished).push((item.obj, done));
                        }
                        Err(e) => {
                            let mut slot = lock(&first_error);
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            stop.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                });
            }
        });

        let mut remark = false;
        let mut gone = None;
        for (obj, done) in lock(&finished).drain(..) {
            match done {
                Done::Uploaded(_) | Done::Proved => {
                    self.done.insert(obj);
                }
                Done::Gone => {
                    remark = true;
                    gone = Some(gone.map_or(obj, |g: ObjRef| g.min(obj)));
                }
            }
        }
        if let Some(e) = lock(&first_error).take() {
            return Err(e);
        }
        let uploaded = uploaded.load(Ordering::SeqCst);
        if fenced.load(Ordering::SeqCst) {
            return Ok(RoundReport {
                end: RoundEnd::Fenced,
                uploaded,
                gone,
            });
        }
        Ok(RoundReport {
            end: RoundEnd::Complete { remark },
            uploaded,
            gone,
        })
    }
}

/// One object: size, HEAD, then PUT or proof. `copy.after_object` follows an
/// object that is on the bucket.
fn one(env: &RoundEnv<'_>, budget: &Budget, threshold: u64, item: Item) -> Result<Done, AddError> {
    let obj = item.obj;
    let rel = key_of(obj)?;
    let len = match env.local.len(obj) {
        Ok(l) => l,
        Err(Error::NotFound { .. }) if !item.named => return Ok(Done::Gone),
        Err(Error::NotFound { .. }) => return Err(AddError::LocalObjectMissing { key: rel }),
        Err(e) => return Err(AddError::Local(e)),
    };
    let key = env.data.volume_key(&rel).map_err(AddError::Store)?;
    let held = budget.take(len);
    let out = put_or_prove(env, &key, item, len, threshold, &rel);
    budget.give(held);
    let done = out?;
    point!(env.points, "copy.after_object")?;
    Ok(done)
}

/// Opens a local object. `Ok(None)`: it vanished since `len` and no FULL of
/// the window names it (a collector or a compaction took it: a re-mark, S-7,
/// review 28 M3); one the window names is damage.
fn open_local(env: &RoundEnv<'_>, item: Item, rel: &str) -> Result<Option<Local>, AddError> {
    match env.local.open(item.obj) {
        Ok(l) => Ok(Some(l)),
        Err(Error::NotFound { .. }) if !item.named => Ok(None),
        Err(Error::NotFound { .. }) => Err(AddError::LocalObjectMissing {
            key: rel.to_owned(),
        }),
        Err(e) => Err(AddError::Local(e)),
    }
}

fn put_or_prove(
    env: &RoundEnv<'_>,
    key: &ObjectKey,
    item: Item,
    len: u64,
    threshold: u64,
    rel: &str,
) -> Result<Done, AddError> {
    let obj = item.obj;
    let size_checked = |remote: u64| {
        if remote == len {
            Ok(())
        } else {
            Err(AddError::SizeMismatch {
                key: rel.to_owned(),
                local: len,
                remote,
            })
        }
    };
    match env.data.head(key) {
        Ok(info) => {
            size_checked(info.size)?;
            let Some(local) = open_local(env, item, rel)? else {
                return Ok(Done::Gone);
            };
            prove_existing(env.data, key, obj, &local)?;
            return Ok(Done::Proved);
        }
        Err(Error::NotFound { .. }) => {}
        Err(e) => return Err(AddError::Store(e)),
    }
    let Some(local) = open_local(env, item, rel)? else {
        return Ok(Done::Gone);
    };
    if local.len() != len {
        return Err(AddError::Invariant {
            what: "a local object changed size while it was copied",
        });
    }
    let created = match local {
        Local::Bytes(b) if len <= threshold => env.data.put_create(key, b, Lane::Bulk),
        Local::Bytes(b) => env.data.put_large(key, LargeBody::Bytes(b), len),
        Local::File { path, .. } => env.data.put_large(key, LargeBody::File(path), len),
    }
    .map_err(AddError::Store)?;
    match created {
        Created::Created => Ok(Done::Uploaded(len)),
        // Landed since the HEAD (an ambiguous earlier attempt, or someone
        // else): the same proof as a found object.
        Created::Exists { size } => {
            size_checked(size)?;
            let Some(local) = open_local(env, item, rel)? else {
                return Ok(Done::Gone);
            };
            prove_existing(env.data, key, obj, &local)?;
            Ok(Done::Proved)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_missing_names_the_least_object_not_on_the_bucket() {
        let seg = |n| ObjRef::Segment(lunix_format::ObjId::from_raw(n).expect("id"));
        let mut live = LiveSet::default();
        live.segments
            .insert(lunix_format::ObjId::from_raw(2).expect("id"), 1);
        let named: BTreeSet<ObjRef> = [seg(1), seg(3)].into_iter().collect();
        let mut c = Copier::default();
        assert_eq!(c.first_missing(&live, &named), Some(seg(1)));
        c.done.insert(seg(1));
        assert_eq!(c.first_missing(&live, &named), Some(seg(2)));
        c.done.extend([seg(2), seg(3)]);
        assert_eq!(c.first_missing(&live, &named), None);
    }
}
