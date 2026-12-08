//! Plan 02 M8, the end-to-end tests on the real stack: the engine, a real
//! lease and a real `Publisher` on the fault store (`async_common::stack`).
//!
//! * `async_roundtrip`: 3 crypto modes x 2 chunk sizes. Writes, flushes and
//!   cuts are published, a detach publishes the final FULL and then releases
//!   the lease, and the volume is reopened from the bucket chain alone (the
//!   chain verified through M5's `verify`, every object downloaded) with the
//!   device equal to the oracle.
//! * the RPO test of the gate: with the bucket reachable the published cut
//!   covers every write made before it.

mod async_common;
#[path = "../../lunix-sync/tests/chain_common.rs"]
mod chain_common;
mod common;
#[path = "../../lunix-sync/tests/lease_common/mod.rs"]
mod lease_common;
#[path = "async_common/stack.rs"]
mod stack;

use std::time::Duration;

use common::*;
use lunix_engine::{DetachOptions, DetachOutcome};
use lunix_format::commit::Commit;
use lunix_format::CommitSeq;
use lunix_iface::block::IoOp;
use lunix_testkit::JournalMode;
use stack::*;

const CHUNKS: u64 = 16;

/// A write of `n` into chunk `c`, into the oracle too.
fn write(live: &mut Live, oracle: &mut [u8], cs: u32, c: u64, n: u64, fua: bool) {
    let d = pattern(n, cs as usize);
    let off = c * u64::from(cs);
    assert!(live.r.write((c % 2) as usize, off, &d, fua).is_ok());
    oracle[off as usize..off as usize + cs as usize].copy_from_slice(&d);
}

fn discard(live: &mut Live, oracle: &mut [u8], cs: u32, c: u64) {
    let off = c * u64::from(cs);
    assert!(live.r.hole(0, IoOp::Discard, off, cs).is_ok());
    oracle[off as usize..off as usize + cs as usize].fill(0);
}

fn roundtrip(mode: lunix_format::CryptoMode, cs: u32) {
    let tag = format!("{mode:?} chunk {cs}");
    let mut st = Stack::new(mode, cs, CHUNKS, 2, JournalMode::Mixed(5));
    let mut live = st.attach();
    let clock = st.v.clock.clone();
    let mut oracle = vec![0u8; (CHUNKS * u64::from(cs)) as usize];
    // Three cuts with writes, an overwrite and a discard between them, a
    // flush before each.
    let mut last = live.claimed_epoch;
    for round in 0..3u64 {
        for c in 0..4 {
            write(
                &mut live,
                &mut oracle,
                cs,
                c + round,
                10 * round + c,
                c == 0,
            );
        }
        if round == 1 {
            discard(&mut live, &mut oracle, cs, 1);
        }
        assert!(live.r.flush(1).is_ok(), "{tag}");
        last = live.cut();
        live.wait_published(&clock, last);
    }
    assert_eq!(live.published(), Some(last), "{tag}");
    // One more write, then a detach: the final FULL is published, then the
    // lease is released.
    write(&mut live, &mut oracle, cs, 9, 99, false);
    let out = live
        .r
        .engine
        .detach_async(
            &PubLink {
                publisher: &live.publisher,
                auth: &live.auth,
            },
            DetachOptions {
                publish_bound: Some(Duration::from_secs(600)),
            },
        )
        .expect("detach");
    let DetachOutcome::Released { final_seq } = out else {
        panic!("{tag}: not released: {out:?}");
    };
    assert!(final_seq > last, "{tag}: a final FULL after the last cut");
    assert_eq!(live.published(), Some(final_seq), "{tag}");
    assert!(
        st.rig.read_lease().expect("a lease object").0.released,
        "{tag}: the lease says released"
    );
    st.crash(live, 1);
    // The bucket chain alone: import it and open the engine on it.
    let imp = st.import();
    assert_eq!(imp.verified.tip.seq, final_seq, "{tag}");
    let mut r2 = imp.v.open().map_err(|e| e.0).expect("open the import");
    assert_eq!(r2.read_all(), oracle, "{tag}: the import is the oracle");
}

#[test]
fn async_roundtrip() {
    for mode in MODES {
        for cs in [16 << 10, 64 << 10] {
            roundtrip(mode, cs);
        }
    }
}

/// The gate's RPO test: with the bucket reachable, every write made before a
/// cut is in the published cut once the publisher has had its three PUT round
/// trips. 100 rounds on one attach; no clock sleeps, the publication is waited
/// for.
#[test]
fn the_published_cut_covers_every_write_before_it() {
    let mut st = Stack::new(
        lunix_format::CryptoMode::Integrity,
        16 << 10,
        CHUNKS,
        2,
        JournalMode::Mixed(3),
    );
    let mut live = st.attach();
    let clock = st.v.clock.clone();
    let mut oracle = vec![0u8; (CHUNKS * 16384) as usize];
    for round in 0..100u64 {
        write(
            &mut live,
            &mut oracle,
            16 << 10,
            round % CHUNKS,
            round,
            false,
        );
        let seq = live.cut();
        live.wait_published(&clock, seq);
        // What the authority holds is the cut: a FULL whose cut_seq covers the
        // write, read back from the bucket.
        let bytes = st.rig.env.stored(seq.0).expect("the FULL is on the bucket");
        let Commit::Full(f) = st.codec().open_commit(seq, &bytes).expect("opens") else {
            panic!("the published commit is not a FULL");
        };
        assert!(
            f.cut_seq.0 >= live.told.cuts_covering(seq),
            "round {round}: the published cut {} is below what the commit covered",
            f.cut_seq.0
        );
        assert_eq!(live.published(), Some(CommitSeq(seq.0)), "round {round}");
    }
    // Nothing is unsynced after the last cut, but for the over-report of the
    // publisher's accounting when it scanned a FULL before the observer was
    // told of it (at most the last cut's bytes).
    assert!(
        live.r.engine.async_status().unsynced_bytes <= 2 * (16384 + 4096),
        "unsynced {}",
        live.r.engine.async_status().unsynced_bytes
    );
}
