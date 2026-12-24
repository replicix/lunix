//! A minimal rig for the collector tests of M14 run C: the phase 1 `Vol`
//! with a remote half over fakes of every port (reaper, tier, HEAD, lease,
//! commit kinds). Run F's fault store and oracle recount extend it.
#![allow(dead_code)]

#[path = "../common/mod.rs"]
pub mod common;

pub mod compact;
pub mod fault;
pub mod gate;
pub mod index_double;
pub mod oracle;
pub mod volume;
pub mod world;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, Hint, ObjId, PackId, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::commits::Probe;
use lunix_gc::remote::config::{RemoteConfig, RemoteGetRate};
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::gate::Authority;
use lunix_gc::remote::half::DedupProof;
use lunix_gc::remote::half::{HalfParts, RemoteGc};
use lunix_gc::remote::ports::{
    Asked, AuthorityRead, Gen, HeadAnswer, Heads, KindAnswer, KindReads, LocalSide, ObjHead,
    OwnEpoch, RepairAnswer, RepairSink, Sender, Settle, Settled, SourceAnswer, SourceReads,
    SubmitFail, Unsent, WindowFacts,
};
use lunix_gc::remote::queue::key_of;
use lunix_gc::Gc;
use lunix_iface::gc::RemoteKey;
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::SegmentStore;
use lunix_iface::{Error, Result};

pub use common::Vol;

/// The remote grace of the rig: longer than the volume's `GRACE` (60 s).
pub const REMOTE_GRACE: Duration = Duration::from_secs(240);

/// The remote grace floor of the rig (the wiring's shared function in a
/// shipped build). Longer than the rig's grace, so that the not-before time
/// still lies ahead when the first verdict of a restarted collector comes.
pub const REPAIR_FLOOR: Duration = Duration::from_secs(600);

/// What the fake publisher answers a repair.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RepairMode {
    /// Not done (the publisher is busy or not there).
    #[default]
    Pending,
    /// PUTs the object into the bucket at its local size and answers `Done`
    /// (from the first ask after the not-before time).
    PutDone,
    /// `Done` without touching the bucket.
    Done,
    /// The object cannot be repaired.
    Lost,
}

/// How the fake reaper settles a key on `pump`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    Deleted,
    AlreadyGone,
    Ambiguous,
    Unsent,
    /// The bucket's own answer (`FaultStore`: a script of faults).
    Store,
}

#[derive(Default)]
struct Inner {
    authority: Option<Authority>,
    window: Option<WindowFacts>,
    listed: bool,
    queue: VecDeque<RemoteKey>,
    settled: Vec<Settled>,
    /// Every key a DELETE was "sent" for, in order.
    sent: Vec<String>,
    epoch: u64,
    kinds: BTreeMap<u64, Probe>,
    kind_errors: BTreeSet<u64>,
    heads: BTreeMap<u64, HeadAnswer>,
    head_requests: Vec<u64>,
    cleared: Vec<ObjectRef>,
    clear_refused: bool,
    forgotten: Vec<ObjectRef>,
    cancelled: BTreeSet<String>,
    on_wire: BTreeSet<String>,
    settled_elsewhere: Vec<String>,
    kind_asked: BTreeSet<u64>,
    kind_requests: Vec<u64>,
    bucket_commits: Option<BTreeSet<u64>>,
    window_reads: u64,
    fail_unlink: BTreeSet<u64>,
    mute_kinds: bool,
    listed_script: VecDeque<bool>,
    unlinked: Vec<u64>,
    submit_fail: Option<SubmitFail>,
    /// A HEAD nobody scripted is answered from the bucket's object set.
    heads_from_bucket: bool,
    /// Commit kinds are answered from the bucket's object set (49 S3).
    kinds_from_bucket: bool,
    head_unanswered: BTreeSet<u64>,
    cancels: u64,
    remote_only: BTreeSet<u64>,
    kinds_closed: bool,
    heads_closed: bool,
    /// Every ranged read asked for, in order: the source and its groups.
    source_requests: Vec<(u64, Vec<Vec<Hint>>)>,
    /// Requests whose answer was not taken yet.
    source_pending: BTreeMap<u64, Vec<Vec<Hint>>>,
    source_closed: bool,
    /// The next `take`s that answer nothing yet (the bytes are on their way).
    source_hold: u32,
    /// The next `request`s refused as `Full`.
    source_full: u32,
    /// Sources whose request was forgotten, in order.
    source_forgets: Vec<u64>,
    /// What the tier "fetched" is the spans asked for times this (1: exact).
    source_fetch_factor: u64,
    /// Answers one result too few (a port fault).
    source_short: bool,
    /// Answers taken so far.
    source_answers: u64,
    /// The progress counter of the port; it grows on every take that holds
    /// when `source_progress_on_hold` is set (a slow bucket that is alive).
    source_progress: u64,
    source_progress_on_hold: bool,
    /// Bytes of reads that were forgotten while pending (they ran anyway).
    source_dropped: u64,
    /// Sources whose read fails with this kind.
    source_fail: BTreeMap<u64, lunix_iface::ErrorKind>,
    /// Rewrites the bytes the bucket serves (a tampered or swapped extent).
    source_rewrite: Option<SourceRewrite>,
    /// The clock the fake stamps settles with (the volume's).
    clock: Option<Arc<dyn lunix_iface::clock::Clock>>,
    /// What the fake publisher answers a repair.
    repair_mode: RepairMode,
    /// Every repair ask: the key, the generation and the not-before time.
    repair_asks: Vec<(String, Gen, Duration)>,
    /// Every HEAD ask of the repair: the key and the clock when it was asked.
    head_asks: Vec<(String, Duration)>,
    /// The next HEAD answers, before the bucket's own.
    head_script: VecDeque<ObjHead>,
    /// Every HEAD of the repair fails while set.
    head_fail: bool,
    /// The repaired objects, with the generation they were repaired for.
    repaired: BTreeMap<String, Gen>,
}

