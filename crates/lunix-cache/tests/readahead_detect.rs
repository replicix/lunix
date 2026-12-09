//! The stream detector's rules (plan 02, M11): what makes a stream, when it is
//! sequential, how its window grows, what a seek drops. Pure: no tier, no
//! clock.

use lunix_cache::readahead::detect::{
    Access, Delta, Detector, Issue, StreamId, StreamView, MAX_STREAMS, NEAR, SEQUENTIAL_AFTER,
    WINDOW_MAX, WINDOW_START,
};

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn view(d: &Detector, id: StreamId) -> StreamView {
    d.views()
        .into_iter()
        .find(|v| v.id == id)
        .expect("the stream is in the table")
}

/// Hands out everything queued, as the issuer does when no bound holds it back.
fn drain(d: &mut Detector) -> Vec<Issue> {
    let mut out = Vec::new();
    while let Some(i) = d.next_issue(WINDOW_MAX) {
        out.push(i);
    }
    out
}

#[test]
fn sequential_detected_after_3() {
    assert_eq!(SEQUENTIAL_AFTER, 3, "the plan says three consecutive hits");
    let mut d = Detector::new();
    let first = d.observe(100);
    assert_eq!(first.access, Access::New);
    let id = first.stream;
    // Hits one and two: a stream, not yet sequential, nothing queued.
    for (hit, chunk) in [(1u32, 101u64), (2, 102)] {
        let s = d.observe(chunk);
        assert_eq!((s.access, s.stream), (Access::Extend, id));
        let v = view(&d, id);
        assert_eq!(v.hits, hit);
        assert!(!v.sequential, "sequential after only {hit} hits");
        assert_eq!(d.queued_chunks(), 0, "prefetch asked for after {hit} hits");
        assert!(d.next_issue(WINDOW_MAX).is_none());
    }
    // The third hit makes it sequential and asks for the first window.
    let s = d.observe(103);
    assert_eq!(s.stream, id);
    let v = view(&d, id);
    assert_eq!(v.hits, 3);
    assert!(v.sequential, "not sequential after three hits");
    assert_eq!(v.window, WINDOW_START);
    let issues = drain(&mut d);
    assert_eq!(
        issues,
        vec![Issue {
            stream: id,
            chunks: 104..106
        }],
        "the first window is the two chunks after the third hit"
    );
}

#[test]
fn random_never_triggers() {
    let mut d = Detector::new();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut seeks = 0u32;
    for _ in 0..50_000 {
        // A space so large that eight streams almost never meet an access.
        let chunk = rng.next() % 100_000_000;
        let s = d.observe(chunk);
        assert_eq!(
            s.delta,
            Delta::default(),
            "a random access changed counters"
        );
        if s.access == Access::New {
            seeks += 1;
        }
        assert_eq!(d.queued_chunks(), 0);
    }
    assert!(seeks > 49_000, "random accesses were taken for a stream");
    assert!(d.next_issue(WINDOW_MAX).is_none());
    assert!(d.views().iter().all(|v| !v.sequential && v.window == 0));
}

#[test]
fn near_is_within_two_chunks_inclusive() {
    assert_eq!(NEAR, 2);
    // One chunk skipped (c = last + 2) still extends the stream...
    let mut d = Detector::new();
    let id = d.observe(10).stream;
    let s = d.observe(12);
    assert_eq!((s.access, s.stream), (Access::Extend, id));
    // ... but two skipped (c = last + 3) is a seek.
    let s = d.observe(15);
    assert_eq!(s.access, Access::New);
    assert_ne!(s.stream, id);
    // Behind every stream's last chunk is not an extension either.
    let s = d.observe(5);
    assert_eq!(s.access, Access::New);
    // The same chunk again (4 KiB reads inside one chunk) is neither.
    let id = d.observe(40).stream;
    let s = d.observe(40);
    assert_eq!((s.access, s.stream), (Access::Repeat, id));
    assert_eq!(view(&d, id).hits, 0, "a repeat counted as a hit");
}

