//! Compaction from sources that are only in the bucket (M14 run D1, design
//! 10, O14): ranged GETs of the live extents through the `SourceReads` port,
//! `verify_id` on what comes back, a byte rate on the GETs, and a crash right
//! after the bytes arrived leaves nothing.

mod remote_common;

use std::sync::Arc;
use std::time::Duration;

use lunix_format::{CryptoMode, SegId};
use lunix_gc::config::{GcHooks, NoHooks};
use lunix_gc::remote::config::RemoteGetRate;
use lunix_gc::Gc;
use lunix_iface::clock::Clock;
use remote_common::compact::{aged_source, pass_over, step_over, swap_content, Evicting};
use remote_common::{config_with_rate, half_over, remote_vol, remote_vol_sized, Fake, Vol};

const SMALL: Duration = Duration::from_millis(100);

/// What the moves of the volume took out of `seg`.
fn moved_from(v: &Vol, seg: SegId) -> usize {
    v.moved.iter().filter(|m| m.old.seg == seg).count()
}

/// The stored length of one extent in the volume's mode.
fn ovh() -> u64 {
    u64::from(CryptoMode::Integrity.extent_ovh())
}

/// A source of 200 extents of which five are live: chunks 0, 10, 20 (close
/// together), 150 and 151 (3 MiB further on). The FULLs that held the rest
/// have aged out. Returns the source.
fn wide_source(v: &mut Vol, live: &[u64]) -> SegId {
    for ci in 0..200 {
        v.write(ci, 1_000 + ci);
    }
    v.commit().expect("commit");
    let s = v.hint(0).seg;
    for ci in (0..200).filter(|ci| !live.contains(ci)) {
        v.write(ci, 5_000 + ci);
    }
    v.commit().expect("commit");
    for k in 0..3 {
        v.write(255, 9_000 + k);
        v.commit().expect("commit");
    }
    s
}

/// Design 10: a source that is not on this disk is read by merged ranges
/// through the port, never extent by extent through `read_extent`; each group
/// fetches at most its live bytes plus 1 MiB; the live extents are moved.
#[test]
fn compaction_from_evicted_source_ranged_get() {
    let (mut v, fake) = remote_vol_sized(200, 256, config_with_rate(RemoteGetRate::SameAsGc));
    let live = [0u64, 10, 20, 150, 151];
    let s = wide_source(&mut v, &live);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("a pass");

    let reqs = fake.source_requests();
    assert_eq!(reqs.len(), 1, "one request for the one source: {reqs:?}");
    let (seg, groups) = &reqs[0];
    assert_eq!(*seg, s.raw());
    assert!(
        groups.len() >= 2,
        "the far extents are a group of their own: {groups:?}"
    );
    let size = lunix_iface::store::SegmentStore::size(&v.store, s)
        .expect("size")
        .expect("the source exists");
    let mut fetched = 0u64;
    for g in groups {
        let first = g.first().expect("a group has extents");
        let last = g.last().expect("a group has extents");
        let span = u64::from(last.off) + ovh() + u64::from(last.clen) - u64::from(first.off);
        let live_bytes: u64 = g.iter().map(|h| ovh() + u64::from(h.clen)).sum();
        assert!(
            span <= live_bytes + (1 << 20),
            "a group fetches at most its live bytes plus 1 MiB: span {span}, live {live_bytes}"
        );
        fetched += span;
    }
    assert!(
        fetched * 4 < size,
        "a ranged read, not the object: fetched {fetched} of {size}"
    );
    let asked: usize = groups.iter().map(Vec::len).sum();
    assert_eq!(asked, live.len(), "exactly the live extents were asked for");
    assert_eq!(
        moved_from(&v, s),
        live.len(),
        "every live extent of the source was moved"
    );
    assert_eq!(ev.slow_reads(), 0, "no extent was read one by one");
    let st = v.gc.remote_stats().expect("stats");
    assert_eq!(st.source_bytes_fetched, fetched, "the counter says it");
}

/// Three sources of 40 extents with two live chunks each; the FULLs that held
/// the others have aged out.
fn three_sources(v: &mut Vol) -> Vec<SegId> {
    for ci in 0..117 {
        v.write(ci, 1_000 + ci);
    }
    v.commit().expect("commit");
    let live = [1u64, 20, 45, 60, 85, 100];
    let sources: Vec<SegId> = [1u64, 45, 85].iter().map(|ci| v.hint(*ci).seg).collect();
    for ci in (0..117).filter(|ci| !live.contains(ci)) {
        v.write(ci, 5_000 + ci);
    }
    v.commit().expect("commit");
    for k in 0..3 {
        v.write(255, 9_000 + k);
        v.commit().expect("commit");
    }
    sources
}