/// What a test makes of the bytes of one extent before the fake serves it.
pub type SourceRewrite = Arc<dyn Fn(&Hint, Vec<u8>) -> Vec<u8> + Send + Sync>;

/// The fake world behind every port of the half.
pub struct Fake {
    inner: Mutex<Inner>,
    store: lunix_testkit::MemStore,
    bucket: Arc<fault::FaultStore>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Fake {
    fn new(store: lunix_testkit::MemStore) -> Arc<Self> {
        Self::with_bucket(store, fault::FaultStore::new(), 1)
    }

    /// An owner of lease epoch `epoch` over `store`, on the shared `bucket`.
    pub fn with_bucket(
        store: lunix_testkit::MemStore,
        bucket: Arc<fault::FaultStore>,
        epoch: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                authority: Some(Authority::Confirmed),
                listed: true,
                epoch,
                ..Inner::default()
            }),
            store,
            bucket,
        })
    }

    /// The bucket this owner sends to.
    pub fn bucket(&self) -> &Arc<fault::FaultStore> {
        &self.bucket
    }

    /// Commit-kind probes are answered from the bucket's object set: a key
    /// that is not there is `Gone`, a key with no recorded kind is `Failed`
    /// (never a default `Full`), and only the kinds the test set are `Known`.
    pub fn answer_kinds_from_bucket(&self, on: bool) {
        lock(&self.inner).kinds_from_bucket = on;
    }

    /// A HEAD that nobody scripted is answered from the bucket's own object
    /// set (the fault store), as the bucket would.
    pub fn answer_heads_from_bucket(&self, on: bool) {
        lock(&self.inner).heads_from_bucket = on;
    }

    /// The lease epoch of this owner's token.
    pub fn token_epoch(&self) -> u64 {
        lock(&self.inner).epoch
    }

    /// Marks a segment as evicted: its unlink frees no local bytes.
    pub fn set_remote_only(&self, seg: SegId) {
        lock(&self.inner).remote_only.insert(seg.raw());
    }

    /// What a dead process loses: the queue and the answers nobody took.
    pub fn forget_inflight(&self) {
        let mut g = lock(&self.inner);
        g.queue.clear();
        g.settled.clear();
    }

    /// How many queued keys the collector cancelled before they were sent.
    pub fn cancels(&self) -> u64 {
        lock(&self.inner).cancels
    }

    /// The clock settles are stamped with.
    pub fn set_clock(&self, clock: Arc<dyn lunix_iface::clock::Clock>) {
        lock(&self.inner).clock = Some(clock);
    }

    /// What the fake publisher answers a repair.
    pub fn set_repair(&self, mode: RepairMode) {
        lock(&self.inner).repair_mode = mode;
    }

    /// Every repair ask so far: the key, the generation, the not-before time.
    pub fn repair_asks(&self) -> Vec<(String, Gen, Duration)> {
        lock(&self.inner).repair_asks.clone()
    }

    /// Every HEAD ask of the repair so far, with the clock at the ask.
    pub fn head_asks(&self) -> Vec<(String, Duration)> {
        lock(&self.inner).head_asks.clone()
    }

    /// Every HEAD of the repair fails (an error, not an answer) while set.
    pub fn fail_repair_heads(&self, on: bool) {
        lock(&self.inner).head_fail = on;
    }

    /// The next HEAD answers of the repair, in order, before the bucket's.
    pub fn script_heads(&self, answers: &[ObjHead]) {
        lock(&self.inner).head_script = answers.iter().copied().collect();
    }

    pub fn set_authority(&self, a: Authority) {
        lock(&self.inner).authority = Some(a);
    }

    pub fn set_window(&self, w: Option<WindowFacts>) {
        lock(&self.inner).window = w;
    }

    pub fn set_listed(&self, on: bool) {
        lock(&self.inner).listed = on;
    }

    pub fn set_kind(&self, seq: u64, p: Probe) {
        lock(&self.inner).kinds.insert(seq, p);
    }

    pub fn fail_kind(&self, seq: u64, on: bool) {
        let mut g = lock(&self.inner);
        if on {
            g.kind_errors.insert(seq);
        } else {
            g.kind_errors.remove(&seq);
        }
    }

    pub fn set_head(&self, seg: SegId, a: HeadAnswer) {
        lock(&self.inner).heads.insert(seg.raw(), a);
    }

    pub fn head_requests(&self) -> Vec<u64> {
        lock(&self.inner).head_requests.clone()
    }

    pub fn refuse_clear(&self, on: bool) {
        lock(&self.inner).clear_refused = on;
    }

    pub fn fail_submit(&self, f: Option<SubmitFail>) {
        lock(&self.inner).submit_fail = f;
    }

    /// Keys queued for the reaper and not yet pumped.
    pub fn queued(&self) -> Vec<String> {
        lock(&self.inner)
            .queue
            .iter()
            .map(|k| k.as_str().to_owned())
            .collect()
    }

    /// Keys a DELETE was sent for (any outcome but unsent).
    pub fn sent(&self) -> Vec<String> {
        lock(&self.inner).sent.clone()
    }

    pub fn in_bucket(&self, key: &str) -> bool {
        self.bucket.has(key)
    }

    pub fn put_in_bucket(&self, key: &str) {
        self.bucket.put(key, 1);
    }

    pub fn cleared(&self) -> Vec<ObjectRef> {
        lock(&self.inner).cleared.clone()
    }

    pub fn forgotten(&self) -> Vec<ObjectRef> {
        lock(&self.inner).forgotten.clone()
    }

    /// Keys the collector told the reaper were closed elsewhere (RC14).
    pub fn settled_elsewhere(&self) -> Vec<String> {
        lock(&self.inner).settled_elsewhere.clone()
    }

    /// Marks every queued key as on the wire: a cancel can no longer win.
    pub fn put_on_wire(&self) {
        let mut g = lock(&self.inner);
        let keys: Vec<String> = g.queue.iter().map(|k| k.as_str().to_owned()).collect();
        g.on_wire.extend(keys);
    }

    /// The bucket's commit objects are the store's now; a commit key it
    /// deletes leaves the set, and a kind read of an absent one is `Gone`.
    pub fn mirror_commits(&self) {
        use lunix_iface::store::CommitStore;
        let seqs: BTreeSet<u64> = CommitStore::list(&self.store)
            .expect("commits")
            .into_iter()
            .map(|c| c.seq.0)
            .collect();
        lock(&self.inner).bucket_commits = Some(seqs);
    }

    pub fn drop_from_bucket(&self, seq: u64) {
        if let Some(set) = &mut lock(&self.inner).bucket_commits {
            set.remove(&seq);
        }
    }

    /// The commit kinds asked for since the last call.
    pub fn take_kind_requests(&self) -> Vec<u64> {
        std::mem::take(&mut lock(&self.inner).kind_requests)
    }

    /// The unlink of `seg` fails (a host error) until switched off.
    pub fn fail_unlink(&self, seg: SegId, on: bool) {
        let mut g = lock(&self.inner);
        if on {
            g.fail_unlink.insert(seg.raw());
        } else {
            g.fail_unlink.remove(&seg.raw());
        }
    }

    /// The commit-kind thread is gone: every request is `Closed` (S14).
    pub fn close_kinds(&self, on: bool) {
        lock(&self.inner).kinds_closed = on;
    }

    /// The HEAD thread is gone: every request is `Closed` (S14).
    pub fn close_heads(&self, on: bool) {
        lock(&self.inner).heads_closed = on;
    }

    /// Every ranged read of compaction, in order: the source and its merged
    /// groups.
    pub fn source_requests(&self) -> Vec<(u64, Vec<Vec<Hint>>)> {
        lock(&self.inner).source_requests.clone()
    }

    /// A held answer counts as progress (a slow bucket that is alive).
    pub fn progress_while_held(&self, on: bool) {
        lock(&self.inner).source_progress_on_hold = on;
    }

    /// Answers of the source thread taken so far.
    pub fn source_answers(&self) -> u64 {
        lock(&self.inner).source_answers
    }

    /// The port answers one result fewer than it was asked for.
    pub fn short_source(&self, on: bool) {
        lock(&self.inner).source_short = on;
    }

    /// The next `n` takes answer nothing: the fetch stays in flight.
    pub fn hold_source(&self, n: u32) {
        lock(&self.inner).source_hold = n;
    }

    /// The next `n` requests are refused as full.
    pub fn full_source(&self, n: u32) {
        lock(&self.inner).source_full = n;
    }

    /// Requests not answered and not forgotten.
    pub fn source_pending(&self) -> usize {
        lock(&self.inner).source_pending.len()
    }

    /// Sources whose request was forgotten.
    pub fn source_forgets(&self) -> Vec<u64> {
        lock(&self.inner).source_forgets.clone()
    }

    /// The bytes the fake says it fetched for a request: its spans times
    /// `factor` (the tier may fetch more than the plan).
    pub fn set_source_fetch_factor(&self, factor: u64) {
        lock(&self.inner).source_fetch_factor = factor;
    }

    /// The ranged-read thread is gone: every request is `Closed`.
    pub fn close_source(&self, on: bool) {
        lock(&self.inner).source_closed = on;
    }

    /// The read of `seg` fails with `kind`, until `None`.
    pub fn fail_source(&self, seg: SegId, kind: Option<lunix_iface::ErrorKind>) {
        let mut g = lock(&self.inner);
        match kind {
            Some(k) => {
                g.source_fail.insert(seg.raw(), k);
            }
            None => {
                g.source_fail.remove(&seg.raw());
            }
        }
    }

    /// The bytes the bucket serves are rewritten by `f` (or not, with `None`).
    pub fn rewrite_source(&self, f: Option<SourceRewrite>) {
        lock(&self.inner).source_rewrite = f;
    }

    /// Kinds asked for and not taken yet.
    pub fn kinds_unread(&self) -> usize {
        lock(&self.inner).kind_asked.len()
    }

    /// The kind reads never answer (a bucket that is down).
    pub fn mute_kinds(&self, on: bool) {
        lock(&self.inner).mute_kinds = on;
    }

    /// How many times the collector read the window.
    pub fn window_reads(&self) -> u64 {
        lock(&self.inner).window_reads
    }

    /// The answers of `commits_listed`, one per call, before it settles on
    /// the plain flag.
    pub fn script_listed(&self, answers: &[bool]) {
        lock(&self.inner).listed_script = answers.iter().copied().collect();
    }

    pub fn unlinked(&self) -> Vec<u64> {
        lock(&self.inner).unlinked.clone()
    }

    /// Settles every queued key by `policy` (the reaper's thread). A key
    /// whose flag was set before it was on the wire settles
    /// `Unsent(Cancelled)`, as the real reaper's worker does; a key already on
    /// the wire settles by the policy whatever the flag.
    pub fn pump(&self, policy: Policy) -> usize {
        self.pump_where(policy, |_| true)
    }

    /// As [`pump`](Self::pump), for the queued keys `take` accepts; the
    /// others stay queued.
    pub fn pump_where(&self, policy: Policy, take: impl Fn(&str) -> bool) -> usize {
        let mut g = lock(&self.inner);
        let mut n = 0;
        let mut kept = VecDeque::new();
        while let Some(key) = g.queue.pop_front() {
            if !take(key.as_str()) {
                kept.push_back(key);
                continue;
            }
            n += 1;
            let name = key.as_str().to_owned();
            let cancelled = g.cancelled.remove(&name);
            let wired = g.on_wire.remove(&name);
            let settle = if cancelled && !wired {
                Settle::Unsent(Unsent::Cancelled)
            } else {
                match policy {
                    Policy::Deleted => {
                        g.sent.push(name.clone());
                        self.bucket.remove(&name);
                        if let Some(seq) = name
                            .strip_prefix("commits/")
                            .and_then(|h| u64::from_str_radix(h, 16).ok())
                        {
                            if let Some(set) = &mut g.bucket_commits {
                                set.remove(&seq);
                            }
                        }
                        Settle::Deleted
                    }
                    Policy::AlreadyGone => {
                        g.sent.push(name.clone());
                        Settle::AlreadyGone
                    }
                    Policy::Ambiguous => {
                        g.sent.push(name.clone());
                        Settle::Ambiguous
                    }
                    Policy::Unsent => Settle::Unsent(Unsent::Fence),
                    Policy::Store => {
                        g.sent.push(name.clone());
                        match self.bucket.delete(&name) {
                            fault::Deleted::Applied => Settle::Deleted,
                            fault::Deleted::Missing => Settle::AlreadyGone,
                            fault::Deleted::Ambiguous => Settle::Ambiguous,
                        }
                    }
                }
            };
            let settled_at = g.clock.as_ref().map_or(Duration::ZERO, |c| c.monotonic());
            g.settled.push(Settled {
                key,
                settle,
                settled_at,
            });
        }
        g.queue = kept;
        n
    }
}

