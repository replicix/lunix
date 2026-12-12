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
//! The map the mark walks is the engine's own (`view.map`); its node reads stay
//! `Demand` until the engine takes a GC map opener (carry for G/H).

use std::time::Duration;

use lunix_iface::gc::{
    Collector, DeadSince, GcBudget, GcPassSummary, GcProgress, GcStats, GcStatusSnapshot, GcView,
    MarkReport, Moved,
};
use lunix_iface::Result;

use super::switch::{GcSegments, SwitchPackStore};
use std::sync::Arc;

/// A collector that runs over the tier's GC views.
pub struct GcViews {
    inner: Box<dyn Collector>,
    segments: GcSegments,
    packs: Arc<SwitchPackStore>,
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
    /// `inner` over the GC side of the wrappers.
    pub fn new(
        inner: Box<dyn Collector>,
        segments: GcSegments,
        packs: Arc<SwitchPackStore>,
    ) -> Self {
        Self {
            inner,
            segments,
            packs,
        }
    }
}

/// `v` with the stores replaced; every other field is the engine's. A free
/// function over two fields, so the caller still borrows `inner` mutably.
fn with_stores<'a>(
    v: &GcView<'a>,
    segments: &'a GcSegments,
    packs: &'a SwitchPackStore,
) -> GcView<'a> {
    GcView {
        segments,
        packs,
        ..*v
    }
}

impl Collector for GcViews {
    fn step(&mut self, view: &GcView<'_>, budget: GcBudget) -> Result<GcProgress> {
        let v = with_stores(view, &self.segments, &self.packs);
        self.inner.step(&v, budget)
    }

    fn urgent(&mut self, view: &GcView<'_>, want_bytes: u64) -> Result<GcProgress> {
        let v = with_stores(view, &self.segments, &self.packs);
        self.inner.urgent(&v, want_bytes)
    }

    fn expedite(
        &mut self,
        view: &GcView<'_>,
        want_bytes: u64,
        budget: GcBudget,
    ) -> Result<GcProgress> {
        let v = with_stores(view, &self.segments, &self.packs);
        self.inner.expedite(&v, want_bytes, budget)
    }

    fn dry_run(&mut self, view: &GcView<'_>) -> Result<GcPassSummary> {
        let v = with_stores(view, &self.segments, &self.packs);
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
        let v = with_stores(view, &self.segments, &self.packs);
        self.inner.propose_dead(&v, dead)
    }
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "gcviews_tests.rs"]
mod tests;
