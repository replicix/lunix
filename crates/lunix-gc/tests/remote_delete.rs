//! The collector with a remote half (M14 run C2): admit, queue, drain.
//!
//! Every test drives the real `Gc` over the phase 1 volume and fakes of the
//! ports (`remote_common`). A dead object is never sent before every
//! condition of rule 3 holds, and the local half follows only a confirmed
//! result.

mod remote_common;

use std::time::Duration;

use lunix_format::CommitSeq;
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::commits::Probe;
use lunix_gc::remote::gate::Authority;
use lunix_gc::remote::ports::{HeadAnswer, SubmitFail, WindowFacts};
use lunix_iface::clock::Clock;
use lunix_iface::store::SegmentStore;
use remote_common::{
    dead_segment, half_over, pass_with, remote_vol, seg_key, urgent, Fake, Policy, Vol,
    REMOTE_GRACE,
};

const STEP: Duration = Duration::from_secs(100);

/// A pass with time between passes.
fn pass(v: &mut Vol) {
    v.clock.advance(Duration::from_secs(300));
    pass_with(v, STEP);
}

/// Passes until `done` holds, at most `max`.
fn until(v: &mut Vol, max: usize, mut done: impl FnMut(&Vol) -> bool) -> bool {
    for _ in 0..max {
        if done(v) {
            return true;
        }
        pass(v);
    }
    done(v)
}

fn commit_keys(f: &Fake) -> Vec<String> {
    f.queued()
        .into_iter()
        .filter(|k| k.starts_with("commits/"))
        .collect()
}

#[test]
fn remote_first_then_local() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    fake.put_in_bucket(&key);
    assert!(
        until(&mut v, 8, |_| fake.queued().contains(&key)),
        "the dead segment is queued"
    );
    // Queued, not deleted: the file and the list entry stay (R1, C14).
    assert!(v.segments().contains(&dead), "the file stays while queued");
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    assert!(fake.unlinked().is_empty());
    assert!(fake.sent().is_empty());
    // The reaper's result arrives; the next step does the local half.
    assert!(fake.pump(Policy::Deleted) >= 1);
    assert!(fake.sent().contains(&key));
    assert!(!fake.in_bucket(&key));
    v.step().expect("stage C");
    assert!(
        !v.segments().contains(&dead),
        "the file is unlinked after the result"
    );
    assert!(!v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    assert!(fake.unlinked().contains(&dead.raw()));
    assert!(fake.cleared().contains(&ObjectRef::Segment(dead)));
    assert!(fake.forgotten().contains(&ObjectRef::Segment(dead)));
    assert!(v.gc.remote_stats().expect("stats").deleted >= 1);
}

#[test]
fn ambiguous_and_unsent_leave_the_object_listed_and_the_file_in_place() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.pump(Policy::Ambiguous);
    v.step().expect("stage C");
    assert!(v.segments().contains(&dead));
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    assert!(
        fake.unlinked().is_empty(),
        "no local step after an ambiguous result"
    );
    assert!(v.gc.remote_stats().expect("stats").ambiguous >= 1);
    // A later pass decides again from a new mark and sends again.
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.pump(Policy::Unsent);
    v.step().expect("stage C");
    assert!(v.segments().contains(&dead));
    assert!(fake.unlinked().is_empty());
    assert!(v.gc.remote_stats().expect("stats").unsent_fence >= 1);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
}

#[test]
fn no_remote_delete_before_own_epoch_confirmed() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    for a in [Authority::NoToken, Authority::EpochChanged] {
        fake.set_authority(a);
        for _ in 0..4 {
            pass(&mut v);
        }
        assert!(fake.queued().is_empty(), "{a:?}");
        assert!(fake.sent().is_empty());
        assert!(v.segments().contains(&dead));
    }
    assert!(
        !v.gc.condemned().is_empty(),
        "the object is still condemned"
    );
    fake.set_authority(Authority::Confirmed);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
}

