//! The shared durable state: one inner store, the op log, the hold gate.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use futures::TryStreamExt;
use lunix_iface::clock::Clock;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectMeta, ObjectStore, ObjectStoreExt, PutPayload};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;

use crate::etag::etag_of_content;

use crate::clock::TokioClock;
use crate::oplog::{Counters, HeldOp, OpRecord};
use crate::script::OpKind;
use crate::store::FaultyStore;

/// How many mutations back a [`crate::Fault::StaleList`] can reach.
pub const UNDO_DEPTH: usize = 4096;

/// The largest object whose replaced versions are kept for
/// [`crate::Fault::StaleGet`] (control objects: the lease, commits, `head`).
pub const STALE_GET_MAX: usize = 64 * 1024;

/// How many replaced versions of one key [`crate::Fault::StaleGet`] can reach.
pub const STALE_GET_DEPTH: usize = 16;

/// A key as it was before a mutation.
#[derive(Debug, Clone)]
pub(crate) enum OldVersion {
    /// The key did not exist.
    Absent,
    /// Its bytes and ETag.
    Body(Bytes, Option<String>),
    /// Larger than [`STALE_GET_MAX`]: not kept.
    Large,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// How a provider answers the conditional writes the authority protocol uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Preset {
    /// The inner store as is: 412 for every lost conditional write (MinIO).
    #[default]
    MinioLike,
    /// A lost `If-Match` swap that overlapped a landed write answers 409
    /// (`ConditionalRequestConflict`), otherwise 412; create races answer 412.
    AwsLike,
    /// As `AwsLike`, with OVH's `OperationAborted` code on the 409.
    OvhLike,
    /// `If-None-Match` and `If-Match` are ignored: the write always lands.
    NoConditional,
    /// Two overlapping conditional PUTs both win (the Ceph RGW versioned case).
    VersionedNonAtomic,
    /// 501 for `If-None-Match: *` (a create, or a conditional multipart complete).
    B2Like,
}

/// What a mutation replaced, to answer a stale LIST.
#[derive(Debug)]
struct Undo {
    key: String,
    prev: Option<ObjectMeta>,
}

#[derive(Debug, Default)]
struct State {
    next_ticket: u64,
    applied_seq: u64,
    last_applied: HashMap<String, u64>,
    log: Vec<OpRecord>,
    undo: VecDeque<Undo>,
    handles: u64,
    counters: Counters,
}

#[derive(Debug)]
struct Parked {
    info: HeldOp,
    tx: Option<oneshot::Sender<()>>,
}

/// Removes a parked op when its future is dropped or it proceeds.
pub(crate) struct ParkGuard {
    bucket: Arc<Bucket>,
    id: u64,
}

impl Drop for ParkGuard {
    fn drop(&mut self) {
        self.bucket.unpark(self.id);
    }
}

/// The durable state shared by every handle: objects, op log, holds.
///
/// Lock order: `mutation` (tokio) before `state` before `parked`; a std lock is
/// never held across an `.await`.
pub struct Bucket {
    pub(crate) inner: Arc<dyn ObjectStore>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) preset: Preset,
    seed: u64,
    state: Mutex<State>,
    pub(crate) mutation: Arc<tokio::sync::Mutex<()>>,
    parked: Mutex<BTreeMap<u64, Parked>>,
    parked_count: watch::Sender<usize>,
    /// Content ETags of the objects written through the store (objects arranged
    /// through `inner()` get theirs from their bytes on first use).
    etags: Mutex<HashMap<String, String>>,
    /// Per key, the versions its mutations replaced (newest last).
    history: Mutex<HashMap<String, VecDeque<OldVersion>>>,
    /// Requests in flight at the "server": a sent mutation outlives its caller.
    tasks: Mutex<JoinSet<()>>,
    uploads: Mutex<BTreeMap<u64, OpenUpload>>,
    next_upload: std::sync::atomic::AtomicU64,
    pub(crate) list_page: usize,
    pub(crate) min_part: u64,
}

/// A multipart upload that is neither completed nor aborted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenUpload {
    pub id: u64,
    pub handle: Arc<str>,
    pub key: String,
    pub parts: usize,
}

/// Configuration of a [`Bucket`].
#[derive(Default)]
pub struct BucketBuilder {
    seed: u64,
    preset: Preset,
    clock: Option<Arc<dyn Clock>>,
    inner: Option<Arc<dyn ObjectStore>>,
    list_page: Option<usize>,
    min_part: Option<u64>,
}

impl BucketBuilder {
    /// Seed of the latency draws (each handle derives its own stream).
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    pub fn preset(mut self, preset: Preset) -> Self {
        self.preset = preset;
        self
    }

