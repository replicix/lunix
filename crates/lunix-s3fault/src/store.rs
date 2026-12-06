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
use tokio::sync::OwnedMutexGuard;

use crate::bucket::{lock, Bucket, Preset};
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
    hold_all: bool,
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
        lock(&self.core.hs).hold_all = on;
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

/// A request in flight. Finishing it writes its op record; dropping it
/// unfinished (a cancelled caller) records `Dropped`.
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
    done: bool,
}

impl Op {
    fn finish(&mut self, outcome: Outcome) {
        if self.done {
            return;
        }
        self.done = true;
        let record = OpRecord {
            n: self.n,
            handle: self.core.name.clone(),
            kind: self.kind,
            key: self.key.clone(),
            range: self.range.clone(),
            outcome,
            applied: self.applied_seq.is_some(),
            applied_seq: self.applied_seq,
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
        Some(Fault::AppliedThenTimeout) => plan.after = Some((timeout_error(), Outcome::Timeout)),
        // Read-side and scheduling faults leave a write alone.
        Some(
            Fault::Truncated(_)
            | Fault::Corrupt { .. }
            | Fault::Latency(_)
            | Fault::Hold
            | Fault::StaleList { .. }
            | Fault::Throttle { .. },
        )
        | None => {}
    }
    plan
}

/// The failure a fault gives a request that has no durable effect (or whose
/// effect is not modelled): the caller sees the error either way.
fn plain_failure(fault: Option<Fault>, kind: OpKind, path: &Path) -> Option<Injected> {
    let plan = write_plan(fault, kind, path, &PutMode::Overwrite);
    plan.reject.or(plan.after)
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

    /// Starts a request: ticket, rules, overlap, then hold and latency.
    pub(crate) async fn begin(
        self: &Arc<Self>,
        kind: OpKind,
        key: String,
        range: Option<GetRange>,
        up: u64,
    ) -> object_store::Result<Op> {
        let now = self.bucket.clock_now();
        let (plan, t_start, partition) = {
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
            let mut plan = plan_rules(&mut hs.rules, kind, &key, local, &self.rng);
            if hs.hold_all {
                plan.hold = true;
            }
            (plan, local, partition)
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
        let (n, seen_seq) = self.bucket.ticket(kind, up);
        let op = Op {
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
            done: false,
        };
        // Let the requests of one batch all start before any lands.
        tokio::task::yield_now().await;
        if hold {
            let (guard, released) = self.bucket.park(HeldOp {
                id: n,
                handle: self.name.clone(),
                kind,
                key: op.key.clone(),
            });
            // A dropped sender means the bucket is gone: proceed.
            let _ = released.await;
            drop(guard);
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(op)
    }

    async fn enter(&self, op: &Op, key: &Path) -> Section {
        let guard = self.bucket.mutation.clone().lock_owned().await;
        let overlapped = self.bucket.overlapped(&op.key, op.seen_seq);
        let prev = match self.bucket.inner.head(key).await {
            Ok(meta) => Some(meta),
            Err(object_store::Error::NotFound { .. }) => None,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "s3fault: cannot read the replaced object; a stale LIST will miss it");
                None
            }
        };
        Section {
            _guard: guard,
            overlapped,
            prev,
        }
    }

    fn commit(&self, op: &mut Op, section: Section) {
        let seq = self.bucket.commit_mutation(&op.key, section.prev);
        op.applied_seq = Some(seq);
    }

    /// PUT, and the complete of a multipart upload (`kind`).
    pub(crate) async fn put(
        self: &Arc<Self>,
        kind: OpKind,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        let mode = opts.mode.clone();
        let len = u64::try_from(payload.content_length()).unwrap_or(u64::MAX);
        let mut op = self.begin(kind, location.to_string(), None, len).await?;
        let plan = write_plan(op.fault, kind, location, &mode);
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        if self.hit(CrashPoint::PutBeforeApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        let section = self.enter(&op, location).await;
        let landed = self.apply_put(&section, location, payload, opts).await;
        match landed {
            Err((err, outcome)) => op.fail(outcome, err),
            Ok(result) => {
                self.commit(&mut op, section);
                if self.hit(CrashPoint::PutAfterApply) {
                    return op.fail(Outcome::Dead, dead_error());
                }
                if let Some((err, outcome)) = plan.after {
                    return op.fail(outcome, err);
                }
                op.finish(Outcome::Ok);
                Ok(result)
            }
        }
    }

    /// The inner PUT, through the provider preset.
    async fn apply_put(
        &self,
        section: &Section,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult, Injected> {
        let inner = &self.bucket.inner;
        let mode = opts.mode.clone();
        let conditional = !matches!(mode, PutMode::Overwrite);
        let preset = self.bucket.preset;
        let overwrite = |opts: &PutOptions| PutOptions {
            mode: PutMode::Overwrite,
            ..opts.clone()
        };
        let result = match preset {
            Preset::NoConditional => inner.put_opts(location, payload, overwrite(&opts)).await,
            Preset::B2Like if matches!(mode, PutMode::Create) => {
                return Err(injected(OpKind::Put, location, 501, false, &mode));
            }
            Preset::VersionedNonAtomic if conditional && section.overlapped => {
                match inner
                    .put_opts(location, payload.clone(), opts.clone())
                    .await
                {
                    Err(
                        object_store::Error::AlreadyExists { .. }
                        | object_store::Error::Precondition { .. },
                    ) => inner.put_opts(location, payload, overwrite(&opts)).await,
                    other => other,
                }
            }
            Preset::MinioLike
            | Preset::AwsLike
            | Preset::OvhLike
            | Preset::VersionedNonAtomic
            | Preset::B2Like => inner.put_opts(location, payload, opts).await,
        };
        match result {
            Ok(r) => Ok(r),
            Err(object_store::Error::Precondition { .. })
                if matches!(mode, PutMode::Update(_))
                    && section.overlapped
                    && matches!(preset, Preset::AwsLike | Preset::OvhLike) =>
            {
                let mut shape = Shape::new("PUT", 409);
                if preset == Preset::OvhLike {
                    shape.code = Some("OperationAborted");
                }
                Err((
                    status_error(location.as_ref(), shape, &mode),
                    Outcome::Status(409),
                ))
            }
            // The inner store words a lost conditional write in its own way;
            // a provider answers 412 (404 for an `If-Match` on a missing key).
            Err(
                object_store::Error::Precondition { .. }
                | object_store::Error::AlreadyExists { .. },
            ) => Err(shaped(location, 412, &mode)),
            Err(object_store::Error::NotFound { .. }) if matches!(mode, PutMode::Update(_)) => {
                Err(shaped(location, 404, &mode))
            }
            Err(e) => {
                let outcome = Outcome::Rejected(variant(&e));
                Err((e, outcome))
            }
        }
    }

    pub(crate) async fn get(
        self: &Arc<Self>,
        location: &Path,
        options: GetOptions,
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
        let fault = op.fault;
        // A refused read has no effect to undo, so the `Applied*` faults leave
        // reads alone.
        if matches!(
            fault,
            Some(Fault::Status(_) | Fault::Bodiless(_) | Fault::Timeout)
        ) {
            if let Some((err, outcome)) = plain_failure(fault, kind, location) {
                return op.fail(outcome, err);
            }
        }
        let found = match self.bucket.inner.get_opts(location, options).await {
            Ok(found) => found,
            Err(e) => {
                let outcome = Outcome::Rejected(variant(&e));
                return op.fail(outcome, e);
            }
        };
        let tamper = match fault {
            Some(f @ (Fault::Truncated(_) | Fault::Corrupt { .. })) if !op.kind.is_head() => {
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
        if !op.kind.is_head() {
            op.down = out.range.end.saturating_sub(out.range.start);
        }
        op.finish(Outcome::Ok);
        Ok(out)
    }

    pub(crate) async fn delete(self: &Arc<Self>, location: &Path) -> object_store::Result<()> {
        let mut op = self
            .begin(OpKind::Delete, location.to_string(), None, 0)
            .await?;
        let plan = write_plan(op.fault, OpKind::Delete, location, &PutMode::Overwrite);
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        if self.hit(CrashPoint::DeleteBeforeApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        let section = self.enter(&op, location).await;
        if let Err(e) = self.bucket.inner.delete(location).await {
            let outcome = Outcome::Rejected(variant(&e));
            return op.fail(outcome, e);
        }
        self.commit(&mut op, section);
        if self.hit(CrashPoint::DeleteAfterApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        if let Some((err, outcome)) = plan.after {
            return op.fail(outcome, err);
        }
        op.finish(Outcome::Ok);
        Ok(())
    }

    async fn copy(
        self: &Arc<Self>,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        let mut op = self.begin(OpKind::Copy, to.to_string(), None, 0).await?;
        let plan = write_plan(op.fault, OpKind::Copy, to, &PutMode::Overwrite);
        if let Some((err, outcome)) = plan.reject {
            return op.fail(outcome, err);
        }
        if self.hit(CrashPoint::PutBeforeApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        let section = self.enter(&op, to).await;
        let options = if self.bucket.preset == Preset::NoConditional {
            CopyOptions {
                mode: CopyMode::Overwrite,
                ..options
            }
        } else {
            options
        };
        if let Err(e) = self.bucket.inner.copy_opts(from, to, options).await {
            let outcome = Outcome::Rejected(variant(&e));
            return op.fail(outcome, e);
        }
        self.commit(&mut op, section);
        if self.hit(CrashPoint::PutAfterApply) {
            return op.fail(Outcome::Dead, dead_error());
        }
        if let Some((err, outcome)) = plan.after {
            return op.fail(outcome, err);
        }
        op.finish(Outcome::Ok);
        Ok(())
    }

    /// All objects under `prefix`, in key order, possibly stale or cut short.
    async fn list_items(self: &Arc<Self>, prefix: Option<Path>) -> object_store::Result<ListOut> {
        let key = prefix.as_ref().map(|p| p.to_string()).unwrap_or_default();
        let mut op = self.begin(OpKind::List, key.clone(), None, 0).await?;
        let fault = op.fault;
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
        if let Some(Fault::StaleList { ops }) = fault {
            items = self.bucket.rewind(items, ops);
            if let Some(p) = prefix.as_ref() {
                items.retain(|m| m.location.prefix_matches(p));
            }
        }
        items.sort_by(|a, b| a.location.cmp(&b.location));
        let mut tail = None;
        if self.hit(CrashPoint::ListMidPage) {
            items.truncate(items.len() / 2);
            tail = Some(dead_error());
            op.finish(Outcome::Dead);
        } else {
            op.finish(Outcome::Ok);
        }
        Ok(ListOut { items, tail })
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
        op.finish(Outcome::Ok);
        Ok(FaultyUpload::new(self.clone(), location.clone(), mode))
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

impl OpKind {
    fn is_head(self) -> bool {
        self == OpKind::Head
    }
}

struct ListOut {
    items: Vec<ObjectMeta>,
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
            if let Some(b) = v.get_mut(offset) {
                *b ^= mask;
            }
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

#[async_trait::async_trait]
impl ObjectStore for FaultyStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.core.put(OpKind::Put, location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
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
            .then(move |location| {
                let core = core.clone();
                async move {
                    let path = location?;
                    core.delete(&path).await?;
                    Ok(path)
                }
            })
            .boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let core = self.core.clone();
        let prefix = prefix.cloned();
        futures::stream::once(async move { core.list_items(prefix).await })
            .flat_map(|listed| match listed {
                Err(e) => futures::stream::iter(vec![Err(e)]).boxed(),
                Ok(out) => {
                    futures::stream::iter(out.items.into_iter().map(Ok).chain(out.tail.map(Err)))
                        .boxed()
                }
            })
            .boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        let out = self.core.list_items(prefix.cloned()).await?;
        if let Some(e) = out.tail {
            return Err(e);
        }
        Ok(delimit(prefix, out.items))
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
