//! The collector with a remote half (M14 run C2): admit, queue, drain.
//!
//! Every test drives the real `Gc` over the phase 1 volume and fakes of the
//! ports (`remote_common`). A dead object is never sent before every
//! condition of rule 3 holds, and the local half follows only a confirmed
//! result.

mod remote_common;

use std::time::Duration;

use lunix_format::CommitSeq;
use std::sync::Arc;

use lunix_gc::condemned::ObjectRef;
use lunix_gc::config::{GcHooks, NoHooks};
use lunix_gc::remote::commits::Probe;
use lunix_gc::remote::gate::Authority;
use lunix_gc::remote::ports::{HeadAnswer, SubmitFail, WindowFacts};
use lunix_gc::Gc;
use lunix_iface::clock::Clock;
use lunix_iface::store::SegmentStore;
use remote_common::{
    dead_segment, half_over, half_with_floor, orphan_segment, pass_with, remote_vol, seg_key,
    urgent, Fake, Policy, Vol, REMOTE_GRACE,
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

/// Stops the collector at one crash point, as a kill would.
struct StopAt(&'static str);

impl GcHooks for StopAt {
    fn crash_at(&self, point: &'static str) -> bool {
        point == self.0
    }
}

fn local_keys(v: &Vol) -> std::collections::BTreeSet<String> {
    use lunix_iface::store::CommitStore;
    let mut keys: std::collections::BTreeSet<String> =
        v.segments().into_iter().map(seg_key).collect();
    keys.extend(
        CommitStore::list(&v.store)
            .expect("commits")
            .into_iter()
            .map(|c| format!("commits/{:016x}", c.seq.0)),
    );
    keys
}

/// Design 12 and R1: killed at each point the collector hits, no object is
/// gone locally unless its DELETE was sent first, and a restarted collector
/// converges.
#[test]
fn remote_first_then_local_at_every_collector_point() {
    for point in lunix_gc::remote::CRASH_POINTS {
        if *point == "gc.remote.after_forget" {
            continue; // the tier prep's point: tests/reap_half.rs and run F
        }
        let (mut v, fake) = remote_vol(4);
        let _ = dead_segment(&mut v);
        let tip = v.tip.common.commit_seq;
        fake.set_window(Some(WindowFacts {
            authority_tip: tip,
            floor: tip,
        }));
        let before = local_keys(&v);
        assert!(
            before.len() >= 8,
            "state exists before the property: {before:?}"
        );
        v.gc = Gc::with_hooks(Arc::new(v.store.clone()), v.cfg, Arc::new(StopAt(point)))
            .with_remote(Arc::new(half_over(&fake, Duration::ZERO)));
        let mut crashed = false;
        for _ in 0..60 {
            v.clock.advance(Duration::from_secs(300));
            let mut r = Ok(());
            for _ in 0..200 {
                match v.step() {
                    Ok(p) if p.done || p.state == lunix_iface::gc::GcState::Idle => break,
                    Ok(_) => v.clock.advance(STEP),
                    Err(e) => {
                        r = Err(e);
                        break;
                    }
                }
            }
            fake.pump(Policy::Deleted);
            if r.is_err() {
                crashed = true;
                break;
            }
        }
        assert!(crashed, "{point} was reached");
        let sent = fake.sent();
        for gone in before.difference(&local_keys(&v)) {
            assert!(
                sent.contains(gone),
                "{point}: {gone} is gone locally and was never sent"
            );
        }
        // A restart: nothing in memory but the list and the files.
        fake.forget_inflight();
        v.gc = Gc::with_hooks(Arc::new(v.store.clone()), v.cfg, Arc::new(NoHooks))
            .with_remote(Arc::new(half_over(&fake, Duration::ZERO)));
        for _ in 0..40 {
            pass(&mut v);
            fake.pump(Policy::Deleted);
            v.step().expect("stage C");
        }
        let sent = fake.sent();
        for gone in before.difference(&local_keys(&v)) {
            assert!(
                sent.contains(gone),
                "{point}: {gone} is gone locally and was never sent"
            );
        }
        assert!(
            local_keys(&v).len() < before.len(),
            "{point}: the restarted collector converges"
        );
    }
}

/// R8, FZ-R3, P5: a retained root that still hints into a dead segment holds
/// its remote delete (phase 1 would delete it), and the wait asks for a cut.
#[test]
fn stale_hint_blocks_remote_delete() {
    fn script(v: &mut Vol) -> lunix_format::SegId {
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
    let (mut r, fake) = remote_vol(8);
    let mut p = Vol::new(8);
    let (sr, sp) = (script(&mut r), script(&mut p));
    let key = seg_key(sr);
    let mut held = false;
    let mut phase1_deleted_first = false;
    for _ in 0..8 {
        pass(&mut r);
        p.passes(1).expect("phase 1 pass");
        let stale = r.gc.remote_stats().expect("stats").deferred_stale_hint;
        if stale > 0 && !fake.queued().contains(&key) {
            held = true;
            phase1_deleted_first |= !p.segments().contains(&sp);
        }
        fake.pump(Policy::Deleted);
        r.commit().expect("commit");
        p.commit().expect("commit");
    }
    let st = r.gc.remote_stats().expect("stats");
    assert!(
        held,
        "a root with a hint into the segment held the remote delete"
    );
    assert!(
        phase1_deleted_first,
        "phase 1 deleted it while the hint stood"
    );
    assert!(st.r8_cuts >= 1, "the wait asked for a cut");
    assert!(
        fake.sent().contains(&key),
        "it goes once no root hints into it"
    );
}

/// R10, rule 5, G9: an unnamed segment above the mark that an earlier owner
/// left goes the normal remote path (condemn, grace, recheck, DELETE); phase 1
/// keeps it for ever.
#[test]
fn orphan_of_earlier_epoch_is_collected_through_the_remote_path() {
    let (mut v, fake) = remote_vol(4);
    let _ = dead_segment(&mut v);
    let orphan = orphan_segment(&v);
    assert!(v.segments().contains(&orphan));
    let key = seg_key(orphan);
    assert!(
        until(&mut v, 8, |_| fake.queued().contains(&key)),
        "the orphan is queued"
    );
    assert!(
        v.segments().contains(&orphan),
        "the file stays until the result"
    );
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    assert!(!v.segments().contains(&orphan));
    // The control: the phase 1 collector keeps it.
    let mut p = Vol::new(4);
    let _ = dead_segment(&mut p);
    let o = orphan_segment(&p);
    p.passes(6).expect("passes");
    assert!(
        p.segments().contains(&o),
        "phase 1 keeps an id above the mark"
    );
}

/// S8, R10: an id the running engine may still be writing (at or above its
/// open floor) is never condemned, whatever its epoch.
#[test]
fn live_flip_inflight_epoch0_output_never_condemned() {
    let (mut v, fake) = remote_vol(4);
    let _ = dead_segment(&mut v);
    let orphan = orphan_segment(&v);
    // An engine whose first id is below the orphan: the orphan is its own.
    let floor = lunix_format::ObjId::new(0, 1).expect("id");
    v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half_with_floor(
        &fake,
        Duration::ZERO,
        floor,
    )));
    let key = seg_key(orphan);
    for _ in 0..8 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
    }
    assert!(!fake.sent().contains(&key) && !fake.queued().contains(&key));
    assert!(!v.gc.condemned().contains(&ObjectRef::Segment(orphan)));
    assert!(v.segments().contains(&orphan));
    assert!(
        fake.sent().iter().any(|k| k.starts_with("segments/")),
        "other dead segments did go: the rig is alive"
    );
}