/// The key of an object, as the bucket names it.
fn key_str(obj: ObjectRef) -> String {
    key_of(obj).expect("key").as_str().to_owned()
}

impl Fake {
    /// The local size of a segment or pack, as the volume's store lists it.
    fn local_size(&self, obj: ObjectRef) -> Option<u64> {
        match obj {
            ObjectRef::Segment(s) => SegmentStore::list(&self.store)
                .ok()?
                .into_iter()
                .find(|i| i.seg == s)
                .map(|i| i.size_bytes),
            ObjectRef::Pack(p) => lunix_iface::store::PackRead::list_packs(&self.store)
                .ok()?
                .into_iter()
                .find(|i| i.pack == p)
                .map(|i| i.size_bytes),
            ObjectRef::Run(_) | ObjectRef::Commit(_) => None,
        }
    }

    fn now(&self) -> Duration {
        lock(&self.inner)
            .clock
            .as_ref()
            .map_or(Duration::ZERO, |c| c.monotonic())
    }
}

impl RepairSink for Fake {
    fn repair(&self, obj: ObjectRef, gen: Gen, not_before: Duration) -> RepairAnswer {
        let key = key_str(obj);
        let now = self.now();
        let size = self.local_size(obj);
        let mut g = lock(&self.inner);
        g.repair_asks.push((key.clone(), gen, not_before));
        if now < not_before {
            return RepairAnswer::Pending;
        }
        match g.repair_mode {
            RepairMode::Pending => RepairAnswer::Pending,
            RepairMode::Lost => RepairAnswer::Lost,
            RepairMode::Done => {
                g.repaired.insert(key, gen);
                RepairAnswer::Done
            }
            RepairMode::PutDone => {
                if g.repaired.get(&key) == Some(&gen) {
                    return RepairAnswer::Done;
                }
                let Some(size) = size else {
                    return RepairAnswer::Lost;
                };
                g.repaired.insert(key.clone(), gen);
                drop(g);
                self.bucket.put(&key, size);
                RepairAnswer::Done
            }
        }
    }

