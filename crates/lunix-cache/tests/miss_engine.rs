//! The real engine over the miss tier: reads and partial writes of evicted
//! data, the queue-thread rule, and what a hung or refusing bucket does to the
//! cut of a cold read-modify-write.

#[path = "miss_common/engine.rs"]
mod bench;
mod miss_common;

use std::time::Duration;

use bench::*;
use lunix_iface::block::BlockEngine;
use lunix_iface::space::SpaceEvents;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use miss_common::real::{cells, Fixture};
use miss_common::tier::Opts;

fn cs(f: &Fixture) -> usize {
    usize::try_from(f.chunk_size).expect("chunk size")
}

/// Eight chunks written and committed, every segment and pack in the bucket.
fn evicted(f: &Fixture, opts: Opts) -> (Bench, Running) {
    let b = Bench::new(f, 16, 3, opts);
    let mut r = b.open();
    for c in 0..8u64 {
        assert!(r
            .write(
                0,
                c * u64::from(f.chunk_size),
                &pattern(100 + c, cs(f)),
                false
            )
            .is_ok());
    }
    r.engine.commit_now(false).expect("commit");
    b.evict(&r, Evict::Segments);
    (b, r)
}

fn patch(f: &Fixture, ci: u64) -> Vec<u8> {
    let mut want = pattern(100 + ci, cs(f));
    want[4096..8192].copy_from_slice(&pattern(7, 4096));
    want
}

fn opts_with_timeout() -> Opts {
    Opts {
        read_timeout: Duration::from_millis(300),
        ..Opts::default()
    }
}

#[test]
fn queue_thread_never_blocks() {
    for f in cells() {
        let (b, mut r) = evicted(&f, Opts::default());
        // A slow bucket: every GET takes 30 ms, so a queue thread that went
        // into the tier would stall (and the bench's check would panic).
        b.parts.fault.script(
            Select::Kind(OpKind::GetRange),
            "",
            Calls::Every,
            Fault::Latency(lunix_s3fault::Latency::Fixed(Duration::from_millis(30))),
        );
        let tags: Vec<_> = (0..6u64)
            .map(|c| {
                r.submit(
                    0,
                    lunix_iface::block::IoOp::Read,
                    false,
                    c * u64::from(f.chunk_size),
                    f.chunk_size,
                    &[],
                )
            })
            .collect();
        let done = r.wait(&tags);
        for (c, (st, data)) in done.iter().enumerate() {
            assert!(st.is_ok(), "chunk {c} ({f:?})");
            assert_eq!(data, &pattern(100 + c as u64, cs(&f)), "chunk {c} ({f:?})");
        }
        assert!(b.parts.count(OpKind::GetRange) >= 6, "{f:?}");
    }
}

#[test]
fn cold_rmw_counted() {
    for f in cells() {
        let (b, mut r) = evicted(&f, Opts::default());
        assert_eq!(r.engine.stats().cold_rmw, 0);
        assert!(r.write(0, 4096, &pattern(7, 4096), false).is_ok());
        r.engine
            .commit_now(false)
            .expect("the cut reads its base remotely");
        // The engine's counter also counts local base reads (N2); here the
        // base was in the bucket only.
        assert_eq!(r.engine.stats().cold_rmw, 1, "{f:?}");
        assert!(
            b.parts.count(OpKind::GetRange) >= 1,
            "{f:?}: the base was fetched"
        );
        let (st, data) = r.read(0, 0, f.chunk_size);
        assert!(st.is_ok());
        assert_eq!(data, patch(&f, 0), "{f:?}");
    }
}

#[test]
fn cold_rmw_bucket_timeout_is_retry_later() {
    for f in cells() {
        let (b, mut r) = evicted(&f, opts_with_timeout());
        b.parts
            .fault
            .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
        assert!(r.write(0, 4096, &pattern(7, 4096), false).is_ok());
        let e = r
            .engine
            .commit_now(false)
            .expect_err("the base never arrives");
        assert!(
            !r.space.is_read_only(),
            "a timeout is not a host EIO: {e} ({f:?})"
        );
        // Nothing was lost: once the bucket answers the same cut goes through.
        b.parts.fault.clear();
        b.parts.fault.release_all();
        r.engine
            .commit_now(false)
            .expect("the cut succeeds after the release");
        let (st, data) = r.read(0, 0, f.chunk_size);
        assert!(st.is_ok());
        assert_eq!(data, patch(&f, 0), "{f:?}");
    }
}

#[test]
fn cold_rmw_remote_auth_stops_commits() {
    // The bucket refuses the request, and the bucket serves a base that does
    // not authenticate: neither is a transient failure (S12).
    let faults = [
        Fault::Status(403),
        Fault::Corrupt {
            offset: 40,
            mask: 0x04,
        },
    ];
    for f in cells() {
        for fault in faults {
            let (b, mut r) = evicted(&f, Opts::default());
            b.parts
                .fault
                .script(Select::AnyGet, "", Calls::Every, fault);
            assert!(r.write(0, 4096, &pattern(7, 4096), false).is_ok());
            r.engine
                .commit_now(false)
                .expect_err("the base read fails for good");
            // The engine stops committing, even once the bucket would answer.
            b.parts.fault.clear();
            let again = r.engine.commit_now(false);
            assert!(
                again.is_err(),
                "no more commits in this process after {fault:?} ({f:?})"
            );
            // Reads of what is in the bucket still work.
            let (st, data) = r.read(0, u64::from(f.chunk_size), f.chunk_size);
            assert!(st.is_ok(), "{f:?}");
            assert_eq!(data, pattern(101, cs(&f)), "{f:?}");
        }
    }
}
