//! The remote half of the collector, over ports (design sections 5 and 6).
//!
//! [`RemoteGc`] implements [`RemoteHalf`]. It decides nothing about liveness:
//! the collector's mark and judge do that. It applies the extra conditions of
//! rule 3 ([`gate::decide`](super::gate::decide)) to a verdict `Delete`, hands
//! the key to the [`Sender`] (the reaper) and gives the settled keys back for
//! stage C. Every dependency on the bucket, the lease, the tier and the
//! reaper is a port, so `lunix-gc` stays free of `lunix-s3` and `lunix-sync`;
//! the wiring (`lunix_sync::reap::half`) builds the ports.
//!
//! Nothing here is durable. The queue and the answers are memory only; after
//! a crash or a new tenure the next pass derives everything again from the
//! condemned list (R3).

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, SegId};
use lunix_iface::index::ChunkIndex;
use lunix_iface::Result;

use super::commits::KindMemo;
use super::config::RemoteConfig;
use super::confirm::{self, Evidence};
use super::epoch::{HighWaterMark, OpenFloor, OrphanRule};
use super::gate::{self, Authority, Decision, Inputs};
use super::ports::{
    Admit, Asked, AuthorityRead, Drained, Gen, Gone, Heads, KindAnswer, KindReads, LocalSide,
    ObjHead, RemoteHalf, RemoteStats, RepairAnswer, RepairSink, Sender, Settle, SourceReads,
    SubmitFail, Unsent, WindowFacts,
};
use super::queue::{key_of, InFlight};
use super::vouch::MarkStart;
use crate::condemned::ObjectRef;

/// The index does not dedup at the token's epoch.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
#[error("the index dedup scope {scope} is not the token's epoch {epoch}")]
pub struct ScopeError {
    /// The scope in force.
    pub scope: u64,
    /// The token's epoch.
    pub epoch: u64,
}

/// Proof that the volume's index dedups at exactly the token's epoch (E-a,
/// design section 9, review 47 M3). It can be had only from
/// [`DedupProof::check`], so a half cannot be built over an index that was
/// opened at scope 0 (a destage that dedups into an earlier-epoch segment
/// with no vouch loses acknowledged data once a delete lands). The raise
/// belongs to the engine, at open and at every arm of the switch (M16).
#[derive(Clone, Copy, Debug)]
pub struct DedupProof(());

impl DedupProof {
    /// Checks `index.dedup_scope() == token`; it never raises the scope.
    ///
    /// # Errors
    /// [`ScopeError`] when the scope is below or above the token's epoch.
    pub fn check(index: &dyn ChunkIndex, token: Epoch) -> std::result::Result<Self, ScopeError> {
        let scope = index.dedup_scope();
        if scope == token.0 {
            Ok(Self(()))
        } else {
            Err(ScopeError {
                scope,
                epoch: token.0,
            })
        }
    }
}

/// What [`RemoteGc::new`] needs.
pub struct HalfParts {
    /// The dedup scope is the token's (M3).
    pub scope: DedupProof,
    /// The settings in force.
    pub config: RemoteConfig,
    /// The owner's authority and window.
    pub auth: Arc<dyn AuthorityRead>,
    /// The first id this engine instance could allocate (C4): read once,
    /// before the first allocation of the process.
    pub open_floor: OpenFloor,
    /// The view's monotonic clock when the token was confirmed: a mark that
    /// began earlier is `MarkStart::Before` (C11, C13).
    pub confirmed_at: Duration,
    /// The reaper.
    pub sender: Arc<dyn Sender>,
    /// The tier's stage C calls.
    pub local: Arc<dyn LocalSide>,
    /// The `ConfirmGone` HEADs.
    pub heads: Arc<dyn Heads>,
    /// The commit-kind reads, on a thread of their own (M2).
    pub kinds: Arc<dyn KindReads>,
    /// The ranged reads of compaction from sources only in the bucket.
    pub source: Arc<dyn SourceReads>,
    /// The publisher's repair port; `None` answers every repair `Pending`
    /// (fail closed: the entry stays listed).
    pub repair: Option<Arc<dyn RepairSink>>,
    /// The remote grace floor from the shared function of the wiring: the
    /// least wait between the anchor of a possibly sent DELETE and the first
    /// HEAD or PUT of a repair.
    pub repair_floor: Duration,
    /// [`RemoteHalf::upload_floor`], from the wiring: built on the client this
    /// attach made, so the figures are the ones its uploads run under.
    pub upload_floor: Arc<dyn Fn(u64) -> Duration + Send + Sync>,
}