#[test]
fn eight_interleaved_streams() {
    assert_eq!(MAX_STREAMS, 8);
    let mut d = Detector::new();
    let bases: Vec<u64> = (0..8).map(|i| 1_000_000 * (i + 1)).collect();
    let mut ids = Vec::new();
    for &b in &bases {
        let s = d.observe(b);
        assert_eq!(s.access, Access::New);
        ids.push(s.stream);
    }
    assert_eq!(d.views().len(), 8);
    // Round robin: every access extends its own stream, none is mistaken for
    // another's, and all eight become sequential.
    for step in 1..=20u64 {
        for (i, &b) in bases.iter().enumerate() {
            let s = d.observe(b + step);
            assert_eq!(s.access, Access::Extend, "stream {i} step {step}");
            assert_eq!(s.stream, ids[i]);
        }
    }
    let views = d.views();
    assert_eq!(views.len(), 8, "a stream was lost or duplicated");
    for (i, id) in ids.iter().enumerate() {
        let v = view(&d, *id);
        assert!(v.sequential, "stream {i} is not sequential");
        assert_eq!(v.last, bases[i] + 20);
    }
    // Every stream asked for prefetch ahead of itself.
    let issues = drain(&mut d);
    for (i, id) in ids.iter().enumerate() {
        let runs: Vec<_> = issues.iter().filter(|x| x.stream == *id).collect();
        assert!(!runs.is_empty(), "stream {i} got no prefetch");
        assert!(runs.iter().all(|r| r.chunks.start > bases[i] + 3));
    }
    // A ninth stream evicts the least recently touched one (the first), and
    // what that stream had fetched and not read is wasted.
    let first_issue = issues
        .iter()
        .find(|x| x.stream == ids[0])
        .expect("an issue of the first stream");
    let two: Vec<u64> = first_issue.chunks.clone().take(2).collect();
    assert_eq!(two.len(), 2);
    let settled = d.settled(first_issue, &two);
    assert_eq!(settled.issued, 2);
    let s = d.observe(5_000_000_000);
    assert_eq!(s.access, Access::New);
    assert_eq!(d.views().len(), 8, "the table grew past eight");
    assert!(
        d.views().iter().all(|v| v.id != ids[0]),
        "wrong stream evicted"
    );
    assert_eq!(s.delta.wasted, 2, "the evicted stream's fetched chunks");
}

/// What the issuer does when nothing holds it back: hands out everything
/// queued and settles it as fetched from the bucket.
fn fetch_all(d: &mut Detector) -> u64 {
    let mut n = 0;
    for i in drain(d) {
        let got: Vec<u64> = i.chunks.clone().collect();
        n += d.settled(&i, &got).issued;
    }
    n
}

#[test]
fn window_doubles_to_32_and_caps() {
    assert_eq!((WINDOW_START, WINDOW_MAX), (2, 32));
    let mut d = Detector::new();
    let id = d.observe(0).stream;
    for c in 1..=3 {
        d.observe(c);
    }
    fetch_all(&mut d);
    let mut windows = vec![view(&d, id).window];
    // Every further hit lands on a chunk that was fetched ahead.
    for c in 4..=14 {
        d.observe(c);
        windows.push(view(&d, id).window);
        fetch_all(&mut d);
    }
    assert_eq!(
        windows,
        [2, 4, 8, 16, 32, 32, 32, 32, 32, 32, 32, 32],
        "the window doubles on every hit on fetched data and stops at 32"
    );
    // Once capped, the stream is still topped up and never past one window
    // beyond the guest.
    let mut issues = Vec::new();
    for c in 15..=60 {
        d.observe(c);
        for i in drain(&mut d) {
            let got: Vec<u64> = i.chunks.clone().collect();
            d.settled(&i, &got);
            assert!(
                i.chunks.end <= c + 1 + u64::from(WINDOW_MAX),
                "ahead by {}",
                i.chunks.end
            );
            issues.push(i);
        }
    }
    assert!(!issues.is_empty(), "the capped stream was not topped up");
    assert!(
        issues
            .iter()
            .all(|i| i.chunks.end - i.chunks.start <= u64::from(WINDOW_MAX)),
        "a run longer than the window"
    );
}

#[test]
fn a_hit_on_a_chunk_that_was_only_queued_does_not_double() {
    // The guest outruns the issuer: nothing is ever handed out, so nothing is
    // ever fetched, and the window has no reason to grow.
    let mut d = Detector::new();
    let id = d.observe(0).stream;
    for c in 1..=10 {
        d.observe(c);
    }
    assert_eq!(view(&d, id).window, WINDOW_START, "grew on queued chunks");
}

