//! M7: the fence gate: nothing new leaves after a latch, PUTs wait while the
//! lease is `Fencing`, head and evidence wait for the confirmed EPOCH, and the
//! gate is the only door.

mod chain_common;
mod lease_common;
mod publish_common;

use std::time::Duration;

use lunix_format::{CryptoMode, Epoch};
use lunix_iface::store::GcStateStore;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, Latency, OpKind};
use lunix_sync::lease::RenewOutcome;
use lunix_sync::publish::{ObjRef, PublishState};
use publish_common::*;

/// Waits until a publisher thread is asleep on the manual clock: it is parked
/// at the gate (the positive evidence that replaces a sleep).
fn park(w: &World) {
    let start = std::time::Instant::now();
    while w.rig.clock.sleepers() == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "no thread parked"
        );
        std::thread::yield_now();
    }
}

fn wait_ops(w: &World, what: &str, f: impl Fn(usize) -> bool) {
    let start = std::time::Instant::now();
    while !f(w.rig.env.bucket.ops().len()) {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::yield_now();
    }
}

#[test]
fn fence_stops_everything() {
    for mode in MODES {
        let mut w = World::new(mode, 16_384);
        let _ = w.attach_live();
        // Calls are in flight when the latch comes.
        w.host.handle.script(
            OpKind::Put,
            "",
            Calls::Every,
            Fault::Latency(Latency::Fixed(Duration::from_millis(40))),
        );
        for _ in 0..30 {
            w.feed(Feed {
                segs: 2,
                ..Feed::default()
            });
        }
        // Wait until calls are really in flight (a PUT the store holds back).
        wait_ops(&w, "calls in flight", |n| n >= 8);
        w.auth().note_commit_lost(Epoch(99));
        let at_latch = w.publisher().status().counters.permits;
        assert_eq!(w.auth().fence(), FenceState::Fenced);
        w.wait_state("fenced", |s| *s == PublishState::Fenced);
        let at_fenced = w.publisher().status().counters.permits;
        assert_eq!(
            at_fenced, at_latch,
            "{mode:?}: a call was started after the latch (calls inside the client may finish, none may start)"
        );
        let n = w.rig.env.bucket.ops().len();
        w.publisher.take(); // joins every thread: the in-flight calls end here
        assert!(w.rig.env.bucket.ops().len() >= n);
    }
}

#[test]
fn puts_park_while_fencing_and_resume_after_the_lease_heals() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.manual_time = true;
    let _ = w.attach_live();
    let a = w.auth().clone();
    // valid_until is 80 s after the acquire's send; 85 s later it is Fencing.
    w.rig.clock.advance(Duration::from_secs(85));
    assert!(matches!(a.fence(), FenceState::Fencing { .. }));
    let before = w.rig.env.bucket.ops().len();
    let s = w.feed(Feed::default());
    park(&w); // a thread is asleep at the gate
    let started = w.publisher().status().counters.permits;
    assert_eq!(
        w.rig.env.bucket.ops().len(),
        before,
        "no request while Fencing"
    );
    assert!(w.rig.env.stored(s.0).is_none());
    // The renewal succeeds: Live again, and the waiting PUTs go out. A thread
    // sleeping on the manual clock needs it to move: step it a little.
    assert_eq!(a.renew_once(), RenewOutcome::Renewed);
    assert_eq!(a.fence(), FenceState::Live);
    assert_eq!(
        w.publisher().status().counters.permits,
        started,
        "no call was started while Fencing"
    );
    let start = std::time::Instant::now();
    while w
        .publisher()
        .status()
        .authority_tip
        .is_none_or(|t| t.0 < s.0)
    {
        w.rig.clock.advance(Duration::from_millis(500));
        assert!(start.elapsed() < Duration::from_secs(30), "resume");
        std::thread::sleep(Duration::from_millis(5));
    }
    w.assert_chains_equal();
}

#[test]
fn fencing_past_the_grace_stops_for_good() {
    let mut w = World::new(CryptoMode::Plain, 16_384);
    w.manual_time = true;
    let _ = w.attach_live();
    w.rig.clock.advance(Duration::from_secs(85));
    w.feed(Feed::default());
    park(&w);
    let started = w.publisher().status().counters.permits;
    w.rig.clock.advance(Duration::from_secs(40));
    assert_eq!(w.auth().fence(), FenceState::Fenced);
    // A waiting thread notices on its next slice.
    let start = std::time::Instant::now();
    while w.publisher().state() != PublishState::Fenced {
        w.rig.clock.advance(Duration::from_secs(1));
        assert!(start.elapsed() < Duration::from_secs(30), "fenced");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        w.publisher().status().counters.permits,
        started,
        "no call was started while Fencing or after the fence"
    );
}

#[test]
fn backlog_has_no_head_or_evidence_until_confirmed() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.feed_as(1, Feed::default(), false);
    w.store.put_evidence(1, b"{}\n").expect("evidence");
    w.objs.put(ObjRef::Evidence(1), b"{}\n".to_vec());
    w.open();
    w.begin(3).expect("begin");
    assert_eq!(
        w.drain(4).expect("drain"),
        lunix_sync::publish::Drained::Done
    );
    // A bounded wait: the aux threads look again every 100 ms, so 300 ms is
    // three looks; the counters below are what is asserted.
    std::thread::sleep(Duration::from_millis(300));
    let h = &w.host.handle;
    assert_eq!(h.calls(OpKind::Put, "head"), 0, "no head in Backlog");
    assert_eq!(h.calls(OpKind::Put, "gc/"), 0, "no evidence in Backlog");
    let _ = w.go_live();
    let start = std::time::Instant::now();
    while w.publisher().status().counters.evidence_put < 1
        || w.publisher().status().counters.head_put < 1
    {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "head and evidence follow the confirmation"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn permit_is_the_only_door() {
    let dir = src_dir("src/publish");
    for e in std::fs::read_dir(dir).expect("dir") {
        let p = e.expect("entry").path();
        if p.extension().is_none_or(|x| x != "rs") || p.file_name().is_some_and(|n| n == "net.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&p).expect("read");
        if p.file_name().is_some_and(|n| n != "mod.rs") {
            for line in text.lines().filter(|l| !l.trim_start().starts_with("//")) {
                assert!(
                    !line.contains("Permit::mint"),
                    "{}: Permit::mint outside net.rs and mod.rs",
                    p.display()
                );
            }
        }
        for bad in [
            ".put_create(",
            ".put_large(",
            ".put_plain(",
            ".put_cas(",
            "publish_head(",
            ".delete(",
        ] {
            // Comments may mention them; code may not.
            for line in text.lines().filter(|l| !l.trim_start().starts_with("//")) {
                assert!(
                    !line.contains(bad),
                    "{}: {bad} outside net.rs: {line}",
                    p.display()
                );
            }
        }
    }
}
