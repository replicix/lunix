//! The rollback floor against a commit DELETE (ADR-31, review 42 R2 note).
//!
//! The floor is raise-only, so a normal pin write can never newly protect a
//! commit that is below the authority window. It can still appear or move
//! under a DELETE that is already queued: the first floor of a volume, and an
//! operator reset or `fsck --repair --truncate-tip`, which lower it. The
//! collector judged the commit at an earlier moment, so the decision is old
//! by the time the request goes out.
//!
//! [`FloorGuard`] is the reaper's own answer: a [`Prep`] that reads
//! `state/pins` **again** in `prepare` for a commit key, which runs after the
//! first fence check and again before the second one. A commit at or above the
//! floor, or a floor that cannot be read, is `Err`: the key is unsent. What no
//! reader can close is the instant between this read and the request leaving;
//! a floor lowered inside it is an offline operator action, which the fence
//! (the owner is `Live` only while the daemon runs) already excludes.

use std::sync::Arc;

use lunix_iface::gc::RemoteKey;
use lunix_iface::store::VolumeDir;
use lunix_iface::{Error, Result};

use super::keys::{self, Kind};
use super::Prep;

/// Re-reads the rollback floor before a commit DELETE; every other key and
/// every other step goes to `inner`.
pub struct FloorGuard {
    dir: Arc<dyn VolumeDir>,
    inner: Arc<dyn Prep>,
}

impl std::fmt::Debug for FloorGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FloorGuard").finish_non_exhaustive()
    }
}

impl FloorGuard {
    /// Guards commit deletes with `dir`'s floor, then runs `inner`.
    pub fn new(dir: Arc<dyn VolumeDir>, inner: Arc<dyn Prep>) -> Self {
        Self { dir, inner }
    }
}

impl Prep for FloorGuard {
    fn prepare(&self, key: &RemoteKey) -> Result<()> {
        if let Some(p) = keys::classify(key.as_str()).filter(|p| p.kind == Kind::Commit) {
            match self.dir.rollback_floor()? {
                Some(f) if p.raw >= f.max_commit_seq.0 => {
                    return Err(Error::Refused {
                        why: "the commit is at or above the rollback floor",
                    })
                }
                Some(_) | None => {}
            }
        }
        self.inner.prepare(key)
    }

    fn sending(&self, key: &RemoteKey) -> bool {
        self.inner.sending(key)
    }

    fn cancel(&self, key: &RemoteKey) {
        self.inner.cancel(key);
    }
}
