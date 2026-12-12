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
    ExtentLocation, PackInfo, PackRead, PackStore, PackWrite, SegmentInfo, SegmentStore,
    SegmentWriter,
};
use lunix_iface::Result;

/// Why a wrapper could not be armed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the wrapper is already armed with another tier")]
pub struct AlreadyArmed;

/// The engine's segment store: the local one until [`arm`](Self::arm).
pub struct SwitchSegments {
    local: Arc<dyn SegmentStore>,
    tier: OnceLock<Views>,
}

/// The tier in the two classes the daemon reads it in: guest reads (`Demand`)
/// and GC (`Gc`: never hedged, never inserted in the slab, carry 37). One arm
/// sets both, so a path cannot get the first without the second.
struct Views {
    demand: TieredSegments,
    gc: TieredSegments,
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

    /// Forwards to `tier` from now on (to its `gc()` view for the
    /// [`GcSegments`] of this wrapper).
    ///
    /// # Errors
    /// [`AlreadyArmed`] when a tier was armed.
    pub fn arm(&self, tier: TieredSegments) -> std::result::Result<(), AlreadyArmed> {
        let views = Views {
            gc: tier.gc(),
            demand: tier.demand(),
        };
        self.tier.set(views).map_err(|_| AlreadyArmed)
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.tier.get().is_some()
    }

    fn active(&self) -> &dyn SegmentStore {
        match self.tier.get() {
            Some(v) => &v.demand,
            None => &*self.local,
        }
    }

    /// The same store in the GC class: what the collector reads and deletes
    /// through. Unarmed it is the local volume, like the wrapper itself.
    #[must_use]
    pub fn gc_side(self: &Arc<Self>) -> GcSegments {
        GcSegments(Arc::clone(self))
    }
}

/// Forwards every [`SegmentStore`] method to `$active` of `$self`.
macro_rules! forward_segment_store {
    ($ty:ty, |$self:ident| $active:expr) => {
        impl SegmentStore for $ty {
            fn open_segment(&$self) -> Result<Box<dyn SegmentWriter>> {
                $active.open_segment()
            }

            fn read_extent(&$self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
                $active.read_extent(hint, out)
            }

            fn read_extent_cached(&$self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
                $active.read_extent_cached(hint, out)
            }

            fn reject_extent(&$self, hint: &Hint) {
                $active.reject_extent(hint);
            }

            fn locate(&$self, hint: &Hint) -> Result<ExtentLocation> {
                $active.locate(hint)
            }

            fn footer(&$self, seg: SegId) -> Result<FooterBody> {
                $active.footer(seg)
            }

            fn list(&$self) -> Result<Vec<SegmentInfo>> {
                $active.list()
            }

            fn list_local(&$self) -> Result<Vec<SegmentInfo>> {
                $active.list_local()
            }

            fn has_remote_tier(&$self) -> bool {
                $active.has_remote_tier()
            }

            fn size(&$self, seg: SegId) -> Result<Option<u64>> {
                $active.size(seg)
            }

            fn delete(&$self, seg: SegId) -> Result<u64> {
                $active.delete(seg)
            }

            fn segment_tail(&$self, seg: SegId) -> Result<([u8; TRAILER_LEN], Vec<u8>)> {
                $active.segment_tail(seg)
            }
        }
    };
}

forward_segment_store!(SwitchSegments, |self| self.active());

/// [`SwitchSegments`] for the collector: the tier's `gc()` view once armed.
/// It shares the wrapper (one arm), so GC and the engine always agree on
/// which store is behind them.
#[derive(Clone)]
pub struct GcSegments(Arc<SwitchSegments>);

impl std::fmt::Debug for GcSegments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GcSegments").field(&self.0).finish()
    }
}

impl GcSegments {
    fn active(&self) -> &dyn SegmentStore {
        match self.0.tier.get() {
            Some(v) => &v.gc,
            None => &*self.0.local,
        }
    }
}

