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

pub(super) fn read(
    cx: &Ctx<'_>,
    chain_epoch: Option<Epoch>,
    now: TimeMs,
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
    // Without a verified chain there is no epoch to be fresh against.
    let fresh = chain_epoch.unwrap_or(Epoch(0));
    match meta.open_lease_fresh(&bytes, fresh) {
        Ok(l) => LeaseView {
            live: !l.released && now.0 <= l.deadline.0,
            epoch: Some(l.epoch),
        },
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
