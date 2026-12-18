//! M17 A2: the persisted "condemned list lost" marker and the clearing pass, as
//! the daemon's stack lives them.
//!
//! A volume with a backend whose condemned list is unusable at an attach has
//! the marker `state/gc/lost` written before anything else reacts. While it
//! stands: the evictor does not run, a graceful detach answers `NotDurable`,
//! every dedup hit into a pre-tenure segment is refused. The remote driver's
//! clearing pass (the same compare as `gc --bucket-compare`) removes it only
//! after the not-before time, with one complete LIST, every local sealed object
//! accounted for and the repair queue empty.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_bucket_lost
//! ```
//!
//! Approximations (stated where they matter): the kills at the crash points of
//! the clearing pass are the driver's own test stop (`HalfHooks::lost_stop`),
//! not a `SIGKILL`; `lunix-fsck --bucket --deep` is not run here (`lunixd` has
//! no fsck dependency): the tests check that every local sealed object is on
//! the bucket at its local size instead.

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::commit::Commit;
use lunix_format::{paths, CryptoMode, SegId};
use lunix_iface::block::BlockEngine;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::{BucketCompare, DetachBody, EvictionStatus};
use lunix_iface::gc::GcControl;
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{CommitStore, SegmentStore};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::bucket::{BackendFactory, BackendKind};
use lunixd::stack::{
    backend_status, AddRequest, BackendAttached, DetachMode, LeaseMode, RemoteEngine, StackLiveSet,
    VolumeStack,
};
use lunixd::testsupport::{
    close, AssumeAuthority, Driver, HostBucket, HostId, Scratch, TestBucket, TestVolume,
    VolumeBuilder,
};
use wire_k::{attach_tuned, Oracle, URL};

/// The detach of `wire_k`, after the driver armed the half: a detach before
/// that leaves the lease to expire (C1).
fn detach_release(a: lunixd::stack::BackendAttached) -> lunix_iface::ctl::DetachBody {
    lunixd::testsupport::wait_driver_armed(&a);
    wire_k::detach_release(a)
}

const SIZE: u64 = 4 << 20;
const CS: u32 = 16 << 10;
/// The second tenure of the listed-object test repairs and clears within
/// this. It takes about 150 s: the collector's own passes (30 s apart) settle,
/// HEAD, repair and unlist the entry; the clearing pass follows at once because
/// its pause starts over at the unlist (A3). Without the restart the pause has
/// doubled by then and the run needs more than 250 s.
const REPAIR_LIMIT_SECS: u64 = 240;

/// The volume with its data on the bucket after one clean tenure.
struct W {
    _scratch: Scratch,
    bucket: TestBucket,
    host: HostBucket,
    clock: Arc<dyn Clock>,
    tv: TestVolume,
    /// A segment the first tenure's newest FULL introduced: local, on the bucket.
    seg: SegId,
}

fn write_some(stack: &VolumeStack, oracle: &mut Oracle, n: usize) {
    let mut d = Driver::new(stack).expect("driver");
    for _ in 0..n {
        oracle.write(&mut d, false);
    }
    let st = d.flush(0);
    assert!(st.is_ok(), "flush: {st:?}");
}

fn newest_new_segments(stack: &VolumeStack) -> Vec<SegId> {
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let mut fulls = Vec::new();
    for info in CommitStore::list(&stack.store).expect("commits") {
        let bytes = CommitStore::get(&stack.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            fulls.push(f);
        }
    }
    fulls.sort_by_key(|f| f.common.commit_seq);
    fulls.pop().expect("a FULL").new_segments
}

fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !done() {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "timed out after {secs} s: {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_published(stack: &VolumeStack) {
    let tip = stack.engine.tip().0;
    wait_for("the cut is published", 60, || {
        stack.engine.async_status().authority_tip == Some(tip)
    });
}

