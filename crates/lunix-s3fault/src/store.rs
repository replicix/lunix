// SPDX-License-Identifier: MPL-2.0
//! `FaultyStore`: one daemon's view of a [`Bucket`]. The wrapper design, the
//! fault matching and the error shapes are from replicix-core
//! `objcas::faulty`; the op log, holds, partitions, crash points, presets and
//! multipart are this crate's.
//!
//! Every request takes a ticket (its `n` and the mutation count it saw),
//! yields once so that concurrent requests overlap, runs the handle's rules,
//! then parks (hold) and sleeps (latency) if told to. Mutations land one at a
//! time under the bucket's mutation lock; a request that started before the
//! last landed write of its key is *overlapping*, which is what the
//! providers' 409 and the non-atomic preset key on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use futures::TryStreamExt;
use lunix_iface::clock::SeededRng;
use object_store::path::Path;
use object_store::{
    CopyMode, CopyOptions, GetOptions, GetRange, GetResult, GetResultPayload, ListResult,
    MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt, PutMode, PutMultipartOptions,
    PutOptions, PutPayload, PutResult,
};
use tokio::sync::{oneshot, watch, OwnedMutexGuard};

use crate::bucket::{lock, Bucket, Preset};
use crate::etag::etag_of_content;
use crate::multipart::{CompleteMode, FaultyUpload};
use crate::oplog::{Counters, HeldOp, OpRecord, Outcome};
use crate::s3_error::{dead_error, status_error, timeout_error, Shape};
use crate::script::{
    plan_rules, Calls, ClockOffset, CrashPoint, Fault, OpKind, PartitionMode, Plan, Rule, Select,
};

#[derive(Default)]
struct HandleState {
    rules: Vec<Rule>,
    calls: HashMap<(OpKind, String), usize>,
    counters: Counters,
    dead: bool,
    armed: Vec<(CrashPoint, u64)>,
    hits: BTreeMap<CrashPoint, u64>,
    partitions: Vec<(Duration, Duration, PartitionMode)>,
    offset: Option<ClockOffset>,
    hold_all: HoldAll,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum HoldAll {
    #[default]
    Off,
    /// Requests are parked once sent: they land on release even if the caller left.
    Sent,
    /// Requests are parked before they leave the host: a dropped caller cancels them.
    NotSent,
}

pub(crate) struct Core {
    pub(crate) bucket: Arc<Bucket>,
    name: Arc<str>,
    hs: Mutex<HandleState>,
    rng: SeededRng,
}

/// One daemon's handle onto a [`Bucket`]; implements `ObjectStore`.
pub struct FaultyStore {
    core: Arc<Core>,
}

impl fmt::Debug for FaultyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FaultyStore({})", self.core.name)
    }
}

impl fmt::Display for FaultyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FaultyStore({})", self.core.name)
    }
}

impl FaultyStore {
    pub(crate) fn new(bucket: Arc<Bucket>, name: &str, seed: u64) -> Arc<Self> {
        Arc::new(Self {
            core: Arc::new(Core {
                bucket,
                name: Arc::from(name),
                hs: Mutex::new(HandleState::default()),
                rng: SeededRng::new(seed),
            }),
        })
    }

    pub fn name(&self) -> &str {
        &self.core.name
    }

    pub fn bucket(&self) -> &Arc<Bucket> {
        &self.core.bucket
    }

    /// Adds a rule: `sel` calls whose key contains `pattern` get `fault` on
    /// the calls `calls` selects. Rules are checked in the order added; see
    /// [`Fault`] for how several firing rules combine.
    pub fn script(&self, sel: impl Into<Select>, pattern: &str, calls: Calls, fault: Fault) {
        lock(&self.core.hs)
            .rules
            .push(Rule::new(sel.into(), pattern, calls, fault));
    }

    /// Drops every rule (partitions, crash points and `hold_all` stay).
    pub fn clear(&self) {
        lock(&self.core.hs).rules.clear();
    }

    /// How many `op` calls on keys containing `pattern` this handle made.
    pub fn calls(&self, op: OpKind, pattern: &str) -> usize {
        lock(&self.core.hs)
            .calls
            .iter()
            .filter(|((kind, key), _)| *kind == op && key.contains(pattern))
            .map(|(_, n)| *n)
            .sum()
    }

    /// This handle's request counts and bytes.
    pub fn counters(&self) -> Counters {
        lock(&self.core.hs).counters.clone()
    }

    /// Arms a crash at the `nth` (from 1) arrival at `point`, counted from now.
    /// It marks this handle dead: that call and every later one fail with an
    /// I/O error; the bucket keeps its state.
    pub fn crash_at(&self, point: CrashPoint, nth: u64) {
        let mut hs = lock(&self.core.hs);
        let base = hs.hits.get(&point).copied().unwrap_or(0);
        hs.armed.push((point, base.saturating_add(nth.max(1))));
    }

    /// Kills the daemon from outside (requests already in flight still land).
    pub fn kill(&self) {
        lock(&self.core.hs).dead = true;
    }

    pub fn is_dead(&self) -> bool {
        lock(&self.core.hs).dead
    }

    /// Every request that starts in `from..to` on this handle's clock is
    /// partitioned.
    pub fn partition(&self, from: Duration, to: Duration, mode: PartitionMode) {
        lock(&self.core.hs).partitions.push((from, to, mode));
    }

    /// Removes every partition window.
    pub fn heal(&self) {
        lock(&self.core.hs).partitions.clear();
    }

    /// Shifts this handle's clock against the bucket's (or back with `None`).
    pub fn set_clock_offset(&self, offset: Option<ClockOffset>) {
        lock(&self.core.hs).offset = offset;
    }