    fn withdraw(&self, obj: ObjectRef, gen: Gen) {
        let key = key_str(obj);
        let mut g = lock(&self.inner);
        if g.repaired.get(&key) == Some(&gen) {
            g.repaired.remove(&key);
        }
    }

    fn head_object(&self, obj: ObjectRef, not_before: Duration) -> ObjHead {
        let key = key_str(obj);
        let now = self.now();
        let mut g = lock(&self.inner);
        g.head_asks.push((key.clone(), now));
        if now < not_before {
            return ObjHead::Pending;
        }
        if g.head_fail {
            return ObjHead::Failed;
        }
        if let Some(a) = g.head_script.pop_front() {
            return a;
        }
        drop(g);
        match self.bucket.size_of(&key) {
            Some(n) => ObjHead::Present(n),
            None => ObjHead::Absent,
        }
    }
}

impl OwnEpoch for Fake {
    fn epoch(&self) -> Epoch {
        Epoch(lock(&self.inner).epoch)
    }
}

impl AuthorityRead for Fake {
    fn authority(&self) -> Authority {
        lock(&self.inner).authority.unwrap_or(Authority::NoToken)
    }

    fn window(&self) -> Option<WindowFacts> {
        let mut g = lock(&self.inner);
        g.window_reads += 1;
        g.window
    }

    fn commits_listed(&self) -> bool {
        let mut g = lock(&self.inner);
        match g.listed_script.pop_front() {
            Some(b) => b,
            None => g.listed && self.bucket.list("commits/").is_some(),
        }
    }
}

impl Sender for Fake {
    fn submit(&self, key: &RemoteKey) -> std::result::Result<(), SubmitFail> {
        // M17 A2c (P4): every DELETE of every kind (segment, pack, run, commit
        // batch) reaches the reaper through here, and the tenure record is
        // durable before the first one.
        assert!(
            lunix_iface::store::GcStateStore::backend_tenure(&self.store)
                .expect("the tenure record reads"),
            "a DELETE of {} was submitted before the tenure record",
            key.as_str()
        );
        let mut g = lock(&self.inner);
        if let Some(f) = g.submit_fail {
            return Err(f);
        }
        if g.queue.contains(key) {
            return Err(SubmitFail::Busy);
        }
        g.queue.push_back(key.clone());
        Ok(())
    }