fn world(tag: &str, seed: u64) -> W {
    let scratch = Scratch::new(tag);
    let bucket = TestBucket::new();
    // A short call span keeps the shared remote grace floor small.
    let host = bucket.host(HostId(0)).with_config(|c| {
        c.call_cap = Duration::from_secs(1);
        c.min_rate = 1 << 40;
    });
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let tv = VolumeBuilder::new(scratch.path().join("a"))
        .mode(CryptoMode::Integrity)
        .chunk_size(CS)
        .size_bytes(SIZE)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    let mut oracle = Oracle::new(SIZE, CS, seed);
    write_some(&stack, &mut oracle, 40);
    stack.engine.commit_now(true).expect("a cut before the add");
    let lease = host
        .lease_deps(
            "main",
            URL,
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    let req = AddRequest::new(
        AddConfig::new("main", URL, 1 << 20),
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add");
    close(stack).expect("the local detach");
    // The first tenure: new data, a FULL, published; a clean detach.
    let a = attach_tuned(&tv, &tv, &host, &clock, LeaseMode::Reclaim, |_| {});
    write_some(&a.stack, &mut oracle, 20);
    a.stack.engine.commit_now(true).expect("a cut");
    let seg = *newest_new_segments(&a.stack)
        .first()
        .expect("the FULL introduced a segment");
    wait_published(&a.stack);
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    W {
        _scratch: scratch,
        bucket,
        host,
        clock,
        tv,
        seg,
    }
}

impl W {
    fn voldir(&self) -> &std::path::Path {
        &self.tv.voldir
    }

    fn marker(&self) -> bool {
        self.voldir().join("state/gc/lost").exists()
    }

    fn key(&self, seg: SegId) -> String {
        self.be()
            .volume_key(&paths::segment(seg))
            .expect("key")
            .full()
            .to_owned()
    }

    fn be(&self) -> lunix_s3::Backend {
        self.host
            .open("main", URL, BackendKind::Data, Arc::clone(&self.clock))
            .expect("a client")
            .for_volume(&self.tv.uuid)
    }

    fn on_bucket(&self, seg: SegId) -> Option<usize> {
        let key = self.key(seg);
        self.bucket
            .image()
            .objects()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.len())
    }

    /// The segment's bytes on the bucket (before a DELETE).
    fn body(&self, seg: SegId) -> Vec<u8> {
        let key = self.key(seg);
        self.bucket
            .image()
            .objects()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_vec())
            .expect("the object is on the bucket")
    }

    /// A DELETE that lands: the object is gone.
    fn delete(&self, seg: SegId) {
        let be = self.be();
        let fence = lunix_iface::gc::DeleteFence {
            epoch: lunix_format::Epoch(0),
            valid_until: Duration::from_secs(1 << 40),
        };
        be.delete(&be.volume_key(&paths::segment(seg)).expect("key"), &fence)
            .expect("the DELETE");
        assert!(self.on_bucket(seg).is_none(), "the DELETE landed");
    }

    /// The list of an earlier life is unusable.
    fn lose_the_list(&self) {
        std::fs::write(self.voldir().join("state/gc/condemned"), b"not a list")
            .expect("damage the list");
    }

    /// The next tenure after a detach that did not release the lease.
    fn reclaim(&self) -> BackendAttached {
        attach_tuned(
            &self.tv,
            &self.tv,
            &self.host,
            &self.clock,
            LeaseMode::Reclaim,
            |r| r.gc.grace = Duration::from_secs(15),
        )
    }

    /// A tenure. `tune` changes the request after the short grace is set.
    fn tenure(&self, tune: impl FnOnce(&mut lunixd::stack::BackendAttach)) -> BackendAttached {
        attach_tuned(
            &self.tv,
            &self.tv,
            &self.host,
            &self.clock,
            LeaseMode::Normal,
            |r| {
                r.gc.grace = Duration::from_secs(15);
                tune(r);
            },
        )
    }

    /// Every local sealed segment is on the bucket at its local size.
    fn assert_bucket_holds_every_local_segment(&self, stack: &VolumeStack) {
        let local = SegmentStore::list_local(&stack.store).expect("local segments");
        assert!(!local.is_empty(), "there are local segments to check");
        for s in local {
            assert_eq!(
                self.on_bucket(s.seg),
                Some(usize::try_from(s.size_bytes).expect("size")),
                "{:?} is on the bucket at its local size",
                s.seg
            );
        }
    }
}

