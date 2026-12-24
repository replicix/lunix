//! M17 A1: the publisher's side of the collector-to-publisher repair. An
//! object a mark references again whose DELETE may have landed is put back
//! from its local copy: HEAD, a create-only PUT only if it is absent and the
//! local file verifies whole, HEAD again; behind the fence gate, at lower
//! priority than the uploads, never sleeping a worker.

mod chain_common;
mod lease_common;
mod publish_common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::{CryptoMode, Epoch, ObjId};
use lunix_gc::remote::ports::{Gen, ObjHead, RepairAnswer, RepairSink};
use lunix_gc::ObjectRef;
use lunix_iface::clock::Clock;
use lunix_iface::gc::DeleteFence;
use lunix_iface::{Error, Result};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::publish::{Drained, LocalVerify, ObjRef, PublishState, RepairEvents, POINTS};
use publish_common::*;

/// The whole-file check of the tests: an object the test marked bad does not
/// verify; one with no local file is `NotFound`.
struct Verify {
    objs: Arc<MemObjects>,
    bad: Mutex<HashSet<ObjRef>>,
    asked: Mutex<Vec<ObjRef>>,
    /// An error the check cannot run with (not a verdict on the copy).
    cannot_run: Mutex<Option<fn() -> Error>>,
}

impl Verify {
    fn new(objs: Arc<MemObjects>) -> Arc<Self> {
        Arc::new(Self {
            objs,
            bad: Mutex::default(),
            asked: Mutex::default(),
            cannot_run: Mutex::default(),
        })
    }
}

impl LocalVerify for Verify {
    fn verify(&self, obj: ObjRef) -> Result<()> {
        self.asked.lock().expect("asked").push(obj);
        if let Some(f) = *self.cannot_run.lock().expect("cannot_run") {
            return Err(f());
        }
        if !self.objs.contains(obj) {
            return Err(Error::NotFound {
                what: "local object",
            });
        }
        if self.bad.lock().expect("bad").contains(&obj) {
            return Err(Error::Corrupt {
                what: "segment",
                detail: "the extent region does not hash to seg_hash",
            });
        }
        Ok(())
    }
}

struct Ready {
    w: World,
    verify: Arc<Verify>,
    seg: ObjRef,
    pack: ObjRef,
}

fn obj_of(key: &str) -> ObjRef {
    let (kind, hex) = key.split_once('/').expect("a key");
    let id = ObjId::from_raw(u64::from_str_radix(hex, 16).expect("hex")).expect("id");
    match kind {
        "segments" => ObjRef::Segment(id),
        "map" => ObjRef::MapPack(id),
        _ => ObjRef::IndexRun(id),
    }
}

fn gc_ref(o: ObjRef) -> ObjectRef {
    match o {
        ObjRef::Segment(id) => ObjectRef::Segment(id),
        ObjRef::MapPack(id) => ObjectRef::Pack(id),
        ObjRef::IndexRun(id) => ObjectRef::Run(id),
        ObjRef::Evidence(_) => panic!("evidence is not repaired"),
    }
}

/// A live publisher with one FULL published: its segment and its map pack are
/// on the bucket and local.
fn ready_with(manual_time: bool) -> Ready {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.manual_time = manual_time;
    w.open();
    let verify = Verify::new(w.objs.clone());
    w.publisher()
        .set_repair_verify(verify.clone())
        .expect("the check is installed while idle");
    let k = w.bucket_tip();
    w.begin(k).expect("begin");
    assert_eq!(w.drain(k).expect("drain"), Drained::Done);
    drop(w.go_live());
    let full = w.feed(Feed::default());
    w.wait_published(full.0);
    let names = w.names(full.0);
    let seg = names
        .iter()
        .find(|k| k.starts_with("segments/"))
        .map(|k| obj_of(k))
        .expect("a segment");
    let pack = names
        .iter()
        .find(|k| k.starts_with("map/"))
        .map(|k| obj_of(k))
        .expect("a pack");
    Ready {
        w,
        verify,
        seg,
        pack,
    }
}

fn ready() -> Ready {
    ready_with(false)
}