    fn cancel(&self, key: &RemoteKey) {
        let mut g = lock(&self.inner);
        if g.queue.contains(key) {
            g.cancelled.insert(key.as_str().to_owned());
            g.cancels += 1;
        }
    }

    fn settled_elsewhere(&self, key: &RemoteKey) {
        lock(&self.inner)
            .settled_elsewhere
            .push(key.as_str().to_owned());
    }

    fn drain(&self) -> Vec<Settled> {
        std::mem::take(&mut lock(&self.inner).settled)
    }

    fn is_closed(&self) -> bool {
        false
    }
}

impl LocalSide for Fake {
    fn unlink_segment(&self, seg: SegId) -> Result<u64> {
        let remote_only = {
            let mut g = lock(&self.inner);
            if g.fail_unlink.contains(&seg.raw()) {
                return Err(Error::Io(std::io::Error::other("injected unlink error")));
            }
            g.unlinked.push(seg.raw());
            g.remote_only.contains(&seg.raw())
        };
        let n = SegmentStore::delete(&self.store, seg)?;
        // An evicted segment has no local bytes: `unlink_local` frees 0.
        Ok(if remote_only { 0 } else { n })
    }

    fn clear_segment_mark(&self, seg: SegId) -> bool {
        let mut g = lock(&self.inner);
        if g.clear_refused {
            return false;
        }
        g.cleared.push(ObjectRef::Segment(seg));
        true
    }

    fn clear_pack_mark(&self, pack: PackId) -> bool {
        let mut g = lock(&self.inner);
        if g.clear_refused {
            return false;
        }
        g.cleared.push(ObjectRef::Pack(pack));
        true
    }

    fn forget_scanned(&self, obj: ObjectRef) {
        lock(&self.inner).forgotten.push(obj);
    }
}

impl Heads for Fake {
    fn request(&self, seg: SegId) -> Asked {
        let mut g = lock(&self.inner);
        if g.heads_closed {
            return Asked::Closed;
        }
        g.head_requests.push(seg.raw());
        g.head_unanswered.insert(seg.raw());
        Asked::Taken
    }

    fn take(&self, seg: SegId) -> Option<HeadAnswer> {
        let mut g = lock(&self.inner);
        if let Some(a) = g.heads.remove(&seg.raw()) {
            return Some(a);
        }
        if g.heads_from_bucket && g.head_unanswered.remove(&seg.raw()) {
            return Some(if self.bucket.has(&seg_key(seg)) {
                HeadAnswer::Present
            } else {
                HeadAnswer::Absent
            });
        }
        None
    }
}

/// The bytes of the merged ranges of `groups` (first byte to last byte of
/// each), in the volume's mode.
pub fn spans_of(groups: &[Vec<Hint>]) -> u64 {
    let ovh = u64::from(lunix_format::CryptoMode::Integrity.extent_ovh());
    groups
        .iter()
        .map(|g| match (g.first(), g.last()) {
            (Some(f), Some(l)) => u64::from(l.off) + ovh + u64::from(l.clen) - u64::from(f.off),
            _ => 0,
        })
        .sum()
}

impl SourceReads for Fake {
    fn request(&self, seg: SegId, groups: Vec<Vec<Hint>>) -> Asked {
        let mut g = lock(&self.inner);
        if g.source_closed {
            return Asked::Closed;
        }
        if g.source_full > 0 {
            g.source_full -= 1;
            return Asked::Full;
        }
        if g.source_pending.contains_key(&seg.raw()) {
            return Asked::Taken;
        }
        g.source_requests.push((seg.raw(), groups.clone()));
        g.source_pending.insert(seg.raw(), groups);
        Asked::Taken
    }

    /// An answer comes only after a request, as from a thread of its own, and
    /// not before `hold_source` takes have passed.
    fn take(&self, seg: SegId) -> Option<SourceAnswer> {
        let (groups, fail, rewrite, factor, short) = {
            let mut g = lock(&self.inner);
            if !g.source_pending.contains_key(&seg.raw()) {
                return None;
            }
            if g.source_hold > 0 {
                g.source_hold -= 1;
                if g.source_progress_on_hold {
                    g.source_progress += 1;
                }
                return None;
            }
            let groups = g.source_pending.remove(&seg.raw())?;
            g.source_answers += 1;
            (
                groups,
                g.source_fail.get(&seg.raw()).copied(),
                g.source_rewrite.clone(),
                g.source_fetch_factor.max(1),
                g.source_short,
            )
        };
        let spans = spans_of(&groups);
        let mut results: Vec<Result<Vec<u8>>> = groups
            .iter()
            .flatten()
            .map(|h| {
                match fail {
                    Some(lunix_iface::ErrorKind::NotFound) => {
                        return Err(Error::not_found("segment"))
                    }
                    Some(lunix_iface::ErrorKind::Corrupt) => {
                        return Err(Error::Corrupt {
                            what: "segment",
                            detail: "injected",
                        })
                    }
                    Some(_) => return Err(Error::Io(std::io::Error::other("injected"))),
                    None => {}
                }
                let mut out = Vec::new();
                SegmentStore::read_extent(&self.store, h, &mut out)?;
                Ok(match &rewrite {
                    Some(f) => f(h, out),
                    None => out,
                })
            })
            .collect();
        if short {
            results.pop();
        }
        Some(SourceAnswer {
            results,
            fetched: spans.saturating_mul(factor),
            footer: SegmentStore::footer(&self.store, seg),
        })
    }

    fn forget(&self, seg: SegId) {
        let mut g = lock(&self.inner);
        if let Some(groups) = g.source_pending.remove(&seg.raw()) {
            g.source_forgets.push(seg.raw());
            // The read ran all the same: its bytes were fetched.
            let factor = g.source_fetch_factor.max(1);
            g.source_dropped = g
                .source_dropped
                .saturating_add(spans_of(&groups).saturating_mul(factor));
        }
    }

