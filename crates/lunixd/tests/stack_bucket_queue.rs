//! M16 run K, `no_queue_thread_blocks_over_the_new_paths` (design section 9,
//! gate): a queue thread never calls the bucket and never waits for it.
//!
//! A volume imported on a second host (so every read is a remote one) runs
//! with the bucket held (`hold_all`: every request parks) through reads,
//! writes, status calls and a detach:
//!
//! * the thread that plays the queue (`lunix-q0`, the name the ublk layer
//!   gives its threads) hands two reads that need the bucket to the engine and
//!   goes on: every other request it makes completes within a bound, and the
//!   two reads are still pending until the bucket is released (the control:
//!   the reads really are held), then complete with the right bytes;
//! * every bucket call of the host carries a thread-kind probe
//!   ([`ThreadProbe`]): none was made on a queue thread, and the probe saw
//!   calls (it is armed);
//! * `status` answers within a bound while the queue works and during the
//!   detach, which ends within its publish bound with the lease left to
//!   expire.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_bucket_queue
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::block::IoOp;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_iface::store::SegmentStore;
use lunixd::stack::{backend_status, LeaseMode, RemoteEngine, VolumeStack};
use lunixd::testsupport::{
    close, payload, BackendOpts, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
};
use wire_k::{attach, detach_ref, detach_release, import, wait_index_complete};

const CS: u32 = 16 << 10;
const CS64: u64 = CS as u64;
const SIZE: u64 = 4 << 20;
/// What a request of the queue may take while the bucket is held (a request
/// that needs no bucket takes milliseconds).
const QUEUE_BOUND: Duration = Duration::from_secs(2);
/// How long the queue thread may take for its whole run with the bucket held.
const QUEUE_DEADLINE: Duration = Duration::from_secs(60);
/// What `status` may take.
const STATUS_BOUND: Duration = Duration::from_millis(500);

/// The first chunks of the origin: chunk `c` holds `payload(500 + c)`.
fn prefill(stack: &VolumeStack) {
    let mut d = Driver::new(stack).expect("driver");
    for c in 0..32u64 {
        let st = d.write(0, c * CS64, &payload(500 + c, CS as usize), true);
        assert!(st.is_ok(), "prefill {c}: {st:?}");
    }
}

/// The 4 KiB the queue writes inside chunk 7: a pattern that is neither zero
/// (a discard's bytes) nor the chunk's own payload.
fn write_pattern() -> Vec<u8> {
    (0..4096u32)
        .map(|i| u8::try_from(i % 251).expect("below 251") | 1)
        .collect()
}