/// The remote half.
pub struct RemoteGc {
    parts: HalfParts,
    memo: Mutex<KindMemo>,
    /// Commits the bucket answered 404 for, until they are forgotten.
    gone: Mutex<std::collections::BTreeSet<CommitSeq>>,
    inflight: InFlight,
    stats: Mutex<RemoteStats>,
    #[cfg(feature = "mutate")]
    off: Option<gate::Gate>,
}

impl std::fmt::Debug for RemoteGc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteGc")
            .field("in_flight", &self.inflight.len())
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // No panic point inside the guarded sections: a poisoned lock is still
    // consistent.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl RemoteGc {
    /// A half for one tenure. Production code builds it through
    /// `lunix_sync::reap::half::build_half`, which checks the index; the
    /// [`DedupProof`] in `parts` cannot be made without that check.
    pub fn new(parts: HalfParts) -> Self {
        Self {
            parts,
            memo: Mutex::new(KindMemo::new()),
            gone: Mutex::new(std::collections::BTreeSet::new()),
            inflight: InFlight::default(),
            stats: Mutex::new(RemoteStats::default()),
            #[cfg(feature = "mutate")]
            off: None,
        }
    }

    /// The half with one condition of rule 3 switched off, for the mutation
    /// gate (`tests/remote_mutate.rs`). Exists only under the `mutate`
    /// feature: the shipped build has no switch.
    #[cfg(feature = "mutate")]
    #[must_use]
    pub fn with_gate_off(mut self, gate: gate::Gate) -> Self {
        self.off = Some(gate);
        self
    }

    fn bump<R>(&self, f: impl FnOnce(&mut RemoteStats) -> R) -> R {
        f(&mut lock(&self.stats))
    }

    #[cfg(feature = "mutate")]
    fn decide(&self, i: &Inputs) -> Decision {
        gate::decide_gated(i, self.off)
    }

    #[cfg(not(feature = "mutate"))]
    fn decide(&self, i: &Inputs) -> Decision {
        gate::decide(i)
    }
}

impl RemoteHalf for RemoteGc {
    fn config(&self) -> RemoteConfig {
        self.parts.config
    }

    fn source_reads(&self) -> Arc<dyn SourceReads> {
        Arc::clone(&self.parts.source)
    }

    fn verify_source_ids(&self) -> bool {
        #[cfg(feature = "mutate")]
        if self.off == Some(gate::Gate::SourceVerifyId) {
            return false;
        }
        true
    }

    fn authority(&self) -> Authority {
        self.parts.auth.authority()
    }

    fn orphan_rule(&self, mark: HighWaterMark) -> Option<OrphanRule> {
        // No rule without a confirmed, live token (C4): the phase 1 rule
        // keeps everything above the mark.
        match self.parts.auth.authority() {
            Authority::Confirmed => Some(OrphanRule::new(
                self.parts.auth.epoch(),
                self.parts.open_floor,
                mark,
            )),
            Authority::NoToken | Authority::EpochChanged | Authority::NotLive(_) => None,
        }
    }

    fn token_epoch(&self) -> Epoch {
        self.parts.auth.epoch()
    }

    fn mark_start(&self, started: Duration) -> MarkStart {
        if started >= self.parts.confirmed_at {
            MarkStart::AfterEpochConfirmed
        } else {
            MarkStart::Before
        }
    }

    fn window(&self) -> Option<WindowFacts> {
        self.parts.auth.window()
    }

    fn commits_listed(&self) -> bool {
        self.parts.auth.commits_listed()
    }

    fn kinds_closed(&self) -> bool {
        self.parts.kinds.is_closed()
    }

    fn commit_kind(&self, seq: CommitSeq) -> KindAnswer {
        if let Some(p) = lock(&self.memo).get(seq) {
            return KindAnswer::Known(p);
        }
        if lock(&self.gone).contains(&seq) {
            return KindAnswer::Gone;
        }
        match self.parts.kinds.take(seq) {
            Some(KindAnswer::Known(p)) => {
                lock(&self.memo).insert(seq, p);
                KindAnswer::Known(p)
            }
            Some(KindAnswer::Gone) => {
                lock(&self.gone).insert(seq);
                KindAnswer::Gone
            }
            Some(KindAnswer::Failed) => KindAnswer::Failed,
            Some(KindAnswer::Pending) | None => match self.parts.kinds.request(seq) {
                Asked::Taken | Asked::Full => KindAnswer::Pending,
                // No answer will ever come: failed, not pending (S14).
                Asked::Closed => {
                    if self.bump(|s| {
                        s.kinds_closed += 1;
                        s.kinds_closed == 1
                    }) {
                        tracing::error!(
                            "gc: the commit-kind thread is gone; no commit is deleted until the wiring builds a new one"
                        );
                    }
                    KindAnswer::Failed
                }
            },
        }
    }