/// O7, K6, R16: the ledger releases what `unlink_local` freed, once; segments
/// with no local bytes release none.
#[test]
fn ledger_counts_local_bytes_only() {
    use lunix_iface::space::{SpaceGate, SpaceKind};
    let seg_bytes = |v: &Vol| v.space.snapshot().by_kind[SpaceKind::Segments.index()];
    let mut released = [0u64; 2];
    for (i, evicted) in [false, true].into_iter().enumerate() {
        let (mut v, fake) = remote_vol(4);
        let dead = dead_segment(&mut v);
        let all: Vec<_> = v.segments().into_iter().collect();
        if evicted {
            for s in &all {
                fake.set_remote_only(*s);
            }
        }
        let key = seg_key(dead);
        assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
        let before = seg_bytes(&v);
        assert!(before > 0, "state exists before the property");
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
        assert!(
            fake.unlinked().contains(&dead.raw()),
            "the segment was unlinked"
        );
        released[i] = before - seg_bytes(&v);
    }
    assert!(
        released[0] > 0,
        "a local segment releases its bytes: {released:?}"
    );
    assert_eq!(
        released[1], 0,
        "a remote-only segment releases none: {released:?}"
    );
}

/// Rule 3 (e): a lazy index (an import not finished) blocks every remote
/// delete; once it is complete the objects go.
#[test]
fn incomplete_index_blocks_gc() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    lunix_iface::index::ChunkIndex::ensure_pending(&*v.index, &[], &[]).expect("lazy");
    assert_eq!(
        lunix_iface::index::ChunkIndex::mode(&*v.index),
        lunix_iface::index::IndexMode::Lazy
    );
    for _ in 0..6 {
        pass(&mut v);
    }
    assert!(
        fake.queued().is_empty() && fake.sent().is_empty(),
        "a lazy index blocks"
    );
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    lunix_iface::index::ChunkIndex::finish_lazy(&*v.index).expect("finish");
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
}