    fn progress(&self) -> u64 {
        lock(&self.inner).source_progress
    }

    fn take_dropped(&self) -> u64 {
        std::mem::take(&mut lock(&self.inner).source_dropped)
    }
}

impl KindReads for Fake {
    fn request(&self, seq: CommitSeq) -> Asked {
        let mut g = lock(&self.inner);
        if g.kinds_closed {
            return Asked::Closed;
        }
        g.kind_requests.push(seq.0);
        g.kind_asked.insert(seq.0);
        Asked::Taken
    }

    /// An answer comes only after a request, as from a thread of its own.
    fn is_closed(&self) -> bool {
        lock(&self.inner).kinds_closed
    }

    fn take(&self, seq: CommitSeq) -> Option<KindAnswer> {
        let mut g = lock(&self.inner);
        if g.mute_kinds || !g.kind_asked.remove(&seq.0) {
            return None;
        }
        if g.kind_errors.contains(&seq.0) {
            return Some(KindAnswer::Failed);
        }
        if g.kinds_from_bucket {
            if !self.bucket.has(&lunix_format::paths::commit(seq)) {
                return Some(KindAnswer::Gone);
            }
            return Some(match g.kinds.get(&seq.0) {
                Some(p) => KindAnswer::Known(*p),
                None => KindAnswer::Failed,
            });
        }
        if let Some(p) = g.kinds.get(&seq.0) {
            return Some(KindAnswer::Known(*p));
        }
        if let Some(set) = &g.bucket_commits {
            if !set.contains(&seq.0) {
                return Some(KindAnswer::Gone);
            }
        }
        // The bucket holds what the store holds: a FULL by default.
        Some(KindAnswer::Known(Probe::Kind(
            lunix_format::commit::CommitKind::Full,
        )))
    }
}

/// A volume whose collector has a remote half over the fakes. The token is
/// confirmed at time 0, epoch 1; the engine opened at `(1, 1)`; the index
/// dedups at the token's epoch, as the engine leaves it (M3).
pub fn remote_vol(extents_per_segment: u64) -> (Vol, Arc<Fake>) {
    let (v, fake) = remote_vol_scope0(extents_per_segment);
    v.index.set_dedup_scope(1);
    (v, fake)
}

/// As [`remote_vol`], with the index left at scope 0 (opened plain): the
/// collector sends nothing until the scope is the token's.
pub fn remote_vol_scope0(extents_per_segment: u64) -> (Vol, Arc<Fake>) {
    let mut v = Vol::new(extents_per_segment);
    let fake = Fake::new(v.store.clone());
    fake.set_clock(v.clock.clone());
    let half = half_over(&fake, Duration::ZERO);
    v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
    (v, fake)
}

/// As [`remote_vol`], over a volume of `chunks` chunks and with `config` for
/// the half (compaction from the bucket: a segment of 200 extents needs 256
/// chunks).
pub fn remote_vol_sized(
    extents_per_segment: u64,
    chunks: u64,
    config: RemoteConfig,
) -> (Vol, Arc<Fake>) {
    let mut v = Vol::sized(extents_per_segment, chunks);
    v.index.set_dedup_scope(1);
    let fake = Fake::new(v.store.clone());
    fake.set_clock(v.clock.clone());
    let half = half_with_config(&fake, Duration::ZERO, ObjId::new(1, 1).expect("id"), config);
    v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
    (v, fake)
}

/// The config of the rig with an explicit `gc_remote_get_rate`.
pub fn config_with_rate(rate: RemoteGetRate) -> RemoteConfig {
    RemoteConfig::new(REMOTE_GRACE, Duration::from_secs(3600), rate).expect("config")
}

/// A half over `fake` whose token was confirmed at `confirmed_at`.
pub fn half_over(fake: &Arc<Fake>, confirmed_at: Duration) -> RemoteGc {
    half_with_floor(fake, confirmed_at, ObjId::new(1, 1).expect("id"))
}

/// As [`half_over`], for an engine whose first id of this instance is `floor`.
pub fn half_with_floor(fake: &Arc<Fake>, confirmed_at: Duration, floor: ObjId) -> RemoteGc {
    half_with_config(
        fake,
        confirmed_at,
        floor,
        config_with_rate(RemoteGetRate::SameAsGc),
    )
}

/// As [`half_with_floor`], with `config`.
pub fn half_with_config(
    fake: &Arc<Fake>,
    confirmed_at: Duration,
    floor: ObjId,
    config: RemoteConfig,
) -> RemoteGc {
    let upload = Arc::new(|_| Duration::ZERO);
    half_with_upload(fake, confirmed_at, floor, config, upload)
}

/// As [`half_with_config`], with the grace an upload of a given size asks for.
pub fn half_with_upload(
    fake: &Arc<Fake>,
    confirmed_at: Duration,
    floor: ObjId,
    config: RemoteConfig,
    upload_floor: Arc<dyn Fn(u64) -> Duration + Send + Sync>,
) -> RemoteGc {
    // The proof comes from an index at the token's scope, as `build_half`
    // takes it.
    let proof_index = lunix_testkit::MemIndex::new(fake.store.mem_ids());
    let epoch = fake.token_epoch();
    proof_index.set_dedup_scope(epoch);
    RemoteGc::new(HalfParts {
        scope: DedupProof::check(&proof_index, Epoch(epoch)).expect("the scope is the token's"),
        config,
        auth: fake.clone(),
        open_floor: OpenFloor::new(floor),
        confirmed_at,
        sender: fake.clone(),
        local: fake.clone(),
        heads: fake.clone(),
        kinds: fake.clone(),
        source: fake.clone(),
        repair: Some(fake.clone()),
        repair_floor: REPAIR_FLOOR,
        upload_floor,
    })
}

