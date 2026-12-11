//! `RemotePacks` (design section 7, S4): `PackStore` over the local one plus
//! the map packs the bucket scan found.
//!
//! `list_packs` is the local packs plus the scanned `map/` ids that are not
//! local, with their scanned sizes (a hint for choosing candidates, R11).
//! Everything else is the local store: reads, `open_pack` and `delete_pack`
//! (a pack with no local file frees 0). A pack deleted from the bucket leaves
//! the scan set through [`RemoteHalf::forget_scanned`], so it is not listed
//! again for the rest of the tenure.
//!
//! [`RemoteHalf::forget_scanned`]: super::ports::RemoteHalf::forget_scanned

use std::collections::BTreeMap;
use std::sync::Arc;

use lunix_format::node::NodeLoc;
use lunix_format::segment::FooterBody;
use lunix_format::PackId;
use lunix_iface::store::{PackInfo, PackRead, PackStore, PackWrite};
use lunix_iface::Result;

/// The packs the bucket scan found: `(pack, size)`.
pub trait ScannedPacks: Send + Sync {
    /// The scanned `map/` ids with their listed sizes.
    fn packs(&self) -> BTreeMap<PackId, u64>;
}

/// The local pack store plus the scanned packs.
pub struct RemotePacks {
    local: Arc<dyn PackStore>,
    scan: Arc<dyn ScannedPacks>,
}

impl std::fmt::Debug for RemotePacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemotePacks").finish_non_exhaustive()
    }
}

impl RemotePacks {
    /// Wraps `local` with the packs `scan` reports.
    pub fn new(local: Arc<dyn PackStore>, scan: Arc<dyn ScannedPacks>) -> Self {
        Self { local, scan }
    }
}

impl PackRead for RemotePacks {
    fn read_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        self.local.read_node(loc, out)
    }

    fn reject_node(&self, loc: NodeLoc) {
        self.local.reject_node(loc);
    }

    fn pack_footer(&self, pack: PackId) -> Result<FooterBody> {
        self.local.pack_footer(pack)
    }

    fn list_packs(&self) -> Result<Vec<PackInfo>> {
        let mut all: BTreeMap<PackId, u64> = self
            .local
            .list_packs()?
            .into_iter()
            .map(|p| (p.pack, p.size_bytes))
            .collect();
        for (pack, size) in self.scan.packs() {
            all.entry(pack).or_insert(size);
        }
        Ok(all
            .into_iter()
            .map(|(pack, size_bytes)| PackInfo { pack, size_bytes })
            .collect())
    }
}

impl PackStore for RemotePacks {
    fn open_pack(&self) -> Result<Box<dyn PackWrite>> {
        self.local.open_pack()
    }

    fn delete_pack(&self, pack: PackId) -> Result<u64> {
        match self.local.delete_pack(pack) {
            Ok(n) => Ok(n),
            // A pack only the bucket holds has no local file: it frees 0.
            Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e),
        }
    }
}