fn delete_on_bucket(w: &World, obj: ObjRef) {
    let key = w
        .rig
        .env
        .backend
        .volume_key(&obj.key().expect("key"))
        .expect("volume key");
    let fence = DeleteFence {
        epoch: Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    w.rig.env.backend.delete(&key, &fence).expect("delete");
    assert!(!w.bucket_keys().contains(&obj.key().expect("key")));
}

/// Asks until the answer is not `Pending` (bounded, real time).
fn settle(w: &World, obj: ObjRef, gen: Gen, nb: Duration) -> RepairAnswer {
    let sink = w.publisher().repair_sink();
    let start = std::time::Instant::now();
    loop {
        let a = sink.repair(gc_ref(obj), gen, nb);
        if a != RepairAnswer::Pending {
            return a;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the repair never settled: {:?}",
            w.publisher().state()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn ops_on(w: &World, obj: ObjRef, kind: OpKind) -> usize {
    let key = obj.key().expect("key");
    w.rig
        .env
        .bucket
        .ops()
        .iter()
        .filter(|o| o.kind == kind && o.key.ends_with(&key))
        .count()
}

#[test]
fn repair_puts_a_deleted_segment_and_a_deleted_map_pack() {
    let r = ready();
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    delete_on_bucket(w, r.pack);
    let bytes = (w.objs.bytes(r.seg), w.objs.bytes(r.pack));
    let before = w.publisher().status().counters.repair_puts;
    assert_eq!(settle(w, r.seg, Gen(0), Duration::ZERO), RepairAnswer::Done);
    assert_eq!(
        settle(w, r.pack, Gen(0), Duration::ZERO),
        RepairAnswer::Done
    );
    let keys = w.bucket_keys();
    assert!(keys.contains(&r.seg.key().expect("key")), "segment is back");
    assert!(keys.contains(&r.pack.key().expect("key")), "pack is back");
    assert_eq!(
        (w.objs.bytes(r.seg), w.objs.bytes(r.pack)),
        bytes,
        "the local copies are untouched"
    );
    let c = w.publisher().status().counters;
    assert_eq!(c.repair_puts - before, 2, "one PUT each");
    assert_eq!(c.repairs_done, 2);
    // The check ran for both, before their PUTs.
    assert!(r.verify.asked.lock().expect("asked").len() >= 2);
}

/// What the publisher told the audit listener.
#[derive(Default)]
struct Told(Mutex<Vec<String>>);

impl RepairEvents for Told {
    fn put(&self, key: &str) {
        self.0.lock().expect("told").push(format!("put {key}"));
    }
    fn lost(&self, key: &str) {
        self.0.lock().expect("told").push(format!("lost {key}"));
    }
}

#[test]
fn the_audit_listener_hears_a_put_once_and_a_loss_once() {
    // A put: one line, the bucket-relative key.
    let r = ready();
    let told = Arc::new(Told::default());
    r.w.publisher().set_repair_events(told.clone());
    delete_on_bucket(&r.w, r.seg);
    assert_eq!(
        settle(&r.w, r.seg, Gen(0), Duration::ZERO),
        RepairAnswer::Done
    );
    // Asked again after `Done`: nothing is put twice, nothing is told twice.
    assert_eq!(
        settle(&r.w, r.seg, Gen(0), Duration::ZERO),
        RepairAnswer::Done
    );
    let key = r.seg.key().expect("key");
    assert_eq!(*told.0.lock().expect("told"), vec![format!("put {key}")]);
    // A loss: no local copy, the object is gone from the bucket.
    let r = ready();
    let told = Arc::new(Told::default());
    r.w.publisher().set_repair_events(told.clone());
    delete_on_bucket(&r.w, r.seg);
    assert!(r.w.objs.remove(r.seg));
    assert_eq!(
        settle(&r.w, r.seg, Gen(0), Duration::ZERO),
        RepairAnswer::Lost
    );
    let key = r.seg.key().expect("key");
    assert_eq!(*told.0.lock().expect("told"), vec![format!("lost {key}")]);
}

#[test]
fn repair_always_heads_and_never_trusts_present() {
    // The object was uploaded by this publisher, so `present` holds it; the
    // bucket copy is gone. A repair that trusted `present` would say Done.
    let r = ready();
    delete_on_bucket(&r.w, r.seg);
    assert_eq!(
        settle(&r.w, r.seg, Gen(0), Duration::ZERO),
        RepairAnswer::Done
    );
    assert!(
        r.w.bucket_keys().contains(&r.seg.key().expect("key")),
        "the object was put back, not assumed present"
    );
    assert_eq!(r.w.publisher().status().counters.repair_puts, 1);
}

#[test]
fn a_confirmed_repair_enters_the_present_set() {
    // Once per tenure (R4): the repaired object is known present, so a later
    // FULL that names it does not PUT it again.
    let r = ready();
    delete_on_bucket(&r.w, r.seg);
    assert_eq!(
        settle(&r.w, r.seg, Gen(0), Duration::ZERO),
        RepairAnswer::Done
    );
    assert!(r.w.publisher().knows_present(r.seg));
}

#[test]
fn an_object_that_is_there_is_confirmed_without_a_put() {
    let r = ready();
    let puts = r.w.publisher().status().counters.repair_puts;
    assert_eq!(
        settle(&r.w, r.seg, Gen(0), Duration::ZERO),
        RepairAnswer::Done
    );
    assert_eq!(r.w.publisher().status().counters.repair_puts, puts);
    assert_eq!(ops_on(&r.w, r.seg, OpKind::Head), 1, "one HEAD");
}

#[test]
fn repair_waits_out_a_settled_delete() {
    let r = ready_with(true);
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    let sink = w.publisher().repair_sink();
    let settled_at = w.clock.monotonic();
    let floor = Duration::from_secs(30);
    let nb = settled_at + floor;
    let heads = ops_on(w, r.seg, OpKind::Head);
    let puts = ops_on(w, r.seg, OpKind::Put);
    assert_eq!(
        sink.repair(gc_ref(r.seg), Gen(0), nb),
        RepairAnswer::Pending
    );
    // Real time passes while the manual clock stands: nothing is sent, and no
    // worker sleeps on it (a sleeping worker would show as a sleeper).
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(ops_on(w, r.seg, OpKind::Head), heads, "no HEAD before nb");
    assert_eq!(ops_on(w, r.seg, OpKind::Put), puts, "no PUT before nb");
    assert_eq!(w.clock.sleepers(), 0, "no worker sleeps for the due time");
    w.clock.advance(floor - Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(ops_on(w, r.seg, OpKind::Put), puts, "one second short");
    w.clock.advance(Duration::from_secs(2));
    assert_eq!(settle_manual(w, r.seg, Gen(0), nb), RepairAnswer::Done);
    assert!(w.bucket_keys().contains(&r.seg.key().expect("key")));
}

/// As `settle`, for a world whose clock only the test moves.
fn settle_manual(w: &World, obj: ObjRef, gen: Gen, nb: Duration) -> RepairAnswer {
    settle(w, obj, gen, nb)
}

#[test]
fn repair_never_starts_after_fence() {
    let r = ready_with(true);
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    let sink = w.publisher().repair_sink();
    let nb = w.clock.monotonic() + Duration::from_secs(10);
    assert_eq!(
        sink.repair(gc_ref(r.seg), Gen(0), nb),
        RepairAnswer::Pending
    );
    w.auth().note_commit_lost(Epoch(99));
    let permits = w.publisher().status().counters.permits;
    let ops = w.rig.env.bucket.ops().len();
    // The repair falls due: the worker that takes it meets the latch at the
    // gate and starts nothing.
    w.clock.advance(Duration::from_secs(20));
    w.wait_state("fenced", |s| *s == PublishState::Fenced);
    for _ in 0..50 {
        assert_eq!(
            sink.repair(gc_ref(r.seg), Gen(0), nb),
            RepairAnswer::Pending,
            "a fenced publisher repairs nothing"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        w.publisher().status().counters.permits,
        permits,
        "no call started after the latch"
    );
    assert_eq!(w.rig.env.bucket.ops().len(), ops, "no request left");
    assert_eq!(
        sink.head_object(gc_ref(r.seg), nb),
        ObjHead::Pending,
        "nor a HEAD for the collector"
    );
    assert_eq!(w.rig.env.bucket.ops().len(), ops, "still no request");
}

#[test]
fn a_fence_between_the_head_and_the_put_stops_the_put() {
    // The gate is asked again before the PUT: a lease lost after the HEAD must
    // not be followed by a PUT.
    let r = ready();
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    let auth = w.auth().clone();
    w.points.probe(Arc::new(move |name| {
        if name == "sync.repair.before_put" {
            auth.note_commit_lost(Epoch(99));
        }
    }));
    let sink = w.publisher().repair_sink();
    for _ in 0..200 {
        let _ = sink.repair(gc_ref(r.seg), Gen(0), Duration::ZERO);
        std::thread::sleep(Duration::from_millis(5));
        if w.points.count("sync.repair.before_put") > 0 {
            break;
        }
    }
    assert!(
        w.points.count("sync.repair.before_put") > 0,
        "the repair reached its PUT"
    );
    w.wait_state("fenced", |s| *s == PublishState::Fenced);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ops_on(w, r.seg, OpKind::Put), 1, "only the original PUT");
    assert!(
        !w.bucket_keys().contains(&r.seg.key().expect("key")),
        "nothing was put back after the fence"
    );
}

#[test]
fn repair_without_local_copy_stops_typed() {
    let r = ready();
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    assert!(w.objs.remove(r.seg));
    assert_eq!(settle(w, r.seg, Gen(0), Duration::ZERO), RepairAnswer::Lost);
    match w.publisher().state() {
        PublishState::Stopped(reason) => {
            assert!(
                format!("{reason:?}").contains("ReferencedObjectLost"),
                "{reason:?}"
            );
            assert!(reason.is_fatal(), "a loud halt");
        }
        other => panic!("not stopped: {other:?}"),
    }
    assert_eq!(w.publisher().status().counters.repairs_lost, 1);
    assert!(!w.bucket_keys().contains(&r.seg.key().expect("key")));
}

#[test]
fn a_truncated_local_file_is_lost_not_put() {
    let r = ready();
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    r.verify.bad.lock().expect("bad").insert(r.seg);
    let puts = ops_on(w, r.seg, OpKind::Put);
    assert_eq!(settle(w, r.seg, Gen(0), Duration::ZERO), RepairAnswer::Lost);
    assert_eq!(
        ops_on(w, r.seg, OpKind::Put),
        puts,
        "a body that does not verify is never put (create-only: it would stay)"
    );
    assert!(matches!(
        w.publisher().state(),
        PublishState::Stopped(lunix_sync::publish::StopReason::ReferencedObjectLost { .. })
    ));
}

#[test]
fn a_timed_out_unapplied_put_is_not_repaired() {
    // A PUT whose error reaches the publisher (here a refusal, which the
    // client does not retry itself) did not land: the answer stays `Pending`
    // and the object stays off the bucket until a later attempt lands it and
    // a HEAD confirms it.
    let r = ready_with(true);
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    let key = r.seg.key().expect("key");
    w.host
        .handle
        .script(OpKind::Put, &key, Calls::Every, Fault::Status(403));
    let sink = w.publisher().repair_sink();
    let start = std::time::Instant::now();
    loop {
        let a = sink.repair(gc_ref(r.seg), Gen(0), Duration::ZERO);
        assert_eq!(
            a,
            RepairAnswer::Pending,
            "a PUT that failed is not a repair"
        );
        if w.publisher().status().counters.retries_refused >= 1 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "no PUT failed");
        std::thread::sleep(Duration::from_millis(2));
    }
    // The failed attempt is answered `Pending`, with the object still absent.
    assert_eq!(
        sink.repair(gc_ref(r.seg), Gen(0), Duration::ZERO),
        RepairAnswer::Pending
    );
    assert!(!w.bucket_keys().contains(&key), "nothing was applied");
    // The bucket heals; the retry falls due and lands.
    w.host.handle.clear();
    w.clock.advance(Duration::from_secs(10));
    assert_eq!(settle(w, r.seg, Gen(0), Duration::ZERO), RepairAnswer::Done);
    assert!(w.bucket_keys().contains(&key));
}

#[test]
fn a_412_with_equal_size_is_success() {
    // The first HEAD says 404 although the object is there (a stale answer);
    // the create-only PUT answers 412 with the same size: success.
    let r = ready();
    let w = &r.w;
    let key = r.seg.key().expect("key");
    w.host
        .handle
        .script(OpKind::Head, &key, Calls::First(1), Fault::Status(404));
    assert_eq!(settle(w, r.seg, Gen(0), Duration::ZERO), RepairAnswer::Done);
    assert_eq!(w.publisher().status().counters.repair_puts, 0, "no create");
    assert!(w.bucket_keys().contains(&key));
}

#[test]
fn a_412_with_another_size_stops() {
    let r = ready();
    let w = &r.w;
    let key = r.seg.key().expect("key");
    // The bucket holds the id at another size: the local file is extended.
    let mut longer = w.objs.bytes(r.seg).expect("bytes");
    longer.extend_from_slice(&[7; 33]);
    w.objs.put(r.seg, longer);
    w.host
        .handle
        .script(OpKind::Head, &key, Calls::First(1), Fault::Status(404));
    assert_eq!(settle(w, r.seg, Gen(0), Duration::ZERO), RepairAnswer::Lost);
    match w.publisher().state() {
        PublishState::Stopped(reason) => {
            assert!(format!("{reason:?}").contains("SizeMismatch"), "{reason:?}");
        }
        other => panic!("not stopped: {other:?}"),
    }
}

#[test]
fn a_repair_is_once_per_generation() {
    let r = ready();
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    assert_eq!(settle(w, r.seg, Gen(3), Duration::ZERO), RepairAnswer::Done);
    let ops = w.rig.env.bucket.ops().len();
    let sink = w.publisher().repair_sink();
    for _ in 0..5 {
        assert_eq!(
            sink.repair(gc_ref(r.seg), Gen(3), Duration::ZERO),
            RepairAnswer::Done
        );
    }
    assert_eq!(w.rig.env.bucket.ops().len(), ops, "no further request");
    assert_eq!(w.publisher().status().counters.repair_puts, 1);
}

#[test]
fn a_stale_gen_result_is_discarded() {
    let r = ready();
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    assert_eq!(settle(w, r.seg, Gen(1), Duration::ZERO), RepairAnswer::Done);
    // The collector sent the DELETE again: its generation moved on. The old
    // `Done` says nothing about the new life of the key.
    delete_on_bucket(w, r.seg);
    let sink = w.publisher().repair_sink();
    assert_eq!(
        sink.repair(gc_ref(r.seg), Gen(2), Duration::ZERO),
        RepairAnswer::Pending,
        "the first ask of a generation is never an answer from the last one"
    );
    assert_eq!(settle(w, r.seg, Gen(2), Duration::ZERO), RepairAnswer::Done);
    assert!(w.bucket_keys().contains(&r.seg.key().expect("key")));
    assert_eq!(w.publisher().status().counters.repair_puts, 2);
}

#[test]
fn the_collectors_head_is_answered_once_after_it_is_due() {
    let r = ready();
    let w = &r.w;
    let sink = w.publisher().repair_sink();
    let start = std::time::Instant::now();
    let a = loop {
        match sink.head_object(gc_ref(r.seg), Duration::ZERO) {
            ObjHead::Pending => {
                assert!(start.elapsed() < Duration::from_secs(30));
                std::thread::sleep(Duration::from_millis(2));
            }
            a => break a,
        }
    };
    let want = w.objs.bytes(r.seg).expect("bytes").len() as u64;
    assert_eq!(a, ObjHead::Present(want));
    // Taken once: the next ask is a new HEAD, which is answered before the
    // object goes.
    assert_eq!(
        sink.head_object(gc_ref(r.seg), Duration::ZERO),
        ObjHead::Pending
    );
    let again = loop {
        match sink.head_object(gc_ref(r.seg), Duration::ZERO) {
            ObjHead::Pending => std::thread::sleep(Duration::from_millis(2)),
            a => break a,
        }
    };
    assert_eq!(again, ObjHead::Present(want));
    delete_on_bucket(w, r.seg);
    assert_eq!(
        sink.head_object(gc_ref(r.seg), Duration::ZERO),
        ObjHead::Pending
    );
    let b = loop {
        match sink.head_object(gc_ref(r.seg), Duration::ZERO) {
            ObjHead::Pending => std::thread::sleep(Duration::from_millis(2)),
            b => break b,
        }
    };
    assert_eq!(b, ObjHead::Absent);
}

#[test]
fn repairs_do_not_starve_publication() {
    // Forty repairs are queued behind a slow PUT; commits still publish at
    // their own pace and the repairs run two at a time at most.
    let r = ready();
    let w = &r.w;
    let mut objs = Vec::new();
    for _ in 0..40 {
        let f = w.feed(Feed::default());
        w.wait_published(f.0);
        let names = w.names(f.0);
        let seg = names
            .iter()
            .find(|k| k.starts_with("segments/"))
            .map(|k| obj_of(k))
            .expect("segment");
        delete_on_bucket(w, seg);
        objs.push(seg);
    }
    w.host.handle.script(
        OpKind::Put,
        "segments/",
        Calls::Every,
        Fault::Latency(lunix_s3fault::Latency::Fixed(Duration::from_millis(20))),
    );
    let sink = w.publisher().repair_sink();
    for o in &objs {
        assert_eq!(
            sink.repair(gc_ref(*o), Gen(0), Duration::ZERO),
            RepairAnswer::Pending
        );
    }
    // Publication goes on while the queue drains.
    let f = w.feed(Feed::default());
    w.wait_published(f.0);
    let done = |sink: &Arc<dyn RepairSink>| {
        objs.iter()
            .filter(|o| sink.repair(gc_ref(**o), Gen(0), Duration::ZERO) == RepairAnswer::Done)
            .count()
    };
    let start = std::time::Instant::now();
    while done(&sink) < objs.len() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the queue never drained"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let f = w.feed(Feed::default());
    w.wait_published(f.0);
    w.assert_chains_equal();
}

/// S2: `repair` is one required method of `RemoteHalf`; there is no default
/// body that a half could be mistaken to implement.
#[test]
fn repair_has_no_default_body() {
    let src = include_str!("../../lunix-gc/src/remote/ports.rs");
    let start = src
        .find("pub trait RemoteHalf: Send + Sync {")
        .expect("the trait is in lunix-gc");
    let body = &src[start..];
    let body = &body[..body.find("\n}\n").expect("the trait ends")];
    for name in [
        "fn repair(",
        "fn head_object(",
        "fn repair_floor(",
        "fn upload_floor(",
    ] {
        let at = body
            .find(name)
            .unwrap_or_else(|| panic!("{name} is declared"));
        let tail = &body[at..];
        let semi = tail.find(';').expect("a declaration ends");
        let brace = tail.find('{').unwrap_or(usize::MAX);
        assert!(semi < brace, "{name} has a default body");
    }
}

#[test]
fn repair_crash_sweep() {
    // Every repair point, at the first and the second repair of the run: the
    // process dies there, restarts, and the collector's next ask repairs the
    // object. The object is never absent from the bucket with its local copy
    // gone (I-R1), and at the end it is on the bucket.
    let repair_points: Vec<&str> = POINTS
        .iter()
        .copied()
        .filter(|p| p.starts_with("sync.repair."))
        .collect();
    assert_eq!(repair_points.len(), 3, "the repair points are in POINTS");
    for point in repair_points {
        for nth in [1u64, 2] {
            let mut r = ready();
            let objs = [r.seg, r.pack];
            for o in objs {
                delete_on_bucket(&r.w, o);
            }
            r.w.points.kill_at(point, nth);
            let sink = r.w.publisher().repair_sink();
            let start = std::time::Instant::now();
            while !r.w.points.killed.load(std::sync::atomic::Ordering::SeqCst) {
                for o in objs {
                    let _ = sink.repair(gc_ref(o), Gen(0), Duration::ZERO);
                }
                assert!(
                    start.elapsed() < Duration::from_secs(30),
                    "{point}#{nth}: never hit"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            drop(sink);
            for o in objs {
                assert!(r.w.objs.contains(o), "the local copy stands at {point}");
            }
            // Restart: a new process, a new publisher; the collector asks again.
            r.w.crash();
            r.w.open();
            r.verify = Verify::new(r.w.objs.clone());
            r.w.publisher()
                .set_repair_verify(r.verify.clone())
                .expect("installed");
            let k = r.w.bucket_tip();
            r.w.begin(k).expect("begin");
            assert_eq!(r.w.drain(k).expect("drain"), Drained::Done);
            drop(r.w.go_live());
            for o in objs {
                assert_eq!(
                    settle(&r.w, o, Gen(0), Duration::ZERO),
                    RepairAnswer::Done,
                    "{point}#{nth}"
                );
                assert!(
                    r.w.bucket_keys().contains(&o.key().expect("key")),
                    "{point}#{nth}: on the bucket at the end"
                );
            }
        }
    }
}

// ------------------------------------------------------------------ M17 A2c

/// S4: a check that cannot run (store closed, busy, unsupported) says nothing
/// about the copy: the repair is tried again, publication does not halt and no
/// `gc_repair_lost` is counted. Only a copy that is gone, corrupt or fails
/// authentication is lost. Mutation: every non-`Io` error is `Lost`.
#[test]
fn a_check_that_cannot_run_is_retried_not_lost() {
    type Make = fn() -> Error;
    let cases: [(&str, Make); 3] = [
        ("closed", || Error::Closed),
        ("busy", || Error::Busy { what: "the volume" }),
        ("unsupported", || Error::Unsupported { what: "the check" }),
    ];
    for (name, make) in cases {
        let r = ready();
        let w = &r.w;
        delete_on_bucket(w, r.seg);
        *r.verify.cannot_run.lock().expect("cannot_run") = Some(make);
        let sink = w.publisher().repair_sink();
        let puts = ops_on(w, r.seg, OpKind::Put);
        // Asked until the check has been run at least twice (a retry).
        let t0 = std::time::Instant::now();
        while r.verify.asked.lock().expect("asked").len() < 2 {
            assert_eq!(
                sink.repair(gc_ref(r.seg), Gen(0), Duration::ZERO),
                RepairAnswer::Pending,
                "{name}: never Lost"
            );
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "{name}: the check was not retried: asked {:?}, state {:?}",
                r.verify.asked.lock().expect("asked"),
                w.publisher().state()
            );
            // A retry is due later on the clock, and no worker sleeps for it:
            // nudged in small steps (a big jump would outlive the lease).
            w.clock.advance(Duration::from_millis(100));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !matches!(w.publisher().state(), PublishState::Stopped(_)),
            "{name}: publication did not halt: {:?}",
            w.publisher().state()
        );
        assert_eq!(w.publisher().status().counters.repairs_lost, 0, "{name}");
        assert_eq!(ops_on(w, r.seg, OpKind::Put), puts, "{name}: nothing put");
        // The check runs again: the object is put back.
        *r.verify.cannot_run.lock().expect("cannot_run") = None;
        let t0 = std::time::Instant::now();
        let done = loop {
            w.clock.advance(Duration::from_millis(100));
            let a = sink.repair(gc_ref(r.seg), Gen(0), Duration::ZERO);
            if a != RepairAnswer::Pending {
                break a;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "{name}: no answer");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(done, RepairAnswer::Done, "{name}");
    }
}

/// S1: a HEAD answer is bound to the not-before time it was asked under. A HEAD
/// that ran before a DELETE landed, still unread, is never read by a later ask
/// with a later not-before time (a `Present` from before the DELETE could
/// unlist a key). Mutation: read any answered HEAD whatever its due time.
#[test]
fn a_head_taken_before_the_not_before_time_is_not_read_after_it() {
    let r = ready_with(true);
    let w = &r.w;
    let sink = w.publisher().repair_sink();
    let heads = ops_on(w, r.seg, OpKind::Head);
    assert_eq!(
        sink.head_object(gc_ref(r.seg), Duration::ZERO),
        ObjHead::Pending
    );
    let t0 = std::time::Instant::now();
    while ops_on(w, r.seg, OpKind::Head) == heads {
        assert!(t0.elapsed() < Duration::from_secs(30), "the HEAD never ran");
        std::thread::sleep(Duration::from_millis(2));
    }
    // The answer (Present) is held, unread; then the DELETE lands.
    std::thread::sleep(Duration::from_millis(100));
    delete_on_bucket(w, r.seg);
    let later = w.clock.monotonic() + Duration::from_secs(30);
    assert_eq!(
        sink.head_object(gc_ref(r.seg), later),
        ObjHead::Pending,
        "the answer from before the not-before time is not an answer"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        sink.head_object(gc_ref(r.seg), later),
        ObjHead::Pending,
        "and the new HEAD waits for its time"
    );
    w.clock.advance(Duration::from_secs(31));
    let t0 = std::time::Instant::now();
    let answer = loop {
        match sink.head_object(gc_ref(r.seg), later) {
            ObjHead::Pending => {
                assert!(t0.elapsed() < Duration::from_secs(30), "no answer");
                std::thread::sleep(Duration::from_millis(2));
            }
            a => break a,
        }
    };
    assert_eq!(answer, ObjHead::Absent, "taken after the DELETE");
}

/// S3: a withdrawn repair never runs; an ask of another generation is left
/// alone. Mutation: `withdraw` does nothing (the PUT happens).
#[test]
fn a_withdrawn_repair_never_runs_and_another_generation_is_left_alone() {
    let r = ready_with(true);
    let w = &r.w;
    delete_on_bucket(w, r.seg);
    let sink = w.publisher().repair_sink();
    let nb = w.clock.monotonic() + Duration::from_secs(30);
    let puts = ops_on(w, r.seg, OpKind::Put);
    assert_eq!(
        sink.repair(gc_ref(r.seg), Gen(5), nb),
        RepairAnswer::Pending
    );
    sink.withdraw(gc_ref(r.seg), Gen(5));
    w.clock.advance(Duration::from_secs(31));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        ops_on(w, r.seg, OpKind::Put),
        puts,
        "no PUT after a withdraw"
    );
    assert!(!w.bucket_keys().contains(&r.seg.key().expect("key")));
    // Another generation's ask stands when a stale withdraw comes.
    assert_eq!(
        sink.repair(gc_ref(r.seg), Gen(6), Duration::ZERO),
        RepairAnswer::Pending
    );
    sink.withdraw(gc_ref(r.seg), Gen(5));
    assert_eq!(settle(w, r.seg, Gen(6), Duration::ZERO), RepairAnswer::Done);
    assert!(w.bucket_keys().contains(&r.seg.key().expect("key")));
}

/// N3: a HEAD still in flight when the collector asks again under a later
/// not-before time. The old HEAD ran before the DELETE that makes the later
/// ask necessary; whatever it returns is never read for the new ask, which
/// stays `Pending` until its own time and then answers what a HEAD taken after
/// the DELETE says. Mutation: the worker's result takes the due time of the
/// newest ask (`due: not_before` read from the entry that stands) or the ask
/// reads any answered entry.
#[test]
fn a_head_in_flight_at_a_re_ask_is_not_read_for_the_new_ask() {
    let r = ready_with(true);
    let w = &r.w;
    let sink = w.publisher().repair_sink();
    let key = r.seg.key().expect("key");
    let base = ops_on(w, r.seg, OpKind::Head);
    w.host
        .handle
        .script(OpKind::Head, &key, Calls::First(1), Fault::Hold);
    assert_eq!(
        sink.head_object(gc_ref(r.seg), Duration::ZERO),
        ObjHead::Pending
    );
    let t0 = std::time::Instant::now();
    while !w
        .rig
        .env
        .bucket
        .held()
        .iter()
        .any(|h| h.kind == OpKind::Head && h.key.ends_with(&key))
    {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the HEAD was never held: {:?}",
            w.publisher().state()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    // The re-ask, under a later time, while the first HEAD is in flight.
    let later = w.clock.monotonic() + Duration::from_secs(30);
    assert_eq!(
        sink.head_object(gc_ref(r.seg), later),
        ObjHead::Pending,
        "a HEAD in flight answers nothing for a later ask"
    );
    // The old HEAD returns (the object is there); the DELETE lands after it.
    assert_eq!(w.rig.env.bucket.release_all(), 1, "the old HEAD proceeds");
    let t0 = std::time::Instant::now();
    while ops_on(w, r.seg, OpKind::Head) == base {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the HEAD never ended"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let heads = ops_on(w, r.seg, OpKind::Head);
    assert_eq!(heads, base + 1, "one HEAD ran");
    std::thread::sleep(Duration::from_millis(200));
    delete_on_bucket(w, r.seg);
    for _ in 0..5 {
        assert_eq!(
            sink.head_object(gc_ref(r.seg), later),
            ObjHead::Pending,
            "the old answer (Present) is not the new ask's"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        ops_on(w, r.seg, OpKind::Head),
        heads,
        "no HEAD for the new ask before its time"
    );
    w.clock.advance(Duration::from_secs(31));
    let t0 = std::time::Instant::now();
    let answer = loop {
        match sink.head_object(gc_ref(r.seg), later) {
            ObjHead::Pending => {
                assert!(
                    t0.elapsed() < Duration::from_secs(30),
                    "no answer: {:?}",
                    w.publisher().state()
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            a => break a,
        }
    };
    assert_eq!(answer, ObjHead::Absent, "taken after the DELETE");
}
