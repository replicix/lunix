//! The buffer budget (P2 review, Opus M1 and S1): a walk unit on a layout
//! that spreads its entries over many segments stays near its records, and a
//! volume that holds little is not drained because another one holds a lot.

use std::collections::BTreeSet;

use lunix_format::IdLen;

use super::sim::{Sim, SimCfg};
use crate::buffer;
use crate::config::GcConfig;
use crate::mark::Mark;

/// Many segments, one or two chunks each (a commit per write), in a random
/// order of chunk numbers.
fn scattered(n: u64) -> Sim {
    let mut cfg = SimCfg::new(16 << 10, IdLen::Sixteen);
    cfg.chunk_count = n + 8;
    let mut s = Sim::new(cfg);
    for k in 0..n {
        // 113 is prime and divides none of the sizes used: every chunk once.
        s.write(k * 113 % n, 1000 + k);
        s.commit().expect("commit");
    }
    s
}

fn until_buffered(m: &mut Mark, s: &Sim) {
    let mut guard = 0;
    while m.pending_len() == 0 {
        assert!(!s.with_view(|v| m.unit(v)).expect("unit"), "ended early");
        guard += 1;
        assert!(guard < 100_000);
    }
}

#[test]
fn a_walk_over_many_segments_costs_its_records_not_a_block_per_segment() {
    let s = scattered(400);
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = 64;
    cfg.mark_mem_bytes = 1 << 30;
    let mut m = Mark::new(cfg, u64::MAX, BTreeSet::new());
    // The walk and its buffering (one chunk per unit in the tests), then a
    // look before anything is resolved: the lists are still there.
    let mut best = 0;
    let mut segs = 0;
    for _ in 0..200 {
        if s.with_view(|v| m.unit(v)).expect("unit") {
            break;
        }
        best = best.max(m.buffer_bytes());
        segs = segs.max(m.segments_buffered());
    }
    assert!(segs > 100, "{segs} segments held at once");
    // One record per segment in a first block of two records (112 bytes), and
    // the same again in an id bucket once the footer pass has run: about 250
    // bytes per segment. A full block per list would be 3 584 bytes.
    assert!(
        best <= segs * 400,
        "{best} bytes for 400 entries in {segs} segments"
    );
    drop(m);
    assert_eq!(
        buffer::held_bytes(),
        0,
        "a dropped mark gives everything back"
    );
}

#[test]
fn a_volume_is_not_drained_because_another_one_holds_the_budget() {
    let s = scattered(60);
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = 64;
    cfg.mark_mem_bytes = 64 << 20;
    let mut a = Mark::new(cfg, u64::MAX, BTreeSet::new());
    until_buffered(&mut a, &s);
    let held_a = buffer::held_bytes();
    assert!(held_a > 0);
    let mut b = Mark::new(cfg, u64::MAX, BTreeSet::new());
    s.with_view(|v| while !b.unit(v).expect("unit") {});
    let lb = b.into_liveness();
    assert_eq!(
        lb.costs.drain_passes, 1,
        "only the final drain, whatever the other mark holds: {:?}",
        lb.costs
    );
    s.with_view(|v| while !a.unit(v).expect("unit") {});
    let la = a.into_liveness();
    assert_eq!(la.costs.drain_passes, 1);
    assert_eq!(buffer::held_bytes(), 0);
}
