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

use crate::clock::TokioClock;
use crate::oplog::{Counters, HeldOp, OpRecord};
use crate::script::OpKind;
use crate::store::FaultyStore;

/// How many mutations back a [`crate::Fault::StaleList`] can reach.
pub const UNDO_DEPTH: usize = 4096;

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
}

/// Configuration of a [`Bucket`].
#[derive(Default)]
pub struct BucketBuilder {
    seed: u64,
    preset: Preset,
    clock: Option<Arc<dyn Clock>>,
    inner: Option<Arc<dyn ObjectStore>>,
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
        })
    }

    /// Build a bucket holding `image` (ETags are not preserved).
    pub async fn from_image(self, image: &BucketImage) -> object_store::Result<Arc<Bucket>> {
        let bucket = self.build();
        for (key, bytes) in &image.objects {
            bucket
                .inner
                .put(&Path::from(key.as_str()), PutPayload::from(bytes.clone()))
                .await?;
        }
        Ok(bucket)
    }
}

/// A snapshot of every object of a bucket (keys and bytes).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BucketImage {
    objects: Vec<(String, Bytes)>,
}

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
        self.objects.iter().map(|(k, b)| (k.as_str(), b))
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

    /// Restores a bucket from [`Bucket::image`] (kill-loop restarts in process).
    /// ETags are not preserved: a client holding an old one gets a lost swap.
    pub async fn from_image(image: &BucketImage) -> object_store::Result<Arc<Self>> {
        Self::builder().from_image(image).await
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

    /// Snapshots every object. Takes the mutation lock, so the image is a
    /// state between two mutations.
    pub async fn image(&self) -> object_store::Result<BucketImage> {
        let _guard = self.mutation.clone().lock_owned().await;
        let mut metas: Vec<ObjectMeta> = self.inner.list(None).try_collect().await?;
        metas.sort_by(|a, b| a.location.cmp(&b.location));
        let mut objects = Vec::with_capacity(metas.len());
        for meta in metas {
            let bytes = self.inner.get(&meta.location).await?.bytes().await?;
            objects.push((meta.location.to_string(), bytes));
        }
        Ok(BucketImage { objects })
    }

    // ---- the engine room of `FaultyStore` ----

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