#[test]
fn a_hit_on_a_handed_out_or_fetched_chunk_doubles() {
    let mut d = Detector::new();
    let id = d.observe(0).stream;
    for c in 1..=3 {
        d.observe(c);
    }
    // Chunks 4 and 5 are handed out (on their way): a hit on 4 doubles.
    let issue = d.next_issue(WINDOW_MAX).expect("the first window");
    assert_eq!(issue.chunks, 4..6);
    d.observe(4);
    assert_eq!(view(&d, id).window, 4, "a hit on a chunk on its way");
    // They settle; 5 is fetched, and a hit on it doubles again.
    d.settled(&issue, &[4, 5]);
    d.observe(5);
    assert_eq!(view(&d, id).window, 8, "a hit on a fetched chunk");
    // 6 and 7 were asked for, not handed out: a hit on 7 does not.
    d.observe(7);
    assert_eq!(view(&d, id).window, 8, "a hit on a queued chunk");
}

#[test]
fn seek_cancels_unissued() {
    let mut d = Detector::new();
    let id = d.observe(0).stream;
    for c in 1..=3 {
        d.observe(c);
    }
    fetch_all(&mut d);
    d.observe(4);
    // Part of what is asked for is handed out (in flight); the rest waits.
    let handed = d.next_issue(2).expect("a first run");
    assert_eq!((handed.stream, handed.chunks.clone()), (id, 6..8));
    let waiting = d.queued_chunks();
    assert!(waiting > 0, "the test needs unissued prefetch");
    // A seek far from everything.
    let s = d.observe(9_000_000);
    assert_eq!(s.access, Access::New);
    assert_eq!(
        s.delta.cancelled, waiting,
        "the unissued chunks were not cancelled"
    );
    assert_eq!(d.queued_chunks(), 0);
    assert!(
        d.next_issue(WINDOW_MAX).is_none(),
        "a cancelled run was issued"
    );
    // What was already handed out is not recalled: it settles and is counted.
    let got: Vec<u64> = handed.chunks.clone().collect();
    let settled = d.settled(&handed, &got);
    assert_eq!(settled.issued, 2);
    // The old stream resumes and asks again from where the handed-out part
    // ends, not from the start of what was cancelled.
    let s = d.observe(5);
    assert_eq!((s.access, s.stream), (Access::Extend, id));
    let again = drain(&mut d);
    assert!(!again.is_empty(), "the stream did not ask again");
    assert_eq!(again[0].chunks.start, 8);
    assert!(again.iter().all(|i| i.stream == id));
}

#[test]
fn large_random_reads_are_one_access_each() {
    // 1 MiB reads of 64 KiB chunks, anywhere: one access each, so no stream
    // gets a hit and nothing is asked for.
    let mut d = Detector::new();
    let mut rng = Rng(0x1357_9BDF_2468_ACE1);
    for _ in 0..5_000 {
        let first = rng.next() % 100_000_000;
        let s = d.observe_range(first, 16);
        assert_eq!(s.access, Access::New);
        assert_eq!(s.delta, Delta::default());
        assert_eq!(d.queued_chunks(), 0);
    }
    assert!(d.views().iter().all(|v| !v.sequential && v.hits == 0));
}

#[test]
fn one_large_read_is_one_hit() {
    let mut d = Detector::new();
    let id = d.observe_range(100, 16).stream;
    assert_eq!(view(&d, id).last, 115);
    let s = d.observe_range(116, 16);
    assert_eq!((s.access, s.stream), (Access::Extend, id));
    assert_eq!(view(&d, id).hits, 1);
    assert!(!view(&d, id).sequential, "two reads made it sequential");
    d.observe_range(132, 16);
    d.observe_range(148, 16);
    assert!(view(&d, id).sequential, "four reads in a row");
    assert_eq!(view(&d, id).last, 163);
    // A read that overlaps the last chunk still extends.
    let s = d.observe_range(160, 16);
    assert_eq!((s.access, s.stream), (Access::Extend, id));
    // A read that ends on the last chunk again is a repeat.
    assert_eq!(d.observe_range(170, 6).access, Access::Repeat);
}

