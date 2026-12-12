//! The segment and pack readers an engine opens over (M16 design 3.3): the
//! local volume until a tier is armed, the tier from then on.
//!
//! The engine fixes its `segments` and the map opener's `packs` at open, so a
//! volume that may gain a bucket (an attach, a live `backend add`) is opened
//! over these wrappers and the tier is armed once it is built (after the space
//! gate, with the lease). Arming happens once: a second, different tier is
//! refused. Every method forwards, so a tier-armed wrapper answers exactly as
//! the tier would (the seam rules of `tools/check-seams.sh`).

use std::sync::{Arc, OnceLock};

use lunix_cache::tier::{TieredPacks, TieredSegments};
use lunix_format::node::NodeLoc;
use lunix_format::segment::{FooterBody, TRAILER_LEN};
use lunix_format::{Hint, PackId, SegId};
use lunix_iface::store::{
    ExtentLocation, PackInfo, PackRead, SegmentInfo, SegmentStore, SegmentWriter,
};
use lunix_iface::Result;

/// Why a wrapper could not be armed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the wrapper is already armed with another tier")]
pub struct AlreadyArmed;

/// The engine's segment store: the local one until [`arm`](Self::arm).
pub struct SwitchSegments {
    local: Arc<dyn SegmentStore>,
    tier: OnceLock<TieredSegments>,
}

impl std::fmt::Debug for SwitchSegments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchSegments")
            .field("armed", &self.is_armed())
            .finish_non_exhaustive()
    }
}

impl SwitchSegments {
    /// Forwards to `local` until armed.
    pub fn new(local: Arc<dyn SegmentStore>) -> Self {
        Self {
            local,
            tier: OnceLock::new(),
        }
    }

    /// Forwards to `tier` from now on.
    ///
    /// # Errors
    /// [`AlreadyArmed`] when a tier was armed.
    pub fn arm(&self, tier: TieredSegments) -> std::result::Result<(), AlreadyArmed> {
        self.tier.set(tier).map_err(|_| AlreadyArmed)
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.tier.get().is_some()
    }

    fn active(&self) -> &dyn SegmentStore {
        match self.tier.get() {
            Some(t) => t,
            None => &*self.local,
        }
    }
}

impl SegmentStore for SwitchSegments {
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        self.active().open_segment()
    }

    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.active().read_extent(hint, out)
    }

    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.active().read_extent_cached(hint, out)
    }

    fn reject_extent(&self, hint: &Hint) {
        self.active().reject_extent(hint);
    }

    fn locate(&self, hint: &Hint) -> Result<ExtentLocation> {
        self.active().locate(hint)
    }

    fn footer(&self, seg: SegId) -> Result<FooterBody> {
        self.active().footer(seg)
    }

    fn list(&self) -> Result<Vec<SegmentInfo>> {
        self.active().list()
    }

    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        self.active().list_local()
    }

    fn has_remote_tier(&self) -> bool {
        self.active().has_remote_tier()
    }

    fn size(&self, seg: SegId) -> Result<Option<u64>> {
        self.active().size(seg)
    }

    fn delete(&self, seg: SegId) -> Result<u64> {
        self.active().delete(seg)
    }

    fn segment_tail(&self, seg: SegId) -> Result<([u8; TRAILER_LEN], Vec<u8>)> {
        self.active().segment_tail(seg)
    }
}

/// The map opener's pack reader: the local one until [`arm`](Self::arm).
pub struct SwitchPacks {
    local: Arc<dyn PackRead>,
    tier: OnceLock<TieredPacks>,
}

impl std::fmt::Debug for SwitchPacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchPacks")
            .field("armed", &self.is_armed())
            .finish_non_exhaustive()
    }
}

impl SwitchPacks {
    /// Forwards to `local` until armed.
    pub fn new(local: Arc<dyn PackRead>) -> Self {
        Self {
            local,
            tier: OnceLock::new(),
        }
    }

    /// Forwards to `tier` from now on.
    ///
    /// # Errors
    /// [`AlreadyArmed`] when a tier was armed.
    pub fn arm(&self, tier: TieredPacks) -> std::result::Result<(), AlreadyArmed> {
        self.tier.set(tier).map_err(|_| AlreadyArmed)
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.tier.get().is_some()
    }

    fn active(&self) -> &dyn PackRead {
        match self.tier.get() {
            Some(t) => t,
            None => &*self.local,
        }
    }
}

impl PackRead for SwitchPacks {
    fn read_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        self.active().read_node(loc, out)
    }

    fn reject_node(&self, loc: NodeLoc) {
        self.active().reject_node(loc);
    }

    fn pack_footer(&self, pack: PackId) -> Result<FooterBody> {
        self.active().pack_footer(pack)
    }

    fn list_packs(&self) -> Result<Vec<PackInfo>> {
        self.active().list_packs()
    }
}