/// The bucket key of a segment.
pub fn seg_key(seg: SegId) -> String {
    key_of(ObjectRef::Segment(seg))
        .expect("key")
        .as_str()
        .to_owned()
}

/// A dead segment: written, overwritten and cut past `retain_last`, so no
/// retained FULL reaches it. Returns it.
pub fn dead_segment(v: &mut Vol) -> SegId {
    v.write(0, 1);
    v.commit().expect("commit");
    let dead = v.hint(0).seg;
    for seed in 2..8 {
        v.write(0, seed);
        v.commit().expect("commit");
    }
    dead
}

/// Steps until the pass is done, advancing the clock by `dt` between steps.
pub fn pass_with(v: &mut Vol, dt: Duration) {
    for _ in 0..10_000 {
        let p = v.step().expect("step");
        if p.done || p.state == lunix_iface::gc::GcState::Idle {
            return;
        }
        v.clock.advance(dt);
    }
    panic!("a pass did not finish");
}

pub fn high_water(commits: &[lunix_format::commit::Commit]) -> u64 {
    use lunix_format::commit::Commit;
    commits
        .iter()
        .filter_map(|c| match c {
            Commit::Full(f) => Some(f),
            _ => None,
        })
        .flat_map(|f| {
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(&f.index_packs)
                .chain(f.map_root.pack.iter())
                .map(|id| id.raw())
                .collect::<Vec<_>>()
        })
        .max()
        .unwrap_or(0)
}

