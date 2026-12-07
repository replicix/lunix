//! M7 follow-up (Fable re-check R-1, R-3): the late `committed()`, the pin
//! replace in `begin`, the panic guard and the pop-time byte budget.

mod chain_common;
mod lease_common;
mod publish_common;

use std::time::Duration;

use lunix_format::{CommitSeq, CryptoMode, Epoch, TimeMs, WriteSeq};
use lunix_iface::sync::CommitPublished;
use lunix_s3fault::{Calls, Fault, Latency, OpKind};
use lunix_sync::publish::{PublishState, StopReason};
use publish_common::*;

fn info(seq: u64) -> CommitPublished {
    CommitPublished {
        commit_seq: CommitSeq(seq),
        cut_seq: WriteSeq(seq),
        epoch: Epoch(1),
        created_at: TimeMs(1),
        new_segments: Vec::new(),
        map_packs: Vec::new(),
        index_runs: Vec::new(),
        commit_bytes: 1,
        object_bytes: 0,
        bytes_admitted: 5,
    }
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_late_committed_below_the_published_tip_adds_no_pin_and_no_edge() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let _ = w.attach_live();
    let s = w.feed(Feed::default());
    w.wait_published(s.0);
    wait("the edge of the published commit is pruned", || {
        let st = w.publisher().status();
        st.edges == 0 && st.pinned == 0
    });
    // The coordinator's call arrives after the publisher has been through.
    w.publisher().observer().committed(&info(s.0));
    w.publisher().observer().committed(&info(s.0 - 1));
    let st = w.publisher().status();
    assert_eq!((st.pinned, st.edges), (0, 0), "{st:?}");
    assert!(w.publisher().pins().roots().expect("roots").is_empty());
}

#[test]
fn begin_keeps_a_pin_above_everything_it_listed() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.feed_as(1, Feed::default(), false); // local 4, listed by begin
    w.open();
    // A commit the coordinator reported that the store listing cannot have
    // seen (it is above the listed tip): its pin must survive the replace.
    w.publisher().observer().committed(&info(99));
    w.begin(3).expect("begin");
    let roots: Vec<u64> = w
        .publisher()
        .pins()
        .roots()
        .expect("roots")
        .iter()
        .map(|r| r.commit_seq.0)
        .collect();
    assert_eq!(roots, vec![4, 99]);
}

#[test]
fn a_thread_that_panics_stops_publication_with_a_reason() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.feed_as(1, Feed::default(), false);
    w.open();
    w.points.panic_at("sync.upload.after_segment");
    w.begin(3).expect("begin");
    w.wait_state(
        "stopped by the guard",
        |st| matches!(st, PublishState::Stopped(StopReason::Local(m)) if m.contains("panicked")),
    );
}

#[test]
fn the_workers_hold_at_most_the_budget_plus_one_object() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.budget = 1 << 20;
    w.workers = 4;
    let _ = w.attach_live();
    w.host.handle.script(
        OpKind::Put,
        "segments/",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(15))),
    );
    let obj = 600 * 1024;
    let mut last = 0;
    for _ in 0..8 {
        last = w
            .feed(Feed {
                segs: 2,
                packs: 0,
                new_run: false,
                admit: 1,
                seg_bytes: obj,
            })
            .0;
    }
    w.wait_published(last);
    let max = w.publisher().status().reading_max;
    assert!(
        max >= u64::try_from(obj).expect("small"),
        "the workers read something: {max}"
    );
    // Two objects (1.2 MiB) do not fit a 1 MiB budget: one at a time.
    assert!(max <= 1 << 20, "resident bytes {max} above the budget");
}