/// `status` calls on this thread until `stop` says so; the slowest answer.
fn watch_status(stack: &VolumeStack, stop: &dyn Fn() -> bool) -> (Duration, u32) {
    let (mut worst, mut n) = (Duration::ZERO, 0);
    while !stop() {
        let t0 = Instant::now();
        let st = backend_status(stack).expect("a backend volume");
        worst = worst.max(t0.elapsed());
        n += 1;
        assert!(!st.lease.state.is_empty(), "{st:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    (worst, n)
}

#[test]
fn no_queue_thread_blocks_over_the_new_paths() {
    let scratch = Scratch::new("k-queue");
    let bucket = TestBucket::new();
    let capped = |h: HostId| {
        bucket
            .host(h)
            .with_config(|c| c.call_cap = Duration::from_secs(1))
    };
    let host_a = capped(HostId(0));
    let (host_b, probe) = capped(HostId(1)).with_thread_probe();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    // The origin: a volume with a backend and data, released.
    let origin = VolumeBuilder::new(scratch.path().join("a"))
        .mode(CryptoMode::Integrity)
        .chunk_size(CS)
        .size_bytes(SIZE)
        .queues(2)
        .small_journal(4)
        .with_backend(
            &bucket,
            HostId(0),
            BackendOpts {
                prefill: Some(Arc::new(prefill)),
                ..BackendOpts::default()
            },
        )
        .expect("the volume with its backend");
    let tv = origin.tv;
    close(origin.stack).expect("the local detach");
    let a = attach(&tv, &tv, &host_a, &clock, LeaseMode::Reclaim);
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");

    // The second host: its reads are the bucket's.
    let imported = import(&tv, &host_b, &scratch.path().join("b"));
    let b = attach(&tv, &imported, &host_b, &clock, LeaseMode::Normal);
    wait_index_complete(&b);
    let shared = b.stack.remote.as_ref().expect("a remote half").shared();
    let engine = RemoteEngine::new(Arc::clone(&b.stack.engine), Arc::clone(&shared));
    let max_io = b.stack.json.max_io_buf_bytes;

    // Phase 1: reads, writes and status with the bucket held.
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (held_tx, held_rx) = mpsc::channel::<Duration>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (worst_status, status_calls) = std::thread::scope(|sc| {
        let stack = &b.stack;
        let engine = &engine;
        let queue = std::thread::Builder::new()
            .name("lunix-q0".into())
            .spawn_scoped(sc, move || {
                // The queue's handlers are built on the queue thread.
                let mut d = Driver::through(stack, engine, max_io).expect("driver");
                ready_tx.send(()).expect("main listens");
                go_rx.recv().expect("main answers");
                let mut worst = Duration::ZERO;
                let mut timed = |what: &str, f: &mut dyn FnMut()| {
                    let t0 = Instant::now();
                    f();
                    let took = t0.elapsed();
                    assert!(
                        took < QUEUE_BOUND,
                        "{what} took {took:?} with the bucket held"
                    );
                    worst = worst.max(took);
                };
                // Two reads of chunks the volume holds only in the bucket.
                let mut reads = Vec::new();
                for c in [5u64, 6] {
                    timed("handing over a remote read", &mut || {
                        reads.push((c, d.submit(0, IoOp::Read, c * CS64, CS)));
                    });
                }
                // A 4 KiB write and a discard inside a chunk the volume holds
                // only in the bucket (Fable kfix SHOULD 5): the journal takes
                // them and they are acknowledged at once; the read of the
                // chunk the destage needs is the coordinator's, never this
                // thread's.
                // The state the write meets: the imported volume holds no
                // segment of its own, so chunk 7 (and every prefilled chunk)
                // is in the bucket only.
                let local = stack.store.list_local().expect("the local segments");
                assert!(local.is_empty(), "state exists: local segments {local:?}");
                // No local segment is not yet "not in the cache": nothing was
                // served from the local store or the slab either.
                let served = stack
                    .remote
                    .as_ref()
                    .expect("a remote half")
                    .shared()
                    .tier()
                    .expect("the tier")
                    .stats();
                assert_eq!(
                    (served.local_hits, served.slab_hits),
                    (0, 0),
                    "state exists: the cache served nothing yet"
                );
                timed("a 4 KiB write inside a remote chunk", &mut || {
                    let st = d.write(0, 7 * CS64, &write_pattern(), false);
                    assert!(st.is_ok(), "write inside chunk 7: {st:?}");
                });
                timed("a discard inside a remote chunk", &mut || {
                    let st = d.discard(0, 7 * CS64 + 8192, 4096);
                    assert!(st.is_ok(), "discard inside chunk 7: {st:?}");
                });
                // The queue goes on: writes, reads of what it wrote, a flush.
                for i in 0..12u64 {
                    let c = 40 + i;
                    timed("a write", &mut || {
                        let st = d.write(0, c * CS64, &payload(900 + i, CS as usize), true);
                        assert!(st.is_ok(), "write {c}: {st:?}");
                    });
                    timed("a read of a written chunk", &mut || {
                        let got = d.read(0, c * CS64, CS).expect("read back");
                        assert_eq!(got, payload(900 + i, CS as usize), "chunk {c}");
                    });
                }
                timed("a flush", &mut || {
                    let st = d.flush(0);
                    assert!(st.is_ok(), "flush: {st:?}");
                });
                // The control: the remote reads are held, not answered.
                std::thread::sleep(Duration::from_millis(300));
                for (c, p) in &mut reads {
                    assert!(
                        d.finish(p).is_none(),
                        "the read of chunk {c} completed with the bucket held"
                    );
                }
                held_tx.send(worst).expect("main listens");
                release_rx.recv().expect("main releases");
                // The bucket is back: the reads complete with the right bytes.
                let t0 = Instant::now();
                for (c, p) in &mut reads {
                    let (status, data) = loop {
                        if let Some(done) = d.finish(p) {
                            break done;
                        }
                        assert!(
                            t0.elapsed() < Duration::from_secs(30),
                            "the read of chunk {c} did not complete after the release"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    };
                    assert!(status.is_ok(), "read of chunk {c}: {status:?}");
                    assert_eq!(data, payload(500 + *c, CS as usize), "chunk {c}");
                }
                // The write and the discard zeroed their blocks of chunk 7
                // and left the rest of the remote chunk alone.
                let mut want = payload(500 + 7, CS as usize);
                want[..4096].copy_from_slice(&write_pattern());
                want[8192..12288].fill(0);
                let got = d.read(0, 7 * CS64, CS).expect("read chunk 7");
                assert_eq!(got, want, "chunk 7 after the write and the discard");
            })
            .expect("the queue thread");
        ready_rx.recv().expect("the queue is up");
        host_b.hold_all(true);
        go_tx.send(()).expect("the queue listens");
        // Status while the queue works.
        // The watch ends when the queue reports, when it is gone (a panic in
        // its asserts drops the sender: the join below then shows it), or at
        // the deadline (a queue call that never returns).
        let done = std::cell::Cell::new(false);
        let began = Instant::now();
        let (worst_status, calls) = watch_status(stack, &|| {
            match held_rx.try_recv() {
                Ok(w) => {
                    eprintln!("worst queue request with the bucket held: {w:?}");
                    done.set(true);
                }
                Err(mpsc::TryRecvError::Disconnected) => done.set(true),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            done.get() || began.elapsed() > QUEUE_DEADLINE
        });
        host_b.hold_all(false);
        host_b.store().release_all();
        // A queue that died does not listen: its panic is the report.
        let listening = release_tx.send(()).is_ok();
        // Inside the scope a queue that never ends cannot be abandoned: the
        // scope's join waits for it after this assert fires, so the assert
        // only names the cause and the test job's own timeout ends the run.
        let t0 = Instant::now();
        while !queue.is_finished() {
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "the queue thread did not end (still listening: {listening})"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        queue.join().expect("the queue thread ended");
        (worst_status, calls)
    });
    assert!(status_calls >= 3, "status was asked {status_calls} times");
    assert!(
        worst_status < STATUS_BOUND,
        "status took {worst_status:?} while the queue worked with the bucket held"
    );

    // Phase 2: the detach with the bucket held ends within its bound with the
    // lease left to expire, and status answers meanwhile.
    drop(engine);
    drop(shared);
    host_b.hold_all(true);
    let bound = Duration::from_secs(2);
    let t0 = Instant::now();
    let ended = std::sync::atomic::AtomicBool::new(false);
    let (worst, calls, body) = std::thread::scope(|sc| {
        let (b, ended) = (&b, &ended);
        let detaching = sc.spawn(move || {
            let body = detach_ref(b, bound, true);
            ended.store(true, std::sync::atomic::Ordering::SeqCst);
            body
        });
        let (worst, calls) = watch_status(&b.stack, &|| {
            ended.load(std::sync::atomic::Ordering::SeqCst)
        });
        (worst, calls, detaching.join().expect("the detach thread"))
    });
    host_b.hold_all(false);
    host_b.store().release_all();
    let took = t0.elapsed();
    assert!(
        matches!(body, DetachBody::LeftToExpire { .. }),
        "a detach that cannot publish leaves the lease to expire: {body:?}"
    );
    assert!(
        took < bound + Duration::from_secs(10),
        "the detach took {took:?}"
    );
    assert!(
        calls >= 3,
        "status was asked {calls} times during the detach"
    );
    assert!(
        worst < STATUS_BOUND,
        "status took {worst:?} during the detach with the bucket held"
    );
    drop(b);

    // The probe: armed, and no call on a queue thread.
    assert!(
        probe.calls() > 0,
        "the probe saw no bucket call: it proves nothing"
    );
    assert_eq!(
        probe.on_queue_threads(),
        Vec::<String>::new(),
        "bucket calls were made on a queue thread"
    );
}
