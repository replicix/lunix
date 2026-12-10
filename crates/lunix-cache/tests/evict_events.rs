//! `CacheEvents`: what the tier tells the policy, and when it stays quiet.

mod miss_common;

use std::sync::{Arc, Mutex};

use lunix_cache::slab::entry::Key;
use lunix_cache::slab::Origin;
use lunix_cache::tier::CacheEvents;
use lunix_format::segment::ContainerKind;
use lunix_format::SegId;
use lunix_iface::store::SegmentStore;
use lunix_iface::ErrorKind;
use miss_common::real::{build, cells, obj};
use miss_common::tier::{hint, Bed, Opts};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ev {
    Inserted(Key, u64, Origin),
    SlabHit(Key),
    LocalHit(SegId),
    Removed(Key),
    RemovedSegment(SegId),
    Reset,
}

#[derive(Debug, Default)]
struct Rec(Mutex<Vec<Ev>>);

impl Rec {
    fn take(&self) -> Vec<Ev> {
        std::mem::take(&mut *self.0.lock().expect("events"))
    }
    fn push(&self, e: Ev) {
        self.0.lock().expect("events").push(e);
    }
}

impl CacheEvents for Rec {
    fn inserted(&self, key: &Key, bytes: u64, origin: Origin) {
        self.push(Ev::Inserted(*key, bytes, origin));
    }
    fn slab_hit(&self, key: &Key) {
        self.push(Ev::SlabHit(*key));
    }
    fn local_hit(&self, seg: SegId) {
        self.push(Ev::LocalHit(seg));
    }
    fn removed(&self, key: &Key) {
        self.push(Ev::Removed(*key));
    }
    fn removed_segment(&self, seg: SegId) {
        self.push(Ev::RemovedSegment(seg));
    }
    fn reset(&self) {
        self.push(Ev::Reset);
    }
}

fn read(bed: &Bed, view: &lunix_cache::tier::TieredSegments, h: &lunix_format::Hint) {
    let mut out = Vec::new();
    view.read_extent(h, &mut out).expect("read");
    bed.settle();
}

#[test]
fn the_tier_announces_inserts_hits_removals_and_resets() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let rec = Arc::new(Rec::default());
        bed.tier.set_events(rec.clone()).expect("set events");
        let a = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        let b = build(&f, ContainerKind::Segment, obj(2), 2, 4);
        bed.put_sync(&a);
        bed.put_sync(&b);
        let (ha, hb) = (hint(&a, 0), hint(&b, 1));
        let (ka, kb) = (Key::data(&ha), Key::data(&hb));
        let slab = bed.tier.slab().expect("slab");

        // A miss fills the slab: one insert, with the bytes the slab holds.
        read(&bed, &bed.tier, &ha);
        let held = slab.entries_by_age();
        let bytes = held.iter().find(|(k, _)| *k == ka).expect("stored").1;
        assert_eq!(
            rec.take(),
            [Ev::Inserted(ka, bytes, Origin::Demand)],
            "{f:?}: a miss"
        );

        // The next read is a slab hit and inserts nothing.
        read(&bed, &bed.tier, &ha);
        assert_eq!(rec.take(), [Ev::SlabHit(ka)], "{f:?}: a hit");

        // A prefetch insert carries its origin.
        read(&bed, &bed.tier.prefetch(), &hb);
        let ev = rec.take();
        assert!(
            matches!(ev.as_slice(), [Ev::Inserted(k, _, Origin::Prefetch)] if *k == kb),
            "{f:?}: {ev:?}"
        );

        // A segment that is local serves from the local store: a local hit,
        // nothing for the slab.
        let c = build(&f, ContainerKind::Segment, obj(3), 3, 2);
        bed.install_local(&c);
        read(&bed, &bed.tier, &hint(&c, 0));
        assert_eq!(rec.take(), [Ev::LocalHit(c.id)], "{f:?}: local");

        // A reader that refuses the bytes removes the entry.
        bed.tier.reject_extent(&ha);
        assert_eq!(rec.take(), [Ev::Removed(ka)], "{f:?}: reject");
        // Nothing to remove, nothing announced.
        bed.tier.reject_extent(&ha);
        assert_eq!(rec.take(), [], "{f:?}: reject of nothing");

        // A deleted segment, and a reset.
        bed.install_local(&b);
        bed.tier.delete(b.id).expect("delete");
        assert_eq!(rec.take(), [Ev::RemovedSegment(b.id)], "{f:?}: delete");
        bed.tier.reset().expect("reset");
        assert_eq!(rec.take(), [Ev::Reset], "{f:?}: reset");
    }
}

#[test]
fn events_are_set_once() {
    let f = &cells()[0];
    let bed = Bed::sync(f, Opts::default());
    bed.tier
        .set_events(Arc::new(Rec::default()))
        .expect("first");
    let e = bed
        .tier
        .set_events(Arc::new(Rec::default()))
        .expect_err("second");
    assert_eq!(e.kind(), ErrorKind::Invalid);
}

#[test]
fn a_repeated_read_announces_no_insert() {
    let f = &cells()[0];
    let bed = Bed::sync(f, Opts::default());
    let rec = Arc::new(Rec::default());
    bed.tier.set_events(rec.clone()).expect("set events");
    let a = build(f, ContainerKind::Segment, obj(1), 1, 4);
    bed.put_sync(&a);
    // The key is in the slab after the first read: nothing is stored twice.
    let h = hint(&a, 0);
    read(&bed, &bed.tier, &h);
    rec.take();
    let slab = bed.tier.slab().expect("slab");
    let before = slab.stats().inserts;
    read(&bed, &bed.tier, &h);
    assert_eq!(slab.stats().inserts, before);
    assert!(
        !rec.take().iter().any(|e| matches!(e, Ev::Inserted(..))),
        "a hit announced an insert"
    );
}
