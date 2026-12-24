//! M17 c20: a large upload stops when its publisher does, does not block the
//! other uploads, and is not sent twice without need.

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, CryptoMode, Epoch};
use lunix_gc::remote::ports::{Gen, RepairAnswer};
use lunix_gc::ObjectRef;
use lunix_iface::gc::DeleteFence;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Select};
use lunix_sync::lease::RenewOutcome;
use lunix_sync::publish::{Drained, LocalVerify, ObjRef, PublishError, PublishState};
use publish_common::*;

const BIG: usize = 48 << 20;
/// Longest a shutdown or a stop may take; a hanging upload left to itself
/// lives for tens of seconds.
const PROMPT: Duration = Duration::from_secs(5);

/// The default config of these tests, but parts that hang stay hanging.
fn cfg() -> BackendConfig {
    BackendConfig {
        request_timeout: Duration::from_secs(60),
        ..chain_common::fast_config()
    }
}

/// [`cfg`] with room in the client's own byte cap beside the parts that hang.
fn roomy() -> BackendConfig {
    BackendConfig {
        upload_inflight_max: 256 << 20,
        ..cfg()
    }
}

fn with_config(w: &mut World, cfg: BackendConfig) {
    w.host.backend = Backend::from_store(
        "chain",
        chain_common::PREFIX,
        w.host.handle.clone(),
        w.rig.env.rt.handle().clone(),
        cfg,
    )
    .expect("backend")
    .for_volume(&chain_common::volume_uuid());
}

fn full(w: &World, seq: u64) -> lunix_format::commit::Full {
    let bytes = w.eng.local_get(seq).expect("local commit");
    let Commit::Full(f) = w
        .codec()
        .open_commit(CommitSeq(seq), &bytes)
        .expect("opens")
    else {
        panic!("seq {seq} is a FULL");
    };
    f
}

/// FULL 4 makes a run, FULL 5 names it; the run is made 48 MiB.
fn big_run(cfg: BackendConfig) -> (World, ObjRef) {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.feed_as(1, Feed::default(), false);
    w.feed_as(1, Feed::default(), false);
    let run = ObjRef::IndexRun(w.manifest.lock().expect("manifest")[0]);
    w.objs.put(run, vec![0x5a; BIG]);
    with_config(&mut w, cfg);
    (w, run)
}

fn key_of(obj: ObjRef) -> String {
    obj.key().expect("key")
}

fn on_bucket(w: &World, obj: ObjRef) -> bool {
    let be = &w.rig.env.backend;
    let key = be.volume_key(&key_of(obj)).expect("key");
    be.head(&key).is_ok()
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < PROMPT, "not within {PROMPT:?}: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn hang_parts_of(w: &World, obj: ObjRef) {
    w.host.handle.script(
        Select::Kind(OpKind::MultipartPart),
        &key_of(obj),
        Calls::Every,
        Fault::Hold,
    );
}

/// The publisher drains a short way into the hang (a detach whose bound has
/// passed) and is shut down: every thread ends, so its clones of the local
/// volume go with it.
#[test]
fn shutdown_during_a_hanging_large_upload_returns_promptly_and_aborts_it() {
    let (mut w, run) = big_run(cfg());
    hang_parts_of(&w, run);
    w.open();
    w.begin(3).expect("begin");
    wait("the upload opens", || {
        !w.rig.env.bucket.open_uploads().is_empty()
    });
    assert!(matches!(
        w.publisher()
            .drain(CommitSeq(5), Duration::ZERO)
            .expect("drain"),
        Drained::TimedOut { .. }
    ));
    let publisher = w.publisher.take().expect("opened");
    let (done, joined) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        publisher.shutdown();
        done.send(()).expect("the test waits");
    });
    let t0 = Instant::now();
    joined.recv_timeout(PROMPT).expect("shutdown returns");
    println!("shutdown took {:?}", t0.elapsed());
    t.join().expect("joins");
    wait("the upload is aborted", || {
        w.rig.env.bucket.open_uploads().is_empty()
    });
    assert!(!on_bucket(&w, run));
}