    fn forget_commit(&self, seq: CommitSeq) {
        lock(&self.gone).remove(&seq);
        lock(&self.memo).forget(seq);
    }

    fn admit(&self, obj: ObjectRef, inputs: &Inputs) -> Admit {
        if let Decision::Defer(c) = self.decide(inputs) {
            return Admit::Deferred(c);
        }
        let Ok(key) = key_of(obj) else {
            return Admit::Later;
        };
        // Recorded before the submit: a key that settles at once is mapped.
        self.inflight.add(key.clone(), obj);
        match self.parts.sender.submit(&key) {
            Ok(()) => Admit::Queued,
            Err(e) => {
                self.inflight.drop_key(&key);
                match e {
                    SubmitFail::QueueFull => {
                        self.bump(|s| s.queue_full += 1);
                        Admit::QueueFull
                    }
                    SubmitFail::Closed => {
                        self.bump(|s| s.reaper_closed += 1);
                        Admit::Closed
                    }
                    SubmitFail::Busy | SubmitFail::NotDeletable => Admit::Later,
                }
            }
        }
    }

    fn cancel(&self, obj: ObjectRef) {
        if let Ok(key) = key_of(obj) {
            // Flag only: the key stays mapped until its result is drained.
            self.parts.sender.cancel(&key);
        }
    }

    fn settled_elsewhere(&self, obj: ObjectRef) {
        if let Ok(key) = key_of(obj) {
            self.parts.sender.settled_elsewhere(&key);
        }
    }

    fn drain(&self) -> Vec<Drained> {
        let mut out = Vec::new();
        for s in self.parts.sender.drain() {
            let Some(obj) = self.inflight.take(&s.key) else {
                tracing::warn!(
                    key = s.key.as_str(),
                    "gc: the reaper settled a key nobody queued"
                );
                continue;
            };
            self.bump(|st| match s.settle {
                Settle::Deleted | Settle::AlreadyGone => st.deleted += 1,
                Settle::Ambiguous => st.ambiguous += 1,
                Settle::Unsent(Unsent::Fence) => st.unsent_fence += 1,
                Settle::Unsent(Unsent::Prep) => st.unsent_prep += 1,
                Settle::Unsent(Unsent::Cancelled) => st.unsent_cancel += 1,
                Settle::Unsent(Unsent::Floor) => st.unsent_floor += 1,
                Settle::Unsent(Unsent::Busy | Unsent::Closed) => st.unsent_busy += 1,
            });
            out.push(Drained {
                obj,
                settle: s.settle,
                settled_at: s.settled_at,
            });
        }
        out
    }

    fn finish_segment(&self, seg: SegId) -> Result<u64> {
        self.parts.local.unlink_segment(seg)
    }

    fn clear_mark(&self, obj: ObjectRef) -> bool {
        match obj {
            ObjectRef::Segment(s) => self.parts.local.clear_segment_mark(s),
            ObjectRef::Pack(p) => self.parts.local.clear_pack_mark(p),
            ObjectRef::Run(_) | ObjectRef::Commit(_) => true,
        }
    }

    fn confirm_gone(&self, seg: SegId) -> Gone {
        let (gone, ev) = confirm::step(&*self.parts.heads, seg);
        match ev {
            Evidence::None => {}
            Evidence::Absent => self.bump(|s| s.gone_confirmed += 1),
            Evidence::Rerecorded => self.bump(|s| s.gone_rerecorded += 1),
            Evidence::Failed => self.bump(|s| s.gone_failed += 1),
            Evidence::Closed => {
                if self.bump(|s| {
                    s.heads_closed += 1;
                    s.heads_closed == 1
                }) {
                    tracing::error!(
                        "gc: the confirm-gone thread is gone; no unlisted segment is dropped until the wiring builds a new one"
                    );
                }
            }
        }
        gone
    }

    fn forget_scanned(&self, obj: ObjectRef) {
        self.parts.local.forget_scanned(obj);
    }

    fn repair(&self, obj: ObjectRef, gen: Gen, not_before: Duration) -> RepairAnswer {
        match &self.parts.repair {
            Some(sink) => sink.repair(obj, gen, not_before),
            None => RepairAnswer::Pending,
        }
    }

    fn head_object(&self, obj: ObjectRef, not_before: Duration) -> ObjHead {
        match &self.parts.repair {
            Some(sink) => sink.head_object(obj, not_before),
            None => ObjHead::Pending,
        }
    }

    fn repair_floor(&self) -> Duration {
        self.parts.repair_floor
    }

    fn upload_floor(&self, bytes: u64) -> Duration {
        (self.parts.upload_floor)(bytes)
    }

    fn stats(&self) -> RemoteStats {
        *lock(&self.stats)
    }
}
