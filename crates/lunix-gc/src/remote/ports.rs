//! The ports of the remote half (design sections 5 to 8).
//!
//! `lunix-gc` stays free of `lunix-s3` and `lunix-sync`, so the remote half
//! talks to the bucket, the lease token and the reaper through the traits
//! below. The wiring (M16) and the reaper implement them.
//!
//! **Join points with the iface work (L2).** [`Bucket`] is the local form of
//! the `RemoteObjects` port (`list_page`, `head`); when `lunix-iface` gains
//! it, [`Bucket`] becomes a re-export or a thin adapter. [`OwnEpoch`] is what
//! `lunix_sync::chain::EpochConfirmed` offers (`epoch()`); the wiring adapts
//! it. `PinKind::AuthorityWindow` is not used here: the window pin reaches
//! the collector as an ordinary `PinSource`.

use lunix_format::{CommitSeq, Epoch};
use lunix_iface::Result;

use super::commits::Probe;
use super::config::RemoteConfig;
use super::epoch::{HighWaterMark, OrphanRule};
use super::gate::{Authority, Condition, Inputs};
use super::vouch::{MarkStart, TipHint};
use crate::condemned::ObjectRef;

/// The proof that this owner's own EPOCH commit is confirmed (R6).
///
/// Implemented by the wiring over `lunix_sync::chain::EpochConfirmed`, which
/// is not constructible outside `lunix-sync`.
pub trait OwnEpoch: Send + Sync {
    /// The epoch the confirmed EPOCH commit carries.
    fn epoch(&self) -> Epoch;
}

/// A directory of the bucket the scan lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BucketDir {
    /// `map/`: map packs.
    Map,
    /// `index/`: index runs.
    Index,
    /// `commits/`: commit objects.
    Commits,
    /// `gc/`: evidence objects.
    Gc,
}

/// One page of a bucket LIST. Keys and sizes choose candidates; they are never
/// evidence for a delete (R11).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ListPage {
    /// `(key relative to the directory, size in bytes)`.
    pub entries: Vec<(String, u64)>,
    /// Where the next page starts; `None` after the last page.
    pub next: Option<String>,
}

/// Read access to the bucket for scans, absence confirmation and
/// `ConfirmGone`.
pub trait Bucket: Send + Sync {
    /// One page of `dir` after `after`.
    ///
    /// A listing that did not finish (an error on any page) is usable for
    /// candidates (R11) but **not** for `commits/`: the ascending rule needs
    /// every lower deletable commit in the map, so an incomplete `commits/`
    /// listing allows no commit delete in that pass (C10, B6).
    ///
    /// # Errors
    /// The backend's error; the scan stops and keeps what it has.
    fn list_page(&self, dir: BucketDir, after: Option<&str>) -> Result<ListPage>;

    /// One HEAD of `key`: its size, or `None` for an authenticated 404.
    ///
    /// # Errors
    /// The backend's error; never mapped to "absent".
    fn head(&self, key: &str) -> Result<Option<u64>>;
}

/// Opens a commit object of the **bucket** and reports what it is.
pub trait CommitKinds: Send + Sync {
    /// The kind of commit `seq` as the bucket holds it: `Ok(None)` for an
    /// authenticated 404 (the caller drops the id from the scan set and
    /// forgets the memo entry), `Ok(Some(Probe::Undecodable))` for bytes that
    /// were read but do not authenticate or decode.
    ///
    /// # Errors
    /// A transport or status failure. The commit waits
    /// ([`Wait::KindUnread`](super::commits::Wait::KindUnread)) and the
    /// failure is not memoized (B4).
    fn probe(&self, seq: CommitSeq) -> Result<Option<Probe>>;
}

/// What [`RemoteHalf::admit`] did with a verdict `Delete`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admit {
    /// Queued for the reaper; the object stays on the condemned list.
    Queued,
    /// A condition does not hold: decided again by a later pass.
    Deferred(Condition),
    /// The reaper queue is full: fail closed, the object stays listed.
    QueueFull,
}

/// The half of the collector that deals with the bucket.
///
/// The collector holds an `Option<Arc<dyn RemoteHalf>>`; `None` is phase 1
/// byte for byte. Everything here is level-triggered: nothing the half
/// returns has to be remembered across a crash.
///
/// ```
/// use std::time::Duration;
/// use lunix_format::{Epoch, ObjId};
/// use lunix_gc::condemned::ObjectRef;
/// use lunix_gc::remote::config::RemoteConfig;
/// use lunix_gc::remote::epoch::{AboveMark, HighWaterMark, OpenFloor, OrphanRule};
/// use lunix_gc::remote::gate::{decide, Authority, Decision, Inputs};
/// use lunix_gc::remote::ports::{Admit, RemoteHalf};
/// use lunix_gc::remote::vouch::{MarkStart, TipHint};
///
/// /// A half that queues whatever rule 3 allows (no reaper behind it).
/// struct Eager {
///     floor: OpenFloor,
/// }
///
/// impl RemoteHalf for Eager {
///     fn config(&self) -> RemoteConfig {
///         RemoteConfig::default()
///     }
///     fn authority(&self) -> Authority {
///         Authority::Confirmed
///     }
///     fn orphan_rule(&self, mark: HighWaterMark) -> Option<OrphanRule> {
///         Some(OrphanRule::new(Epoch(1), self.floor, mark))
///     }
///     fn admit(&self, _obj: ObjectRef, inputs: &Inputs) -> Admit {
///         match decide(inputs) {
///             Decision::Delete => Admit::Queued,
///             Decision::Defer(c) => Admit::Deferred(c),
///         }
///     }
///     fn note_tip_hints(&self, _start: MarkStart, _tip: &[TipHint]) {}
/// }
///
/// // An engine opened at (epoch 1, counter 1): an epoch 0 id above the mark
/// // is an orphan of an earlier owner.
/// let floor = OpenFloor::new(ObjId::new(1, 1)?);
/// let half = Eager { floor };
/// assert_eq!(half.config().remote_grace(), Duration::from_secs(240));
/// let rule = half.orphan_rule(HighWaterMark::from(0)).expect("token held");
/// assert_eq!(rule.classify(ObjId::new(0, 3)?), AboveMark::Orphan);
/// # Ok::<(), lunix_format::FormatError>(())
/// ```
pub trait RemoteHalf: Send + Sync {
    /// The settings in force.
    fn config(&self) -> RemoteConfig;

    /// The owner's authority, read now (R6, P1).
    fn authority(&self) -> Authority;

    /// The above-the-mark rule of a pass with tip mark `mark` (R10). `None`
    /// without a confirmed token: the phase 1 rule applies and everything
    /// above the mark is kept (C4).
    fn orphan_rule(&self, mark: HighWaterMark) -> Option<OrphanRule>;

    /// Applies the extra conditions of rule 3 to a verdict `Delete` and
    /// queues the object when every one holds.
    fn admit(&self, obj: ObjectRef, inputs: &Inputs) -> Admit;

    /// Hands the half the tip root's hint targets of a finished mark; it
    /// vouches the footer-confirmed earlier-epoch ones for dedup (M2).
    fn note_tip_hints(&self, start: MarkStart, tip: &[TipHint]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The traits are object safe: the collector stores `dyn RemoteHalf`.
    #[test]
    fn ports_are_object_safe() {
        fn takes(
            _: Option<&dyn RemoteHalf>,
            _: Option<&dyn Bucket>,
            _: Option<&dyn CommitKinds>,
            _: Option<&dyn OwnEpoch>,
        ) {
        }
        takes(None, None, None, None);
    }
}