/// R1, design 10: an extent that comes back from the bucket is opened with
/// `verify_id`, as a scan opens it. One whose bytes do not hash to its id
/// (sealed under the right id, valid checksum) skips its source and reports
/// it, and is not moved. (The mutation gate `SourceVerifyId` switches
/// the check off: `tests/remote_mutate.rs`.)
#[test]
fn remote_source_extent_verified_as_scan() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    swap_content(&v, &fake);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("a pass");
    assert!(
        !fake.source_requests().is_empty(),
        "state exists: it was read"
    );
    assert_eq!(
        v.gc.skipped_sources(),
        vec![s],
        "the source whose extent does not verify is reported"
    );
    let swapped = v.id_of(200);
    assert!(
        v.moved.iter().all(|m| m.id != swapped),
        "the extent that does not verify was not moved"
    );
    assert!(v.segments().contains(&s), "and the source is still there");
}

/// A source the bucket does not have, or whose read fails, is skipped for the
/// pass and counted: never read as "nothing to move", never reported as bad.
#[test]
fn a_remote_source_that_does_not_read_is_skipped_and_counted() {
    for kind in [lunix_iface::ErrorKind::NotFound, lunix_iface::ErrorKind::Io] {
        let (mut v, fake) = remote_vol(8);
        let s = aged_source(&mut v);
        fake.fail_source(s, Some(kind));
        let ev = Evicting::new(v.store.clone());
        ev.evict(s);
        v.clock.advance(Duration::from_secs(300));
        pass_over(&mut v, &ev, SMALL).expect("a pass");
        assert_eq!(fake.source_requests().len(), 1, "{kind:?}: state exists");
        assert_eq!(moved_from(&v, s), 0, "{kind:?}");
        // S3: a skipped source is not recorded as compacted.
        assert_eq!(
            lunix_iface::gc::Collector::stats(&v.gc).segments_compacted,
            0,
            "{kind:?}: nothing was compacted"
        );
        assert!(v.gc.last_compacted().is_empty(), "{kind:?}");
        assert!(v.gc.skipped_sources().is_empty(), "{kind:?}: not bad");
        assert_eq!(v.gc.remote_stats().expect("stats").sources_skipped, 1);
        // The next pass tries again, and now it reads.
        fake.fail_source(s, None);
        v.write(255, 9_100);
        v.commit().expect("a new tip makes a pass due");
        v.clock.advance(Duration::from_secs(300));
        pass_over(&mut v, &ev, SMALL).expect("the next pass");
        assert!(moved_from(&v, s) > 0, "{kind:?}: compacted once it reads");
    }
}

/// A dead read thread skips the source and moves nothing; the pass still ends.
#[test]
fn a_dead_source_thread_skips_the_source() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    fake.close_source(true);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("a pass");
    assert_eq!(moved_from(&v, s), 0);
    assert_eq!(v.gc.remote_stats().expect("stats").sources_skipped, 1);
}

/// Design 10: `gc_remote_get_rate` is a byte rate on the GETs. Three sources
/// at 100 000 B/s: over any time `t` since the compaction began at most
/// `rate x t`, one second of burst and the one request in flight are fetched,
/// and the pass takes the time that implies.
#[test]
fn remote_compaction_rate_cap() {
    const RATE: u64 = 100_000;
    let rate = RemoteGetRate::BytesPerSecond(std::num::NonZeroU64::new(RATE).expect("nonzero"));
    let (mut v, fake) = remote_vol_sized(40, 256, config_with_rate(rate));
    let sources = three_sources(&mut v);
    let ev = Evicting::new(v.store.clone());
    for s in &sources {
        ev.evict(*s);
    }
    v.clock.advance(Duration::from_secs(300));
    let mut began: Option<Duration> = None;
    let mut elapsed_ms = 0u128;
    for _ in 0..100_000 {
        let p = step_over(&mut v, &ev).expect("step");
        let now = v.clock.monotonic();
        if p.state == lunix_iface::gc::GcState::Compacting {
            began.get_or_insert(now);
        }
        if let Some(b) = began {
            elapsed_ms = now.saturating_sub(b).as_millis();
            let spans = request_spans(&fake);
            let max = spans.iter().copied().max().unwrap_or(0);
            let allowed = u128::from(RATE) * elapsed_ms / 1000 + u128::from(RATE) + u128::from(max);
            let got: u64 = spans.iter().sum();
            assert!(
                u128::from(got) <= allowed,
                "fetched {got} in {elapsed_ms} ms, allowed {allowed}"
            );
        }
        if p.done {
            break;
        }
        v.clock
            .advance(if p.state == lunix_iface::gc::GcState::Compacting {
                SMALL
            } else {
                Duration::from_secs(300)
            });
    }
    let spans = request_spans(&fake);
    assert_eq!(spans.len(), sources.len(), "every source was fetched");
    let total: u64 = spans.iter().sum();
    let max = spans.iter().copied().max().unwrap_or(0);
    // Without the cap the three requests go in the first steps.
    let floor_ms = u128::from(total.saturating_sub(RATE + max)) * 1000 / u128::from(RATE);
    assert!(
        elapsed_ms >= floor_ms,
        "the pass took {elapsed_ms} ms, the rate needs at least {floor_ms} ms"
    );
    assert!(floor_ms > 0, "the scenario is big enough to need the cap");
}