#[test]
fn a_range_read_uses_every_fetched_chunk_it_covers() {
    let mut d = Detector::new();
    let id = d.observe(0).stream;
    for c in 1..=3 {
        d.observe(c);
    }
    fetch_all(&mut d);
    for c in 4..=6 {
        d.observe(c);
        fetch_all(&mut d);
    }
    assert_eq!(view(&d, id).last, 6);
    // One read of 7..=10 covers four fetched chunks: all used, none wasted.
    let s = d.observe_range(7, 4);
    assert_eq!(s.access, Access::Extend);
    assert_eq!((s.delta.used, s.delta.wasted), (4, 0));
}

#[test]
fn a_stray_read_inside_the_window_does_not_end_the_scan() {
    let mut d = Detector::new();
    let id = d.observe(0).stream;
    for c in 1..=20 {
        d.observe(c);
        fetch_all(&mut d);
    }
    assert!(view(&d, id).sequential);
    // One random read that lands inside the window, far above the guest.
    let stray = d.observe(35);
    assert_eq!(stray.access, Access::New, "a stray read took the scan over");
    assert_ne!(stray.stream, id);
    // The scan goes on where it was: the same stream, still sequential, and
    // the chunks it reads from the slab were not counted wasted.
    let mut wasted = 0;
    for c in 21..=30 {
        let s = d.observe(c);
        assert_eq!((s.access, s.stream), (Access::Extend, id), "chunk {c}");
        wasted += s.delta.wasted;
        fetch_all(&mut d);
    }
    assert_eq!(wasted, 0);
    assert!(view(&d, id).sequential);
}

#[test]
fn the_seek_does_not_touch_other_streams_queues() {
    // The stream touched just before the seek loses its unissued prefetch; an
    // older stream keeps its own.
    let mut d = Detector::new();
    let a = d.observe(0).stream;
    for c in 1..=5 {
        d.observe(c);
    }
    let b = d.observe(1_000_000).stream;
    for c in 1_000_001..=1_000_005 {
        d.observe(c);
    }
    // Back to the first stream: it is the one touched last.
    d.observe(6);
    let a_queued = view(&d, a).queued;
    let b_queued = view(&d, b).queued;
    assert!(a_queued > 0 && b_queued > 0, "{a_queued} {b_queued}");
    let s = d.observe(50_000_000);
    assert_eq!(s.delta.cancelled, a_queued);
    assert_eq!(
        view(&d, a).queued,
        0,
        "the stream before the seek kept its queue"
    );
    assert_eq!(
        view(&d, b).queued,
        b_queued,
        "an older stream lost its queue"
    );
}

#[test]
fn accounting_used_wasted_and_late() {
    let mut d = Detector::new();
    d.observe(0);
    for c in 1..=3 {
        d.observe(c);
    }
    // Windows: 2 (chunks 4,5), then more as the guest goes on.
    let first = d.next_issue(WINDOW_MAX).expect("first window");
    assert_eq!(first.chunks, 4..6);
    // The guest reads chunk 4 while the fetch is on its way: the read joins
    // the fetch, so the chunk is used when the fetch settles.
    d.observe(4);
    let s = d.settled(&first, &[4, 5]);
    assert_eq!((s.issued, s.used, s.wasted), (2, 1, 0));
    // Chunk 5 is read after the fetch settled: used at the read.
    let s = d.observe(5);
    assert_eq!(s.delta.used, 1);
    // A skip over a fetched chunk wastes it.
    let more = drain(&mut d);
    let all: Vec<u64> = more.iter().flat_map(|i| i.chunks.clone()).collect();
    let mut issued = 0;
    for i in &more {
        let got: Vec<u64> = i.chunks.clone().collect();
        issued += d.settled(i, &got).issued;
    }
    assert_eq!(issued, u64::try_from(all.len()).expect("len"));
    let lowest = *all.iter().min().expect("chunks");
    let s = d.observe(lowest + 1);
    assert_eq!(s.access, Access::Extend);
    assert_eq!(s.delta.used, 1);
    assert_eq!(s.delta.wasted, 1, "the skipped chunk");
    // Ending the stream wastes what is left ahead of the guest.
    let left = d.end_all();
    let rest = all.iter().filter(|c| **c > lowest + 1).count();
    assert_eq!(left.wasted, u64::try_from(rest).expect("len"));
    assert!(d.views().is_empty());
    // A fetch that lands after its stream ended is issued and wasted.
    let late = d.settled(&first, &[4, 5]);
    assert_eq!((late.issued, late.wasted, late.used), (2, 2, 0));
}