forward_segment_store!(GcSegments, |self| self.active());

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

/// The engine's map-pack store: the local one until [`arm`](Self::arm).
///
/// The engine uses it to write packs and list them, and the collector reads
/// pack footers and deletes packs through it, so once armed its reads are the
/// tier's **`gc()`** view (never inserted in the slab) and a delete reaches the
/// tier: the cache of the pack is retired (the mark first, carry 37 and the
/// `EngineDeps.packs` note of review 54) before the local file goes. The map
/// reader of guest reads is [`SwitchPacks`].
pub struct SwitchPackStore {
    local: Arc<dyn PackStore>,
    tier: OnceLock<TieredPacks>,
}

impl std::fmt::Debug for SwitchPackStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchPackStore")
            .field("armed", &self.is_armed())
            .finish_non_exhaustive()
    }
}

impl SwitchPackStore {
    /// Forwards to `local` until armed.
    pub fn new(local: Arc<dyn PackStore>) -> Self {
        Self {
            local,
            tier: OnceLock::new(),
        }
    }

    /// Forwards to the `gc()` view of `tier` from now on.
    ///
    /// # Errors
    /// [`AlreadyArmed`] when a tier was armed.
    pub fn arm(&self, tier: &TieredPacks) -> std::result::Result<(), AlreadyArmed> {
        self.tier.set(tier.gc()).map_err(|_| AlreadyArmed)
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.tier.get().is_some()
    }

    fn active(&self) -> &dyn PackRead {
        match self.tier.get() {
            Some(t) => t,
            None => self.local.as_ref(),
        }
    }
}

impl PackRead for SwitchPackStore {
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

impl PackStore for SwitchPackStore {
    fn open_pack(&self) -> Result<Box<dyn PackWrite>> {
        self.local.open_pack()
    }

    fn delete_pack(&self, pack: PackId) -> Result<u64> {
        // The tier first, as for a segment (`TieredSegments::delete`): a failed
        // retire leaves the local file, so the caller's retry still frees it.
        if let Some(t) = self.tier.get() {
            t.retire_pack(pack)?;
        }
        self.local.delete_pack(pack)
    }
}

/// The three wrappers a volume's engine opens over, armed together with one
/// tier (an attach, or the arm of a live `backend add`).
pub struct TierSwitches {
    /// The engine's segment store (guest reads, the destager, GC through
    /// [`SwitchSegments::gc_side`]).
    pub segments: Arc<SwitchSegments>,
    /// The map opener's pack reader (guest reads).
    pub packs: Arc<SwitchPacks>,
    /// `EngineDeps.packs`.
    pub pack_store: Arc<SwitchPackStore>,
}

impl std::fmt::Debug for TierSwitches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TierSwitches")
            .field("armed", &self.is_armed())
            .finish_non_exhaustive()
    }
}

impl TierSwitches {
    /// Wrappers over the local volume.
    pub fn new(
        segments: Arc<dyn SegmentStore>,
        packs: Arc<dyn PackRead>,
        pack_store: Arc<dyn PackStore>,
    ) -> Self {
        Self {
            segments: Arc::new(SwitchSegments::new(segments)),
            packs: Arc::new(SwitchPacks::new(packs)),
            pack_store: Arc::new(SwitchPackStore::new(pack_store)),
        }
    }

    /// Arms all three with `tier`. A refusal of any leaves the others as they
    /// were armed so far (the caller fails the open).
    ///
    /// # Errors
    /// [`AlreadyArmed`] when a wrapper was armed.
    pub fn arm(&self, tier: &TieredSegments) -> std::result::Result<(), AlreadyArmed> {
        self.segments.arm(tier.clone())?;
        self.packs.arm(tier.packs())?;
        self.pack_store.arm(&tier.packs())
    }

    /// True when all three forward to a tier.
    pub fn is_armed(&self) -> bool {
        self.segments.is_armed() && self.packs.is_armed() && self.pack_store.is_armed()
    }
}