/// The bytes asked for in each request: the spans of its groups.
fn request_spans(fake: &Fake) -> Vec<u64> {
    fake.source_requests()
        .iter()
        .map(|(_, groups)| {
            groups
                .iter()
                .map(|g| match (g.first(), g.last()) {
                    (Some(f), Some(l)) => {
                        u64::from(l.off) + ovh() + u64::from(l.clen) - u64::from(f.off)
                    }
                    _ => 0,
                })
                .sum()
        })
        .collect()
}

/// Design 12: stopped right after the ranged GETs came back, nothing is
/// written: no segment, no move, no index change. A restarted collector
/// fetches again and compacts.
#[test]
fn compact_fetch_crash_leaves_nothing() {
    struct StopAt(&'static str);
    impl GcHooks for StopAt {
        fn crash_at(&self, point: &'static str) -> bool {
            point == self.0
        }
    }
    for point in lunix_gc::remote::source::CRASH_POINTS {
        let (mut v, fake) = remote_vol(8);
        let s = aged_source(&mut v);
        let ev = Evicting::new(v.store.clone());
        ev.evict(s);
        let before = v.segments();
        v.gc = Gc::with_hooks(Arc::new(v.store.clone()), v.cfg, Arc::new(StopAt(point)))
            .with_remote(Arc::new(half_over(&fake, Duration::ZERO)));
        v.clock.advance(Duration::from_secs(300));
        let died = pass_over(&mut v, &ev, SMALL);
        assert!(died.is_err(), "{point} was reached");
        assert_eq!(fake.source_requests().len(), 1, "the bytes had come back");
        assert!(v.moved.is_empty(), "no move");
        assert_eq!(v.segments(), before, "no segment was written");
        assert!(v.gc.unnamed_outputs().is_empty(), "no output is pending");
        // A restart: nothing in memory.
        v.gc = Gc::with_hooks(Arc::new(v.store.clone()), v.cfg, Arc::new(NoHooks))
            .with_remote(Arc::new(half_over(&fake, Duration::ZERO)));
        v.clock.advance(Duration::from_secs(300));
        pass_over(&mut v, &ev, SMALL).expect("the restarted pass");
        assert!(moved_from(&v, s) > 0, "compacted after the restart");
    }
}

/// Design 10: with a half the urgent pass compacts no source that is only in
/// the bucket (a fetch is not waited for there); the phase 1 behaviour for a
/// local source is unchanged.
#[test]
fn urgent_pass_does_not_compact_a_source_only_in_the_bucket() {
    use remote_common::compact::urgent_over;
    let window = |v: &Vol, fake: &Fake| {
        let tip = v.tip.common.commit_seq;
        fake.set_window(Some(lunix_gc::remote::ports::WindowFacts {
            authority_tip: tip,
            floor: tip,
        }));
    };
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    window(&v, &fake);
    let ev = Evicting::new(v.store.clone());
    let local = urgent_over(&mut v, &ev, u64::MAX / 2).expect("urgent");
    assert!(
        local.moved.iter().any(|m| m.old.seg == s),
        "local: compacted"
    );
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    window(&v, &fake);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    let r = urgent_over(&mut v, &ev, u64::MAX / 2).expect("urgent");
    assert!(
        r.moved.iter().all(|m| m.old.seg != s),
        "evicted: not compacted"
    );
    assert!(fake.source_requests().is_empty(), "nothing was fetched");
    assert_eq!(ev.slow_reads(), 0, "and nothing was read one by one");
}

/// Steps over `ev` until the first request for the source reaches the fake
/// (the fetch is in flight), at most `max` steps.
fn until_asked(v: &mut Vol, ev: &Evicting, fake: &Fake) {
    for _ in 0..100_000 {
        let p = step_over(v, ev).expect("step");
        assert!(!p.done, "the pass ended before the source was asked for");
        if !fake.source_requests().is_empty() {
            return;
        }
        v.clock
            .advance(if p.state == lunix_iface::gc::GcState::Compacting {
                SMALL
            } else {
                Duration::from_secs(300)
            });
    }
    panic!("the source was never asked for");
}

/// S6: a fetch whose answer is not there yet yields the pass and resumes: one
/// request, the pass ends, the extents move. A full queue of the port waits
/// the same way.
#[test]
fn remote_fetch_wait_yields_and_resumes() {
    for (hold, full) in [(5u32, 0u32), (0, 3)] {
        let (mut v, fake) = remote_vol(8);
        let s = aged_source(&mut v);
        fake.hold_source(hold);
        fake.full_source(full);
        let ev = Evicting::new(v.store.clone());
        ev.evict(s);
        v.clock.advance(Duration::from_secs(300));
        let mut waits = 0;
        for _ in 0..100_000 {
            let p = step_over(&mut v, &ev).expect("step");
            if p.done {
                break;
            }
            if p.state == lunix_iface::gc::GcState::Compacting && v.moved.is_empty() {
                waits += 1;
            }
            v.clock.advance(SMALL);
        }
        assert_eq!(fake.source_requests().len(), 1, "hold {hold} full {full}");
        assert!(waits >= 3, "the pass yielded while waiting: {waits}");
        assert!(moved_from(&v, s) > 0, "it resumed and compacted");
        assert_eq!(fake.source_pending(), 0, "nothing is left in the port");
    }
}

/// M2: an urgent pass aborts a regular pass in the middle of a fetch. The
/// request is forgotten (no answer is left in the port), and the next pass,
/// after the source's liveness changed, asks again and compacts it with its
/// own answer, not the stale one; the source is not reported bad.
#[test]
fn aborted_pass_mid_fetch_leaves_no_answer() {
    use remote_common::compact::urgent_over;
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    let tip = v.tip.common.commit_seq;
    fake.set_window(Some(lunix_gc::remote::ports::WindowFacts {
        authority_tip: tip,
        floor: tip,
    }));
    fake.hold_source(u32::MAX);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    until_asked(&mut v, &ev, &fake);
    assert_eq!(fake.source_pending(), 1, "the fetch is in flight");
    urgent_over(&mut v, &ev, 1).expect("the urgent pass aborts the regular one");
    assert_eq!(fake.source_pending(), 0, "the aborted fetch was given up");
    assert_eq!(fake.source_forgets(), vec![s.raw()]);
    // The host overwrites a live chunk of the source, and the old FULLs go.
    fake.hold_source(0);
    for seed in [7_777, 7_778] {
        v.write(0, seed);
        v.commit().expect("commit");
    }
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("the next pass");
    assert_eq!(fake.source_requests().len(), 2, "asked again");
    assert!(v.gc.skipped_sources().is_empty(), "not marked bad");
    assert!(moved_from(&v, s) > 0, "compacted from its own answer");
    assert_eq!(fake.source_pending(), 0);
}

/// S5: a fetch that never answers is given up after its deadline (the tier's
/// read timeout per range and one for the footer): the source is skipped for
/// the pass and counted, the request is forgotten, the pass ends.
#[test]
fn a_fetch_past_its_deadline_is_skipped_and_forgotten() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    fake.hold_source(u32::MAX);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, Duration::from_secs(1)).expect("a pass");
    assert_eq!(moved_from(&v, s), 0);
    assert_eq!(v.gc.remote_stats().expect("stats").sources_skipped, 1);
    assert_eq!(fake.source_forgets(), vec![s.raw()]);
    assert!(v.gc.skipped_sources().is_empty(), "not bad");
}