/// S6: with a half, the urgent pass does not compact while nothing can be
/// freed (no authority window, a lease that is not live); with a window it
/// compacts as in phase 1.
#[test]
fn urgent_pass_does_not_compact_when_nothing_can_be_freed() {
    fn compactable(v: &mut Vol) {
        for ci in 0..5 {
            v.write(ci, 200 + ci);
        }
        v.commit().expect("commit");
        for ci in 2..5 {
            v.discard(ci);
        }
        for _ in 0..4 {
            v.commit().expect("commit");
        }
    }
    // Control: phase 1 compacts in the urgent pass.
    let mut p = Vol::new(8);
    compactable(&mut p);
    let moved = {
        use lunix_iface::gc::Collector;
        let mut gc = std::mem::replace(&mut p.gc, Gc::new(Arc::new(p.store.clone()), p.cfg));
        let r = remote_common::with_view(&p, |view| gc.urgent(view, u64::MAX / 2));
        p.gc = gc;
        r.expect("urgent").moved.len()
    };
    assert!(moved > 0, "the control compacts");
    // Remote, window known and lease live: compacts too.
    let (mut v, fake) = remote_vol(8);
    compactable(&mut v);
    let tip = v.tip.common.commit_seq;
    fake.set_window(Some(WindowFacts {
        authority_tip: tip,
        floor: tip,
    }));
    assert!(!urgent(&mut v, u64::MAX / 2).expect("urgent").moved.is_empty());
    // Remote, no window: nothing can be freed, nothing is compacted.
    let (mut v, fake) = remote_vol(8);
    compactable(&mut v);
    fake.set_window(None);
    assert!(urgent(&mut v, u64::MAX / 2)
        .expect("urgent")
        .moved
        .is_empty());
    // Remote, lease not live: the same.
    let (mut v, fake) = remote_vol(8);
    compactable(&mut v);
    fake.set_window(Some(WindowFacts {
        authority_tip: tip,
        floor: tip,
    }));
    fake.set_authority(Authority::NoToken);
    assert!(urgent(&mut v, u64::MAX / 2)
        .expect("urgent")
        .moved
        .is_empty());
}

/// K4, E-b, FZ-R1: after a complete mark that began after the token, a dedup
/// hit into an earlier-epoch segment the tip hints into (footer confirmed)
/// is allowed; before it, and after a mark that began before the token, it is
/// a miss. The vouch is the whole set of the mark, with the token's epoch as
/// its scope.
#[test]
fn dedup_into_vouched_tip_live_segment_allowed() {
    use lunix_iface::index::ChunkIndex;
    for token_first in [true, false] {
        let (mut v, fake) = remote_vol(4);
        v.write(0, 4_001);
        v.commit().expect("commit");
        let hinted = v.hint(0).seg;
        let id = v.id_of(4_001);
        v.index.set_dedup_scope(1);
        assert!(
            v.index.get_for_dedup(&id).expect("dedup").is_none(),
            "closed before a mark"
        );
        if !token_first {
            let late = half_over(&fake, Duration::from_secs(10_000_000));
            v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(late));
        }
        pass(&mut v);
        let hit = v.index.get_for_dedup(&id).expect("dedup");
        if token_first {
            assert_eq!(
                hit.map(|h| h.hint.seg),
                Some(hinted),
                "vouched by the tip's hint"
            );
        } else {
            assert!(hit.is_none(), "a mark before the token vouches nothing");
        }
    }
}

/// E-b: a scope that is not the token's epoch drops the vouch.
#[test]
fn a_vouch_under_another_scope_is_not_made() {
    use lunix_iface::index::ChunkIndex;
    let (mut v, _fake) = remote_vol(4);
    v.write(0, 4_002);
    v.commit().expect("commit");
    let id = v.id_of(4_002);
    v.index.set_dedup_scope(2); // the token's epoch is 1: the scope is above it
    pass(&mut v);
    assert!(v.index.get_for_dedup(&id).expect("dedup").is_none());
    assert_eq!(v.index.dedup_scope(), 2);
}

/// S2, design 5.1: an un-condemn of an object whose key was cancelled before
/// the send is an ordinary un-condemn; of one whose DELETE settled
/// `Ambiguous` it is an integrity event: the entry and the mark stay.
#[test]
fn uncondemn_after_a_send_is_an_integrity_event_and_before_it_is_not() {
    use lunix_iface::store::{PinKind, PinRoot};
    let pin_first_full = |v: &Vol| {
        v.store.set_pins(vec![PinRoot {
            kind: PinKind::Snapshot,
            name: "first".into(),
            commit_seq: CommitSeq(1),
            deadline: None,
        }]);
    };
    // Before the send: queued, then referenced again by a pin.
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    pin_first_full(&v);
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(fake.cancels() >= 1, "the queued key was cancelled first");
    assert!(
        !v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "un-condemned"
    );
    assert_eq!(v.gc.remote_stats().expect("stats").uncondemn_after_send, 0);
    assert!(fake.sent().is_empty());
    // After an ambiguous send: kept listed, an error counted.
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.pump(Policy::Ambiguous);
    v.step().expect("stage C");
    pin_first_full(&v);
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(
        v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "stays listed"
    );
    assert!(v.segments().contains(&dead));
    assert!(v.gc.remote_stats().expect("stats").uncondemn_after_send >= 1);
}