    /// The clock of op timestamps and partition windows. The default is a
    /// [`TokioClock`]; latency is always slept on tokio's clock, so pair a
    /// manual clock with a paused runtime.
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Wrap this store instead of a fresh `InMemory`. Mutations that suspend
    /// inside the inner store are still serialised by the bucket.
    pub fn inner(mut self, inner: Arc<dyn ObjectStore>) -> Self {
        self.inner = Some(inner);
        self
    }

    /// Keys per LIST page (default 1000, as S3). Each page is a request of its own.
    pub fn list_page(mut self, keys: usize) -> Self {
        self.list_page = Some(keys.max(1));
        self
    }

    /// The smallest part of a multipart upload except the last (default 5 MiB,
    /// as S3: a smaller one fails the complete with 400 `EntityTooSmall`).
    pub fn min_part_size(mut self, bytes: u64) -> Self {
        self.min_part = Some(bytes);
        self
    }

    pub fn build(self) -> Arc<Bucket> {
        let (parked_count, _) = watch::channel(0);
        Arc::new(Bucket {
            inner: self.inner.unwrap_or_else(|| Arc::new(InMemory::new())),
            clock: self.clock.unwrap_or_else(|| Arc::new(TokioClock::new())),
            preset: self.preset,
            seed: self.seed,
            state: Mutex::new(State::default()),
            mutation: Arc::new(tokio::sync::Mutex::new(())),
            parked: Mutex::new(BTreeMap::new()),
            parked_count,
            etags: Mutex::new(HashMap::new()),
            history: Mutex::new(HashMap::new()),
            tasks: Mutex::new(JoinSet::new()),
            uploads: Mutex::new(BTreeMap::new()),
            next_upload: std::sync::atomic::AtomicU64::new(0),
            list_page: self.list_page.unwrap_or(1000),
            min_part: self.min_part.unwrap_or(5 * 1024 * 1024),
        })
    }

    /// Build a bucket holding `image`; objects keep their ETags (the builder's
    /// own settings apply, not the image's).
    pub async fn from_image(self, image: &BucketImage) -> object_store::Result<Arc<Bucket>> {
        let bucket = self.build();
        for (key, bytes, etag) in &image.objects {
            bucket
                .inner
                .put(&Path::from(key.as_str()), PutPayload::from(bytes.clone()))
                .await?;
            lock(&bucket.etags).insert(key.clone(), etag.clone());
        }
        Ok(bucket)
    }
}

/// A snapshot of every object (keys, bytes, ETags) and of the bucket's
/// configuration: preset, seed and clock. Object attributes are not kept.
#[derive(Clone)]
pub struct BucketImage {
    objects: Vec<(String, Bytes, String)>,
    preset: Preset,
    seed: u64,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for BucketImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BucketImage")
            .field("objects", &self.objects.len())
            .field("preset", &self.preset)
            .field("seed", &self.seed)
            .finish_non_exhaustive()
    }
}

impl PartialEq for BucketImage {
    fn eq(&self, other: &Self) -> bool {
        self.objects == other.objects && self.preset == other.preset && self.seed == other.seed
    }
}

impl Eq for BucketImage {}

impl BucketImage {
    /// The number of objects.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Keys and bytes in key order.
    pub fn objects(&self) -> impl Iterator<Item = (&str, &Bytes)> {
        self.objects.iter().map(|(k, b, _)| (k.as_str(), b))
    }

    pub fn preset(&self) -> Preset {
        self.preset
    }
}

impl Bucket {
    /// An empty bucket over `InMemory`, [`Preset::MinioLike`], seed 0.
    pub fn new() -> Arc<Self> {
        Self::builder().build()
    }

    pub fn builder() -> BucketBuilder {
        BucketBuilder::default()
    }

    /// Restores a bucket from [`Bucket::image`] (kill-loop restarts in process)
    /// with the image's preset, seed and clock; objects keep their ETags.
    pub async fn from_image(image: &BucketImage) -> object_store::Result<Arc<Self>> {
        Self::builder()
            .preset(image.preset)
            .seed(image.seed)
            .clock(image.clock.clone())
            .from_image(image)
            .await
    }

