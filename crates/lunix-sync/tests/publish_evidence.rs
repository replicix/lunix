//! M7 P4 and P6: `gc/<pass>` evidence verbatim and best effort, the advisory
//! head, `state/sync`.

mod chain_common;
mod lease_common;
mod publish_common;

use std::time::{Duration, Instant};

use bytes::Bytes;
use lunix_format::paths;
use lunix_iface::store::GcStateStore;
use lunix_s3::Lane;
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::publish::{FsSyncHint, ObjRef, SyncHintStore};
use publish_common::*;

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn gc_key(w: &World, pass: u64) -> lunix_s3::ObjectKey {
    w.rig
        .env
        .backend
        .volume_key(&paths::gc_pass(pass).expect("pass"))
        .expect("key")
}

#[test]
fn evidence_uploaded_verbatim() {
    for mode in MODES {
        let mut w = World::new(mode, 16_384);
        let _ = w.attach_live();
        let bytes = b"{\"time\":1,\"action\":\"condemn\"}\n".to_vec();
        w.objs.put(ObjRef::Evidence(1), bytes.clone());
        w.store.put_evidence(1, &bytes).expect("local evidence");
        wait_for("evidence uploaded", || {
            w.publisher().status().counters.evidence_put >= 1
        });
        let got = w
            .rig
            .env
            .backend
            .get(&gc_key(&w, 1), 1 << 20)
            .expect("on the bucket");
        assert_eq!(got.body.to_vec(), bytes, "{mode:?}: byte for byte");
        // A 412 with the same size is the same object; another size is a
        // collision (a missing G12 seed), counted, and the pass still advances.
        w.rig
            .env
            .backend
            .put_create(&gc_key(&w, 2), Bytes::from(bytes.clone()), Lane::Bulk)
            .expect("plant 2");
        w.rig
            .env
            .backend
            .put_create(&gc_key(&w, 3), Bytes::from(vec![1u8; 3]), Lane::Bulk)
            .expect("plant 3");
        for p in [2u64, 3] {
            w.objs.put(ObjRef::Evidence(p), bytes.clone());
            w.store.put_evidence(p, &bytes).expect("local");
        }
        wait_for("collision counted", || {
            w.publisher().status().counters.evidence_collided >= 1
        });
        wait_for("hint", || {
            w.hint
                .load()
                .expect("hint")
                .is_some_and(|h| h.evidence_high >= 3)
        });
        let c = w.publisher().status().counters;
        assert_eq!((c.evidence_put, c.evidence_collided), (1, 1), "{mode:?}");
    }
}

#[test]
fn evidence_lost_is_tolerated() {
    let mut w = World::new(lunix_format::CryptoMode::Integrity, 16_384);
    let _ = w.attach_live();
    w.host
        .handle
        .script(OpKind::Put, "gc/", Calls::Every, Fault::Status(500));
    w.objs.put(ObjRef::Evidence(1), b"{}\n".to_vec());
    w.store.put_evidence(1, b"{}\n").expect("local");
    let s = w.feed(Feed::default());
    w.wait_published(s.0);
    w.assert_chains_equal();
    assert_eq!(
        w.publisher().status().counters.evidence_put,
        0,
        "never uploaded, publication unaffected"
    );
}

#[test]
fn head_best_effort() {
    let mut w = World::new(lunix_format::CryptoMode::Plain, 16_384);
    let _ = w.attach_live();
    w.host
        .handle
        .script(OpKind::Put, "head", Calls::Every, Fault::Status(500));
    let mut last = 0;
    for _ in 0..50 {
        last = w
            .feed(Feed {
                admit: 1,
                ..Feed::default()
            })
            .0;
    }
    w.wait_published(last);
    w.assert_chains_equal();
    wait_for("a failed head was counted", || {
        w.publisher().status().counters.head_failed >= 1
    });
    // The clock stands still: at most one attempt per virtual second.
    let c = w.publisher().status().counters;
    assert!(
        c.head_failed + c.head_put <= 2, // the EPOCH's head, and at most one more before a virtual second
        "{c:?}: head attempts in no virtual time"
    );
    // Two virtual seconds later one more is allowed, and with a healthy head
    // it lands.
    w.host.handle.clear();
    w.rig.clock.advance(Duration::from_secs(2));
    let s = w.feed(Feed::default());
    w.wait_published(s.0);
    // The commit that was pending takes the first head; the newest follows
    // one gap later.
    w.rig.clock.advance(Duration::from_secs(2));
    wait_for("head follows", || {
        w.rig
            .env
            .backend
            .get(&w.rig.env.backend.volume_key("head").expect("k"), 64)
            .map(|g| lunix_sync::chain::parse_head(&g.body).is_some_and(|h| h.0 >= s.0))
            .unwrap_or(false)
    });
}

#[test]
fn the_hint_follows_publication_and_damage_is_ignored() {
    let mut w = World::new(lunix_format::CryptoMode::Integrity, 16_384);
    let _ = w.attach_live();
    let s = w.feed(Feed::default());
    w.wait_published(s.0);
    let h = w.hint.load().expect("hint").expect("written");
    assert_eq!(h.tip, s);
    assert_eq!(h.epoch.0, w.epoch());
    assert_eq!(
        h.tip_hash,
        w.codec().object_hash(&w.eng.local_get(s.0).expect("c"))
    );
    // A damaged file is no hint, never an error.
    let dir = tempfile::tempdir().expect("dir");
    let fs = FsSyncHint::new(dir.path());
    fs.store(&h).expect("store");
    let p = dir.path().join("state").join("sync");
    let mut b = std::fs::read(&p).expect("read");
    b[3] ^= 0xff;
    std::fs::write(&p, b).expect("write");
    assert_eq!(fs.load().expect("no error"), None);
}

#[test]
fn the_pass_floor_seeded_from_the_bucket_avoids_the_collision() {
    // A previous owner left gc/5 and gc/9; this host's local directory is empty.
    let w = World::new(lunix_format::CryptoMode::Integrity, 16_384);
    assert_eq!(
        lunix_sync::publish::bucket_gc_high(&w.rig.env.backend).expect("list"),
        0
    );
    for p in [5u64, 9] {
        w.rig
            .env
            .backend
            .put_create(&gc_key(&w, p), Bytes::from(vec![1u8; 4]), Lane::Bulk)
            .expect("plant");
    }
    let high = lunix_sync::publish::bucket_gc_high(&w.rig.env.backend).expect("list");
    assert_eq!(high, 9);
    assert_eq!(
        w.store.next_pass().expect("next"),
        1,
        "unseeded: the collision"
    );
    w.store.seed_pass_floor(high);
    assert_eq!(w.store.next_pass().expect("next"), 10);
}