#[test]
fn a_fence_ends_a_hanging_large_upload_and_aborts_it() {
    let (mut w, run) = big_run(cfg());
    hang_parts_of(&w, run);
    w.open();
    w.begin(3).expect("begin");
    wait("the upload opens", || {
        !w.rig.env.bucket.open_uploads().is_empty()
    });
    let t0 = Instant::now();
    w.clock.advance(Duration::from_secs(1_000));
    wait("the upload is aborted", || {
        w.rig.env.bucket.open_uploads().is_empty()
    });
    println!("fence to abort took {:?}", t0.elapsed());
    w.wait_state("fenced", |s| *s == PublishState::Fenced);
    assert!(!on_bucket(&w, run));
}

/// The client's own restarts end with the call cap (600 ms here, against a
/// deadline of 48 s); the publisher then looks first and sends again.
#[test]
fn an_outage_returns_to_the_publisher_which_heads_and_sends_again() {
    let (mut w, run) = big_run(chain_common::fast_config());
    w.host.handle.script(
        Select::Kind(OpKind::MultipartPart),
        &key_of(run),
        Calls::Every,
        Fault::Status(500),
    );
    w.open();
    w.begin(3).expect("begin");
    let key = key_of(run);
    wait("a second HEAD of the run", || {
        w.host.handle.calls(OpKind::Head, &key) >= 2
    });
    w.host.handle.clear();
    assert_eq!(w.drain(5).expect("drain"), Drained::Done);
    assert!(on_bucket(&w, run));
}

/// The complete lands, but its answer comes after the attempt's limit.
#[test]
fn a_complete_that_answers_too_late_is_not_sent_again() {
    let cfg = BackendConfig {
        // Above the attempt limit: a restart inside the client would still
        // be allowed when the complete gives up.
        call_cap: Duration::from_secs(5),
        request_timeout: Duration::from_secs(1),
        // So that the complete's limit, which grows with the length, stays
        // about one second.
        min_rate: 1 << 40,
        ..chain_common::fast_config()
    };
    let (mut w, run) = big_run(cfg);
    let key = key_of(run);
    // The HEAD is slow enough to answer after the complete has landed.
    for (op, ms) in [(OpKind::MultipartComplete, 1_500), (OpKind::Head, 800)] {
        w.host.handle.script(
            Select::Kind(op),
            &key,
            Calls::Every,
            Fault::Latency(Latency::Fixed(Duration::from_millis(ms))),
        );
    }
    w.open();
    w.begin(3).expect("begin");
    assert_eq!(w.drain(5).expect("drain"), Drained::Done);
    assert!(on_bucket(&w, run));
    assert_eq!(w.host.handle.calls(OpKind::MultipartPart, &key), 3);
    assert_eq!(w.host.handle.calls(OpKind::MultipartCreate, &key), 1);
}

/// While the run hangs, and a large pack of a later commit waits behind it,
/// the segments of the later commits still go up, within the memory bound.
#[test]
fn small_uploads_go_on_while_a_large_one_hangs() {
    let cfg = BackendConfig {
        // The client's own byte cap is not what this test is about.
        upload_inflight_max: 256 << 20,
        // So that the run holds less in memory than it is long.
        part_concurrency: 1,
        ..cfg()
    };
    let (mut w, run) = big_run(cfg.clone());
    w.feed_as(1, Feed::default(), false);
    w.feed_as(1, Feed::default(), false);
    let pack = ObjRef::MapPack(full(&w, 6).map_packs[0]);
    w.objs.put(pack, vec![0x33; BIG]);
    let segs: Vec<ObjRef> = (4..=7)
        .map(|s| ObjRef::Segment(full(&w, s).new_segments[0]))
        .collect();
    hang_parts_of(&w, run);
    w.open();
    w.begin(3).expect("begin");
    wait("every segment is uploaded", || {
        segs.iter().all(|s| on_bucket(&w, *s))
    });
    assert!(
        !on_bucket(&w, run),
        "state exists: the run is still hanging"
    );
    // A negative: give a second large upload, were one allowed, time to start.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        w.host.handle.calls(OpKind::MultipartCreate, &key_of(pack)),
        0,
        "one large upload at a time"
    );
    let large = cfg.part_size * u64::try_from(cfg.part_concurrency).expect("fits");
    let big = u64::try_from(BIG).expect("fits");
    let held = w.publisher().status().reading_max;
    assert!(
        large < big,
        "state exists: the run is longer than its charge"
    );
    assert!(held >= large, "state exists: the run was charged, {held}");
    assert!(held < big && held <= w.budget + large, "{held}");
    w.host.handle.clear();
    w.host.handle.release_all();
    assert_eq!(w.drain(7).expect("drain"), Drained::Done);
    assert!(on_bucket(&w, run) && on_bucket(&w, pack));
}