    /// This handle's clock now.
    pub fn now(&self) -> Duration {
        self.core.local_now()
    }

    /// Parks every request this handle starts, like a SIGSTOP'd process; they
    /// proceed on `release`. Turning it off does not release what is parked.
    pub fn hold_all(&self, on: bool) {
        lock(&self.core.hs).hold_all = if on { HoldAll::Sent } else { HoldAll::Off };
    }

    /// Like [`FaultyStore::hold_all`], but the parked requests were never sent:
    /// a caller that drops its future cancels the request (SIGSTOP before the
    /// write syscall). Sent requests (the default) outlive their caller.
    pub fn hold_all_not_sent(&self, on: bool) {
        lock(&self.core.hs).hold_all = if on { HoldAll::NotSent } else { HoldAll::Off };
    }

    /// Stops holding and releases this handle's parked requests; the count.
    pub fn release_all(&self) -> usize {
        self.hold_all(false);
        let mut n = 0;
        for op in self.core.bucket.held() {
            if *op.handle == *self.core.name && self.core.bucket.release(op.id) {
                n += 1;
            }
        }
        n
    }

    /// A multipart upload whose complete is `mode` (through the trait,
    /// `PutMultipartOptions::extensions` carries a [`CompleteMode`]).
    pub async fn begin_multipart(
        &self,
        location: &Path,
        mode: CompleteMode,
    ) -> object_store::Result<FaultyUpload> {
        self.core.multipart_create(location, mode).await
    }
}

/// The HTTP method of a request kind (for error texts).
fn method_of(kind: OpKind) -> &'static str {
    match kind {
        OpKind::Put | OpKind::MultipartPart | OpKind::Copy => "PUT",
        OpKind::Get | OpKind::GetRange | OpKind::List => "GET",
        OpKind::Head => "HEAD",
        OpKind::Delete | OpKind::MultipartAbort => "DELETE",
        OpKind::DeleteBatch => "POST",
        OpKind::MultipartCreate | OpKind::MultipartComplete => "POST",
    }
}

fn variant(e: &object_store::Error) -> &'static str {
    match e {
        object_store::Error::AlreadyExists { .. } => "AlreadyExists",
        object_store::Error::Precondition { .. } => "Precondition",
        object_store::Error::NotModified { .. } => "NotModified",
        object_store::Error::NotFound { .. } => "NotFound",
        object_store::Error::PermissionDenied { .. } => "PermissionDenied",
        object_store::Error::Unauthenticated { .. } => "Unauthenticated",
        object_store::Error::Generic { .. } => "Generic",
        _ => "Other",
    }
}

tokio::task_local! {
    /// Set inside a request running at the "server": turns true when its
    /// caller has dropped the future waiting for the answer.
    static ABANDONED: watch::Receiver<bool>;
}

fn abandoned() -> bool {
    ABANDONED.try_with(|rx| *rx.borrow()).unwrap_or(false)
}

/// Tells the in-flight request that nobody waits for its answer any more.
struct AbandonGuard {
    tx: watch::Sender<bool>,
    armed: bool,
}

impl Drop for AbandonGuard {
    fn drop(&mut self) {
        if self.armed {
            self.tx.send_replace(true);
        }
    }
}

/// The answer channel of an in-flight request; the first `send` wins (a
/// `LandsLater` request answers early, the final result then goes nowhere).
struct Reply<T>(Arc<Mutex<Option<oneshot::Sender<object_store::Result<T>>>>>);

impl<T> Clone for Reply<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Reply<T> {
    fn send(&self, result: object_store::Result<T>) {
        if let Some(tx) = lock(&self.0).take() {
            // The caller may have gone: the request already landed or failed.
            let _ = tx.send(result);
        }
    }
}

/// A request in flight. Finishing it writes its op record; dropping it
/// unfinished (a cancelled caller of a read, a runtime shutdown) records
/// `Dropped`.
pub(crate) struct Op {
    core: Arc<Core>,
    n: u64,
    kind: OpKind,
    key: String,
    range: Option<GetRange>,
    t_start: Duration,
    seen_seq: u64,
    pub(crate) fault: Option<Fault>,
    bytes: u64,
    down: u64,
    applied_seq: Option<u64>,
    t_applied: Option<Duration>,
    applied_keys: Vec<String>,
    pending_hold: bool,
    hold_unsent: bool,
    delay: Duration,
    lands_later: bool,
    done: bool,
}

impl Op {
    fn finish(&mut self, outcome: Outcome) {
        if self.done {
            return;
        }
        self.done = true;
        // The caller left before the answer: the log says so, `applied` says
        // what the request did anyway.
        let outcome = if abandoned() {
            Outcome::Dropped
        } else {
            outcome
        };
        let record = OpRecord {
            n: self.n,
            handle: self.core.name.clone(),
            kind: self.kind,
            key: self.key.clone(),
            range: self.range.clone(),
            outcome,
            applied: self.applied_seq.is_some(),
            applied_seq: self.applied_seq,
            t_applied: self.t_applied,
            applied_keys: std::mem::take(&mut self.applied_keys),
            t_start: self.t_start,
            t_end: self.core.local_now(),
            bytes: self.bytes.saturating_add(self.down),
        };
        lock(&self.core.hs).counters.down(self.down);
        self.core.bucket.push_log(record, self.down);
    }

    /// Finishes with `outcome` and hands the error back.
    fn fail<T>(&mut self, outcome: Outcome, err: object_store::Error) -> object_store::Result<T> {
        self.finish(outcome);
        Err(err)
    }

