//! P5: the account after a commit is on the bucket byte for byte.
//!
//! Order (each step durable before the next, each failure mode stated):
//! floor and `max_epoch` together (FZ6), the `state/sync` hint, the pin drop,
//! then the in-memory notes. A crash anywhere re-derives a superset of the
//! pins at the next open (the floor is raise-only).

use std::sync::atomic::Ordering;
use std::time::Duration;

use lunix_format::local::RollbackFloor;
use lunix_format::CommitSeq;
use lunix_iface::sync::AuthorityState;
use lunix_iface::ErrorKind;

use super::core::{Entry, Main};
use super::deps::SyncHint;
use super::{lock, Halt, StopReason};

/// The drain rate averages this many publications.
const RATE_WINDOW: usize = 4;

impl Main {
    pub(crate) fn p5(&mut self, e: Entry, bytes: &[u8]) -> Result<(), Halt> {
        let sh = self.sh.clone();
        let seq = e.seq;
        let hash = sh.d.codec.object_hash(bytes);

        // 2. The rollback floor and max_epoch, after the bucket holds it.
        let want = RollbackFloor {
            max_commit_seq: seq,
            tip_hash: hash,
        };
        match sh.d.dir.rollback_floor() {
            // N-7: the engine raises no floor with a backend, so a floor above
            // the commit the bucket just confirmed was not raised by this chain.
            Ok(Some(f)) if f.max_commit_seq > seq => {
                return Err(sh.stop_with(StopReason::FloorAbovePublished {
                    slot: seq.0,
                    floor: f.max_commit_seq.0,
                }));
            }
            Ok(Some(f)) if f.max_commit_seq == seq && f.tip_hash != hash => {
                return Err(sh.stop_with(StopReason::FloorFork { slot: seq.0 }));
            }
            Ok(_) => {
                if let Err(err) = sh.d.dir.raise_floor_and_epoch(&want, e.epoch.0) {
                    if err.kind() == ErrorKind::Refused {
                        return Err(sh.stop_with(StopReason::FloorFork { slot: seq.0 }));
                    }
                    // A lower floor is the safe side; the next P5 raises it.
                    sh.c.floor_io.fetch_add(1, Ordering::SeqCst);
                    tracing::warn!(commit = seq.0, error = %err, "the rollback floor was not raised");
                }
            }
            Err(err) => {
                sh.c.floor_io.fetch_add(1, Ordering::SeqCst);
                tracing::warn!(commit = seq.0, error = %err, "the rollback floor was not read");
            }
        }
        point!(sh, "sync.account.after_floor")?;

        // 3. The hint.
        *lock(&sh.tip_info) = (seq, hash);
        sh.write_hint();
        point!(sh, "sync.account.after_hint")?;

        // 4. The notes (before the tip rises: `drain` must not say Done early).
        if e.kind == lunix_format::commit::CommitKind::Full {
            sh.d.auth.note_published(e.cut_seq);
            sh.pub_created_at
                .store(e.created_at.0.saturating_add(1), Ordering::SeqCst);
        }
        sh.d.auth.note_tip(seq);
        // The edge is taken now (M8 review S-7): the scan may have read the
        // commit between C6 and the observer's call and then carried the
        // previous commit's figure, which would leave `unsynced` too high for
        // good when nothing follows. An edge that is still not there is not
        // lost (R-4): the tip is raised below, and the edge is read once more
        // after that; `committed()` for the commit at the tip raises the
        // figure itself.
        let admitted = if e.from_edge {
            e.admitted
        } else {
            lock(&sh.core)
                .edges
                .get(&seq.0)
                .map_or(e.admitted, |&a| a.max(e.admitted))
        };
        sh.pub_admitted.store(admitted, Ordering::SeqCst);
        // The present set is pruned before the tip rises: whoever sees the
        // tip also sees the set this publication left.
        // Keep what later queued entries still name. Only a FULL prunes: a
        // non-FULL (EPOCH, CONFIG) names no objects and changes no reference,
        // so the objects the published chain references stay on the bucket
        // until a newer FULL drops them, and `present` (seeded from the base
        // FULL, which may name runs still pending locally) must survive it.
        // The match is exhaustive on purpose: a new kind must choose.
        //
        // Lost side effect: the claim EPOCH used to empty `present`, so the
        // next FULL re-PUT every locally held object it named, and a bucket
        // that lost an object under an intact commit (a restore, a lifecycle
        // rule) was repaired by accident. The seed is now trusted for the
        // whole tenure, except for an object the `Distrusted` probe names (its
        // DELETE was or may have been sent): that one is re-PUT. Any other
        // referenced-but-missing key is not detected by this publisher, and no
        // remote scan reports it today (a carry).
        match e.kind {
            lunix_format::commit::CommitKind::Full => {
                let mut core = lock(&sh.core);
                let mut keep: std::collections::HashSet<_> = e.lists.iter().copied().collect();
                for later in &self.entries {
                    keep.extend(later.lists.iter().copied());
                }
                core.present.retain(|o| keep.contains(o));
                drop(core);
                // An object this FULL named that is distrusted now is not
                // vouched for by the publication: it leaves `present`, so a
                // later FULL naming it checks (or PUTs) it again once the
                // distrust ends. An object a queued entry still names stays:
                // that entry waits for it, and its own dispatch has probed.
                let later: std::collections::HashSet<_> = self
                    .entries
                    .iter()
                    .flat_map(|later| later.lists.iter().copied())
                    .collect();
                let named: Vec<_> = e
                    .lists
                    .iter()
                    .copied()
                    .filter(|o| !later.contains(o))
                    .collect();
                let doubtful = sh.distrusted_of(&named);
                if !doubtful.is_empty() {
                    let mut core = lock(&sh.core);
                    for o in &doubtful {
                        core.present.remove(o);
                    }
                }
            }
            lunix_format::commit::CommitKind::Epoch
            | lunix_format::commit::CommitKind::Config
            | lunix_format::commit::CommitKind::Transfer
            | lunix_format::commit::CommitKind::Delta => {
                debug_assert!(e.lists.is_empty(), "a non-FULL commit names no objects");
            }
        }
        // 5. The pin and the tip, together under the pins lock.
        {
            let mut pins = lock(&sh.pins);
            pins.remove(&seq.0);
            sh.tip_plus1
                .store(seq.0.saturating_add(1), Ordering::SeqCst);
        }
        // The last look at the edge, after the tip is raised: an observer call
        // that was between its own two locks inserted it before this read, a
        // later one sees the raised tip and raises `pub_admitted` itself.
        let late = {
            let mut core = lock(&sh.core);
            let late = core.edges.get(&seq.0).copied();
            core.edges.retain(|&k, _| k > seq.0);
            late
        };
        let admitted = match late {
            Some(a) => {
                sh.pub_admitted.fetch_max(a, Ordering::SeqCst);
                admitted.max(a)
            }
            None => admitted,
        };

        self.sample(admitted);
        sh.head_target
            .fetch_max(seq.0.saturating_add(1), Ordering::SeqCst);

        self.tip = seq;
        self.tip_hash = hash;
        self.tip_epoch = e.epoch;
        sh.tip_plus1
            .store(seq.0.saturating_add(1), Ordering::SeqCst);
        sh.bell.notify_all();
        sh.done.notify_all();
        Ok(())
    }