/// S1: an answer of the wrong length is a fault of the port: the source is
/// skipped for the pass, counted apart, and not marked bad for good.
#[test]
fn a_wrong_answer_count_skips_the_source_without_marking_it_bad() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    fake.short_source(true);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("a pass");
    assert_eq!(moved_from(&v, s), 0);
    assert!(v.gc.skipped_sources().is_empty(), "not bad");
    let st = v.gc.remote_stats().expect("stats");
    assert_eq!((st.source_answer_faults, st.sources_skipped), (1, 1));
    fake.short_source(false);
    v.write(255, 9_100);
    v.commit().expect("a new tip makes a pass due");
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("the next pass");
    assert!(moved_from(&v, s) > 0, "compacted by the next pass");
}

/// S2: the footer of a remote source comes with its extents, off the
/// coordinator thread: the compaction phase reads no footer of it inline.
#[test]
fn the_footer_of_a_remote_source_is_not_read_under_the_step() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    let ev = Evicting::new(v.store.clone());
    ev.watch(&fake);
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("a pass");
    assert!(moved_from(&v, s) > 0, "state exists: it was compacted");
    assert_eq!(fake.source_requests().len(), 1);
    assert_eq!(ev.footer_reads(), 0, "no inline footer read");
}

/// M1: the bytes the tier says it fetched are what the counter and the rate
/// charge, not the plan's spans.
#[test]
fn source_bytes_fetched_are_what_the_tier_fetched() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    fake.set_source_fetch_factor(3);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("a pass");
    let planned: u64 = request_spans(&fake).iter().sum();
    assert!(planned > 0, "state exists");
    assert_eq!(
        v.gc.remote_stats().expect("stats").source_bytes_fetched,
        3 * planned
    );
}

