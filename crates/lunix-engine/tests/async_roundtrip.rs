//! Plan 02 M8, the end-to-end tests on the real stack: the engine, a real
//! lease and a real `Publisher` on the fault store (`async_common::stack`).
//!
//! * `async_roundtrip`: 3 crypto modes x 2 chunk sizes. Writes, flushes and
//!   cuts are published, a detach publishes the final FULL and then releases
//!   the lease, and the volume is reopened from the bucket chain alone (the
//!   chain verified through M5's `verify`, every object downloaded) with the
//!   device equal to the oracle.
//! * the RPO test of the gate: every write is in a FULL published within
//!   `T` + 3 PUT round trips (virtual time), the cut made by the `T` timer.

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
use lunix_iface::block::IoOp;
use lunix_iface::clock::Clock;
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

/// The plan's RPO rule: `T` = 5 s, and with the bucket reachable the published
/// `cut_seq` after `T` plus three PUT round trips covers every write before it.
const T: Duration = Duration::from_secs(5);
/// One PUT round trip of the model, in virtual time. The fault store's own
/// latency runs on its paused tokio clock and costs the engine's clock
/// nothing, so the bound allows each of the three PUTs of a publication (the
/// objects, the commit, the lease) this much.
const PUT_RTT: Duration = Duration::from_millis(250);
/// The virtual step of the driver; well inside `3 x PUT_RTT`.
const STEP: Duration = Duration::from_millis(50);

/// `rounds` writes, each followed by virtual time until a FULL published on
/// the bucket covers the write's own `write_seq`. The cut is made by the `T`
/// timer of the background coordinator (`commit_interval`), never by the
/// test. Each write's delay (virtual) must stay within `T + 3 x PUT_RTT`;
/// the answer is the first violation.
fn rpo_run(timer: bool, rounds: u64) -> std::result::Result<Duration, String> {
    let mut st = Stack::new(
        lunix_format::CryptoMode::Integrity,
        16 << 10,
        CHUNKS,
        2,
        JournalMode::Mixed(3),
    );
    st.tweak = Some(std::sync::Arc::new(move |c| {
        c.background = true;
        c.background_period = Duration::from_millis(1);
        // The mutation of the negative control: no timer.
        c.commit_interval = if timer {
            T
        } else {
            Duration::from_secs(1 << 30)
        };
    }));
    let mut live = st.attach();
    let clock = st.v.clock.clone();
    let hooks = st.v.hooks.clone();
    let mut oracle = vec![0u8; (CHUNKS * 16384) as usize];
    let bound = T + 3 * PUT_RTT;
    let mut worst = Duration::ZERO;
    hooks.take_seqs();
    for round in 0..rounds {
        write(
            &mut live,
            &mut oracle,
            16 << 10,
            round % CHUNKS,
            round,
            false,
        );
        let write_seq = hooks
            .take_seqs()
            .iter()
            .map(|(_, _, s)| s.0)
            .max()
            .ok_or("the write was never sequenced")?;
        let t0 = clock.monotonic();
        loop {
            let covered = live
                .engine()
                .async_status()
                .published_cut_seq
                .is_some_and(|c| c.0 >= write_seq);
            if covered {
                break;
            }
            let waited = clock.monotonic() - t0;
            if waited > bound {
                return Err(format!(
                    "round {round}: write_seq {write_seq} is not in a published FULL after {waited:?} (bound {bound:?})"
                ));
            }
            clock.advance(STEP);
            // Let the background coordinator and the publisher act on the
            // new time: a bounded settle, in which only the clock above
            // decides what counts as late.
            let settle = std::time::Instant::now();
            while settle.elapsed() < Duration::from_millis(20) {
                std::thread::yield_now();
            }
        }
        let delay = clock.monotonic() - t0;
        worst = worst.max(delay);
        // Read back from the bucket: the published tip is a FULL whose cut
        // covers the write.
        let tip = live.published().ok_or("no authority tip")?;
        let bytes = st
            .rig
            .env
            .stored(tip.0)
            .ok_or("the tip is not on the bucket")?;
        match st.codec().open_commit(tip, &bytes) {
            Ok(Commit::Full(f)) if f.cut_seq.0 >= write_seq => {}
            other => return Err(format!("round {round}: the published tip is {other:?}")),
        }
    }
    Ok(worst)
}

/// With the `T` timer on, every write is in a published FULL within the plan's
/// bound.
#[test]
fn the_published_cut_covers_every_write_within_the_rpo_bound() {
    let worst = rpo_run(true, 12).unwrap_or_else(|e| panic!("{e}"));
    println!("worst write-to-published delay: {worst:?}");
}

/// The negative control: the same run with the timer off must fail, so the
/// check above can fail (review M2).
#[test]
fn the_rpo_check_fails_without_the_timer() {
    let err = rpo_run(false, 2).expect_err("with no timer nothing is cut in time");
    assert!(err.contains("is not in a published FULL"), "{err}");
}
