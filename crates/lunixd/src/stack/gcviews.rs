//! The collector behind the tier's GC class (carry 37, review 54 ruling 3).
//!
//! The engine builds one `GcView` from its own stores, which are the
//! guest-read views of the tier. GC must not read through them: a `Demand`
//! read is hedged and inserts into the slab, so a compaction or a mark of a
//! backend volume would push guest data out of the cache. [`GcViews`] wraps
//! the collector and hands it a view whose `segments` and `packs` are the
//! tier's `gc()` views (an unarmed wrapper is the local volume, so a local
//! volume is unchanged).
//!
//! The map the mark walks is the engine's own (`view.map`), whose node reads
//! are guest-class (`Demand`). The wrapper therefore hands the collector a
//! [`GcMap`]: the walks go to a map opened over the GC-class pack reader by the
//! GC map opener, and everything else (the root, the dirty count, entries) is
//! the engine's (review runF S1).
//!
//! Once the volume's [`SwitchHalf`] is armed the collector also reads through
//! the half's own ports (design 4.3): the roots (`PublishRoots`), the commit
//! objects of the bucket and the packs the bucket lists. The ports come from
//! the half itself, so a swap of the half swaps them in the same call and a
//! view never pairs one half with another's ports.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_engine::MapOpener;
use lunix_format::commit::MapRoot;
use lunix_format::node::DataEntry;
use lunix_iface::gc::{
    Collector, DeadSince, GcBudget, GcPassSummary, GcProgress, GcStats, GcStatusSnapshot, GcView,
    MarkReport, Moved,
};
use lunix_iface::map::{BlockMap, Cached, ChunkNo, MapTxn, NodeHash, NodeRef, SealResult};
use lunix_iface::store::PackWrite;
use lunix_iface::Result;
use lunix_sync::reap::switch::{GcPorts, SwitchHalf};

use super::switch::{GcSegments, SwitchPackStore};

/// The map of the last call with the root and size it was opened for.
type Walker = (MapRoot, u64, Arc<dyn BlockMap>);

/// A collector that runs over the tier's GC views.
pub struct GcViews {
    inner: Box<dyn Collector>,
    segments: GcSegments,
    packs: Arc<SwitchPackStore>,
    /// Opens maps over the GC-class pack reader.
    maps: Arc<dyn MapOpener>,
    /// The walking map of the last call, reused while the tip's root and size
    /// stay (opening reads no node, but the map keeps a node cache).
    walker: Mutex<Option<Walker>>,
    /// The volume's remote half, `None` for a volume with no bucket.
    half: Option<Arc<SwitchHalf>>,
}

impl std::fmt::Debug for GcViews {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcViews")
            .field("segments", &self.segments)
            .field("packs", &self.packs)
            .finish_non_exhaustive()
    }
}

impl GcViews {
    /// `inner` over the GC side of the wrappers; `maps` opens the maps its
    /// marks walk (over the same GC-class pack reader as `packs`).
    pub fn new(
        inner: Box<dyn Collector>,
        segments: GcSegments,
        packs: Arc<SwitchPackStore>,
        maps: Arc<dyn MapOpener>,
        half: Option<Arc<SwitchHalf>>,
    ) -> Self {
        Self {
            inner,
            segments,
            packs,
            maps,
            walker: Mutex::new(None),
            half,
        }
    }

    /// The ports of the adopted half, taken once at the start of every call:
    /// this is where the collector adopts a stored or offered half, so the
    /// view and the half's `confirmed_at` are of one moment.
    fn ports(&self) -> Option<GcPorts> {
        self.half.as_ref().and_then(|h| h.adopt_ports())
    }

    /// The map the marks walk for this call.
    fn walker(&self, view: &GcView<'_>) -> Result<Arc<dyn BlockMap>> {
        let root = view.tip.map_root;
        let chunks = view.map.chunk_count();
        let mut g = crate::lock(&self.walker);
        if let Some((r, c, m)) = &*g {
            if *r == root && *c == chunks {
                return Ok(Arc::clone(m));
            }
        }
        let m = self.maps.open(&root, chunks)?;
        *g = Some((root, chunks, Arc::clone(&m)));
        Ok(m)
    }
}

/// The engine's map for everything but the traversals, which read nodes
/// through the GC class.
struct GcMap<'a> {
    engine: &'a dyn BlockMap,
    walker: Arc<dyn BlockMap>,
}