#[test]
fn a_mark_that_began_before_the_token_is_no_recheck() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    // The token is confirmed far in the future of every mark so far.
    let late = half_over(&fake, Duration::from_secs(10_000_000));
    v.gc = lunix_gc::Gc::new(std::sync::Arc::new(v.store.clone()), v.cfg)
        .with_remote(std::sync::Arc::new(late));
    for _ in 0..6 {
        pass(&mut v);
    }
    assert!(fake.queued().is_empty());
    assert!(v.segments().contains(&dead));
    // Marks that begin after the confirmation qualify.
    v.clock.advance(Duration::from_secs(20_000_000));
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
}

#[test]
fn the_remote_grace_is_not_shortened_by_pressure() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    {
        use lunix_iface::gc::Collector;
        v.gc.set_pressure(true);
        v.gc.set_segment_grace(Some(Duration::from_secs(1)));
    }
    let mut condemned_at = None;
    let mut queued_at = None;
    for _ in 0..200 {
        v.step().expect("step");
        let now = v.clock.monotonic();
        if condemned_at.is_none() && !v.gc.condemned().is_empty() {
            condemned_at = Some(now);
        }
        if fake.queued().contains(&key) {
            queued_at = Some(now);
            break;
        }
        v.clock.advance(Duration::from_secs(5));
    }
    let (c, q) = (condemned_at.expect("condemned"), queued_at.expect("queued"));
    assert!(q.saturating_sub(c) >= REMOTE_GRACE, "{c:?} {q:?}");
}

#[test]
fn abort_cancels_queued_keys_before_send() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    assert_eq!(fake.cancels(), 0);
    urgent(&mut v, 1).expect("urgent");
    assert!(
        fake.cancels() >= 1,
        "the abort cancelled the queued key first"
    );
    assert!(fake.sent().is_empty(), "nothing was sent");
}

#[test]
fn a_full_queue_and_a_busy_reaper_keep_the_object_listed() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    for f in [SubmitFail::QueueFull, SubmitFail::Busy, SubmitFail::Closed] {
        fake.fail_submit(Some(f));
        for _ in 0..3 {
            pass(&mut v);
        }
        assert!(fake.queued().is_empty(), "{f:?}");
        assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    }
    assert!(v.gc.remote_stats().expect("stats").queue_full >= 1);
    fake.fail_submit(None);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
}

#[test]
fn a_refused_mark_clear_is_asked_again_at_the_next_step() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.refuse_clear(true);
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    assert!(!v.segments().contains(&dead), "the file is unlinked");
    assert!(fake.cleared().is_empty(), "a live token keeps the mark");
    fake.refuse_clear(false);
    v.step().expect("a later step");
    assert!(fake.cleared().contains(&ObjectRef::Segment(dead)));
}

#[test]
fn unlisted_segment_confirm_gone_404_closes() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| !v.gc.condemned().is_empty()));
    // The file leaves every listing before the DELETE is confirmed.
    SegmentStore::delete(&v.store, dead).expect("unlink");
    pass(&mut v);
    assert!(
        fake.head_requests().contains(&dead.raw()),
        "one HEAD is asked"
    );
    assert!(
        v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "pending, not dropped"
    );
    fake.set_head(dead, HeadAnswer::Absent);
    pass(&mut v);
    assert!(!v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    assert!(fake.forgotten().contains(&ObjectRef::Segment(dead)));
    assert_eq!(v.gc.remote_stats().expect("stats").gone_confirmed, 1);
}

#[test]
fn unlisted_segment_confirm_gone_200_rerecords() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| !v.gc.condemned().is_empty()));
    SegmentStore::delete(&v.store, dead).expect("unlink");
    pass(&mut v);
    fake.set_head(dead, HeadAnswer::Present(4096));
    pass(&mut v);
    assert_eq!(fake.rerecorded(), vec![dead.raw()]);
    assert!(
        v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "the entry stays and is judged again"
    );
    assert_eq!(v.gc.remote_stats().expect("stats").gone_rerecorded, 1);
}

