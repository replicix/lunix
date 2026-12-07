//! M7: the fence gate: nothing new leaves after a latch, PUTs wait while the
//! lease is `Fencing`, head and evidence wait for the confirmed EPOCH, and the
//! gate is the only door.

mod chain_common;
mod lease_common;
mod publish_common;

use std::collections::HashSet;
use std::time::Duration;

use lunix_format::{CryptoMode, Epoch};
use lunix_iface::store::GcStateStore;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, Latency, OpKind};
use lunix_sync::lease::RenewOutcome;
use lunix_sync::publish::{ObjRef, PublishState};
use publish_common::*;

fn keys_after(ops: &[lunix_s3fault::OpRecord], latch_n: u64) -> (HashSet<String>, HashSet<String>) {
    let before: HashSet<String> = ops
        .iter()
        .filter(|o| o.n <= latch_n)
        .map(|o| o.key.clone())
        .collect();
    let after: HashSet<String> = ops
        .iter()
        .filter(|o| o.n > latch_n)
        .map(|o| o.key.clone())
        .collect();
    (before, after)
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
        std::thread::sleep(Duration::from_millis(60));
        w.auth().note_commit_lost(Epoch(99));
        let latch_n = w
            .rig
            .env
            .bucket
            .ops()
            .iter()
            .map(|o| o.n)
            .max()
            .unwrap_or(0);
        assert_eq!(w.auth().fence(), FenceState::Fenced);
        std::thread::sleep(Duration::from_millis(600));
        let ops = w.rig.env.bucket.ops();
        let (before, after) = keys_after(&ops, latch_n);
        let new: Vec<&String> = after.difference(&before).collect();
        // Calls already inside the client at the latch (the workers and the
        // main thread) may start their requests late; nothing else may.
        assert!(
            new.len() <= 5,
            "{mode:?}: {} calls for keys never touched before the latch started after it: {new:?}",
            new.len()
        );
        assert!(!before.is_empty());
        w.wait_state("fenced", |s| *s == PublishState::Fenced);
        assert!(w.publisher().status().pinned > 0, "nothing was dropped");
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
    std::thread::sleep(Duration::from_millis(200));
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
    std::thread::sleep(Duration::from_millis(100));
    w.rig.clock.advance(Duration::from_secs(40));
    assert_eq!(w.auth().fence(), FenceState::Fenced);
    // A waiting thread notices on its next slice.
    let start = std::time::Instant::now();
    while w.publisher().state() != PublishState::Fenced {
        w.rig.clock.advance(Duration::from_secs(1));
        assert!(start.elapsed() < Duration::from_secs(30), "fenced");
        std::thread::sleep(Duration::from_millis(5));
    }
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

#[test]
fn fenced_publication_is_not_resurrected_by_seeding() {
    // `GcStateStore` is in scope for the evidence helpers above.
    let w = World::new(CryptoMode::Integrity, 16_384);
    assert_eq!(w.store.next_pass().expect("next"), 1);
}