    /// The hold gate and the latency. A request that was never sent (`hold_unsent`)
    /// vanishes when its caller drops it; a sent one stays parked.
    async fn gate(&mut self) -> object_store::Result<()> {
        if self.pending_hold {
            let bucket = &self.core.bucket;
            let (guard, released) = bucket.park(HeldOp {
                id: self.n,
                handle: self.core.name.clone(),
                kind: self.kind,
                key: self.key.clone(),
            });
            if self.hold_unsent {
                let mut gone = ABANDONED.try_with(|rx| rx.clone()).ok();
                let vanished = async {
                    match gone.as_mut() {
                        Some(rx) => {
                            let _ = rx.wait_for(|g| *g).await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    // A dropped sender means the bucket is gone: proceed.
                    _ = released => {}
                    () = vanished => return Err(dead_error()),
                }
            } else {
                let _ = released.await;
            }
            drop(guard);
            // A parked conditional write is not concurrent with what landed
            // while it waited: it was sent long before and is judged now.
            self.seen_seq = self.core.bucket.applied_seq();
        }
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        Ok(())
    }
}

impl Drop for Op {
    fn drop(&mut self) {
        self.finish(Outcome::Dropped);
    }
}

/// The write lock of one landing mutation.
struct Section {
    _guard: OwnedMutexGuard<()>,
    overlapped: bool,
    prev: Option<ObjectMeta>,
    prev_etag: Option<String>,
    /// The replaced bytes, for a stale GET (small objects only).
    prev_body: crate::bucket::OldVersion,
}

/// The error and outcome of an injected failure.
type Injected = (object_store::Error, Outcome);

/// What a fault does to a request whose effect is durable: `reject` fails it
/// before it lands, `after` fails the caller after it landed.
struct WritePlan {
    reject: Option<Injected>,
    after: Option<Injected>,
}

fn injected(kind: OpKind, path: &Path, status: u16, bodiless: bool, mode: &PutMode) -> Injected {
    let mut shape = Shape::new(method_of(kind), status);
    shape.bodiless = bodiless;
    (
        status_error(path.as_ref(), shape, mode),
        Outcome::Status(status),
    )
}

/// A provider's answer to a lost conditional write, logged as the inner store's
/// variant would be.
fn shaped(path: &Path, status: u16, mode: &PutMode) -> Injected {
    let err = status_error(path.as_ref(), Shape::new("PUT", status), mode);
    let outcome = Outcome::Rejected(variant(&err));
    (err, outcome)
}

fn write_plan(fault: Option<Fault>, kind: OpKind, path: &Path, mode: &PutMode) -> WritePlan {
    let mut plan = WritePlan {
        reject: None,
        after: None,
    };
    match fault {
        Some(Fault::Status(s)) => plan.reject = Some(injected(kind, path, s, false, mode)),
        Some(Fault::Bodiless(s)) => plan.reject = Some(injected(kind, path, s, true, mode)),
        Some(Fault::Timeout) => plan.reject = Some((timeout_error(), Outcome::Timeout)),
        Some(Fault::AppliedThen(s)) => plan.after = Some(injected(kind, path, s, false, mode)),
        Some(Fault::Reject412OnRetry) => plan.after = Some(injected(kind, path, 412, false, mode)),
        Some(Fault::AppliedThenTimeout | Fault::AppliedPartial(_)) => {
            plan.after = Some((timeout_error(), Outcome::Timeout));
        }
        // `LandsLater` is the request's own business (`Op::lands_later`);
        // read-side and scheduling faults leave a write alone.
        Some(
            Fault::LandsLater
            | Fault::Truncated(_)
            | Fault::Corrupt { .. }
            | Fault::Latency(_)
            | Fault::Hold
            | Fault::StaleList { .. }
            | Fault::StaleGet { .. }
            | Fault::Throttle { .. },
        )
        | None => {}
    }
    plan
}

/// A read has nothing to undo, so an `Applied*` fault is the failure the
/// caller sees.
fn read_fault(fault: Option<Fault>) -> Option<Fault> {
    match fault {
        Some(Fault::AppliedThen(s)) => Some(Fault::Status(s)),
        Some(Fault::Reject412OnRetry) => Some(Fault::Status(412)),
        Some(Fault::AppliedThenTimeout | Fault::AppliedPartial(_) | Fault::LandsLater) => {
            Some(Fault::Timeout)
        }
        other => other,
    }
}

/// The failure a fault gives a request that has no durable effect.
fn plain_failure(fault: Option<Fault>, kind: OpKind, path: &Path) -> Option<Injected> {
    let plan = write_plan(read_fault(fault), kind, path, &PutMode::Overwrite);
    plan.reject.or(plan.after)
}

/// A multipart complete's own verdict and ETag.
pub(crate) struct Multi {
    pub(crate) etag: String,
    pub(crate) reject: Option<Injected>,
}

/// Matches an `If-Match`/`If-None-Match` header value against an ETag.
fn etag_listed(header: &str, etag: &str) -> bool {
    header
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == "*" || candidate == etag)
}

impl Core {
    fn local_now(&self) -> Duration {
        let now = self.bucket.clock_now();
        match lock(&self.hs).offset {
            None => now,
            Some(ClockOffset::Ahead(d)) => now.saturating_add(d),
            Some(ClockOffset::Behind(d)) => now.saturating_sub(d),
        }
    }

    /// Counts an arrival at `point`; true when an armed crash fires (the
    /// handle is then dead).
    fn hit(&self, point: CrashPoint) -> bool {
        let mut hs = lock(&self.hs);
        let count = {
            let c = hs.hits.entry(point).or_default();
            *c = c.saturating_add(1);
            *c
        };
        let fires = hs.armed.iter().any(|(p, at)| *p == point && *at == count);
        if fires {
            hs.dead = true;
        }
        fires
    }