/// Runs `f` over the volume's view (the one the phase 1 `Vol` builds).
pub fn with_view<R>(v: &Vol, f: impl FnOnce(&lunix_iface::gc::GcView<'_>) -> R) -> R {
    with_view_cfg(v, None, f)
}

/// As [`with_view`], with the tip's `newest_config` the engine found.
pub fn with_view_cfg<R>(
    v: &Vol,
    newest_config: Option<CommitSeq>,
    f: impl FnOnce(&lunix_iface::gc::GcView<'_>) -> R,
) -> R {
    with_view_over(v, &v.store, &v.store, newest_config, f)
}

/// As [`with_view_cfg`], over the given segment and commit stores in place of
/// the volume's own (a tier with evicted segments, a commit store that reads
/// through to the bucket).
pub fn with_view_over<R>(
    v: &Vol,
    segments: &dyn lunix_iface::store::SegmentStore,
    commits: &dyn lunix_iface::store::CommitStore,
    newest_config: Option<CommitSeq>,
    f: impl FnOnce(&lunix_iface::gc::GcView<'_>) -> R,
) -> R {
    use lunix_iface::gc::{GcView, TipInfo};
    let view = GcView {
        retained: &v.retained,
        tip: TipInfo {
            commit_seq: v.tip.common.commit_seq,
            map_root: v.tip.map_root,
            chain_floor: v.tip.chain_floor,
            high_water_mark: high_water(&v.retained),
            newest_config,
        },
        pins: &v.store,
        map: &*v.map,
        index: &*v.index,
        segments,
        packs: &v.store,
        commits,
        commit_codec: &*v.commit_codec,
        extents: &*v.codec,
        state: &v.store,
        space: &*v.space,
        clock: &*v.clock,
        params: v.params(),
    };
    f(&view)
}

/// One collector step as `Vol::step` makes it, over a pin source and an index
/// of the caller's (`None`: the volume's own). Neither may borrow `v`.
pub fn step_over(
    v: &mut Vol,
    pins: Option<&dyn lunix_iface::store::PinSource>,
    index: Option<&dyn ChunkIndex>,
) -> Result<lunix_iface::gc::GcProgress> {
    use lunix_iface::gc::{GcBudget, GcView, TipInfo};
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = {
        let view = GcView {
            retained: &v.retained,
            tip: TipInfo {
                commit_seq: v.tip.common.commit_seq,
                map_root: v.tip.map_root,
                chain_floor: v.tip.chain_floor,
                high_water_mark: high_water(&v.retained),
                newest_config: None,
            },
            pins: pins.unwrap_or(&v.store),
            map: &*v.map,
            index: index.unwrap_or(&*v.index),
            segments: &v.store,
            packs: &v.store,
            commits: &v.store,
            commit_codec: &*v.commit_codec,
            extents: &*v.codec,
            state: &v.store,
            space: &*v.space,
            clock: &*v.clock,
            params: v.params(),
        };
        lunix_iface::gc::Collector::step(&mut gc, &view, budget)
    };
    v.gc = gc;
    let p = r?;
    v.moved.extend(p.moved.iter().copied());
    v.cut_requests += u64::from(p.cut_wanted);
    Ok(p)
}

/// One pass over `index` instead of the volume's own: the clock moves, steps
/// run to the end of the pass.
pub fn pass_with_index(v: &mut Vol, index: &dyn ChunkIndex) {
    v.clock.advance(Duration::from_secs(300));
    for _ in 0..10_000 {
        let p = step_over(v, None, Some(index)).expect("a step");
        if p.done || p.state == lunix_iface::gc::GcState::Idle {
            return;
        }
        v.clock.advance(Duration::from_secs(100));
    }
    panic!("a pass did not finish");
}

/// One urgent pass (it aborts the pass in progress first).
pub fn urgent(v: &mut Vol, want: u64) -> Result<lunix_iface::gc::GcProgress> {
    use lunix_iface::gc::Collector;
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = with_view(v, |view| gc.urgent(view, want));
    v.gc = gc;
    r
}

/// One expedited pass of the space ladder.
pub fn expedite(v: &mut Vol, want: u64) -> Result<lunix_iface::gc::GcProgress> {
    use lunix_iface::gc::{Collector, GcBudget};
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = with_view(v, |view| gc.expedite(view, want, budget));
    v.gc = gc;
    r
}

/// A sealed segment no commit names and no entry points into: an output of an
/// earlier owner (or of a retry of this process), above the volume's mark.
pub fn orphan_segment(v: &Vol) -> SegId {
    use lunix_format::{Codec, ExtentKind, Level};
    use lunix_iface::crypto::EncodingDesc;
    let data = v.data_of(9_999);
    let id = v.codec.chunk_id(ExtentKind::Data, &data);
    let mut ext = Vec::new();
    v.codec
        .seal(
            ExtentKind::Data,
            &id,
            &EncodingDesc {
                codec: Codec::Raw,
                level: Level(0),
                ulen: v.shape.chunk,
                dict_id: None,
            },
            &data,
            &mut ext,
        )
        .expect("seal");
    let mut w = v.store.open_segment().expect("open");
    w.append_extent(&id, None, &ext).expect("append");
    w.seal(None).expect("seal segment").seg
}

/// Steps until the pass is done over a view with `newest_config` (the volume
/// has a CONFIG commit the engine knows of).
pub fn pass_cfg(v: &mut Vol, newest_config: Option<CommitSeq>, dt: Duration) {
    use lunix_iface::gc::{Collector, GcBudget, GcState};
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    for _ in 0..10_000 {
        let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
        let r = with_view_cfg(v, newest_config, |view| gc.step(view, budget));
        v.gc = gc;
        let p = r.expect("step");
        if p.done || p.state == GcState::Idle {
            return;
        }
        v.clock.advance(dt);
    }
    panic!("a pass did not finish");
}

/// The repair scene shared by the repair tests and the crash sweep: a dead
/// segment whose DELETE landed after the un-condemn, and the helpers that
/// drive the collector over it (M17 A1).
pub mod repair_scene {
    use std::sync::Arc;
    use std::time::Duration;

    use lunix_gc::condemned::{CondemnedList, ObjectRef};
    use lunix_gc::config::GcHooks;
    use lunix_gc::Gc;
    use lunix_iface::clock::Clock;
    use lunix_iface::index::ChunkIndex;
    use lunix_iface::store::{GcStateStore, PinKind, PinRoot};

    use super::{dead_segment, half_over, pass_with, seg_key, Fake, Policy, Vol};

    pub const STEP: Duration = Duration::from_secs(100);

    /// A pass with time between passes (the tests that watch the not-before time
    /// use `short_pass`).
    pub fn pass(v: &mut Vol) {
        v.clock.advance(Duration::from_secs(300));
        pass_with(v, STEP);
    }

    /// Passes until `done` holds, at most `max`.
    pub fn until(v: &mut Vol, max: usize, mut done: impl FnMut(&Vol) -> bool) -> bool {
        for _ in 0..max {
            if done(v) {
                return true;
            }
            pass(v);
        }
        done(v)
    }

    /// The first FULL names every segment again: the next mark finds the dead
    /// segment referenced.
    pub fn reference(v: &Vol, on: bool) {
        let roots = if on {
            vec![PinRoot {
                kind: PinKind::Snapshot,
                name: "1".to_owned(),
                commit_seq: lunix_format::CommitSeq(1),
                deadline: None,
            }]
        } else {
            Vec::new()
        };
        v.store.set_pins(roots);
    }

    pub fn listed(v: &Vol, seg: lunix_format::SegId) -> bool {
        v.gc.condemned().contains(&ObjectRef::Segment(seg))
    }

    pub fn flagged(v: &Vol, seg: lunix_format::SegId) -> bool {
        v.index.condemned().expect("flags").contains(&seg)
    }

    /// A dead segment whose DELETE is on the wire when a pin names the segment
    /// again: the cancel loses, the DELETE lands, and the result is an integrity
    /// event, the local file and the entry stay.
    pub fn landed_after_a_lost_cancel(v: &mut Vol, fake: &Arc<Fake>) -> lunix_format::SegId {
        let dead = dead_segment(v);
        let key = seg_key(dead);
        let size = lunix_iface::store::SegmentStore::size(&v.store, dead)
            .expect("size")
            .expect("the file is local");
        fake.bucket().put(&key, size);
        assert!(until(v, 8, |_| fake.queued().contains(&key)));
        fake.put_on_wire();
        reference(v, true);
        for _ in 0..3 {
            pass(v);
        }
        assert!(fake.cancels() >= 1, "the un-condemn set the flag");
        fake.pump(Policy::Deleted); // the request was already out
        v.step().expect("stage C");
        assert!(!fake.in_bucket(&key), "the DELETE landed");
        assert!(
            v.segments().contains(&dead) && listed(v, dead),
            "the local copy and the entry stay"
        );
        dead
    }

    /// Restarts the collector over the same store: the list is read from disk, so
    /// every entry is a seeded one. The fake loses what a dead process loses.
    pub fn restart_collector(v: &mut Vol, fake: &Arc<Fake>, hooks: Arc<dyn GcHooks>) {
        fake.forget_inflight();
        v.gc = Gc::with_hooks(Arc::new(v.store.clone()), v.cfg, hooks)
            .with_remote(Arc::new(half_over(fake, v.clock.monotonic())));
    }

    /// The stored list names `seg` (what a restart would read).
    pub fn listed_on_disk(v: &Vol, seg: lunix_format::SegId) -> bool {
        match v.store.condemned_state().expect("state") {
            lunix_iface::store::CondemnedState::List(f) => CondemnedList::from_file(&f)
                .is_some_and(|l| l.entries.contains_key(&ObjectRef::Segment(seg))),
            _ => false,
        }
    }

    pub struct StopAt(pub &'static str);

    impl GcHooks for StopAt {
        fn crash_at(&self, point: &'static str) -> bool {
            point == self.0
        }
    }
}
