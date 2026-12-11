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