    /// Runs a request at the "server", owned by the bucket: when its caller
    /// drops the future that waits for the answer, the request still runs to
    /// its end (a sent mutation lands, as on S3 after a client timeout).
    async fn detach<T, F, Fut>(self: &Arc<Self>, task: F) -> object_store::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Core>, Reply<T>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = object_store::Result<T>> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let reply = Reply(Arc::new(Mutex::new(Some(tx))));
        let (gone_tx, gone_rx) = watch::channel(false);
        let core = self.clone();
        let task_reply = reply.clone();
        self.bucket.spawn(ABANDONED.scope(gone_rx, async move {
            let result = task(core, task_reply.clone()).await;
            task_reply.send(result);
        }));
        let mut guard = AbandonGuard {
            tx: gone_tx,
            armed: true,
        };
        let answer = rx.await;
        guard.armed = false;
        // No answer: the runtime dropped the request (a shutdown).
        answer.unwrap_or_else(|_| Err(dead_error()))
    }

    /// Starts a request: ticket, rules, then (unless it lands later) the hold
    /// and the latency.
    pub(crate) async fn begin(
        self: &Arc<Self>,
        kind: OpKind,
        key: String,
        range: Option<GetRange>,
        up: u64,
    ) -> object_store::Result<Op> {
        let now = self.bucket.clock_now();
        let (plan, t_start, partition, hold_all) = {
            let mut hs = lock(&self.hs);
            if hs.dead {
                return Err(dead_error());
            }
            let local = match hs.offset {
                None => now,
                Some(ClockOffset::Ahead(d)) => now.saturating_add(d),
                Some(ClockOffset::Behind(d)) => now.saturating_sub(d),
            };
            let n = hs.calls.entry((kind, key.clone())).or_default();
            *n = n.saturating_add(1);
            hs.counters.start(kind, up);
            let partition = hs
                .partitions
                .iter()
                .find(|(from, to, _)| *from <= local && local < *to)
                .map(|(_, _, mode)| *mode);
            let plan = plan_rules(&mut hs.rules, kind, &key, local, &self.rng);
            (plan, local, partition, hs.hold_all)
        };
        let Plan {
            mut fault,
            delay,
            hold,
        } = plan;
        if let Some(mode) = partition {
            fault = Some(if kind.is_mutation() && mode == PartitionMode::After {
                Fault::AppliedThenTimeout
            } else {
                Fault::Timeout
            });
        }
        if fault == Some(Fault::LandsLater) && !kind.is_mutation() {
            fault = Some(Fault::Timeout);
        }
        let lands_later = fault == Some(Fault::LandsLater);
        let (n, seen_seq) = self.bucket.ticket(kind, up);
        let mut op = Op {
            core: self.clone(),
            n,
            kind,
            key,
            range,
            t_start,
            seen_seq,
            fault,
            bytes: up,
            down: 0,
            applied_seq: None,
            t_applied: None,
            applied_keys: Vec::new(),
            pending_hold: hold || lands_later || hold_all != HoldAll::Off,
            hold_unsent: hold_all == HoldAll::NotSent,
            delay,
            lands_later,
            done: false,
        };
        // Let the requests of one batch all start before any lands.
        tokio::task::yield_now().await;
        if !lands_later {
            op.gate().await?;
        }
        Ok(op)
    }

    async fn enter(&self, op: &Op, key: &Path) -> Section {
        let guard = self.bucket.mutation.clone().lock_owned().await;
        let overlapped = self.bucket.overlapped(&op.key, op.seen_seq);
        let (prev, prev_etag) = self.replaced(key).await;
        let prev_body = self.replaced_body(key, prev.as_ref(), &prev_etag).await;
        Section {
            _guard: guard,
            overlapped,
            prev,
            prev_etag,
            prev_body,
        }
    }