/// The collector's own repairs (entries rebuilt from the flags of a lost
/// list) are done: a detach before that is not durable either.
fn wait_no_repairs(a: &BackendAttached) {
    wait_for("no repair is pending", 180, || {
        backend_status(&a.stack)
            .expect("status")
            .remote_gc
            .repair
            .queued
            == 0
    });
}

fn list_lost(a: &BackendAttached) -> bool {
    backend_status(&a.stack)
        .expect("a backend volume")
        .remote_gc
        .list_lost
}

/// The compare, as the daemon's `gc --bucket-compare` asks it.
fn compare(a: &BackendAttached) -> Result<BucketCompare, lunixd::stack::ScanAsk> {
    let desk = Arc::clone(
        a.stack
            .remote
            .as_ref()
            .expect("a remote part")
            .shared()
            .compare_desk(),
    );
    desk.ask()
}

fn compare_ok(a: &BackendAttached) -> BucketCompare {
    wait_for("the remote half is adopted", 60, || {
        a.stack
            .remote
            .as_ref()
            .expect("a remote part")
            .shared()
            .half()
            .is_adopted()
    });
    compare(a).expect("the compare")
}

// ------------------------------------------------------------------- tests

/// An unusable list at an attach: the marker is there before the attach
/// returns, the evictor does not run, the status says so; the clearing pass
/// removes it (every local object is on the bucket) and a detach is then clean.
#[test]
fn invalid_list_marks_the_evictor_stays_out_until_it_clears() {
    let w = world("a2-invalid", 0xa2a);
    w.lose_the_list();
    let a = w.tenure(|_| {});
    assert!(
        w.marker(),
        "the marker stands the moment the attach returns"
    );
    let st = backend_status(&a.stack).expect("status");
    assert!(st.remote_gc.list_lost, "{:?}", st.remote_gc);
    assert_eq!(
        st.eviction,
        EvictionStatus::NoEvictorCondemnedList,
        "no evictor while the marker stands"
    );
    wait_for("the clearing pass removes the marker", 120, || !w.marker());
    wait_for("the status follows", 30, || !list_lost(&a));
    w.assert_bucket_holds_every_local_segment(&a.stack);
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    // The next tenure starts with a good list and no marker.
    let b = w.tenure(|_| {});
    assert!(!w.marker());
    assert_ne!(
        backend_status(&b.stack).expect("status").eviction,
        EvictionStatus::NoEvictorCondemnedList,
        "the evictor starts at the next attach, as documented"
    );
    let body = detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

/// The marker alone (the list decodes, or is absent) keeps the evictor out:
/// the list proves nothing about the DELETEs of an earlier life.
#[test]
fn a_marker_alone_keeps_the_evictor_out() {
    let w = world("a2-marker-only", 0xa34);
    std::fs::write(w.voldir().join("state/gc/lost"), b"").expect("the marker");
    let a = w.tenure(|r| r.half_hooks.disabled = true);
    assert_eq!(
        backend_status(&a.stack).expect("status").eviction,
        EvictionStatus::NoEvictorCondemnedList
    );
    assert!(w.marker(), "and it stands: no driver ran");
    let _ = detach_release(a);
}

/// Absent after a backend tenure is lost (M3); a fresh volume's absent list is
/// not.
#[test]
fn an_absent_list_after_a_tenure_marks_and_a_fresh_one_does_not() {
    let w = world("a2-absent", 0xa2b);
    // The first tenure admitted nothing, so it recorded no tenure: an absent
    // list is nothing.
    let _ = std::fs::remove_file(w.voldir().join("state/gc/condemned"));
    let a = w.tenure(|r| r.half_hooks.disabled = true);
    assert!(
        !w.marker(),
        "no tenure was recorded: an absent list is not lost"
    );
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    // The record, as the collector writes it before its first DELETE: an
    // empty file. With it the same absent list is lost.
    std::fs::write(w.voldir().join("state/gc/tenure"), b"").expect("the record");
    let _ = std::fs::remove_file(w.voldir().join("state/gc/condemned"));
    let a = w.tenure(|r| r.half_hooks.disabled = true);
    assert!(w.marker(), "absent after a backend tenure is lost");
    let _ = detach_release(a);
}

/// While the marker stands a graceful detach is not clean: `NotDurable` with
/// the marker stated, and the lease is not released. The marker survives the
/// detach and a clean one follows once the clearing pass ran.
#[test]
fn detach_with_the_marker_standing_is_not_durable() {
    let w = world("a2-detach", 0xa2c);
    w.lose_the_list();
    // No driver: the clearing pass never runs in this tenure.
    let a = w.tenure(|r| r.half_hooks.disabled = true);
    assert!(w.marker());
    assert!(list_lost(&a), "the status says so");
    match detach_release(a) {
        DetachBody::NotDurable {
            repairs_pending,
            list_lost,
        } => {
            assert_eq!(repairs_pending, 0);
            assert!(list_lost, "the answer names the marker");
        }
        other => panic!("a standing marker must not detach clean: {other:?}"),
    }
    assert!(w.marker(), "the marker survives the detach");
    // The next tenure (the lease was not released), with its driver, clears it.
    let b = w.reclaim();
    wait_for("the clearing pass removes the marker", 120, || !w.marker());
    let body = detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

/// A `--no-wait` detach checks nothing and exits 0, but with the marker
/// standing its answer still says to keep the local copy. Without the marker
/// the same detach does not say it. Mutation: drop the marker arm of the
/// detach answer.
#[test]
fn a_no_wait_detach_with_the_marker_standing_says_keep_the_local_copy() {
    let no_wait = |a: BackendAttached| {
        let shared = a.stack.remote.as_ref().expect("a remote half").shared();
        shared.set_mode(DetachMode::Detach {
            publish_bound: None,
            release: false,
        });
        RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&shared))
            .quiesce()
            .expect("the engine's quiesce");
        let body = shared.take_outcome().expect("the detach answered");
        drop(a);
        body
    };
    let w = world("a2e-nowait", 0xa2e);
    let clean = no_wait(w.tenure(|r| r.half_hooks.disabled = true));
    let DetachBody::LeftToExpire { reason, .. } = clean else {
        panic!("a --no-wait detach leaves the lease to expire: {clean:?}");
    };
    assert!(!reason.contains("keep the local copy"), "{reason}");
    w.lose_the_list();
    // The half is disabled: no clearing pass removes the marker meanwhile.
    let a = attach_tuned(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim, |r| {
        r.gc.grace = Duration::from_secs(15);
        r.half_hooks.disabled = true;
    });
    assert!(w.marker(), "the damaged list stands as a marker");
    let body = no_wait(a);
    let DetachBody::LeftToExpire { reason, .. } = body else {
        panic!("a --no-wait detach leaves the lease to expire: {body:?}");
    };
    assert!(reason.contains("keep the local copy"), "{reason}");
    assert!(reason.contains("--no-wait"), "{reason}");
}

