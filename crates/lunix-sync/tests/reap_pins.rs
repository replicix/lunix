//! M14 run G: `never_deletes_named_by_window`, `never_deletes_unpublished_named`
//! and `r8_deferral_requests_cuts_until_window_slides` with the **real
//! `PublishRoots`** as the pin source (the collector tests of `lunix-gc` run
//! them over the testkit's pin list; review 49 carry list).
//!
//! The roots of every mark are what `PublishRoots` reads: the `Unpublished`
//! pins, the authority tip the test moves, and the window FULLs read through
//! the commit codec. The window facts the half asks its lease port for are set
//! from that same read before each pass (the real `LeaseView` needs a claimed
//! lease and is run in `reap_lease.rs`). Everything else of the half is the
//! collector tests' fake ports over the fault store.

#[path = "../../lunix-gc/tests/remote_common/mod.rs"]
mod remote_common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, SegId, WriteSeq};
use lunix_gc::remote::ports::WindowFacts;
use lunix_iface::store::{PinKind, PinRoot};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_sync::reap::window::PublishRoots;
use remote_common::{remote_vol, seg_key, Fake, Policy, Vol};

/// The authority of a test: epoch 1, live, and a tip the test moves.
struct TipAuth {
    tip: Mutex<Option<u64>>,
}

impl TipAuth {
    fn at(tip: u64) -> Arc<Self> {
        Arc::new(Self {
            tip: Mutex::new(Some(tip)),
        })
    }

    fn move_to(&self, tip: u64) {
        *self.tip.lock().expect("tip") = Some(tip);
    }
}

impl AuthorityState for TipAuth {
    fn epoch(&self) -> Epoch {
        Epoch(1)
    }
    fn fence(&self) -> FenceState {
        FenceState::Live
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        self.tip.lock().expect("tip").map(CommitSeq)
    }
    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}

/// The real pin source over the volume: the `Unpublished` pins of the volume's
/// store, the commits from the store (the local set and the bucket's are one
/// store here), the commit codec of the volume.
fn real_roots(v: &Vol, auth: Arc<TipAuth>) -> PublishRoots {
    PublishRoots::new(
        Arc::new(v.store.clone()),
        auth,
        Arc::new(v.store.clone()),
        Arc::new(v.store.clone()),
        v.commit_codec.clone(),
    )
}

/// The most steps a pass may take.
const PASS_STEPS: u32 = 10_000;

/// One pass: the window facts of this mark are the real read's, the clock
/// moves, steps run to the end of the pass, the fake reaper answers and stage
/// C settles.
fn pass(v: &mut Vol, fake: &Fake, roots: &PublishRoots) {
    v.clock.advance(Duration::from_secs(300));
    let read = roots.read().expect("the roots read");
    let window = read.window.as_ref().expect("an authority tip is set");
    fake.set_window(Some(WindowFacts {
        authority_tip: window.tip,
        floor: window.floor,
    }));
    let mut finished = false;
    for _ in 0..PASS_STEPS {
        let p = remote_common::step_over(v, Some(roots), None).expect("a step over the real roots");
        if p.done || p.state == lunix_iface::gc::GcState::Idle {
            finished = true;
            break;
        }
        v.clock.advance(Duration::from_secs(100));
    }
    // The cap is a bound on the test, never a silent end of the pass (49 N5).
    assert!(finished, "a pass needed more than {PASS_STEPS} steps");
    fake.pump(Policy::Deleted);
    remote_common::step_over(v, Some(roots), None).expect("stage C over the real roots");
}

/// Eight FULLs, each overwriting chunk 0: the segment of FULL `n` is named by
/// that FULL alone.
fn named_script(v: &mut Vol) -> Vec<SegId> {
    let mut segs = Vec::new();
    for seed in 1..=8 {
        v.write(0, 500 + seed);
        v.commit().expect("commit");
        segs.push(v.hint(0).seg);
    }
    segs
}

/// Whether any of `segs` was sent a DELETE.
fn sent_any(fake: &Fake, segs: &[SegId]) -> bool {
    segs.iter().any(|s| fake.sent().contains(&seg_key(*s)))
}

fn pin(kind: PinKind, seqs: &[u64]) -> Vec<PinRoot> {
    seqs.iter()
        .map(|&n| PinRoot {
            kind,
            name: CommitSeq(n).to_string(),
            commit_seq: CommitSeq(n),
            deadline: None,
        })
        .collect()
}

