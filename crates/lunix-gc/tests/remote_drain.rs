//! `Collector::drain_remote` (M16 run Ic): one remote-drain step, no pass and
//! no mark (review m16i S2). A collector that never stepped loads the
//! persisted condemned list before it drains, and a drain in the middle of a
//! pass leaves the pass to finish.

mod remote_common;

use std::sync::Arc;
use std::time::Duration;

use lunix_gc::condemned::ObjectRef;
use lunix_gc::Gc;
use lunix_iface::gc::{Collector, GcState};
use lunix_iface::store::GcStateStore;
use remote_common::{
    dead_segment, half_over, pass_with, remote_vol, seg_key, with_view, Fake, Policy, Vol,
};

const STEP: Duration = Duration::from_secs(100);

fn passes_of(v: &Vol) -> u64 {
    Collector::stats(&v.gc).passes
}

fn pass(v: &mut Vol) {
    v.clock.advance(Duration::from_secs(300));
    pass_with(v, STEP);
}

fn until(v: &mut Vol, max: usize, mut done: impl FnMut(&Vol) -> bool) -> bool {
    for _ in 0..max {
        if done(v) {
            return true;
        }
        pass(v);
    }
    done(v)
}

/// One drain of the volume's own collector, as the stop makes it.
fn drain(v: &mut Vol) -> lunix_iface::Result<()> {
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = with_view(v, |view| gc.drain_remote(view));
    v.gc = gc;
    r
}

/// One step with no time to spend: the pass yields after its first unit, so
/// it is in progress between two calls.
fn short_step(v: &mut Vol) -> lunix_iface::gc::GcProgress {
    use lunix_iface::gc::GcBudget;
    let budget = GcBudget {
        max_duration: Duration::ZERO,
        max_bytes: 4 << 20,
    };
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = with_view(v, |view| gc.step(view, budget));
    v.gc = gc;
    r.expect("a step")
}

/// A volume whose dead segment is condemned, listed and queued.
fn queued() -> (Vol, Arc<Fake>, lunix_format::SegId) {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    fake.put_in_bucket(&key);
    assert!(
        until(&mut v, 8, |_| fake.queued().contains(&key)),
        "state exists: the dead segment is queued"
    );
    (v, fake, dead)
}

/// A dead segment of block `block`, written over seeds from `seed`.
fn dead_segment_of(v: &mut Vol, block: u64, seed: u64) -> lunix_format::SegId {
    v.write(block, seed);
    v.commit().expect("commit");
    let dead = v.hint(block).seg;
    for s in seed + 1..seed + 7 {
        v.write(block, s);
        v.commit().expect("commit");
    }
    dead
}

/// A collector that never stepped (a stop before its first step) holds an
/// empty list: the drain loads the persisted one first, so both listed entries
/// are in the list afterwards. A drain that skipped the load would leave it
/// empty (review m16ifix NIT: the byte-identical list of one entry held without
/// the load). A fresh half has no inflight map, so the results that waited at
/// the reaper are not applied by this drain; the next tenure settles them.
#[test]
fn a_drain_on_a_collector_that_never_stepped_loads_the_list_and_keeps_it() {
    let (mut v, fake) = remote_vol(4);
    let first = dead_segment_of(&mut v, 0, 1);
    let second = dead_segment_of(&mut v, 1, 20);
    let (k1, k2) = (seg_key(first), seg_key(second));
    fake.put_in_bucket(&k1);
    fake.put_in_bucket(&k2);
    assert!(
        until(&mut v, 12, |_| {
            let q = fake.queued();
            q.contains(&k1) && q.contains(&k2)
        }),
        "state exists: both dead segments are queued"
    );
    let before = v
        .store
        .load_condemned()
        .expect("the list loads")
        .expect("state exists: a list was persisted");
    let half = half_over(&fake, Duration::ZERO);
    let mut fresh = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
    assert!(fresh.condemned().is_empty(), "state exists: not loaded yet");
    with_view(&v, |view| fresh.drain_remote(view)).expect("a drain step");
    assert!(
        fresh.condemned().contains(&ObjectRef::Segment(first))
            && fresh.condemned().contains(&ObjectRef::Segment(second)),
        "the drain read the persisted list"
    );
    let after = v
        .store
        .load_condemned()
        .expect("the list loads")
        .expect("still a list");
    assert_eq!(after, before, "the persisted list is what it was");
}

/// A drain between two steps of a pass (the grace is being waited out) starts
/// no pass and no mark and sends no DELETE; it applies the result that waited
/// at the reaper (the entry leaves the list, the file goes), and the pass goes
/// on and ends as it would have.
#[test]
fn a_drain_in_the_middle_of_a_pass_starts_nothing_and_the_pass_finishes() {
    let (mut v, fake, dead) = queued();
    let key = seg_key(dead);
    let obj = ObjectRef::Segment(dead);
    // A pass is in progress (its grace is being waited out); then the result
    // of the reaper arrives.
    let mut seen = Vec::new();
    let mut midway = false;
    for _ in 0..40 {
        v.clock.advance(Duration::from_secs(300));
        let p = short_step(&mut v);
        seen.push((p.state, p.done));
        if !p.done && p.state != GcState::Idle {
            midway = true;
            break;
        }
    }
    assert!(midway, "state exists: a pass in progress; steps: {seen:?}");
    assert!(
        v.gc.condemned().contains(&obj),
        "state exists: the entry waits for its result"
    );
    assert!(fake.pump(Policy::Deleted) >= 1, "state exists: a result");
    let passes = passes_of(&v);
    let sent = fake.sent().len();
    let queued_before = fake.queued();
    drain(&mut v).expect("a drain step in the middle of a pass");
    assert_eq!(
        passes_of(&v),
        passes,
        "the drain finished or started a pass"
    );
    assert_eq!(fake.sent().len(), sent, "the drain sent a DELETE");
    assert_eq!(fake.queued(), queued_before, "the drain queued a key");
    assert!(
        !v.gc.condemned().contains(&obj),
        "the drain applied the result: the entry left the list"
    );
    assert!(!v.segments().contains(&dead), "the file of {key} is gone");
    // The pass goes on to its end.
    pass_with(&mut v, STEP);
    assert!(passes_of(&v) > passes, "the pass finished after the drain");
}