impl BlockMap for GcMap<'_> {
    fn chunk_count(&self) -> u64 {
        self.engine.chunk_count()
    }

    fn get(&self, ci: ChunkNo) -> Result<Option<DataEntry>> {
        self.engine.get(ci)
    }

    fn try_get_cached(&self, ci: ChunkNo) -> Cached {
        self.engine.try_get_cached(ci)
    }

    fn begin_update(&self) -> Result<Box<dyn MapTxn + '_>> {
        self.engine.begin_update()
    }

    fn seal(&self, packs: &mut dyn PackWrite) -> Result<SealResult> {
        self.engine.seal(packs)
    }

    fn grow(&self, new_chunk_count: u64) -> Result<()> {
        self.engine.grow(new_chunk_count)
    }

    fn root(&self) -> MapRoot {
        self.engine.root()
    }

    fn dirty_leaf_count(&self) -> u64 {
        self.engine.dirty_leaf_count()
    }

    fn walk_leaves(&self, root: &MapRoot, f: &mut dyn FnMut(ChunkNo, &DataEntry)) -> Result<()> {
        self.walker.walk_leaves(root, f)
    }

    fn walk_leaves_skipping(
        &self,
        root: &MapRoot,
        skip: &HashSet<NodeHash>,
        f: &mut dyn FnMut(ChunkNo, &DataEntry),
    ) -> Result<()> {
        self.walker.walk_leaves_skipping(root, skip, f)
    }

    fn walk_nodes(&self, root: &MapRoot, f: &mut dyn FnMut(&NodeRef)) -> Result<()> {
        self.walker.walk_nodes(root, f)
    }

    fn walk_nodes_skipping(
        &self,
        root: &MapRoot,
        skip: &HashSet<NodeHash>,
        f: &mut dyn FnMut(&NodeRef),
    ) -> Result<()> {
        self.walker.walk_nodes_skipping(root, skip, f)
    }
}

/// `v` with the stores and the map replaced; every other field is the
/// engine's. A free function over the fields, so the caller still borrows
/// `inner` mutably.
fn with_stores<'a>(
    v: &GcView<'a>,
    segments: &'a GcSegments,
    packs: &'a SwitchPackStore,
    map: &'a GcMap<'a>,
    ports: Option<&'a GcPorts>,
) -> GcView<'a> {
    match ports {
        Some(p) => GcView {
            segments,
            packs: &*p.packs,
            map,
            pins: &*p.pins,
            commits: &*p.commits,
            ..*v
        },
        None => GcView {
            segments,
            packs,
            map,
            ..*v
        },
    }
}

impl Collector for GcViews {
    fn step(&mut self, view: &GcView<'_>, budget: GcBudget) -> Result<GcProgress> {
        let map = GcMap {
            engine: view.map,
            walker: self.walker(view)?,
        };
        let ports = self.ports();
        let v = with_stores(view, &self.segments, &self.packs, &map, ports.as_ref());
        self.inner.step(&v, budget)
    }

    fn urgent(&mut self, view: &GcView<'_>, want_bytes: u64) -> Result<GcProgress> {
        let map = GcMap {
            engine: view.map,
            walker: self.walker(view)?,
        };
        let ports = self.ports();
        let v = with_stores(view, &self.segments, &self.packs, &map, ports.as_ref());
        self.inner.urgent(&v, want_bytes)
    }

    fn expedite(
        &mut self,
        view: &GcView<'_>,
        want_bytes: u64,
        budget: GcBudget,
    ) -> Result<GcProgress> {
        let map = GcMap {
            engine: view.map,
            walker: self.walker(view)?,
        };
        let ports = self.ports();
        let v = with_stores(view, &self.segments, &self.packs, &map, ports.as_ref());
        self.inner.expedite(&v, want_bytes, budget)
    }

    fn drain_remote(&mut self, view: &GcView<'_>) -> Result<()> {
        let map = GcMap {
            engine: view.map,
            walker: self.walker(view)?,
        };
        let ports = self.ports();
        let v = with_stores(view, &self.segments, &self.packs, &map, ports.as_ref());
        self.inner.drain_remote(&v)
    }

    fn dry_run(&mut self, view: &GcView<'_>) -> Result<GcPassSummary> {
        let map = GcMap {
            engine: view.map,
            walker: self.walker(view)?,
        };
        let ports = self.ports();
        let v = with_stores(view, &self.segments, &self.packs, &map, ports.as_ref());
        self.inner.dry_run(&v)
    }

    fn stats(&self) -> GcStats {
        self.inner.stats()
    }

    fn request_pass(&mut self) -> bool {
        self.inner.request_pass()
    }

    fn status(&self) -> GcStatusSnapshot {
        self.inner.status()
    }

    fn take_moved(&mut self) -> Vec<Moved> {
        self.inner.take_moved()
    }

    fn set_pressure(&mut self, raised: bool) {
        self.inner.set_pressure(raised);
    }

    fn set_segment_grace(&mut self, grace: Option<Duration>) {
        self.inner.set_segment_grace(grace);
    }

    fn set_tip_refs(&mut self, on: bool) {
        self.inner.set_tip_refs(on);
    }

    fn set_shadow_judge(&mut self, on: bool) {
        self.inner.set_shadow_judge(on);
    }

    fn take_mark_report(&mut self) -> Option<MarkReport> {
        self.inner.take_mark_report()
    }

    fn propose_dead(&mut self, view: &GcView<'_>, dead: &[DeadSince]) -> bool {
        // An offer is only a hint: with no walking map the engine offers again.
        let walker = match self.walker(view) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(error = %e, "no map for a dead-segment offer: offered again later");
                return false;
            }
        };
        let map = GcMap {
            engine: view.map,
            walker,
        };
        let ports = self.ports();
        let v = with_stores(view, &self.segments, &self.packs, &map, ports.as_ref());
        self.inner.propose_dead(&v, dead)
    }
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "gcviews_tests.rs"]
mod tests;
