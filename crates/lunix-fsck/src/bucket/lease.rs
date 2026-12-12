//! The lease object (`open_lease_fresh`) and whether its owner is live.

use lunix_format::{Epoch, TimeMs};
use lunix_iface::ErrorKind;

use super::io::{not_found, read_failed};
use super::{Ctx, Out};
use crate::code;
use crate::report::Finding;

/// The most bytes of a lease object a GET accepts.
const LEASE_GET_CAP: u64 = 64 << 10;

/// What the lease says.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LeaseView {
    /// An authentic, fresh lease that is not released and not past its
    /// deadline: the owner may be running GC now.
    pub(super) live: bool,
    /// Its epoch, when it authenticated and is not a replay.
    pub(super) epoch: Option<Epoch>,
}

/// Whether the owner may be running GC: the chain is verified (else the
/// lease's epoch is not known to be current), the lease is not released and
/// its deadline is not past. An unreadable clock says nothing is live (a
/// made-up time would excuse every loss).
fn is_live(verified: bool, released: bool, deadline: TimeMs, now: Option<TimeMs>) -> bool {
    verified && !released && now.is_some_and(|n| n.0 <= deadline.0)
}

pub(super) fn read(
    cx: &Ctx<'_>,
    chain_epoch: Option<Epoch>,
    now: Option<TimeMs>,
    out: &mut Out,
) -> LeaseView {
    let bytes = match cx.rd.get(&lunix_format::paths::lease(), LEASE_GET_CAP) {
        Ok(b) => b,
        Err(e) if not_found(&e) => {
            out.push(Finding::new(
                code::LEASE_ABSENT,
                "lease",
                "the bucket holds no lease object",
            ));
            return LeaseView::default();
        }
        Err(e) => {
            out.push(read_failed("lease", "read the lease", &e));
            return LeaseView::default();
        }
    };
    let meta = cx.crypto.meta();
    // Without a verified chain the local copy's `max_epoch` is the epoch to
    // be fresh against, and the lease is never taken as live: nothing is
    // known to excuse a 404 with.
    let verified = chain_epoch.is_some();
    let fresh = chain_epoch.unwrap_or(Epoch(cx.opts.max_epoch));
    if !verified {
        out.uncovered.push(
            "lease: no verified chain; its freshness is judged against max_epoch and it is not taken as live (no loss is excused as a race)"
                .to_owned(),
        );
    }
    match meta.open_lease_fresh(&bytes, fresh) {
        Ok(l) => {
            if now.is_none() {
                out.push(Finding::new(
                    code::IO,
                    "lease",
                    "the system clock cannot be read: whether the lease is live is unknown, so no loss is excused as a race",
                ));
            }
            LeaseView {
                live: is_live(verified, l.released, l.deadline, now),
                epoch: Some(l.epoch),
            }
        }
        Err(e) if e.kind() == ErrorKind::Refused => {
            match meta.open_lease(&bytes) {
                Ok(l) => out.push(Finding::new(
                    code::LEASE_STALE,
                    "lease",
                    format!(
                        "the lease has epoch {}, below the chain's newest epoch {}: a replayed older lease",
                        l.epoch.0, fresh.0
                    ),
                )),
                Err(e) => out.push(Finding::new(code::LEASE_AUTH, "lease", format!("{e}"))),
            }
            LeaseView::default()
        }
        Err(e) => {
            out.push(Finding::new(code::LEASE_AUTH, "lease", format!("{e}")));
            LeaseView::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_is_live_until_released_or_past_its_deadline() {
        let t = |ms| Some(TimeMs(ms));
        assert!(is_live(true, false, TimeMs(10), t(10)));
        assert!(!is_live(true, false, TimeMs(10), t(11)));
        assert!(!is_live(true, true, TimeMs(10), t(5)));
    }

    #[test]
    fn an_unreadable_clock_is_never_live() {
        assert!(!is_live(true, false, TimeMs(u64::MAX), None));
    }

    #[test]
    fn a_lease_without_a_verified_chain_is_never_live() {
        assert!(!is_live(false, false, TimeMs(u64::MAX), Some(TimeMs(1))));
    }
}