/// The clearing pass puts back an object the bucket lacks when the local copy
/// is whole, and clears the marker once it is confirmed.
#[test]
fn the_clearing_pass_repairs_a_missing_object_with_a_local_copy_then_clears() {
    let w = world("a2-repair", 0xa2d);
    let local = {
        let a = w.tenure(|r| r.half_hooks.disabled = true);
        let n = SegmentStore::size(&a.stack.store, w.seg)
            .expect("size")
            .expect("local");
        let _ = detach_release(a);
        n
    };
    w.delete(w.seg);
    w.lose_the_list();
    let a = w.tenure(|_| {});
    assert!(w.marker());
    wait_for("the object is back on the bucket", 180, || {
        w.on_bucket(w.seg).is_some()
    });
    assert_eq!(
        w.on_bucket(w.seg),
        Some(usize::try_from(local).expect("size")),
        "at the local size"
    );
    // The collector owns an entry the lost list's flags made: its passes
    // unlist it once the publisher put it back, and only then does the
    // compare clear the marker (a quiet volume runs no pass of its own).
    wait_for("the marker is cleared", 180, || {
        a.stack.engine.run_pass(false).expect("a pass on request");
        !w.marker()
    });
    w.assert_bucket_holds_every_local_segment(&a.stack);
    wait_no_repairs(&a);
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

/// An out-of-band loss with no marker and no list entry: the on-demand compare
/// finds the object missing, writes the marker (S6), asks the publisher, and
/// when the local copy does not verify the object is `lost`: publication stops
/// loudly (`ReferencedObjectLost`), the marker stays, a detach is not clean.
#[test]
fn a_missing_object_without_a_usable_local_copy_halts_loudly() {
    let w = world("a2-lost", 0xa2e);
    w.delete(w.seg);
    // The local copy is cut short: the whole-file check fails.
    let path = w.voldir().join(paths::local::segment_sealed(w.seg));
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("the local copy");
    let len = f.metadata().expect("len").len();
    f.set_len(len - 1).expect("truncate");
    drop(f);
    let a = w.tenure(|_| {});
    assert!(!w.marker(), "nothing lost a list: no marker yet");
    let c = compare_ok(&a);
    assert!(
        c.marked && c.list_lost,
        "the compare writes the marker: {c:?}"
    );
    assert!(w.marker());
    let mut last = c;
    wait_for("the object is lost", 180, || {
        last = compare(&a).expect("compare");
        last.lost >= 1
    });
    assert!(!last.cleared && last.list_lost, "{last:?}");
    wait_for("publication stops", 60, || {
        backend_status(&a.stack)
            .expect("status")
            .publish
            .fatal
            .is_some()
    });
    let fatal = backend_status(&a.stack)
        .expect("status")
        .publish
        .fatal
        .expect("fatal");
    assert!(
        fatal.to_lowercase().contains("referenced"),
        "the halt names the cause: {fatal}"
    );
    assert!(w.marker(), "the marker stays");
    assert!(w.on_bucket(w.seg).is_none(), "nothing was put back");
    assert!(
        !matches!(detach_release(a), DetachBody::Released { .. }),
        "a lost object never detaches clean"
    );
}

/// Nothing is cleared before the not-before time: the first compare of a fresh
/// tenure says how long is left, the marker stands, and a later one clears.
#[test]
fn clearing_waits_for_the_not_before_time() {
    let w = world("a2-nb", 0xa2f);
    w.lose_the_list();
    let a = w.tenure(|_| {});
    let c = compare_ok(&a);
    assert!(c.complete, "{c:?}");
    assert!(
        c.not_before_ms.is_some() && !c.cleared && c.list_lost,
        "nothing clears before the not-before time: {c:?}"
    );
    assert!(w.marker());
    wait_for("it clears after the not-before time", 180, || !w.marker());
    let c = compare_ok(&a);
    assert!(c.not_before_ms.is_none() && !c.list_lost, "{c:?}");
    let _ = detach_release(a);
}

/// An incomplete LIST never clears: while every LIST of `segments/` fails the
/// marker stands; the same pass clears once the listing works.
#[test]
fn an_incomplete_list_never_clears() {
    let w = world("a2-list", 0xa30);
    w.lose_the_list();
    let a = w.tenure(|_| {});
    wait_for("the remote half is adopted", 60, || {
        a.stack
            .remote
            .as_ref()
            .expect("remote")
            .shared()
            .half()
            .is_adopted()
    });
    // From here on no listing works (the not-before time has not passed).
    w.host
        .store()
        .script(OpKind::List, "", Calls::Every, Fault::Status(503));
    // Well past the not-before time: the marker is there because the LIST
    // is not, and for no other reason.
    std::thread::sleep(Duration::from_secs(20));
    assert!(w.marker(), "an incomplete LIST does not clear");
    assert!(
        compare(&a).is_err(),
        "the compare itself fails: no partial answer"
    );
    w.host.store().clear();
    wait_for("the marker clears once the LIST works", 180, || !w.marker());
    let _ = detach_release(a);
}

/// A LIST absence is confirmed with a HEAD: a listing that lags (the object
/// was back before the LIST) does not make the object missing, and nothing is
/// put back for it.
#[test]
fn a_list_absence_is_confirmed_by_a_head() {
    let w = world("a2-head", 0xa31);
    let body = w.body(w.seg);
    w.delete(w.seg);
    // The object is back, but a listing as of one mutation ago lacks it.
    let be = w.be();
    let key = be.volume_key(&paths::segment(w.seg)).expect("key");
    be.put_plain(&key, body.into(), lunix_s3::Lane::Bulk)
        .expect("put it back");
    w.lose_the_list();
    w.host.store().script(
        OpKind::List,
        "segments/",
        Calls::Every,
        Fault::StaleList { ops: 1 },
    );
    let puts_before = w.host.store().calls(OpKind::Put, "segments/");
    let a = w.tenure(|_| {});
    wait_for("the marker clears", 180, || !w.marker());
    assert_eq!(
        w.host.store().calls(OpKind::Put, "segments/"),
        puts_before,
        "the HEAD found it: nothing was put back"
    );
    let c = compare_ok(&a);
    assert_eq!(
        (c.repairing, c.lost, c.on_bucket),
        (0, 0, c.local),
        "the HEAD accounted for it: nothing was asked of the publisher: {c:?}"
    );
    let _ = detach_release(a);
}

/// A kill before the marker is removed: the marker stands at the next attach,
/// which repeats the pass and clears it. A kill after it: clean.
#[test]
fn a_kill_at_the_clearing_points_repeats_or_finds_it_clean() {
    for (point, stands_after) in [
        ("gc.lost.before_clear", true),
        ("gc.lost.after_clear", false),
    ] {
        let w = world("a2-kill", 0xa32);
        w.lose_the_list();
        let hits: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::default();
        let seen = Arc::clone(&hits);
        let a = w.tenure(|r| {
            r.half_hooks.lost_stop = Some(Arc::new(move |name| {
                if name == point {
                    seen.lock().expect("hits").push(name);
                    return true;
                }
                false
            }));
        });
        // The driver stopped at the point, as a kill would.
        // The marker's state alone could be reached with the hook never
        // called (no pass ran): the recorded hit proves the driver reached
        // the point.
        wait_for("the driver reached the point", 180, || {
            !hits.lock().expect("hits").is_empty()
        });
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(w.marker(), stands_after, "{point}");
        assert_eq!(
            hits.lock().expect("hits").as_slice(),
            [point],
            "{point}: the driver stopped at the point, once"
        );
        // The volume is closed as after a kill (no clean detach is asked of it).
        let body = detach_release(a);
        if stands_after {
            assert!(
                matches!(
                    body,
                    DetachBody::NotDurable {
                        list_lost: true,
                        ..
                    }
                ),
                "{point}: {body:?}"
            );
        } else {
            assert!(
                matches!(body, DetachBody::Released { .. }),
                "{point}: {body:?}"
            );
        }
        // The next attach repeats (before) or finds nothing to do (after).
        let b = if stands_after {
            w.reclaim()
        } else {
            w.tenure(|_| {})
        };
        wait_for("the marker is gone", 180, || !w.marker());
        let body = detach_release(b);
        assert!(
            matches!(body, DetachBody::Released { .. }),
            "{point}: {body:?}"
        );
    }
}

/// The dedup stack test (R2): the only candidate for a rewritten chunk is a
/// pre-tenure segment whose DELETE landed. With the marker standing the chunk is
/// written again into a segment of this tenure and the FULL that names it is
/// published, so the tip never names a missing object. (No driver runs, so
/// nothing vouches for the old segment: the scope alone would refuse it too;
/// the floor itself is pinned by the engine and index tests.)
#[test]
fn a_lost_list_never_dedups_into_a_deleted_pre_tenure_segment() {
    let w = world("a2-dedup", 0xa33);
    w.delete(w.seg);
    w.lose_the_list();
    let a = w.tenure(|r| r.half_hooks.disabled = true);
    let before = SegmentStore::list_local(&a.stack.store)
        .expect("local segments")
        .len();
    // The same payloads again (the oracle replays its seed).
    let mut oracle = Oracle::new(SIZE, CS, 0xa33);
    write_some(&a.stack, &mut oracle, 60);
    a.stack.engine.commit_now(true).expect("a cut");
    let new = newest_new_segments(&a.stack);
    wait_published(&a.stack);
    let after = SegmentStore::list_local(&a.stack.store)
        .expect("local segments")
        .len();
    assert!(!new.is_empty(), "the chunks were written again");
    assert!(
        new.iter().all(|s| s.epoch() == a.lease_epoch),
        "into segments of this tenure: {new:?}"
    );
    for s in &new {
        assert!(w.on_bucket(*s).is_some(), "{s:?} is on the bucket");
    }
    assert!(after > before, "new local segments");
    assert!(w.on_bucket(w.seg).is_none(), "the deleted one stays gone");
    let _ = detach_release(a);
}

// -------------------------------------------------------------- A2c fixes

/// The condemned list names the segment (the collector adopted the flag).
fn list_names(a: &BackendAttached, seg: SegId) -> bool {
    use lunix_gc::{CondemnedList, ObjectRef};
    use lunix_iface::store::{CondemnedState, GcStateStore};
    match a.stack.store.condemned_state().expect("state") {
        CondemnedState::List(f) => CondemnedList::from_file(&f)
            .is_some_and(|l| l.entries.contains_key(&ObjectRef::Segment(seg))),
        _ => false,
    }
}

/// M1 (a), the quiet-volume scenario: a lost tenure with a complete index, a
/// segment whose DELETE landed in an earlier life, and one cut: the collector
/// adopts every flag as an entry and stores the list, so the segment is
/// listed. Then no further pass. Listed is a claim, not proof: after the
/// not-before time the compare finds the bucket lacking the segment, so the
/// marker stands, nothing is asked of the publisher (the collector owns it)
/// and the detach is `NotDurable`. The next tenure's passes repair it, the
/// compare clears the marker, and the detach is `Released`.
///
/// Mutation: count a listed object before the LIST/HEAD proof (the old
/// `else if listed.contains` order) and the marker clears with the object
/// missing.
#[test]
fn a_listed_object_the_bucket_lacks_keeps_the_marker_until_it_is_repaired() {
    let w = world("a2c-listed", 0xa2c1);
    w.delete(w.seg);
    w.lose_the_list();
    // A long remote grace floor F (N-fix): no pass of this test can land after
    // the not-before time and start a repair, whatever the load.
    let long = w.bucket.host(HostId(0)).with_config(|c| {
        c.call_cap = Duration::from_secs(6);
        c.min_rate = 1 << 40;
    });
    let a = attach_tuned(&w.tv, &w.tv, &long, &w.clock, LeaseMode::Normal, |r| {
        r.gc.grace = Duration::from_secs(30);
    });
    assert!(w.marker());
    wait_for("the remote half is adopted", 60, || {
        a.stack
            .remote
            .as_ref()
            .expect("a remote part")
            .shared()
            .half()
            .is_adopted()
    });
    // The one pass: it adopts the flags as entries and stores the list.
    let t0 = Instant::now();
    while !list_names(&a, w.seg) {
        assert!(
            t0.elapsed() < Duration::from_secs(120),
            "the list never named the segment"
        );
        a.stack.engine.run_pass(false).expect("a pass on request");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Past the not-before time, with no further pass.
    let t0 = Instant::now();
    let c = loop {
        let c = compare_ok(&a);
        if c.not_before_ms.is_none() {
            break c;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(180),
            "the not-before time never passed"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(c.complete, "{c:?}");
    assert!(c.listed >= 1, "the entry covers the missing segment: {c:?}");
    assert!(c.unaccounted >= 1, "and blocks the clear: {c:?}");
    assert_eq!((c.cleared, c.repairing, c.lost), (false, 0, 0), "{c:?}");
    assert!(
        w.marker(),
        "the marker stands: the object is not on the bucket"
    );
    assert!(
        w.on_bucket(w.seg).is_none(),
        "nothing was put back: the collector owns the entry"
    );
    match detach_release(a) {
        DetachBody::NotDurable {
            list_lost: true, ..
        } => {}
        other => panic!("the marker stands, so not clean: {other:?}"),
    }
    // The next tenure, with no pass on request (N2): the collector's own
    // passes (the entry is on its condemned list, so it has a reason to run)
    // head the entry, ask the publisher and unlist it; the clearing pass then
    // clears. Its pause starts over when a pass unlists an entry (A3), so this
    // takes seconds, not the doubled pause of minutes.
    let b = w.reclaim();
    let t0 = Instant::now();
    loop {
        // The marker first, then the bucket: a correct clear removes the
        // marker only once the object is on the bucket, so a marker read as
        // gone followed by a bucket read without the object is a premature
        // clear (A4). Reading the bucket first could not show that.
        let marker = w.marker();
        let on_bucket = w.on_bucket(w.seg);
        if !marker {
            assert!(
                on_bucket.is_some(),
                "the marker cleared while the segment is not on the bucket"
            );
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(REPAIR_LIMIT_SECS),
            "no repair: on bucket {on_bucket:?}, marker {marker}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    w.assert_bucket_holds_every_local_segment(&b.stack);
    wait_no_repairs(&b);
    let body = detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

/// Clears every flag and vouches every local segment, as a complete mark and
/// an un-condemn would leave it, then writes again the chunks of the first
/// tenure (the seed of `world(.., 0xa2c2)`) and cuts. The new segments and the
/// dedup hits the writes made.
fn rewrite_with_every_segment_vouched(w: &W, a: &BackendAttached) -> (Vec<SegId>, u64) {
    let all: Vec<SegId> = SegmentStore::list_local(&a.stack.store)
        .expect("local segments")
        .into_iter()
        .map(|s| s.seg)
        .collect();
    assert!(all.contains(&w.seg), "the first tenure's segment is local");
    a.stack
        .index
        .unmark_condemned_all(&all)
        .expect("the flags are cleared");
    a.stack
        .index
        .vouch_for_dedup(a.stack.index.dedup_scope(), &all);
    let mut oracle = Oracle::new(SIZE, CS, 0xa2c2);
    let hits_before = BlockEngine::stats(&*a.stack.engine).dedup_hits;
    write_some(&a.stack, &mut oracle, 60);
    a.stack.engine.commit_now(true).expect("a cut");
    let new = newest_new_segments(&a.stack);
    wait_published(&a.stack);
    let hits = BlockEngine::stats(&*a.stack.engine)
        .dedup_hits
        .saturating_sub(hits_before);
    (new, hits)
}

/// The positive control of the floor test: the same writes on a volume with
/// no marker (nothing deleted, nothing lost) DO dedup into the vouched
/// segments, so the zero of the marked run is the floor's doing and not an
/// artifact of the writes. Mutation: none (it proves the other test is not
/// vacuous): without the marker the floor must not refuse.
#[test]
fn without_the_marker_the_same_rewrite_dedups() {
    let w = world("a2e-floor-control", 0xa2c2);
    let a = w.tenure(|r| r.half_hooks.disabled = true);
    assert!(!w.marker(), "no marker stands");
    let (new, hits) = rewrite_with_every_segment_vouched(&w, &a);
    assert!(
        hits >= 1,
        "the rewritten chunks dedup: {hits} hits, new {new:?}"
    );
    let _ = detach_release(a);
}
/// M2: the daemon's real index gets the floor at the open of a lost-list
/// tenure (`dedup_floor_epoch == lease_epoch`), and the floor refuses what no
/// flag does: a vouched hit in a pre-tenure segment whose DELETE landed, after
/// the flags are cleared (an un-condemn within the tenure clears one).
/// Mutation: the engine does not set the floor (the chunks dedup into the
/// deleted segment and no new segment is written).
#[test]
fn the_real_index_gets_the_floor_and_refuses_a_vouched_pre_tenure_hit() {
    let w = world("a2c-floor", 0xa2c2);
    w.delete(w.seg);
    w.lose_the_list();
    let a = w.tenure(|r| r.half_hooks.disabled = true);
    assert_eq!(
        a.stack.index.dedup_floor_epoch(),
        a.lease_epoch,
        "the daemon's own index has the floor"
    );
    let (new, hits) = rewrite_with_every_segment_vouched(&w, &a);
    assert!(!new.is_empty(), "the chunks were written again");
    // No rewritten chunk was adopted by dedup (so none resolves to the old
    // segment or to any other of an earlier epoch): every one was written.
    assert_eq!(
        hits, 0,
        "a rewritten chunk was adopted from a segment of an earlier epoch"
    );
    assert!(
        new.iter().all(|s| s.epoch() == a.lease_epoch),
        "into segments of this tenure: {new:?}"
    );
    for s in &new {
        assert!(w.on_bucket(*s).is_some(), "{s:?} is on the bucket");
    }
    assert!(w.on_bucket(w.seg).is_none(), "the deleted one stays gone");
    let _ = detach_release(a);
}