    /// A new handle: its own fault script, clock offset and liveness. Handles
    /// of the same name are independent (a restarted daemon).
    pub fn handle(self: &Arc<Self>, name: &str) -> Arc<FaultyStore> {
        let index = {
            let mut st = lock(&self.state);
            let i = st.handles;
            st.handles = st.handles.saturating_add(1);
            i
        };
        let seed = self
            .seed
            .wrapping_add(index.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        FaultyStore::new(self.clone(), name, seed)
    }

    /// The inner store, untouched by any rule and not logged (for arranging
    /// state). Writes through it do not enter the op log or the stale-list undo.
    pub fn inner(&self) -> Arc<dyn ObjectStore> {
        self.inner.clone()
    }

    pub fn preset(&self) -> Preset {
        self.preset
    }

    /// Every finished op, in the order they started. An op that is parked
    /// appears when it finishes.
    pub fn ops(&self) -> Vec<OpRecord> {
        let mut log = lock(&self.state).log.clone();
        log.sort_by_key(|r| r.n);
        log
    }

    /// The op log, one canonical line per op.
    pub fn ops_text(&self) -> String {
        let mut out = String::new();
        for r in self.ops() {
            out.push_str(&r.to_string());
            out.push('\n');
        }
        out
    }

    /// Requests of all handles.
    pub fn counters(&self) -> Counters {
        lock(&self.state).counters.clone()
    }

    /// The parked ops, by id.
    pub fn held(&self) -> Vec<HeldOp> {
        lock(&self.parked)
            .values()
            .map(|p| p.info.clone())
            .collect()
    }

    /// Resolves once at least `count` ops are parked.
    pub async fn wait_held(&self, count: usize) {
        let mut rx = self.parked_count.subscribe();
        // The sender lives in `self`, so `wait_for` cannot see it closed.
        let _ = rx.wait_for(|n| *n >= count).await;
    }

    /// Lets the parked op `id` proceed; false if it is not parked.
    pub fn release(&self, id: u64) -> bool {
        let tx = {
            let mut parked = lock(&self.parked);
            let tx = parked.remove(&id).and_then(|mut p| p.tx.take());
            self.parked_count.send_replace(parked.len());
            tx
        };
        match tx {
            Some(tx) => tx.send(()).is_ok(),
            None => false,
        }
    }

    /// Releases every parked op, in id order; returns how many.
    pub fn release_all(&self) -> usize {
        let all = {
            let mut parked = lock(&self.parked);
            let all: Vec<_> = std::mem::take(&mut *parked).into_values().collect();
            self.parked_count.send_replace(0);
            all
        };
        let n = all.len();
        for mut p in all {
            if let Some(tx) = p.tx.take() {
                let _ = tx.send(());
            }
        }
        n
    }

    /// Snapshots every object and the configuration. Takes the mutation lock,
    /// so the image is a state between two mutations.
    pub async fn image(&self) -> object_store::Result<BucketImage> {
        let _guard = self.mutation.clone().lock_owned().await;
        let mut metas: Vec<ObjectMeta> = self.inner.list(None).try_collect().await?;
        metas.sort_by(|a, b| a.location.cmp(&b.location));
        let mut objects = Vec::with_capacity(metas.len());
        for meta in metas {
            let bytes = self.inner.get(&meta.location).await?.bytes().await?;
            let etag = self
                .etag_of(&meta.location)
                .await
                .unwrap_or_else(|| etag_of_content(&bytes));
            objects.push((meta.location.to_string(), bytes, etag));
        }
        Ok(BucketImage {
            objects,
            preset: self.preset,
            seed: self.seed,
            clock: self.clock.clone(),
        })
    }

    /// Waits until every request in flight at the "server" has finished (a
    /// mutation whose caller dropped it, a parked one that was released). A
    /// request still parked in the hold gate never finishes: release first.
    pub async fn settle(&self) {
        loop {
            let mut set = std::mem::take(&mut *lock(&self.tasks));
            if set.is_empty() {
                return;
            }
            while let Some(done) = set.join_next().await {
                if let Err(e) = done {
                    if e.is_panic() {
                        std::panic::resume_unwind(e.into_panic());
                    }
                }
            }
        }
    }

    /// Multipart uploads neither completed nor aborted (a crashed daemon leaves
    /// its orphans here). A complete that failed leaves its upload open.
    pub fn open_uploads(&self) -> Vec<OpenUpload> {
        lock(&self.uploads).values().cloned().collect()
    }

    // ---- the engine room of `FaultyStore` ----

    /// Runs a request at the "server": it lives past its caller.
    pub(crate) fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut set = lock(&self.tasks);
        while set.try_join_next().is_some() {}
        set.spawn(task);
    }

    pub(crate) fn applied_seq(&self) -> u64 {
        lock(&self.state).applied_seq
    }

    /// The ETag of the object at `key`: what was recorded when it was written,
    /// else the MD5 of its bytes. `None` when there is no such object.
    pub(crate) async fn etag_of(&self, key: &Path) -> Option<String> {
        if let Some(e) = lock(&self.etags).get(key.as_ref()) {
            return Some(e.clone());
        }
        let bytes = match self.inner.get(key).await {
            Ok(r) => r.bytes().await.ok()?,
            Err(_) => return None,
        };
        let etag = etag_of_content(&bytes);
        lock(&self.etags).insert(key.to_string(), etag.clone());
        Some(etag)
    }

