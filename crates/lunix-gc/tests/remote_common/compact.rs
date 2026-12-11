//! The rig of the compaction tests of M14 run D: a segment store whose
//! evicted segments have no local file, and the volumes that make sources for
//! it.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::segment::FooterBody;
use lunix_format::{Hint, SegId};
use lunix_gc::Gc;
use lunix_iface::gc::{Collector, GcBudget, GcProgress, GcState};
use lunix_iface::store::{ExtentLocation, SegmentInfo, SegmentStore, SegmentWriter};
use lunix_iface::{Error, Result};

use super::{with_view_over, Fake, Vol};

/// A store in which the segments marked evicted are in the bucket only: no
/// local listing shows them, the cached read misses, and a plain
/// `read_extent` (the slow path that compaction must not use for them) is
/// counted. Footers and sizes are still served, as a tier does from its
/// inventory.
pub struct Evicting {
    inner: lunix_testkit::MemStore,
    evicted: Mutex<BTreeSet<u64>>,
    slow: AtomicU64,
    watch: Mutex<Option<Arc<Fake>>>,
    footers: AtomicU64,
    footers_all: AtomicU64,
}

impl Evicting {
    /// Over `inner`; nothing is evicted yet.
    pub fn new(inner: lunix_testkit::MemStore) -> Self {
        Self {
            inner,
            evicted: Mutex::new(BTreeSet::new()),
            slow: AtomicU64::new(0),
            watch: Mutex::new(None),
            footers: AtomicU64::new(0),
            footers_all: AtomicU64::new(0),
        }
    }

    /// Counts the footer reads of evicted segments made after the first
    /// answer of `fake`'s source port was taken: the mark's own footer reads
    /// come before, the compactor's copy after.
    pub fn watch(&self, fake: &Arc<Fake>) {
        *self.watch.lock().expect("watch") = Some(Arc::clone(fake));
    }

    /// Footer reads of evicted segments since the first answer.
    pub fn footer_reads(&self) -> u64 {
        self.footers.load(Ordering::Relaxed)
    }

    /// Footer reads of evicted segments, the mark's and the compactor's.
    pub fn footer_reads_all(&self) -> u64 {
        self.footers_all.load(Ordering::Relaxed)
    }

    /// `seg` has no local file from now on.
    pub fn evict(&self, seg: SegId) {
        self.evicted.lock().expect("evicted").insert(seg.raw());
    }

    fn is_evicted(&self, seg: SegId) -> bool {
        self.evicted.lock().expect("evicted").contains(&seg.raw())
    }

    /// Plain `read_extent` calls on evicted segments.
    pub fn slow_reads(&self) -> u64 {
        self.slow.load(Ordering::Relaxed)
    }
}

impl SegmentStore for Evicting {
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        self.inner.open_segment()
    }
    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        if self.is_evicted(hint.seg) {
            self.slow.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.read_extent(hint, out)
    }
    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        if self.is_evicted(hint.seg) {
            return Err(Error::not_found("segment (evicted)"));
        }
        self.inner.read_extent_cached(hint, out)
    }
    fn reject_extent(&self, hint: &Hint) {
        self.inner.reject_extent(hint);
    }
    fn locate(&self, hint: &Hint) -> Result<ExtentLocation> {
        self.inner.locate(hint)
    }
    fn footer(&self, seg: SegId) -> Result<FooterBody> {
        let after_answer = self
            .watch
            .lock()
            .expect("watch")
            .as_ref()
            .is_some_and(|f| f.source_answers() > 0);
        if after_answer && self.is_evicted(seg) {
            self.footers.fetch_add(1, Ordering::Relaxed);
        }
        if self.is_evicted(seg) {
            self.footers_all.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.footer(seg)
    }
    fn list(&self) -> Result<Vec<SegmentInfo>> {
        self.inner.list()
    }
    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        Ok(self
            .inner
            .list_local()?
            .into_iter()
            .filter(|s| !self.is_evicted(s.seg))
            .collect())
    }
    fn has_remote_tier(&self) -> bool {
        true
    }
    fn size(&self, seg: SegId) -> Result<Option<u64>> {
        if self.is_evicted(seg) {
            return Ok(None);
        }
        self.inner.size(seg)
    }
    fn delete(&self, seg: SegId) -> Result<u64> {
        self.inner.delete(seg)
    }
}

/// One collector step over `ev`; its moves go to `v.moved`.
pub fn step_over(v: &mut Vol, ev: &Evicting) -> Result<GcProgress> {
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = with_view_over(v, ev, &v.store, None, |view| gc.step(view, budget));
    v.gc = gc;
    let p = r?;
    v.moved.extend(p.moved.iter().copied());
    Ok(p)
}

/// Steps over `ev` until a pass is done. The clock jumps by 300 s while the
/// pass waits out a grace and by `small` otherwise (the rate of the GETs is
/// measured in the compaction phase).
pub fn pass_over(v: &mut Vol, ev: &Evicting, small: Duration) -> Result<()> {
    for _ in 0..100_000 {
        let p = step_over(v, ev)?;
        if p.done || p.state == GcState::Idle {
            return Ok(());
        }
        v.clock.advance(if p.state == GcState::Compacting {
            small
        } else {
            Duration::from_secs(300)
        });
    }
    panic!("a pass did not finish");
}

/// A segment of five chunks of which two (0 and 1) stay live, the FULL that
/// held the others aged out: the next pass compacts it. Returns the source.
pub fn aged_source(v: &mut Vol) -> SegId {
    for ci in 0..5 {
        v.write(ci, 200 + ci);
    }
    v.commit().expect("commit");
    let s = v.hint(0).seg;
    for ci in 2..5 {
        v.discard(ci);
    }
    v.commit().expect("commit");
    for _ in 0..3 {
        v.commit().expect("commit");
    }
    s
}

/// The bucket serves, for the first live extent of [`aged_source`], bytes
/// sealed under its id whose content is another chunk's: the extent opens
/// (same id, valid checksum) and only `verify_id` can tell.
pub fn swap_content(v: &Vol, fake: &Arc<Fake>) {
    use lunix_format::{Codec, ExtentKind, Level};
    use lunix_iface::crypto::EncodingDesc;
    let target = v.hint(0);
    let id = v.id_of(200);
    let codec = v.codec.clone();
    let bogus = v.data_of(777);
    let chunk = v.shape.chunk;
    fake.rewrite_source(Some(Arc::new(move |h: &Hint, bytes: Vec<u8>| {
        if *h != target {
            return bytes;
        }
        let mut out = Vec::new();
        codec
            .seal(
                ExtentKind::Data,
                &id,
                &EncodingDesc {
                    codec: Codec::Raw,
                    level: Level(0),
                    ulen: chunk,
                    dict_id: None,
                },
                &bogus,
                &mut out,
            )
            .expect("seal");
        assert_eq!(out.len(), bytes.len(), "same stored length");
        out
    })));
}

/// One urgent pass over `ev`.
pub fn urgent_over(v: &mut Vol, ev: &Evicting, want: u64) -> Result<GcProgress> {
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = with_view_over(v, ev, &v.store, None, |view| gc.urgent(view, want));
    v.gc = gc;
    r
}