/// With the authority tip at the newest FULL, the old segments go (control);
/// with the tip at FULL 3 the segments the window names (FULLs 2 and 3, read
/// by the real `PublishRoots` through the commit codec) are never sent and are
/// still local, whatever the local retention says.
#[test]
fn never_deletes_named_by_window() {
    // Control: the publisher is caught up, so the old FULLs are no roots.
    let (mut c, cf) = remote_vol(4);
    let segs = named_script(&mut c);
    let auth = TipAuth::at(8);
    let croots = real_roots(&c, auth);
    for _ in 0..10 {
        pass(&mut c, &cf, &croots);
    }
    assert!(
        sent_any(&cf, &segs[..6]),
        "control: with the window at the tip the old segments are sent"
    );
    // The publisher is behind: FULL 3 is the authority tip.
    let (mut v, fake) = remote_vol(4);
    let segs = named_script(&mut v);
    let auth = TipAuth::at(3);
    let roots = real_roots(&v, auth);
    let window = roots.read().expect("read").window.expect("a window");
    assert!(
        window.fulls.contains(&CommitSeq(2)) && window.fulls.contains(&CommitSeq(3)),
        "state exists: the window reaches FULLs 2 and 3: {window:?}"
    );
    for _ in 0..10 {
        pass(&mut v, &fake, &roots);
    }
    for n in [2usize, 3] {
        let s = segs[n - 1];
        assert!(
            !fake.sent().contains(&seg_key(s)),
            "FULL {n} is in the window and names {s:?}"
        );
        assert!(v.segments().contains(&s), "{s:?} is still local");
    }
}

/// Six unpublished FULLs (`Unpublished` pins, read by the real `PublishRoots`
/// first, before the tip) keep what they name though `retain_last` is 2.
#[test]
fn never_deletes_unpublished_named() {
    let (mut c, cf) = remote_vol(4);
    let segs = named_script(&mut c);
    let croots = real_roots(&c, TipAuth::at(0));
    for _ in 0..10 {
        pass(&mut c, &cf, &croots);
    }
    assert!(
        sent_any(&cf, &segs[..4]),
        "control: unpinned FULLs' segments are sent"
    );
    let (mut v, fake) = remote_vol(4);
    let segs = named_script(&mut v);
    v.store
        .set_pins(pin(PinKind::Unpublished, &[1, 2, 3, 4, 5, 6]));
    let roots = real_roots(&v, TipAuth::at(0));
    let read = roots.read().expect("read");
    assert_eq!(read.pins.len(), 6, "state exists: six unpublished pins");
    for _ in 0..10 {
        pass(&mut v, &fake, &roots);
    }
    for (i, s) in segs[..6].iter().enumerate() {
        assert!(
            !fake.sent().contains(&seg_key(*s)),
            "FULL {} names {s:?}",
            i + 1
        );
        assert!(v.segments().contains(s));
    }
}

/// R8: a segment the collector compacted is still hinted by a window root, so
/// the remote delete waits and asks for cuts, until the window slides past it
/// (the authority tip moves). Phase 1 deletes it meanwhile (the control below
/// runs the same script without the half), and the held segment is still local
/// while the wait lasts.
#[test]
fn r8_deferral_requests_cuts_until_window_slides() {
    fn script(v: &mut Vol) -> SegId {
        for ci in 0..5 {
            v.write(ci, 200 + ci);
        }
        v.commit().expect("commit");
        let s = v.hint(0).seg;
        for ci in 2..5 {
            v.discard(ci);
        }
        v.commit().expect("commit");
        for _ in 0..3 {
            v.commit().expect("commit");
        }
        v.passes(1).expect("compaction pass");
        assert!(!v.moved.is_empty(), "the segment was compacted");
        v.commit().expect("the moves are applied");
        s
    }
    // Control: phase 1 deletes the compacted segment locally.
    let mut p1 = Vol::new(8);
    let s1 = script(&mut p1);
    for _ in 0..8 {
        p1.clock.advance(Duration::from_secs(300));
        p1.pass().expect("phase 1 pass");
        p1.commit().expect("commit");
    }
    assert!(
        !p1.segments().contains(&s1),
        "control: phase 1 deleted the compacted segment"
    );
    let (mut r, fake) = remote_vol(8);
    let s = script(&mut r);
    let key = seg_key(s);
    // The authority tip stays at FULL 5 (the last FULL that hints `s`): the
    // window is [4, 5], and the mark has moved on (the index names the copy).
    let auth = TipAuth::at(5);
    let roots = real_roots(&r, auth.clone());
    // `deferred_stale_hint` is cumulative: a pass holds the segment when the
    // count grew in that pass and the key is not queued.
    let (mut held, mut seen) = (false, 0);
    for _ in 0..8 {
        pass(&mut r, &fake, &roots);
        let stale = r.gc.remote_stats().expect("stats").deferred_stale_hint;
        held |= stale > seen && !fake.queued().contains(&key);
        seen = stale;
        assert!(
            r.segments().contains(&s) || fake.sent().contains(&key),
            "the segment is local while the wait lasts"
        );
        r.commit().expect("commit");
    }
    assert!(held, "a window root with a hint into the segment held it");
    assert!(
        !fake.sent().contains(&key),
        "it is not sent while the window root hints it"
    );
    let st = r.gc.remote_stats().expect("stats");
    assert!(st.r8_cuts >= 1, "the wait asked for a cut");
    assert!(r.cut_requests >= 1, "and the engine was asked for it");
    // The window slides: the publisher reaches the newest FULL.
    auth.move_to(r.tip.common.commit_seq.0);
    for _ in 0..8 {
        pass(&mut r, &fake, &roots);
        r.commit().expect("commit");
        auth.move_to(r.tip.common.commit_seq.0);
    }
    assert!(
        fake.sent().contains(&key),
        "it goes once no root hints into it"
    );
}