    pub(crate) fn set_etag(&self, key: &str, etag: String) {
        lock(&self.etags).insert(key.to_string(), etag);
    }

    /// Remembers the version a mutation of `key` replaced.
    pub(crate) fn record_replaced(&self, key: &str, old: OldVersion) {
        let mut h = lock(&self.history);
        let q = h.entry(key.to_string()).or_default();
        q.push_back(old);
        while q.len() > STALE_GET_DEPTH {
            q.pop_front();
        }
    }

    /// The version `back` mutations of `key` ago; `None` when the history does
    /// not reach.
    pub(crate) fn replaced_back(&self, key: &str, back: usize) -> Option<OldVersion> {
        let h = lock(&self.history);
        let q = h.get(key)?;
        let at = q.len().checked_sub(back)?;
        q.get(at).cloned()
    }

    pub(crate) fn forget_etag(&self, key: &str) {
        lock(&self.etags).remove(key);
    }

    pub(crate) fn open_upload(&self, handle: Arc<str>, key: String) -> u64 {
        let id = self
            .next_upload
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        lock(&self.uploads).insert(
            id,
            OpenUpload {
                id,
                handle,
                key,
                parts: 0,
            },
        );
        id
    }

    pub(crate) fn upload_part_staged(&self, id: u64) {
        if let Some(u) = lock(&self.uploads).get_mut(&id) {
            u.parts = u.parts.saturating_add(1);
        }
    }

    pub(crate) fn close_upload(&self, id: u64) {
        lock(&self.uploads).remove(&id);
    }

    pub(crate) fn clock_now(&self) -> std::time::Duration {
        self.clock.monotonic()
    }

    /// The next op number and the mutation count at its start.
    pub(crate) fn ticket(&self, kind: OpKind, up: u64) -> (u64, u64) {
        let mut st = lock(&self.state);
        let n = st.next_ticket;
        st.next_ticket = st.next_ticket.saturating_add(1);
        st.counters.start(kind, up);
        (n, st.applied_seq)
    }

    pub(crate) fn push_log(&self, record: OpRecord, down: u64) {
        let mut st = lock(&self.state);
        st.counters.down(down);
        st.log.push(record);
    }

    /// Whether a mutation of `key` landed after an op that saw `seen_seq` (the
    /// sequence number the next landing mutation gets, so `>=`).
    pub(crate) fn overlapped(&self, key: &str, seen_seq: u64) -> bool {
        lock(&self.state)
            .last_applied
            .get(key)
            .is_some_and(|seq| *seq >= seen_seq)
    }

    /// Records a landed mutation of `key` that replaced `prev`; its sequence.
    pub(crate) fn commit_mutation(&self, key: &str, prev: Option<ObjectMeta>) -> u64 {
        let mut st = lock(&self.state);
        let seq = st.applied_seq;
        st.applied_seq = st.applied_seq.saturating_add(1);
        st.last_applied.insert(key.to_string(), seq);
        st.undo.push_back(Undo {
            key: key.to_string(),
            prev,
        });
        while st.undo.len() > UNDO_DEPTH {
            st.undo.pop_front();
        }
        seq
    }

    /// `metas` as they were `ops` mutations ago.
    pub(crate) fn rewind(&self, metas: Vec<ObjectMeta>, ops: usize) -> Vec<ObjectMeta> {
        let mut by_key: BTreeMap<String, ObjectMeta> = metas
            .into_iter()
            .map(|m| (m.location.to_string(), m))
            .collect();
        let st = lock(&self.state);
        for undo in st.undo.iter().rev().take(ops) {
            match &undo.prev {
                Some(meta) => {
                    by_key.insert(undo.key.clone(), meta.clone());
                }
                None => {
                    by_key.remove(&undo.key);
                }
            }
        }
        by_key.into_values().collect()
    }

    /// Registers a parked op; the receiver fires on release.
    pub(crate) fn park(self: &Arc<Self>, info: HeldOp) -> (ParkGuard, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let id = info.id;
        {
            let mut parked = lock(&self.parked);
            parked.insert(id, Parked { info, tx: Some(tx) });
            self.parked_count.send_replace(parked.len());
        }
        (
            ParkGuard {
                bucket: self.clone(),
                id,
            },
            rx,
        )
    }

    fn unpark(&self, id: u64) {
        let mut parked = lock(&self.parked);
        if parked.remove(&id).is_some() {
            self.parked_count.send_replace(parked.len());
        }
    }
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bucket")
            .field("preset", &self.preset)
            .field("seed", &self.seed)
            .finish_non_exhaustive()
    }
}