/// M1, the rate: a tier that fetches more than the plan is charged for it.
#[test]
fn the_rate_charges_what_the_tier_fetched() {
    const RATE: u64 = 100_000;
    let rate = RemoteGetRate::BytesPerSecond(std::num::NonZeroU64::new(RATE).expect("nonzero"));
    let (mut v, fake) = remote_vol_sized(40, 256, config_with_rate(rate));
    let sources = three_sources(&mut v);
    fake.set_source_fetch_factor(4);
    let ev = Evicting::new(v.store.clone());
    for s in &sources {
        ev.evict(*s);
    }
    v.clock.advance(Duration::from_secs(300));
    let mut began: Option<Duration> = None;
    for _ in 0..100_000 {
        let p = step_over(&mut v, &ev).expect("step");
        let now = v.clock.monotonic();
        if p.state == lunix_iface::gc::GcState::Compacting {
            began.get_or_insert(now);
        }
        if let Some(b) = began {
            let ms = now.saturating_sub(b).as_millis();
            let spans = request_spans(&fake);
            let max = 4 * spans.iter().copied().max().unwrap_or(0);
            let got: u64 = 4 * spans.iter().sum::<u64>();
            let allowed = u128::from(RATE) * ms / 1000 + u128::from(RATE) + u128::from(max);
            assert!(u128::from(got) <= allowed, "fetched {got} in {ms} ms");
        }
        if p.done {
            break;
        }
        v.clock
            .advance(if p.state == lunix_iface::gc::GcState::Compacting {
                SMALL
            } else {
                Duration::from_secs(300)
            });
    }
    assert_eq!(request_spans(&fake).len(), sources.len(), "state exists");
}

/// R-S1: a bucket that is slow but alive (the port's progress grows while the
/// answer is held) is not given up after a fixed time since the ask: the
/// source is compacted in the end from one request.
#[test]
fn a_slow_bucket_that_keeps_progressing_is_not_given_up() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    // 60 polls of 1 s: three times the old deadline of two read timeouts.
    fake.hold_source(60);
    fake.progress_while_held(true);
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, Duration::from_secs(1)).expect("a pass");
    assert_eq!(fake.source_requests().len(), 1, "asked once");
    assert!(fake.source_forgets().is_empty(), "never given up");
    assert!(moved_from(&v, s) > 0, "compacted in the end");
}

/// R-S1: a fetch that is given up still fetched its bytes. They are charged
/// by the next poll (the next pass's fetcher), so the counter never
/// undercounts what the bucket served, and the rate slows the retry.
#[test]
fn a_given_up_fetch_is_charged_when_the_next_pass_polls() {
    let (mut v, fake) = remote_vol(8);
    let s = aged_source(&mut v);
    fake.set_source_fetch_factor(3);
    fake.hold_source(u32::MAX); // no progress: given up after a read timeout
    let ev = Evicting::new(v.store.clone());
    ev.evict(s);
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, Duration::from_secs(1)).expect("the pass that gives up");
    assert_eq!(fake.source_forgets(), vec![s.raw()]);
    assert_eq!(moved_from(&v, s), 0);
    // The read ran anyway; the next pass answers and compacts.
    fake.hold_source(0);
    v.write(255, 9_100);
    v.commit().expect("a new tip makes a pass due");
    v.clock.advance(Duration::from_secs(300));
    pass_over(&mut v, &ev, SMALL).expect("the next pass");
    assert!(moved_from(&v, s) > 0, "compacted by the next pass");
    let spans = request_spans(&fake);
    assert_eq!(spans.len(), 2, "state exists: asked in both passes");
    assert_eq!(
        v.gc.remote_stats().expect("stats").source_bytes_fetched,
        3 * spans.iter().sum::<u64>(),
        "the given-up read's bytes are counted too"
    );
}