/// The complete lands and its answer is lost, or a part finds the upload gone:
/// publication goes on.
#[test]
fn a_lost_answer_or_a_lost_upload_does_not_stop_publication() {
    for (op, calls, fault, creates) in [
        (
            OpKind::MultipartComplete,
            Calls::Every,
            Fault::AppliedThen(404),
            1,
        ),
        (
            OpKind::MultipartPart,
            Calls::First(1),
            Fault::Status(404),
            2,
        ),
    ] {
        let (mut w, run) = big_run(chain_common::fast_config());
        let key = key_of(run);
        w.host.handle.script(Select::Kind(op), &key, calls, fault);
        w.open();
        w.begin(3).expect("begin");
        assert_eq!(w.drain(5).expect("drain"), Drained::Done, "{op:?}");
        assert!(on_bucket(&w, run), "{op:?}");
        assert_eq!(
            w.host.handle.calls(OpKind::MultipartCreate, &key),
            creates,
            "{op:?}"
        );
    }
}

/// A whole-file check that passes.
struct Verified;

impl LocalVerify for Verified {
    fn verify(&self, _: ObjRef) -> lunix_iface::Result<()> {
        Ok(())
    }
}

/// A large upload that hangs, with a second one queued behind it, does not
/// hold back a repair the collector asks for.
#[test]
fn a_repair_runs_while_a_large_upload_hangs_and_another_is_queued() {
    let (mut w, run) = big_run(roomy());
    w.feed_as(1, Feed::default(), false);
    let pack = ObjRef::MapPack(full(&w, 6).map_packs[0]);
    w.objs.put(pack, vec![0x33; BIG]);
    let seg = ObjRef::Segment(full(&w, 4).new_segments[0]);
    let last = ObjRef::Segment(full(&w, 6).new_segments[0]);
    hang_parts_of(&w, run);
    w.open();
    w.publisher()
        .set_repair_verify(Arc::new(Verified))
        .expect("installed while idle");
    w.begin(3).expect("begin");
    wait("the small uploads are done", || {
        on_bucket(&w, seg) && on_bucket(&w, last)
    });
    assert_eq!(
        w.host.handle.calls(OpKind::MultipartCreate, &key_of(pack)),
        0,
        "state exists: the pack is queued"
    );
    let key = w.rig.env.backend.volume_key(&key_of(seg)).expect("key");
    let fence = DeleteFence {
        epoch: Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    w.rig.env.backend.delete(&key, &fence).expect("delete");
    assert!(!on_bucket(&w, seg), "state exists: the segment is gone");

    let sink = w.publisher().repair_sink();
    let ObjRef::Segment(id) = seg else {
        panic!("a segment");
    };
    let gc = ObjectRef::Segment(id);
    wait("the segment is repaired", || {
        sink.repair(gc, Gen(0), Duration::ZERO) == RepairAnswer::Done
    });
    assert!(on_bucket(&w, seg));
    assert!(!on_bucket(&w, run), "state exists: the run still hangs");
}

/// The publisher starts a new generation during a large upload: the upload
/// ends and is aborted, and the new generation's large uploads run.
#[test]
fn a_new_generation_ends_a_hanging_large_upload_and_uploads_again() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.feed_as(1, Feed::default(), false);
    w.feed_as(1, Feed::default(), false);
    let pack = ObjRef::MapPack(full(&w, 5).map_packs[0]);
    w.objs.put(pack, vec![0x33; BIG]);
    // The commit's PUT is held until the upload is open: its call must not end
    // on its own first.
    with_config(
        &mut w,
        BackendConfig {
            call_cap: Duration::from_secs(10),
            ..roomy()
        },
    );
    let key = key_of(pack);
    hang_parts_of(&w, pack);
    w.open();
    // Another writer's commit holds slot 4. The publisher meets it during the
    // upload of commit 5's pack.
    let rival = w.stage_foreign_full(3, 1);
    w.plant(4, &rival);
    let slot = lunix_format::paths::commit(CommitSeq(4));
    w.host
        .handle
        .script(Select::Kind(OpKind::Put), &slot, Calls::Every, Fault::Hold);
    w.begin(3).expect("begin");
    wait("the upload opens", || {
        !w.rig.env.bucket.open_uploads().is_empty()
    });
    let held_put = || {
        let held = w.rig.env.bucket.held();
        held.into_iter()
            .find(|op| op.kind == OpKind::Put && op.key.contains(&slot))
    };
    wait("the commit's PUT is held", || held_put().is_some());
    let put = held_put().expect("held");
    assert!(w.rig.env.bucket.release(put.id), "parked");
    // The drain's bound is on the manual clock: nothing here may wait on it.
    let start = Instant::now();
    let err = loop {
        match w.publisher().drain(CommitSeq(5), Duration::ZERO) {
            Ok(got) => assert!(start.elapsed() < PROMPT, "commit 4 is taken: {got:?}"),
            Err(e) => break e,
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(matches!(err, PublishError::Raced { .. }), "{err}");
    wait("the upload is aborted", || {
        w.rig.env.bucket.open_uploads().is_empty()
    });
    assert!(!on_bucket(&w, pack));

    // The local chain takes the rival's commit, with commit 5 on top of it.
    let mut five = full(&w, 5);
    five.common.parent_hash = w.codec().object_hash(&rival);
    w.eng.push_local(4, &rival);
    let sealed = w.codec().seal_commit(&Commit::Full(five)).expect("seal");
    w.eng.push_local(5, &sealed.bytes);
    w.host.handle.clear();
    w.begin(4).expect("begin again");
    // Bounded in real time first: a drain's bound is on the manual clock.
    wait("the pack is uploaded", || on_bucket(&w, pack));
    assert_eq!(w.drain(5).expect("drain"), Drained::Done);
    assert_eq!(w.host.handle.calls(OpKind::MultipartCreate, &key), 2);
}

/// The lease goes `Fencing` during a large upload: it stops. After a renewal
/// the publisher looks at the key and sends again.
#[test]
fn a_fencing_lease_pauses_a_large_upload_and_it_resumes_with_a_head() {
    let (mut w, run) = big_run(cfg());
    w.manual_time = true;
    let key = key_of(run);
    hang_parts_of(&w, run);
    w.open();
    w.begin(3).expect("begin");
    wait("the upload opens", || {
        !w.rig.env.bucket.open_uploads().is_empty()
    });
    let a = w.auth().clone();
    w.rig.clock.advance(Duration::from_secs(85));
    assert!(matches!(a.fence(), FenceState::Fencing { .. }));
    wait("the upload is aborted", || {
        w.rig.env.bucket.open_uploads().is_empty()
    });
    assert!(!on_bucket(&w, run));
    let heads = w.host.handle.calls(OpKind::Head, &key);
    w.host.handle.clear();
    assert_eq!(a.renew_once(), RenewOutcome::Renewed);
    wait("the run is uploaded", || {
        // A thread asleep on the manual clock needs it to move.
        w.rig.clock.advance(Duration::from_millis(100));
        on_bucket(&w, run)
    });
    assert!(
        w.host.handle.calls(OpKind::Head, &key) > heads,
        "looked before sending again"
    );
    let state = w.publisher().state();
    assert!(
        matches!(state, PublishState::Backlog | PublishState::Live),
        "{state:?}"
    );
}