    /// The object a mutation of `key` replaces: its meta (with the ETag) and the ETag.
    async fn replaced(&self, key: &Path) -> (Option<ObjectMeta>, Option<String>) {
        match self.bucket.inner.head(key).await {
            Ok(mut meta) => {
                let etag = self.bucket.etag_of(key).await;
                meta.e_tag = etag.clone();
                (Some(meta), etag)
            }
            Err(object_store::Error::NotFound { .. }) => (None, None),
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "s3fault: cannot read the replaced object; a stale LIST will miss it");
                (None, None)
            }
        }
    }

    /// What the mutation replaces, for a stale GET: the bytes when the object
    /// is small enough to keep, else `Large` (a stale GET sees it current).
    async fn replaced_body(
        &self,
        key: &Path,
        prev: Option<&ObjectMeta>,
        etag: &Option<String>,
    ) -> crate::bucket::OldVersion {
        use crate::bucket::OldVersion;
        let Some(meta) = prev else {
            return OldVersion::Absent;
        };
        if usize::try_from(meta.size).map_or(true, |n| n > crate::bucket::STALE_GET_MAX) {
            return OldVersion::Large;
        }
        let read = async { self.bucket.inner.get(key).await?.bytes().await };
        match read.await {
            Ok(bytes) => OldVersion::Body(bytes, etag.clone()),
            Err(_) => OldVersion::Large,
        }
    }

    fn commit(&self, op: &mut Op, section: Section) {
        self.bucket
            .record_replaced(&op.key, section.prev_body.clone());
        let seq = self.bucket.commit_mutation(&op.key, section.prev);
        op.applied_seq = Some(seq);
        op.t_applied = Some(self.bucket.clock_now());
    }

    /// PUT, and the complete of a multipart upload (`kind`).
    pub(crate) async fn put(
        self: &Arc<Self>,
        kind: OpKind,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
        multi: Option<Multi>,
    ) -> object_store::Result<PutResult> {
        let location = location.clone();
        self.detach(move |core, reply| async move {
            core.put_task(kind, location, payload, opts, multi, reply)
                .await
        })
        .await
    }

    async fn put_task(
        self: &Arc<Self>,
        kind: OpKind,
        location: Path,
        payload: PutPayload,
        opts: PutOptions,
        multi: Option<Multi>,
        reply: Reply<PutResult>,
    ) -> object_store::Result<PutResult> {
        let mode = opts.mode.clone();
        let len = u64::try_from(payload.content_length()).unwrap_or(u64::MAX);
        let mut op = self.begin(kind, location.to_string(), None, len).await?;
        let plan = write_plan(op.fault, kind, &location, &mode);
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        let etag = match multi {
            Some(Multi {
                reject: Some((err, outcome)),
                ..
            }) => return op.fail(outcome, err),
            Some(Multi { etag, .. }) => Some(etag),
            None => None,
        };
        if op.lands_later {
            reply.send(Err(timeout_error()));
            op.gate().await?;
        }
        if self.hit(CrashPoint::PutBeforeApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        let section = self.enter(&op, &location).await;
        match self
            .apply_put(&section, kind, &location, payload, opts, etag)
            .await
        {
            Err((err, outcome)) => op.fail(outcome, err),
            Ok(result) => {
                self.commit(&mut op, section);
                if self.hit(CrashPoint::PutAfterApply) {
                    return op.fail(Outcome::Dead, dead_error());
                }
                if op.lands_later {
                    return op.fail(Outcome::Timeout, timeout_error());
                }
                if let Some((err, outcome)) = plan.after {
                    return op.fail(outcome, err);
                }
                op.finish(Outcome::Ok);
                Ok(result)
            }
        }
    }

    /// The conditional write of S3 under the provider preset: the condition is
    /// judged on the content ETags, then the bytes land.
    async fn apply_put(
        &self,
        section: &Section,
        kind: OpKind,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
        etag: Option<String>,
    ) -> Result<PutResult, Injected> {
        let mode = opts.mode.clone();
        let preset = self.bucket.preset;
        if preset == Preset::B2Like && matches!(mode, PutMode::Create) {
            return Err(injected(kind, location, 501, false, &mode));
        }
        let lost: Option<u16> = match &mode {
            PutMode::Overwrite => None,
            PutMode::Create => section.prev_etag.as_ref().map(|_| 412),
            PutMode::Update(want) => match (&section.prev_etag, &want.e_tag) {
                (None, _) => Some(404),
                (Some(cur), Some(want)) if cur == want => None,
                (Some(_), _) => Some(412),
            },
        };
        let lands = match (preset, lost) {
            (_, None) | (Preset::NoConditional, _) => true,
            (Preset::VersionedNonAtomic, Some(_)) => section.overlapped,
            _ => false,
        };
        if let (false, Some(status)) = (lands, lost) {
            if status == 412
                && matches!(mode, PutMode::Update(_))
                && section.overlapped
                && matches!(preset, Preset::AwsLike | Preset::OvhLike)
            {
                let mut shape = Shape::new(method_of(kind), 409);
                if preset == Preset::OvhLike {
                    shape.code = Some("OperationAborted");
                }
                return Err((
                    status_error(location.as_ref(), shape, &mode),
                    Outcome::Status(409),
                ));
            }
            return Err(shaped(location, status, &mode));
        }
        let etag = match etag {
            Some(e) => e,
            None => {
                let mut bytes = Vec::new();
                for chunk in payload.iter() {
                    bytes.extend_from_slice(chunk);
                }
                etag_of_content(&bytes)
            }
        };
        let overwrite = PutOptions {
            mode: PutMode::Overwrite,
            ..opts
        };
        if let Err(e) = self
            .bucket
            .inner
            .put_opts(location, payload, overwrite)
            .await
        {
            let outcome = Outcome::Rejected(variant(&e));
            return Err((e, outcome));
        }
        self.bucket.set_etag(location.as_ref(), etag.clone());
        Ok(PutResult {
            e_tag: Some(etag),
            version: None,
            extensions: Default::default(),
        })
    }

    pub(crate) async fn get(
        self: &Arc<Self>,
        location: &Path,
        mut options: GetOptions,
    ) -> object_store::Result<GetResult> {
        let kind = if options.head {
            OpKind::Head
        } else if options.range.is_some() {
            OpKind::GetRange
        } else {
            OpKind::Get
        };
        let mut op = self
            .begin(kind, location.to_string(), options.range.clone(), 0)
            .await?;
        let fault = read_fault(op.fault);
        if matches!(
            fault,
            Some(Fault::Status(_) | Fault::Bodiless(_) | Fault::Timeout)
        ) {
            if let Some((err, outcome)) = plain_failure(fault, kind, location) {
                return op.fail(outcome, err);
            }
        }
        // The inner store compares its own version counters, so the
        // conditional headers are judged here, on the content ETags.
        let current = self.bucket.etag_of(location).await;
        if let Some(cur) = &current {
            let precondition = options
                .if_match
                .take()
                .is_some_and(|want| !etag_listed(&want, cur));
            let not_modified = options
                .if_none_match
                .take()
                .is_some_and(|have| etag_listed(&have, cur));
            if precondition || not_modified {
                let status = if precondition { 412 } else { 304 };
                let err = status_error(
                    location.as_ref(),
                    Shape::new(method_of(kind), status),
                    &PutMode::Overwrite,
                );
                let outcome = Outcome::Rejected(variant(&err));
                return op.fail(outcome, err);
            }
        }
        options.if_match = None;
        options.if_none_match = None;
        let mut found = match self.bucket.inner.get_opts(location, options).await {
            Ok(found) => found,
            Err(e) => {
                let outcome = Outcome::Rejected(variant(&e));
                return op.fail(outcome, e);
            }
        };
        found.meta.e_tag = current;
        if let (Some(Fault::StaleGet { back }), OpKind::Get) = (fault, kind) {
            use crate::bucket::OldVersion;
            let old = self.bucket.replaced_back(location.as_ref(), back);
            if let Some(OldVersion::Absent) = old {
                let err = object_store::Error::NotFound {
                    path: location.to_string(),
                    source: "injected StaleGet: the key did not exist then".into(),
                };
                let outcome = Outcome::Rejected(variant(&err));
                return op.fail(outcome, err);
            }
            if let Some(OldVersion::Body(bytes, etag)) = old {
                let mut meta = found.meta.clone();
                meta.size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                meta.e_tag = etag;
                let len = meta.size;
                op.down = len;
                op.finish(Outcome::Ok);
                return Ok(GetResult {
                    range: 0..len,
                    payload: GetResultPayload::Stream(Box::pin(futures::stream::once(
                        async move { Ok(bytes) },
                    ))),
                    meta,
                    attributes: found.attributes.clone(),
                    extensions: Default::default(),
                });
            }
        }
        let tamper = match fault {
            Some(f @ (Fault::Truncated(_) | Fault::Corrupt { .. })) if kind != OpKind::Head => {
                Some(f)
            }
            _ => None,
        };
        let out = match tamper {
            Some(f) => match tampered(found, f).await {
                Ok(r) => r,
                Err(e) => {
                    let outcome = Outcome::Rejected(variant(&e));
                    return op.fail(outcome, e);
                }
            },
            None => found,
        };
        if kind != OpKind::Head {
            op.down = out.range.end.saturating_sub(out.range.start);
        }
        op.finish(Outcome::Ok);
        Ok(out)
    }

    pub(crate) async fn delete(self: &Arc<Self>, location: &Path) -> object_store::Result<()> {
        let location = location.clone();
        self.detach(move |core, reply| async move { core.delete_task(location, reply).await })
            .await
    }

    async fn delete_task(
        self: &Arc<Self>,
        location: Path,
        reply: Reply<()>,
    ) -> object_store::Result<()> {
        let mut op = self
            .begin(OpKind::Delete, location.to_string(), None, 0)
            .await?;
        let plan = write_plan(op.fault, OpKind::Delete, &location, &PutMode::Overwrite);
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        if op.lands_later {
            reply.send(Err(timeout_error()));
            op.gate().await?;
        }
        if self.hit(CrashPoint::DeleteBeforeApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        let section = self.enter(&op, &location).await;
        if let Err(e) = self.bucket.inner.delete(&location).await {
            let outcome = Outcome::Rejected(variant(&e));
            return op.fail(outcome, e);
        }
        self.bucket.forget_etag(location.as_ref());
        self.commit(&mut op, section);
        if self.hit(CrashPoint::DeleteAfterApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        if op.lands_later {
            return op.fail(Outcome::Timeout, timeout_error());
        }
        if let Some((err, outcome)) = plan.after {
            return op.fail(outcome, err);
        }
        op.finish(Outcome::Ok);
        Ok(())
    }

    /// One `DeleteObjects` request: per-key results, the fault vocabulary on
    /// the whole batch (a hold parks all of it, `AppliedPartial(k)` deletes the
    /// first `k` keys and then times out).
    pub(crate) async fn delete_batch(
        self: &Arc<Self>,
        paths: Vec<Path>,
    ) -> Vec<object_store::Result<Path>> {
        if paths.is_empty() {
            return Vec::new();
        }
        let keys = paths.clone();
        let outcome = self
            .detach(move |core, reply| async move { core.batch_task(paths, reply).await })
            .await;
        match outcome {
            Ok(results) => results,
            Err(e) => {
                // The request as a whole failed: every key carries the failure.
                let text = e.to_string();
                keys.into_iter()
                    .map(|_| {
                        Err(object_store::Error::Generic {
                            store: "S3",
                            source: text.clone().into(),
                        })
                    })
                    .collect()
            }
        }
    }

    async fn batch_task(
        self: &Arc<Self>,
        paths: Vec<Path>,
        reply: Reply<Vec<object_store::Result<Path>>>,
    ) -> object_store::Result<Vec<object_store::Result<Path>>> {
        let first = paths.first().cloned().unwrap_or_default();
        let mut op = self
            .begin(OpKind::DeleteBatch, first.to_string(), None, 0)
            .await?;
        let plan = write_plan(op.fault, OpKind::DeleteBatch, &first, &PutMode::Overwrite);
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        if op.lands_later {
            reply.send(Err(timeout_error()));
            op.gate().await?;
        }
        if self.hit(CrashPoint::DeleteBeforeApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        let limit = match op.fault {
            Some(Fault::AppliedPartial(k)) => k.min(paths.len()),
            _ => paths.len(),
        };
        let guard = self.bucket.mutation.clone().lock_owned().await;
        let mut deleted = Vec::new();
        let mut first_seq = None;
        for path in paths.iter().take(limit) {
            let (prev, _) = self.replaced(path).await;
            if let Err(e) = self.bucket.inner.delete(path).await {
                drop(guard);
                op.applied_seq = first_seq;
                op.applied_keys = deleted;
                let outcome = Outcome::Rejected(variant(&e));
                return op.fail(outcome, e);
            }
            self.bucket.forget_etag(path.as_ref());
            let seq = self.bucket.commit_mutation(path.as_ref(), prev);
            first_seq.get_or_insert(seq);
            deleted.push(path.to_string());
        }
        drop(guard);
        if !deleted.is_empty() {
            op.applied_seq = first_seq;
            op.t_applied = Some(self.bucket.clock_now());
            op.applied_keys = deleted;
        }
        if self.hit(CrashPoint::DeleteAfterApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        if op.lands_later {
            return op.fail(Outcome::Timeout, timeout_error());
        }
        if let Some((err, outcome)) = plan.after {
            return op.fail(outcome, err);
        }
        op.finish(Outcome::Ok);
        Ok(paths.into_iter().map(Ok).collect())
    }

    async fn copy(
        self: &Arc<Self>,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        let (from, to) = (from.clone(), to.clone());
        self.detach(
            move |core, reply| async move { core.copy_task(from, to, options, reply).await },
        )
        .await
    }

    async fn copy_task(
        self: &Arc<Self>,
        from: Path,
        to: Path,
        options: CopyOptions,
        reply: Reply<()>,
    ) -> object_store::Result<()> {
        let mut op = self.begin(OpKind::Copy, to.to_string(), None, 0).await?;
        let plan = write_plan(op.fault, OpKind::Copy, &to, &PutMode::Overwrite);
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        if op.lands_later {
            reply.send(Err(timeout_error()));
            op.gate().await?;
        }
        if self.hit(CrashPoint::PutBeforeApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        let section = self.enter(&op, &to).await;
        let options = if self.bucket.preset == Preset::NoConditional {
            CopyOptions {
                mode: CopyMode::Overwrite,
                ..options
            }
        } else {
            options
        };
        let source_etag = self.bucket.etag_of(&from).await;
        match self.bucket.inner.copy_opts(&from, &to, options).await {
            Ok(()) => {}
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => {
                let (err, outcome) = shaped(&to, 412, &PutMode::Create);
                return op.fail(outcome, err);
            }
            Err(e) => {
                let outcome = Outcome::Rejected(variant(&e));
                return op.fail(outcome, e);
            }
        }
        if let Some(etag) = source_etag {
            self.bucket.set_etag(to.as_ref(), etag);
        }
        self.commit(&mut op, section);
        if self.hit(CrashPoint::PutAfterApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        if op.lands_later {
            return op.fail(Outcome::Timeout, timeout_error());
        }
        if let Some((err, outcome)) = plan.after {
            return op.fail(outcome, err);
        }
        op.finish(Outcome::Ok);
        Ok(())
    }

    /// One LIST page: the objects under `prefix` after the key `after`, in key
    /// order, possibly stale or cut short.
    async fn list_items(
        self: &Arc<Self>,
        prefix: Option<Path>,
        after: Option<String>,
    ) -> object_store::Result<ListOut> {
        let key = prefix.as_ref().map(|p| p.to_string()).unwrap_or_default();
        let mut op = self.begin(OpKind::List, key.clone(), None, 0).await?;
        let fault = read_fault(op.fault);
        if matches!(
            fault,
            Some(Fault::Status(_) | Fault::Bodiless(_) | Fault::Timeout)
        ) {
            if let Some((err, outcome)) =
                plain_failure(fault, OpKind::List, &Path::from(key.as_str()))
            {
                return op.fail(outcome, err);
            }
        }
        let mut items: Vec<ObjectMeta> =
            match self.bucket.inner.list(prefix.as_ref()).try_collect().await {
                Ok(items) => items,
                Err(e) => {
                    let outcome = Outcome::Rejected(variant(&e));
                    return op.fail(outcome, e);
                }
            };
        for meta in &mut items {
            if let Some(etag) = self.bucket.etag_of(&meta.location).await {
                meta.e_tag = Some(etag);
            }
        }
        if let Some(Fault::StaleList { ops }) = fault {
            items = self.bucket.rewind(items, ops);
            if let Some(p) = prefix.as_ref() {
                items.retain(|m| m.location.prefix_matches(p));
            }
        }
        items.sort_by(|a, b| a.location.cmp(&b.location));
        if let Some(after) = &after {
            items.retain(|m| m.location.as_ref() > after.as_str());
        }
        let page = self.bucket.list_page;
        let more = items.len() > page;
        items.truncate(page);
        let mut tail = None;
        if self.hit(CrashPoint::ListMidPage) {
            items.truncate(items.len() / 2);
            tail = Some(dead_error());
            op.finish(Outcome::Dead);
        } else {
            op.finish(Outcome::Ok);
        }
        Ok(ListOut { items, more, tail })
    }

    pub(crate) async fn multipart_create(
        self: &Arc<Self>,
        location: &Path,
        mode: CompleteMode,
    ) -> object_store::Result<FaultyUpload> {
        let mut op = self
            .begin(OpKind::MultipartCreate, location.to_string(), None, 0)
            .await?;
        if let Some((err, outcome)) = plain_failure(op.fault, OpKind::MultipartCreate, location) {
            return op.fail(outcome, err);
        }
        let id = self
            .bucket
            .open_upload(self.name.clone(), location.to_string());
        op.finish(Outcome::Ok);
        Ok(FaultyUpload::new(self.clone(), location.clone(), mode, id))
    }

    /// Stages one part; the error faults of `MultipartPart` apply.
    pub(crate) async fn multipart_part(
        self: &Arc<Self>,
        location: &Path,
        data: Bytes,
        stage: impl FnOnce(Bytes),
    ) -> object_store::Result<()> {
        let up = u64::try_from(data.len()).unwrap_or(u64::MAX);
        let mut op = self
            .begin(OpKind::MultipartPart, location.to_string(), None, up)
            .await?;
        let plan = write_plan(
            op.fault,
            OpKind::MultipartPart,
            location,
            &PutMode::Overwrite,
        );
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        stage(data);
        if let Some((err, outcome)) = plan.after {
            return op.fail(outcome, err);
        }
        op.finish(Outcome::Ok);
        Ok(())
    }

    pub(crate) async fn multipart_abort(
        self: &Arc<Self>,
        location: &Path,
    ) -> object_store::Result<()> {
        let mut op = self
            .begin(OpKind::MultipartAbort, location.to_string(), None, 0)
            .await?;
        if let Some((err, outcome)) = plain_failure(op.fault, OpKind::MultipartAbort, location) {
            return op.fail(outcome, err);
        }
        op.finish(Outcome::Ok);
        Ok(())
    }
}

struct ListOut {
    items: Vec<ObjectMeta>,
    /// Another page follows.
    more: bool,
    /// The error a listing that died mid-page ends with.
    tail: Option<object_store::Error>,
}

/// `full` with a fault's damage: cut short, or one byte flipped.
async fn tampered(full: GetResult, fault: Fault) -> object_store::Result<GetResult> {
    let mut meta = full.meta.clone();
    let attributes = full.attributes.clone();
    let start = full.range.start;
    let mut bytes = full.bytes().await?;
    let whole = start == 0 && u64::try_from(bytes.len()).is_ok_and(|n| n == meta.size);
    match fault {
        Fault::Truncated(n) => {
            bytes.truncate(n);
            if whole {
                meta.size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            }
        }
        Fault::Corrupt { offset, mask } => {
            let mut v = bytes.to_vec();
            let Some(b) = v.get_mut(offset) else {
                // A script that corrupts nothing would pass vacuously.
                return Err(object_store::Error::Generic {
                    store: "S3",
                    source: Box::new(std::io::Error::other(format!(
                        "injected Corrupt offset {offset} is beyond the {} returned bytes",
                        v.len()
                    ))),
                });
            };
            *b ^= mask;
            bytes = Bytes::from(v);
        }
        _ => {}
    }
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let range: Range<u64> = start..start.saturating_add(len);
    Ok(GetResult {
        range,
        payload: GetResultPayload::Stream(Box::pin(futures::stream::once(
            async move { Ok(bytes) },
        ))),
        meta,
        attributes,
        extensions: Default::default(),
    })
}

/// The objects and common prefixes directly under `prefix`.
fn delimit(prefix: Option<&Path>, items: Vec<ObjectMeta>) -> ListResult {
    let root = prefix.cloned().unwrap_or_default();
    let mut common = BTreeSet::new();
    let mut objects = Vec::new();
    for meta in items {
        let (first, nested) = {
            let Some(mut rest) = meta.location.prefix_match(&root) else {
                continue;
            };
            let Some(first) = rest.next() else {
                continue;
            };
            (first.as_ref().to_string(), rest.next().is_some())
        };
        if nested {
            common.insert(root.clone().join(first));
        } else {
            objects.push(meta);
        }
    }
    ListResult {
        common_prefixes: common.into_iter().collect(),
        objects,
        extensions: Default::default(),
    }
}

/// Where a paged listing stands.
enum Page {
    First,
    After(String),
    Done,
}

#[async_trait::async_trait]
impl ObjectStore for FaultyStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.core
            .put(OpKind::Put, location, payload, opts, None)
            .await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        // Fake-only: the real `AmazonS3` ignores extensions, so production code
        // must send its own conditional Complete.
        let mode = opts
            .extensions
            .get::<CompleteMode>()
            .copied()
            .unwrap_or_default();
        Ok(Box::new(self.core.multipart_create(location, mode).await?))
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.core.get(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let core = self.core.clone();
        locations
            .chunks(1000)
            .then(move |chunk| {
                let core = core.clone();
                async move {
                    let mut out = Vec::new();
                    let mut paths = Vec::new();
                    for location in chunk {
                        match location {
                            Ok(path) => paths.push(path),
                            Err(e) => out.push(Err(e)),
                        }
                    }
                    // One key is a plain DELETE request; several are one
                    // `DeleteObjects` request.
                    if let [only] = paths.as_slice() {
                        let result = core.delete(only).await.map(|()| only.clone());
                        out.push(result);
                    } else {
                        out.extend(core.delete_batch(paths).await);
                    }
                    futures::stream::iter(out)
                }
            })
            .flatten()
            .boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let core = self.core.clone();
        let prefix = prefix.cloned();
        futures::stream::unfold(Page::First, move |page| {
            let core = core.clone();
            let prefix = prefix.clone();
            async move {
                let after = match page {
                    Page::Done => return None,
                    Page::First => None,
                    Page::After(key) => Some(key),
                };
                match core.list_items(prefix, after).await {
                    Err(e) => Some((vec![Err(e)], Page::Done)),
                    Ok(out) => {
                        let next = match (&out.tail, out.more, out.items.last()) {
                            (None, true, Some(last)) => Page::After(last.location.to_string()),
                            _ => Page::Done,
                        };
                        let mut batch: Vec<_> = out.items.into_iter().map(Ok).collect();
                        batch.extend(out.tail.map(Err));
                        Some((batch, next))
                    }
                }
            }
        })
        .flat_map(futures::stream::iter)
        .boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        let mut all = Vec::new();
        let mut after = None;
        loop {
            let out = self.core.list_items(prefix.cloned(), after).await?;
            if let Some(e) = out.tail {
                return Err(e);
            }
            after = out.items.last().map(|m| m.location.to_string());
            all.extend(out.items);
            if !out.more {
                break;
            }
        }
        Ok(delimit(prefix, all))
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.core.copy(from, to, options).await
    }
}
