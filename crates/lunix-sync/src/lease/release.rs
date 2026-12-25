//! Graceful release (DESIGN 8.5): after the final FULL is **published**, CAS
//! `released = true` at the same epoch. A failure is logged and tolerated (the
//! lease expires on its own).

use lunix_format::lease::Lease;
use lunix_format::Epoch;
use lunix_s3::{is_transient, CasOutcome, Expect};

use bytes::Bytes;

use super::own::OwnEntry;
use super::state::{lock, Authority, Cause};
use super::LEASE_GET_CAP;

/// How a release ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Released {
    /// The object says `released` at our epoch.
    Confirmed,
    /// Not confirmed (superseded, gone, or the request failed): the lease
    /// expires on its own.
    NotConfirmed,
}

impl Authority {
    /// Latches `Fenced` (no write after a release starts), stops the renewer,
    /// and releases the lease. An owner already fenced sends nothing.
    pub fn release(&self) -> Released {
        let s = &*self.0;
        let was_fenced = s.fence_state().is_fenced();
        s.latch(Cause::Released);
        self.stop_renewer();
        let _one_at_a_time = lock(&s.renew_lock);
        if was_fenced {
            return Released::NotConfirmed;
        }
        // `renew_lock` is held: nobody else writes the lease or the record. Copy
        // out what is needed, so the writer mutex is not held across a GET, an
        // fsync or a PUT.
        let (mut version, pending, mut record, mut settled) = {
            let w = lock(&s.writer);
            (
                w.version.clone(),
                w.pending.clone(),
                w.record.clone(),
                w.confirmed,
            )
        };
        if !pending.is_empty() {
            // The last renewal was ambiguous: settle which version holds.
            match s.backend.get(&s.key, LEASE_GET_CAP) {
                Ok(g) => {
                    if pending.iter().any(|r| r.bytes == g.body) {
                        version = g.version;
                        settled = OwnEntry::of(s.epoch.0, &g.body);
                    } else if g.version != version {
                        tracing::warn!(
                            epoch = s.epoch.0,
                            "release: the lease is not ours any more"
                        );
                        return Released::NotConfirmed;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "release: the lease could not be read");
                    return Released::NotConfirmed;
                }
            }
        }
        let body = Lease {
            released: true,
            epoch: Epoch(s.epoch.0),
            deadline: s.clock.now(),
            host: s.me.host.clone(),
            cluster: s.me.cluster.clone(),
            transferred_to: None,
        };
        let bytes = match s.codec.seal_lease(&body) {
            Ok(b) => Bytes::from(b),
            Err(e) => {
                tracing::warn!(error = %e, "release: the lease does not seal");
                return Released::NotConfirmed;
            }
        };
        // The body settled on stands until this one lands.
        if !record.push(OwnEntry::of(s.epoch.0, &bytes), &[settled]) {
            tracing::warn!("release: state/lease-own has no room; nothing sent");
            return Released::NotConfirmed;
        }
        if let Err(e) = s.own.store(&record) {
            tracing::warn!(error = %e, "release: state/lease-own could not be written; nothing sent");
            return Released::NotConfirmed;
        }
        let r = s.backend.put_cas(&s.key, bytes, Expect::Version(version));
        lunix_iface::crashpoint!("lease.release.after_cas");
        if let Err(e) = s.points.hit("lease.release.after_cas") {
            tracing::warn!(error = %e, "release aborted at lease.release.after_cas");
            return Released::NotConfirmed;
        }
        match r {
            Ok(CasOutcome::Won(_)) => {
                tracing::info!(epoch = s.epoch.0, "lease released");
                Released::Confirmed
            }
            Ok(CasOutcome::Lost | CasOutcome::Missing) => {
                tracing::warn!(epoch = s.epoch.0, "release: the lease is not ours any more");
                Released::NotConfirmed
            }
            Err(e) => {
                tracing::warn!(error = %e, transient = is_transient(&e), "release failed; the lease will expire");
                Released::NotConfirmed
            }
        }
    }
}