/// A volume with commits below the floors and a confirmed window.
fn commit_vol() -> (Vol, std::sync::Arc<Fake>) {
    let (mut v, fake) = remote_vol(4);
    let _ = dead_segment(&mut v);
    let tip = v.tip.common.commit_seq;
    fake.set_window(Some(WindowFacts {
        authority_tip: tip,
        floor: tip,
    }));
    (v, fake)
}

#[test]
fn commits_go_ascending_one_at_a_time() {
    let (mut v, fake) = commit_vol();
    let mut order = Vec::new();
    for _ in 0..40 {
        pass(&mut v);
        let keys = commit_keys(&fake);
        assert!(keys.len() <= 1, "one commit DELETE in flight: {keys:?}");
        if fake.pump(Policy::Deleted) > 0 {
            order.extend(
                fake.sent()
                    .into_iter()
                    .filter(|k| k.starts_with("commits/"))
                    .skip(order.len()),
            );
        }
        v.step().expect("stage C");
    }
    assert!(order.len() >= 2, "commits were deleted: {order:?}");
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted, "ascending");
}

#[test]
fn incomplete_commit_listing_deletes_no_commit() {
    let (mut v, fake) = commit_vol();
    fake.set_listed(false);
    for _ in 0..6 {
        pass(&mut v);
    }
    assert!(
        commit_keys(&fake).is_empty(),
        "no commit key with a partial listing"
    );
    assert!(
        !v.gc
            .condemned()
            .iter()
            .any(|o| matches!(o, ObjectRef::Commit(_))),
        "no commit is condemned either"
    );
    fake.set_listed(true);
    assert!(until(&mut v, 8, |_| !commit_keys(&fake).is_empty()));
}

#[test]
fn no_authority_window_no_commit_delete() {
    let (mut v, fake) = commit_vol();
    fake.set_window(None);
    for _ in 0..6 {
        pass(&mut v);
    }
    assert!(commit_keys(&fake).is_empty());
}

#[test]
fn epoch_commit_is_never_condemned() {
    let (mut v, fake) = commit_vol();
    for seq in 0..8 {
        fake.set_kind(seq, Probe::Kind(lunix_format::commit::CommitKind::Epoch));
    }
    for _ in 0..8 {
        pass(&mut v);
    }
    assert!(commit_keys(&fake).is_empty());
    assert!(!v
        .gc
        .condemned()
        .iter()
        .any(|o| matches!(o, ObjectRef::Commit(_))));
    assert!(fake.sent().iter().all(|k| !k.starts_with("commits/")));
}

#[test]
fn commit_kind_read_from_bucket_not_local() {
    let (mut v, fake) = commit_vol();
    // The local store holds a FULL at seq 1; the bucket's commit 1 is an EPOCH.
    fake.set_kind(1, Probe::Kind(lunix_format::commit::CommitKind::Epoch));
    for _ in 0..10 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    assert!(!fake.sent().contains(&"commits/0000000000000001".to_owned()));
    assert!(
        fake.sent().iter().any(|k| k.starts_with("commits/")),
        "others went"
    );
}

#[test]
fn undecodable_commit_does_not_block_higher_deletes() {
    let (mut v, fake) = commit_vol();
    fake.set_kind(0, Probe::Undecodable);
    for _ in 0..10 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    assert!(!fake.sent().contains(&"commits/0000000000000000".to_owned()));
    assert!(fake.sent().contains(&"commits/0000000000000001".to_owned()));
    assert!(v.gc.remote_stats().expect("stats").commit_kept_undecodable >= 1);
}

#[test]
fn a_kind_read_error_holds_every_higher_commit() {
    let (mut v, fake) = commit_vol();
    fake.fail_kind(0, true);
    for _ in 0..6 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    assert!(
        fake.sent().iter().all(|k| !k.starts_with("commits/")),
        "{:?}",
        fake.sent()
    );
    fake.fail_kind(0, false);
    assert!(until(&mut v, 8, |_| {
        fake.pump(Policy::Deleted);
        fake.sent().contains(&"commits/0000000000000000".to_owned())
    }));
    let _ = CommitSeq(0);
}