    /// One drain-rate sample: the bytes admitted between two publications over
    /// the time between them, averaged over the last four.
    fn sample(&mut self, admitted: u64) {
        let now = self.sh.d.clock.monotonic();
        let Some((t0, a0)) = self.last_sample else {
            self.last_sample = Some((now, admitted));
            return;
        };
        self.last_sample = Some((now, admitted));
        let dt = now.saturating_sub(t0);
        let da = admitted.saturating_sub(a0);
        if dt.is_zero() || da == 0 {
            return;
        }
        self.ring.push_back((da, dt));
        while self.ring.len() > RATE_WINDOW {
            self.ring.pop_front();
        }
        let bytes: u128 = self.ring.iter().map(|(b, _)| u128::from(*b)).sum();
        let time: Duration = self.ring.iter().map(|(_, d)| *d).sum();
        let nanos = time.as_nanos().max(1);
        let rate = bytes.saturating_mul(1_000_000_000) / nanos;
        let rate = u64::try_from(rate).unwrap_or(u64::MAX).max(1);
        self.sh.drain_rate.store(rate, Ordering::SeqCst);
    }
}

impl super::Shared {
    /// Writes `state/sync` from the current tip and `evidence_high`. Failure
    /// is counted and logged: the hint is rebuildable.
    pub(crate) fn write_hint(&self) {
        let _one_writer = lock(&self.hint_lock);
        let (tip, tip_hash) = *lock(&self.tip_info);
        let h = SyncHint {
            epoch: self.d.auth.epoch(),
            tip: CommitSeq(tip.0),
            tip_hash,
            evidence_high: self.evidence_high.load(Ordering::SeqCst),
        };
        if let Err(e) = self.d.hint.store(&h) {
            self.c.hint_io.fetch_add(1, Ordering::SeqCst);
            tracing::warn!(error = %e, "state/sync was not written");
        }
    }
}
