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

/// Passes the collector finished.
fn passes_of(v: &Vol) -> u64 {
    lunix_iface::gc::Collector::stats(&v.gc).passes
}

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

/// The pack twin of `remote_first_then_local` (M17 carry: the order of
/// `delete_pack` was untested): a condemned map pack is queued for the bucket
/// first, its local file stays while the DELETE is queued, an ambiguous result
/// leaves it too, and only the confirmed result unlinks it.
#[test]
fn a_pack_goes_from_the_bucket_first_and_from_disk_after_the_result() {
    use lunix_gc::remote::queue::key_of;
    let (mut v, fake) = remote_vol(4);
    let _ = dead_segment(&mut v);
    let queued_pack = |fake: &Fake| fake.queued().into_iter().find(|k| k.starts_with("map/"));
    assert!(
        until(&mut v, 12, |_| queued_pack(&fake).is_some()),
        "state exists: a dead map pack is queued for the bucket"
    );
    let key = queued_pack(&fake).expect("a queued pack key");
    let pack = v
        .packs()
        .into_iter()
        .find(|p| key_of(ObjectRef::Pack(*p)).expect("key").as_str() == key)
        .expect("state exists: the queued pack has a local file");
    assert!(v.gc.condemned().contains(&ObjectRef::Pack(pack)));
    // Queued, not deleted: the local file stays (the bucket goes first).
    assert!(v.packs().contains(&pack), "the file stays while queued");
    assert!(fake.sent().is_empty(), "nothing is on the wire yet");
    // An ambiguous result is no confirmation: the file stays.
    fake.put_in_bucket(&key);
    assert!(fake.pump_where(Policy::Ambiguous, |k| k == key) >= 1);
    v.step().expect("stage C");
    assert!(
        v.packs().contains(&pack),
        "no local unlink after an ambiguous result"
    );
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    assert!(v.packs().contains(&pack), "the file stays while re-queued");
    // The confirmed result: the DELETE was sent, then the next step unlinks.
    assert!(fake.pump_where(Policy::Deleted, |k| k == key) >= 1);
    assert!(fake.sent().contains(&key));
    assert!(v.packs().contains(&pack), "the file waits for the step");
    v.step().expect("stage C");
    assert!(
        !v.packs().contains(&pack),
        "the pack is unlinked after the result"
    );
    assert!(!v.gc.condemned().contains(&ObjectRef::Pack(pack)));
}

/// M17 carry (`runs_without_local_file`): an index run that only the bucket
/// holds is not in the local index, so no list of the collector names it and
/// no pass of this host condemns, queues or deletes it, whatever its age. This
/// pins the behaviour (a known leak, `docs/reference/gc.md`); the run sweep of
/// `lunix_gc::remote::runs` is not wired to a bucket listing.
#[test]
fn a_run_only_the_bucket_holds_is_never_condemned_by_a_pass() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let stray = format!("index/{:016x}", 0x7fff_0001u64);
    fake.put_in_bucket(&stray);
    let seg = seg_key(dead);
    fake.put_in_bucket(&seg);
    let before = passes_of(&v);
    // The control: the same passes do collect the dead segment, so the passes
    // ran long enough (past both graces) for a stray run to be condemned.
    assert!(
        until(&mut v, 12, |_| fake.queued().contains(&seg)),
        "state exists: a dead segment is queued by these passes"
    );
    for _ in 0..8 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    assert!(passes_of(&v) > before, "state exists: passes ran");
    assert!(
        fake.in_bucket(&stray),
        "the stray run is still in the bucket"
    );
    assert!(
        !fake.sent().contains(&stray) && !fake.queued().contains(&stray),
        "no DELETE was queued or sent for it"
    );
    assert!(
        v.gc.condemned()
            .iter()
            .all(|o| !matches!(o, ObjectRef::Run(r) if r.raw() == 0x7fff_0001)),
        "it never entered the condemned list"
    );
}

/// One drain of the volume's own collector, as the stop makes it.
fn drain(v: &mut Vol) -> lunix_iface::Result<()> {
    use lunix_iface::gc::Collector;
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = remote_common::with_view(v, |view| gc.drain_remote(view));
    v.gc = gc;
    r
}

/// M16 carry (dirty map at the stop): a drain that finds the map ahead of the
/// tip (the stop came during a cut) is refused before it touches anything: the
/// result stays at the reaper, the file stays, the entry stays listed and the
/// persisted list is what it was. The next drain, after the cut, settles it.
#[test]
fn a_drain_with_the_map_ahead_of_the_tip_changes_nothing_and_the_next_one_settles() {
    use lunix_iface::map::ChunkNo;
    use lunix_iface::store::GcStateStore;
    use lunix_iface::ErrorKind;
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let (key, obj) = (seg_key(dead), ObjectRef::Segment(dead));
    fake.put_in_bucket(&key);
    assert!(
        until(&mut v, 8, |_| fake.queued().contains(&key)),
        "state exists: the dead segment is queued"
    );
    assert!(fake.pump(Policy::Deleted) >= 1, "state exists: a result");
    let listed = v.store.load_condemned().expect("the list loads");
    assert!(listed.is_some(), "state exists: a list was persisted");
    // The map moves ahead of the tip: a write the cut has not sealed yet.
    let e = v.map.get(ChunkNo(0)).expect("get").expect("mapped");
    let mut txn = v.map.begin_update().expect("update");
    txn.set(ChunkNo(1), e).expect("set");
    txn.commit().expect("commit");
    assert!(
        v.map.dirty_leaf_count() > 0,
        "state exists: the map is dirty"
    );
    let passes = passes_of(&v);
    let err = drain(&mut v).expect_err("a drain over a dirty map");
    assert_eq!(err.kind(), ErrorKind::Invalid, "{err}");
    assert!(v.segments().contains(&dead), "the file stays");
    assert!(v.gc.condemned().contains(&obj), "the entry stays listed");
    assert_eq!(
        v.store.load_condemned().expect("the list loads"),
        listed,
        "the persisted list is what it was"
    );
    assert_eq!(passes_of(&v), passes, "no pass ran");
    // The cut seals the map; the next drain applies the waiting result.
    v.commit().expect("the cut");
    assert_eq!(
        v.map.dirty_leaf_count(),
        0,
        "state exists: the cut sealed it"
    );
    drain(&mut v).expect("a drain over the sealed map");
    assert!(!v.segments().contains(&dead), "the file of {key} is gone");
    assert!(!v.gc.condemned().contains(&obj), "the entry left the list");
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
        "the abort set the cancel flag of the queued key"
    );
    // The flag is no answer: the key's own result is (M1).
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    assert!(fake.sent().is_empty(), "nothing was sent");
    assert!(v.gc.remote_stats().expect("stats").unsent_cancel >= 1);
    assert!(v.segments().contains(&dead), "the local file stays");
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
    fake.pump(Policy::Unsent); // no key is queued any more
    v.step().expect("stage C");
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
    let stats = v.gc.remote_stats().expect("stats");
    assert_eq!((stats.gone_confirmed, stats.repair_lost), (1, 0));
    assert!(
        fake.settled_elsewhere().contains(&seg_key(dead)),
        "RC14: the reaper is told the key was closed elsewhere"
    );
}

#[test]
fn unlisted_segment_confirm_gone_200_rerecords() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| !v.gc.condemned().is_empty()));
    fake.pump(Policy::Unsent); // no key is queued any more
    v.step().expect("stage C");
    SegmentStore::delete(&v.store, dead).expect("unlink");
    pass(&mut v);
    fake.set_head(dead, HeadAnswer::Present);
    pass(&mut v);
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
    assert!(until(&mut v, 14, |_| !commit_keys(&fake).is_empty()));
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
    assert!(until(&mut v, 14, |_| {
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
        if point.starts_with("gc.remote.repair.") {
            continue; // a plain delete never reaches them: remote_crash.rs
        }
        let (mut v, fake) = remote_vol(4);
        let _ = dead_segment(&mut v);
        let tip = v.tip.common.commit_seq;
        fake.set_window(Some(WindowFacts {
            authority_tip: tip,
            floor: tip,
        }));
        fake.mirror_commits();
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
        // Converged (S6): every object whose DELETE was sent is gone locally
        // and no condemned entry is left for an object that is gone from
        // both sides.
        let now = local_keys(&v);
        for sent_key in fake.sent() {
            assert!(
                !now.contains(&sent_key),
                "{point}: {sent_key} was sent and is still here"
            );
        }
        assert!(now.len() < before.len(), "{point}: something was deleted");
        for o in v.gc.condemned() {
            let key = match o {
                ObjectRef::Segment(s) => seg_key(s),
                ObjectRef::Commit(c) => format!("commits/{:016x}", c.0),
                ObjectRef::Pack(_) | ObjectRef::Run(_) => continue,
            };
            assert!(
                now.contains(&key),
                "{point}: {key} is condemned but gone from both sides"
            );
        }
    }
}

/// R8, FZ-R3, P5: a retained root that still hints into a dead segment holds
/// its remote delete (phase 1 would delete it), and the wait asks for a cut.
#[test]
fn stale_hint_blocks_remote_delete() {
    r8_script_check();
}

/// `r8_deferral_requests_cuts_until_window_slides` (plan name): the same
/// scenario, read for the cuts it asks for.
#[test]
fn r8_deferral_requests_cuts_until_window_slides() {
    r8_script_check();
}

fn r8_script_check() {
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
    assert!(r.cut_requests >= 1, "and the engine was asked for it");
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
    assert!(!urgent(&mut v, u64::MAX / 2)
        .expect("urgent")
        .moved
        .is_empty());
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

fn pin_commit(v: &Vol, kind: lunix_iface::store::PinKind, seqs: &[u64]) {
    use lunix_iface::store::PinRoot;
    v.store.set_pins(
        seqs.iter()
            .map(|&n| PinRoot {
                kind,
                name: CommitSeq(n).to_string(),
                commit_seq: CommitSeq(n),
                deadline: None,
            })
            .collect(),
    );
}

/// M1, S2, design 5.1: a cancel flag is no answer. A key whose request is
/// already on the wire settles `Deleted`; an un-condemn that raced it is an
/// integrity event and the local copy and the entry stay (Scenarios 1 and 3
/// of review 47).
#[test]
fn cancel_that_loses_the_race_is_an_integrity_event() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.put_on_wire();
    // The first FULL names the segment again: the next mark finds it live.
    pin_commit(&v, lunix_iface::store::PinKind::Snapshot, &[1]);
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(fake.cancels() >= 1, "the un-condemn set the flag");
    assert!(
        v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "the un-condemn waits for the key's result"
    );
    assert!(v.gc.remote_stats().expect("stats").uncondemn_after_send == 0);
    fake.pump(Policy::Deleted); // the request was already out
    v.step().expect("stage C");
    assert!(v.gc.remote_stats().expect("stats").uncondemn_after_send >= 1);
    assert!(
        v.segments().contains(&dead) && !fake.unlinked().contains(&dead.raw()),
        "the local copy of an object found referenced is kept"
    );
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    assert!(
        !fake.unlinked().is_empty(),
        "the other dead segments were finished: the rig is alive"
    );
}

/// M1: a cancel that wins settles `Unsent(Cancelled)`; only then is the object
/// un-condemned, and nothing was sent.
#[test]
fn a_cancel_that_wins_lets_the_next_mark_uncondemn() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    pin_commit(&v, lunix_iface::store::PinKind::Snapshot, &[1]);
    pass(&mut v);
    assert!(
        v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "waits for the result"
    );
    fake.pump(Policy::Deleted); // the flag was first: Unsent(Cancelled)
    v.step().expect("stage C");
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(!fake.sent().contains(&key), "nothing was sent");
    assert!(
        !v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "un-condemned"
    );
    assert_eq!(v.gc.remote_stats().expect("stats").uncondemn_after_send, 0);
}

/// A half that forwards to the rig's and answers whether a mark stands.
struct Marked {
    inner: Arc<lunix_gc::remote::half::RemoteGc>,
    stands: std::sync::atomic::AtomicBool,
    /// What the collector published of its own counters.
    counts: std::sync::Mutex<lunix_gc::remote::ports::CollectorCounts>,
}

impl lunix_gc::remote::ports::RemoteHalf for Marked {
    fn config(&self) -> lunix_gc::remote::config::RemoteConfig {
        self.inner.config()
    }
    fn source_reads(&self) -> Arc<dyn lunix_gc::remote::ports::SourceReads> {
        self.inner.source_reads()
    }
    fn verify_source_ids(&self) -> bool {
        self.inner.verify_source_ids()
    }
    fn authority(&self) -> Authority {
        self.inner.authority()
    }
    fn orphan_rule(
        &self,
        m: lunix_gc::remote::epoch::HighWaterMark,
    ) -> Option<lunix_gc::remote::epoch::OrphanRule> {
        self.inner.orphan_rule(m)
    }
    fn admit(
        &self,
        o: ObjectRef,
        i: &lunix_gc::remote::gate::Inputs,
    ) -> lunix_gc::remote::ports::Admit {
        self.inner.admit(o, i)
    }
    fn token_epoch(&self) -> lunix_format::Epoch {
        self.inner.token_epoch()
    }
    fn mark_start(&self, s: Duration) -> lunix_gc::remote::vouch::MarkStart {
        self.inner.mark_start(s)
    }
    fn window(&self) -> Option<WindowFacts> {
        self.inner.window()
    }
    fn commits_listed(&self) -> bool {
        self.inner.commits_listed()
    }
    fn kinds_closed(&self) -> bool {
        self.inner.kinds_closed()
    }
    fn commit_kind(&self, s: CommitSeq) -> lunix_gc::remote::ports::KindAnswer {
        self.inner.commit_kind(s)
    }
    fn forget_commit(&self, s: CommitSeq) {
        self.inner.forget_commit(s);
    }
    fn cancel(&self, o: ObjectRef) {
        self.inner.cancel(o);
    }
    fn settled_elsewhere(&self, o: ObjectRef) {
        self.inner.settled_elsewhere(o);
    }
    fn drain(&self) -> Vec<lunix_gc::remote::ports::Drained> {
        self.inner.drain()
    }
    fn finish_segment(&self, s: lunix_format::SegId) -> lunix_iface::Result<u64> {
        self.inner.finish_segment(s)
    }
    fn mark_stands(&self, _o: ObjectRef) -> bool {
        self.stands.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn collector_counts(&self, c: lunix_gc::remote::ports::CollectorCounts) {
        *self.counts.lock().expect("counts") = c;
    }
    fn clear_mark(&self, o: ObjectRef) -> bool {
        self.inner.clear_mark(o)
    }
    fn confirm_gone(&self, s: lunix_format::SegId) -> lunix_gc::remote::ports::Gone {
        self.inner.confirm_gone(s)
    }
    fn forget_scanned(&self, o: ObjectRef) {
        self.inner.forget_scanned(o);
    }
    fn repair(
        &self,
        obj: lunix_gc::ObjectRef,
        gen: lunix_gc::remote::ports::Gen,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        self.inner.repair(obj, gen, not_before)
    }
    fn head_object(
        &self,
        obj: lunix_gc::ObjectRef,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        self.inner.head_object(obj, not_before)
    }
    fn repair_floor(&self) -> std::time::Duration {
        self.inner.repair_floor()
    }
    fn upload_floor(&self, bytes: u64) -> std::time::Duration {
        self.inner.upload_floor(bytes)
    }
    fn stats(&self) -> lunix_gc::remote::ports::RemoteStats {
        self.inner.stats()
    }
}

/// Fable m16h STOP (a): an object un-condemned while the tier's delete mark of
/// it stands is counted (the mark is never cleared there: the DELETE of an
/// earlier life may have landed). The same un-condemn with no mark counts
/// nothing.
#[test]
fn an_uncondemn_that_leaves_the_tier_mark_is_counted() {
    for stands in [false, true] {
        let (mut v, fake) = remote_vol(4);
        let half = Arc::new(Marked {
            inner: Arc::new(half_over(&fake, Duration::ZERO)),
            stands: std::sync::atomic::AtomicBool::new(stands),
            counts: std::sync::Mutex::new(Default::default()),
        });
        v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(half.clone());
        let dead = dead_segment(&mut v);
        let key = seg_key(dead);
        assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
        pin_commit(&v, lunix_iface::store::PinKind::Snapshot, &[1]);
        pass(&mut v);
        fake.pump(Policy::Deleted); // the flag was first: Unsent(Cancelled)
        v.step().expect("stage C");
        for _ in 0..3 {
            pass(&mut v);
        }
        assert!(
            !v.gc.condemned().contains(&ObjectRef::Segment(dead)),
            "state exists: the object was un-condemned (mark stands: {stands})"
        );
        let counted = v.gc.remote_stats().expect("stats").uncondemned_marked;
        assert_eq!(
            counted >= 1,
            stands,
            "counted {counted}, mark stands: {stands}"
        );
        assert!(stands || counted == 0, "no mark, no count");
        assert_eq!(
            half.counts.lock().expect("counts").uncondemned_marked,
            counted,
            "the count reaches the half"
        );
    }
}

/// M1 scenario 2, O10: an abort and a restarted pass in one call do not
/// submit the key a second time. Its real result is not dropped (S4, M17 A1):
/// the DELETE landed but the verdict was withdrawn, so the local file stays as
/// the last copy; a later fresh `Delete` verdict sends the key again, the
/// bucket answers 404 (`AlreadyGone`) and only then does the local half
/// finish.
#[test]
fn a_cancelled_key_is_not_resubmitted_before_its_result_is_drained() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.put_on_wire();
    urgent(&mut v, 1).expect("urgent");
    assert_eq!(
        fake.queued().iter().filter(|k| **k == key).count(),
        1,
        "one submit of the key"
    );
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    assert!(
        !fake.unlinked().contains(&dead.raw()),
        "a landed key whose verdict was withdrawn keeps its local copy"
    );
    assert!(
        v.segments().contains(&dead) && v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "the file and the entry stay"
    );
    // A fresh `Delete` verdict sends the key again; the bucket has no copy.
    assert!(
        until(&mut v, 8, |_| fake.queued().contains(&key)),
        "decided Delete again and sent again"
    );
    fake.pump(Policy::AlreadyGone);
    v.step().expect("stage C");
    assert!(
        fake.unlinked().contains(&dead.raw()),
        "the local half finishes after the 404"
    );
    assert!(!v.gc.condemned().contains(&ObjectRef::Segment(dead)));
}

/// S4: an abort sets every flag before it waits for anything (it does not
/// wait at all).
#[test]
fn abort_sets_every_flag_before_any_wait() {
    let (mut v, fake) = remote_vol(4);
    let _ = dead_segment(&mut v);
    assert!(until(&mut v, 8, |_| fake.queued().len() >= 3));
    let queued = fake.queued().len() as u64;
    urgent(&mut v, 1).expect("urgent");
    assert_eq!(fake.cancels(), queued, "every queued key was flagged");
}

/// S5: a verdict that is not `Delete` binds the queued key too.
#[test]
fn a_deferral_cancels_the_queued_key() {
    let (mut v, fake) = commit_vol();
    assert!(until(&mut v, 14, |_| !commit_keys(&fake).is_empty()));
    fake.set_window(None); // the commit rule now waits
    for _ in 0..2 {
        pass(&mut v);
    }
    assert!(fake.cancels() >= 1, "the deferral set the flag");
    fake.pump(Policy::Deleted);
    assert!(
        fake.sent().iter().all(|k| !k.starts_with("commits/")),
        "the cancelled commit key was not sent"
    );
}

/// S1: a local half that fails does not lose the other drained results.
#[test]
fn a_failing_local_unlink_does_not_lose_other_results() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |_| fake.queued().len() >= 3));
    fake.fail_unlink(dead, true);
    fake.pump(Policy::Deleted);
    v.step()
        .expect("a failing local half does not fail the step (N15)");
    assert!(
        fake.unlinked().len() >= 2,
        "the other results were finished: {:?}",
        fake.unlinked()
    );
    fake.fail_unlink(dead, false);
    v.step().expect("the failed one is retried");
    assert!(fake.unlinked().contains(&dead.raw()));
    assert!(!v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    // S11: it was not sent a second time meanwhile.
    let key = seg_key(dead);
    assert_eq!(fake.sent().iter().filter(|k| **k == key).count(), 1);
}

/// S11: an object whose local half is pending is not admitted again.
#[test]
fn an_object_awaiting_its_local_half_is_not_admitted_again() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.fail_unlink(dead, true);
    fake.pump(Policy::Deleted);
    for _ in 0..4 {
        v.clock.advance(Duration::from_secs(300));
        for _ in 0..60 {
            if v.step().is_err() {
                break; // the failing unlink is retried at every step
            }
            v.clock.advance(STEP);
        }
    }
    assert!(!fake.queued().contains(&key), "no second submit");
    assert_eq!(fake.sent().iter().filter(|k| **k == key).count(), 1);
}

/// S2: the `Gone` branch asks no HEAD while the reaper holds the key.
#[test]
fn gone_branch_waits_for_a_queued_key() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    SegmentStore::delete(&v.store, dead).expect("unlink");
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(
        !fake.head_requests().contains(&dead.raw()),
        "no HEAD for a queued key"
    );
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
}

/// S7: a pack, run or commit with no listing is not recorded as deleted.
#[test]
fn unlisted_bucket_only_pack_is_not_recorded_as_deleted() {
    use lunix_iface::store::PackStore;
    let (mut v, fake) = remote_vol(4);
    let _ = dead_segment(&mut v);
    // Hold the packs: with no verdict `Delete` they are condemned first.
    fake.set_authority(Authority::NoToken);
    assert!(until(&mut v, 8, |v| v
        .gc
        .condemned()
        .iter()
        .any(|o| matches!(o, ObjectRef::Pack(_)))));
    let pack =
        v.gc.condemned()
            .into_iter()
            .find_map(|o| match o {
                ObjectRef::Pack(p) => Some(p),
                _ => None,
            })
            .expect("a condemned pack");
    PackStore::delete_pack(&v.store, pack).expect("unlist");
    pass(&mut v);
    assert!(
        !v.gc.condemned().contains(&ObjectRef::Pack(pack)),
        "dropped from the list"
    );
    assert!(v.gc.remote_stats().expect("stats").unlisted_dropped >= 1);
    assert!(fake.sent().iter().all(|k| !k.starts_with("map/")));
}

/// M2: the kind reads never answer (a bucket that is down): the collector
/// only asks, never waits, and no commit is deleted.
#[test]
fn no_bucket_read_under_the_step() {
    let (mut v, fake) = commit_vol();
    fake.mute_kinds(true);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(
        !fake.take_kind_requests().is_empty(),
        "the kinds were asked for"
    );
    assert!(commit_keys(&fake).is_empty());
    assert!(fake.sent().iter().all(|k| !k.starts_with("commits/")));
    fake.mute_kinds(false);
    assert!(until(&mut v, 14, |_| !commit_keys(&fake).is_empty()));
}

/// M2: after the first failed kind read no further kind is asked for in that
/// mark.
#[test]
fn a_kind_read_error_stops_the_probing() {
    let (mut v, fake) = commit_vol();
    fake.fail_kind(1, true);
    pass(&mut v); // asks for every kind
    let first = fake.take_kind_requests();
    assert!(first.len() >= 3, "state exists: {first:?}");
    // The marks of that pass took seq 0 and met the failure of seq 1: the
    // answers of the commits above it were not even taken.
    assert!(
        fake.kinds_unread() > 0,
        "the probing stopped at the failure"
    );
    pass(&mut v);
    assert!(
        fake.take_kind_requests().iter().all(|&s| s <= 1),
        "nothing above the failed commit is asked for"
    );
    assert!(commit_keys(&fake).is_empty());
}

/// M3, design 9: with the index below the token's epoch nothing is sent; with
/// the scope the token's, the object goes.
#[test]
fn admit_waits_while_the_index_scope_is_not_the_tokens() {
    let (mut v, fake) = remote_common::remote_vol_scope0(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    for _ in 0..6 {
        pass(&mut v);
    }
    assert!(
        fake.queued().is_empty() && fake.sent().is_empty(),
        "scope 0 sends nothing"
    );
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    lunix_iface::index::ChunkIndex::set_dedup_scope(&*v.index, 1);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
}

/// S9: a dead worker is reported once and keeps every object listed.
#[test]
fn a_closed_reaper_is_counted_and_keeps_objects_listed() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    fake.fail_submit(Some(SubmitFail::Closed));
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(v.gc.remote_stats().expect("stats").reaper_closed >= 1);
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    assert!(fake.queued().is_empty());
}

/// S8: a `commits/` scan that ends during the mark allows no commit delete in
/// that mark; the window is read once per mark.
#[test]
fn a_scan_that_ends_during_the_mark_allows_no_commit_delete() {
    let (mut v, fake) = commit_vol();
    // The scan ends between the start of each mark and its first unit.
    fake.script_listed(&[true, false, true, false]);
    pass(&mut v);
    assert!(
        fake.take_kind_requests().is_empty(),
        "no verdict, no kind read"
    );
    assert!(commit_keys(&fake).is_empty());
    assert!(until(&mut v, 14, |_| !commit_keys(&fake).is_empty()));
}

#[test]
fn the_window_is_the_marks_own_read() {
    let (mut v, fake) = commit_vol();
    pass(&mut v);
    pass(&mut v);
    let marks = v.gc.status().mark.marks;
    assert!(marks >= 2, "state exists: {marks}");
    assert_eq!(
        fake.window_reads(),
        marks,
        "one read per mark, none at its end"
    );
}

/// S6: a commit that is local but not in the bucket is deleted locally with
/// no request.
#[test]
fn a_commit_gone_from_the_bucket_is_deleted_locally() {
    use lunix_iface::store::CommitStore;
    let (mut v, fake) = commit_vol();
    fake.mirror_commits();
    fake.drop_from_bucket(1);
    for _ in 0..30 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    let local: Vec<u64> = CommitStore::list(&v.store)
        .expect("list")
        .into_iter()
        .map(|c| c.seq.0)
        .collect();
    assert!(!local.contains(&1), "deleted locally: {local:?}");
    assert!(
        !fake.sent().contains(&"commits/0000000000000001".to_owned()),
        "no request for it"
    );
    assert!(
        fake.sent().iter().any(|k| k.starts_with("commits/")),
        "the others went"
    );
}

/// The window floor is the binding floor: a commit at or above it stays
/// whatever the local floor says.
#[test]
fn the_window_floor_is_the_binding_floor() {
    let (mut v, fake) = commit_vol();
    let tip = v.tip.common.commit_seq;
    fake.set_window(Some(WindowFacts {
        authority_tip: tip,
        floor: CommitSeq(3),
    }));
    for _ in 0..30 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    let seqs: Vec<u64> = fake
        .sent()
        .iter()
        .filter_map(|k| k.strip_prefix("commits/"))
        .map(|h| u64::from_str_radix(h, 16).expect("hex"))
        .collect();
    assert!(!seqs.is_empty(), "state exists");
    assert!(
        seqs.iter().all(|&s| s < 3),
        "only below the window floor: {seqs:?}"
    );
}

/// C7 end to end: the newest CONFIG at or below the authority tip stays, and
/// a bucket that does not show it as a CONFIG holds every commit delete.
#[test]
fn latest_config_kept_below_floor() {
    use lunix_format::commit::CommitKind;
    use lunix_gc::remote::commits::Probe;
    let run = |bucket_says_config: bool| -> Vec<u64> {
        let (mut v, fake) = commit_vol();
        if bucket_says_config {
            fake.set_kind(2, Probe::Kind(CommitKind::Config));
        }
        for _ in 0..30 {
            v.clock.advance(Duration::from_secs(300));
            remote_common::pass_cfg(&mut v, Some(CommitSeq(2)), STEP);
            fake.pump(Policy::Deleted);
        }
        fake.sent()
            .iter()
            .filter_map(|k| k.strip_prefix("commits/"))
            .map(|h| u64::from_str_radix(h, 16).expect("hex"))
            .collect()
    };
    let agreed = run(true);
    assert!(
        agreed.contains(&0) && agreed.contains(&1),
        "state exists: {agreed:?}"
    );
    assert!(!agreed.contains(&2), "the newest CONFIG stays: {agreed:?}");
    let disagreed = run(false);
    assert!(
        disagreed.is_empty(),
        "an anchor the bucket does not confirm holds everything: {disagreed:?}"
    );
}

fn named_script(v: &mut Vol) -> Vec<lunix_format::SegId> {
    let mut segs = Vec::new();
    for seed in 1..=8 {
        v.write(0, 500 + seed);
        v.commit().expect("commit");
        segs.push(v.hint(0).seg);
    }
    segs
}

fn never_deletes_pinned(kind: lunix_iface::store::PinKind) {
    // Control: unpinned, the old segments go.
    let (mut c, cf) = remote_vol(4);
    let segs = named_script(&mut c);
    for _ in 0..10 {
        pass(&mut c);
    }
    assert!(
        segs[..4].iter().any(|s| cf.queued().contains(&seg_key(*s))),
        "control: unpinned FULLs' segments are queued"
    );
    // Six FULLs pinned (`retain_last` is 2): what they name stays.
    let (mut v, fake) = remote_vol(4);
    let segs = named_script(&mut v);
    pin_commit(&v, kind, &[1, 2, 3, 4, 5, 6]);
    for _ in 0..10 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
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

#[test]
fn never_deletes_unpublished_named() {
    never_deletes_pinned(lunix_iface::store::PinKind::Unpublished);
}

#[test]
fn never_deletes_named_by_window() {
    never_deletes_pinned(lunix_iface::store::PinKind::AuthorityWindow);
}

/// N15: one local half that keeps failing stops neither the step, nor the
/// urgent pass, nor the ladder's expedited pass: each runs its units, and the
/// failure is counted.
#[test]
fn a_failing_local_half_does_not_stop_the_pass() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |_| fake.queued().len() >= 3));
    fake.fail_unlink(dead, true);
    fake.pump(Policy::Deleted);
    v.step().expect("the step");
    assert!(
        v.gc.remote_stats().expect("stats").local_half_failed >= 1,
        "the failure is counted"
    );
    let passes = passes_of(&v);
    urgent(&mut v, 1).expect("the urgent pass runs its units");
    assert!(passes_of(&v) > passes, "the urgent pass ran a whole pass");
    let passes = passes_of(&v);
    for _ in 0..200 {
        v.clock.advance(STEP);
        let p = remote_common::expedite(&mut v, 1).expect("the expedited pass");
        if p.done && passes_of(&v) > passes {
            break;
        }
    }
    assert!(
        passes_of(&v) > passes,
        "the expedited pass ran a whole pass"
    );
    assert!(
        !fake.unlinked().contains(&dead.raw()),
        "the failing one is still waiting"
    );
}

/// S13: an object that a mark finds referenced while its local half is
/// pending is an integrity event: the bucket copy is gone, so the local copy
/// is the last and is never unlinked, and the event is counted once.
#[test]
fn found_referenced_while_the_local_half_waits_keeps_the_local_copy() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.fail_unlink(dead, true);
    // Only this key: the pack that names it must stay for the pinned mark.
    fake.pump_where(Policy::Deleted, |k| k == key);
    drop(v.step()); // the local half fails and waits
    pin_commit(&v, lunix_iface::store::PinKind::Snapshot, &[1]);
    for _ in 0..4 {
        pass(&mut v);
    }
    fake.fail_unlink(dead, false);
    for _ in 0..3 {
        v.step().expect("a step after the disk recovered");
    }
    assert_eq!(
        v.gc.remote_stats().expect("stats").uncondemn_after_send,
        1,
        "one event, counted once however many marks saw it"
    );
    assert!(
        v.segments().contains(&dead) && !fake.unlinked().contains(&dead.raw()),
        "the local copy of an object found referenced is kept"
    );
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
    // What a restart would read: the entry is on the persisted list, so the
    // next life seeds the tier's mark from it (the evictor never takes the
    // last copy).
    let stored = lunix_iface::store::GcStateStore::load_condemned(&v.store)
        .expect("the list loads")
        .expect("a list was stored");
    let list = lunix_gc::condemned::CondemnedList::from_file(&stored).expect("it decodes");
    assert!(
        list.entries.contains_key(&ObjectRef::Segment(dead)),
        "an object moved to ambiguous by S13 left the persisted list"
    );
}

/// N11: a DELETE of unknown outcome whose object a mark finds referenced is
/// counted once per object, not once per pass.
#[test]
fn an_unsettled_delete_found_referenced_is_counted_once_per_object() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.pump_where(Policy::Ambiguous, |k| k == key);
    v.step().expect("stage C");
    pin_commit(&v, lunix_iface::store::PinKind::Snapshot, &[1]);
    for _ in 0..5 {
        pass(&mut v);
    }
    assert_eq!(v.gc.remote_stats().expect("stats").uncondemn_after_send, 1);
    assert!(v.segments().contains(&dead));
}

/// The collector's un-condemn counters reach the half (and so the status):
/// the engine owns the collector, the status reads the half's stats.
#[test]
fn the_uncondemn_counter_is_published_to_the_half() {
    let (mut v, fake) = remote_vol(4);
    let spy = spy_on(&mut v, &fake);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.pump_where(Policy::Ambiguous, |k| k == key);
    v.step().expect("stage C");
    pin_commit(&v, lunix_iface::store::PinKind::Snapshot, &[1]);
    for _ in 0..5 {
        pass(&mut v);
    }
    let published = spy.counts();
    assert_eq!(published.uncondemn_after_send, 1, "{published:?}");
    assert_eq!(
        published.uncondemn_after_send,
        v.gc.remote_stats().expect("stats").uncondemn_after_send,
        "the collector's own and the published figure agree"
    );
}

/// N12: a CONFIG anchor whose kind is still being read asks for another pass,
/// even when every other kind is known.
#[test]
fn a_pending_config_anchor_asks_for_another_pass() {
    let (mut v, fake) = remote_vol(4);
    v.write(0, 800);
    v.commit().expect("commit");
    let tip = v.tip.common.commit_seq;
    // No commit is below a floor: the anchor is the only kind asked for.
    fake.set_window(Some(WindowFacts {
        authority_tip: tip,
        floor: CommitSeq(0),
    }));
    v.clock.advance(Duration::from_secs(300));
    remote_common::pass_cfg(&mut v, Some(tip), STEP);
    assert_eq!(fake.kinds_unread(), 1, "the anchor was asked for");
    v.clock.advance(Duration::from_secs(300));
    remote_common::pass_cfg(&mut v, Some(tip), STEP);
    assert_eq!(fake.kinds_unread(), 0, "a second mark took the answer");
}

/// A volume whose commits are all live (no garbage): only the kinds drive its
/// passes.
fn idle_commit_vol() -> (Vol, std::sync::Arc<Fake>) {
    let (mut v, fake) = remote_vol(4);
    for ci in 0..5 {
        v.write(ci, 700 + ci);
        v.commit().expect("commit");
    }
    let tip = v.tip.common.commit_seq;
    fake.set_window(Some(WindowFacts {
        authority_tip: tip,
        floor: tip,
    }));
    (v, fake)
}

/// A half that forwards to a real one and keeps what the collector publishes
/// of its own counters (`RemoteHalf::collector_counts`).
struct Spy {
    inner: lunix_gc::remote::half::RemoteGc,
    counts: std::sync::Mutex<lunix_gc::remote::ports::CollectorCounts>,
}

impl Spy {
    fn counts(&self) -> lunix_gc::remote::ports::CollectorCounts {
        *self.counts.lock().expect("counts")
    }
}

mod spy_forward {
    use super::Spy;
    use lunix_format::{CommitSeq, SegId};
    use lunix_gc::condemned::ObjectRef;
    use lunix_gc::remote::config::RemoteConfig;
    use lunix_gc::remote::epoch::{HighWaterMark, OrphanRule};
    use lunix_gc::remote::gate::{Authority, Inputs};
    use lunix_gc::remote::ports::{
        Admit, CollectorCounts, Drained, Gone, KindAnswer, RemoteHalf, RemoteStats, SourceReads,
        WindowFacts,
    };
    use lunix_gc::remote::vouch::MarkStart;
    use std::sync::Arc;
    use std::time::Duration;

    impl RemoteHalf for Spy {
        fn config(&self) -> RemoteConfig {
            self.inner.config()
        }
        fn source_reads(&self) -> Arc<dyn SourceReads> {
            self.inner.source_reads()
        }
        fn verify_source_ids(&self) -> bool {
            self.inner.verify_source_ids()
        }
        fn authority(&self) -> Authority {
            self.inner.authority()
        }
        fn orphan_rule(&self, m: HighWaterMark) -> Option<OrphanRule> {
            self.inner.orphan_rule(m)
        }
        fn admit(&self, o: ObjectRef, i: &Inputs) -> Admit {
            self.inner.admit(o, i)
        }
        fn token_epoch(&self) -> lunix_format::Epoch {
            self.inner.token_epoch()
        }
        fn mark_start(&self, s: Duration) -> MarkStart {
            self.inner.mark_start(s)
        }
        fn window(&self) -> Option<WindowFacts> {
            self.inner.window()
        }
        fn commits_listed(&self) -> bool {
            self.inner.commits_listed()
        }
        fn kinds_closed(&self) -> bool {
            self.inner.kinds_closed()
        }
        fn commit_kind(&self, s: CommitSeq) -> KindAnswer {
            self.inner.commit_kind(s)
        }
        fn forget_commit(&self, s: CommitSeq) {
            self.inner.forget_commit(s);
        }
        fn cancel(&self, o: ObjectRef) {
            self.inner.cancel(o);
        }
        fn settled_elsewhere(&self, o: ObjectRef) {
            self.inner.settled_elsewhere(o);
        }
        fn drain(&self) -> Vec<Drained> {
            self.inner.drain()
        }
        fn finish_segment(&self, s: SegId) -> lunix_iface::Result<u64> {
            self.inner.finish_segment(s)
        }
        fn mark_stands(&self, o: ObjectRef) -> bool {
            self.inner.mark_stands(o)
        }
        fn collector_counts(&self, c: CollectorCounts) {
            *self.counts.lock().expect("counts") = c;
        }
        fn clear_mark(&self, o: ObjectRef) -> bool {
            self.inner.clear_mark(o)
        }
        fn confirm_gone(&self, s: SegId) -> Gone {
            self.inner.confirm_gone(s)
        }
        fn forget_scanned(&self, o: ObjectRef) {
            self.inner.forget_scanned(o);
        }
        fn repair(
            &self,
            obj: lunix_gc::ObjectRef,
            gen: lunix_gc::remote::ports::Gen,
            not_before: std::time::Duration,
        ) -> lunix_gc::remote::ports::RepairAnswer {
            self.inner.repair(obj, gen, not_before)
        }
        fn head_object(
            &self,
            obj: lunix_gc::ObjectRef,
            not_before: std::time::Duration,
        ) -> lunix_gc::remote::ports::ObjHead {
            self.inner.head_object(obj, not_before)
        }
        fn repair_floor(&self) -> std::time::Duration {
            self.inner.repair_floor()
        }
        fn upload_floor(&self, bytes: u64) -> std::time::Duration {
            self.inner.upload_floor(bytes)
        }
        fn stats(&self) -> RemoteStats {
            self.inner.stats()
        }
    }
}

/// `v` with a spy half over `fake` in place of its collector's half.
fn spy_on(v: &mut Vol, fake: &Arc<Fake>) -> Arc<Spy> {
    let spy = Arc::new(Spy {
        inner: remote_common::half_over(fake, Duration::ZERO),
        counts: std::sync::Mutex::new(Default::default()),
    });
    v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(spy.clone());
    spy
}

/// S14: a commit-kind thread that is gone is counted, fails the kind and asks
/// for no extra pass: an idle volume does not mark at every interval for ever.
#[test]
fn a_dead_kind_worker_is_reported_once_and_asks_for_no_extra_pass() {
    let (mut v, fake) = idle_commit_vol();
    fake.close_kinds(true);
    // Let the garbage of the commits (old map packs) go first.
    for _ in 0..12 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    assert!(
        v.gc.condemned().is_empty(),
        "state exists: the list is empty"
    );
    assert!(
        v.gc.remote_stats().expect("stats").kinds_closed >= 1,
        "the dead thread was met and counted"
    );
    // Idle: only a kind asked for again could start a pass.
    let before = passes_of(&v);
    for _ in 0..8 {
        pass(&mut v);
    }
    assert_eq!(passes_of(&v), before, "no extra pass for a dead thread");
    assert!(
        commit_keys(&fake).is_empty() && fake.sent().iter().all(|k| !k.starts_with("commits/"))
    );
}

/// The starts of the marks of one idle hour, in 10 s ticks, grouped in
/// retries: the marks within a minute of one another (the ask and the pass
/// that takes its answer) are one retry. Returns the gaps between retries.
fn retry_gaps(v: &mut Vol) -> Vec<Duration> {
    let tick = Duration::from_secs(10);
    let mut seen = passes_of(v);
    let mut starts: Vec<Duration> = Vec::new();
    for _ in 0..360 {
        v.clock.advance(tick);
        pass_with(v, tick);
        let now = passes_of(v);
        if now > seen {
            let at = v.clock.monotonic();
            if starts
                .last()
                .is_none_or(|last| at - *last > Duration::from_secs(60))
            {
                starts.push(at);
            }
            seen = now;
        }
    }
    starts.windows(2).map(|w| w[1] - w[0]).collect()
}

/// RC23 (N17): a commit-kind read that fails at every mark, its thread alive,
/// is asked for again after a pause that doubles up to five minutes, not at
/// every interval: an idle hour costs a handful of retries. A read that works
/// ends the streak, and the next failure starts the pauses over.
#[test]
fn kind_read_failure_backs_off() {
    let (mut v, fake) = idle_commit_vol();
    let spy = spy_on(&mut v, &fake);
    let fail = |on: bool| {
        for seq in 0..=16 {
            fake.fail_kind(seq, on);
        }
    };
    fail(true);
    // Let the garbage of the commits (old map packs) go first.
    for _ in 0..12 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    let gaps = retry_gaps(&mut v);
    assert!(gaps.len() >= 3, "state exists: the retries go on: {gaps:?}");
    let counted = spy.counts().kind_read_backoffs;
    assert!(
        counted >= u64::try_from(gaps.len()).expect("fits"),
        "each put-off retry was published: {counted}"
    );
    assert!(
        gaps.len() <= 14,
        "an idle hour made {} retries",
        gaps.len() + 1
    );
    assert!(
        gaps.iter().all(|g| *g >= Duration::from_secs(290)),
        "the streak is at its cap: {gaps:?}"
    );
    assert!(
        gaps.iter().all(|g| *g <= Duration::from_secs(330)),
        "and never above it: {gaps:?}"
    );
    // The reads work again: every kind becomes known, the streak is over.
    fail(false);
    for _ in 0..12 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    assert!(
        v.gc.condemned().is_empty(),
        "state exists: the commits went once their kinds were known"
    );
    // A new commit has an unknown kind; its reads fail from the start.
    v.write(0, 900);
    v.commit().expect("commit");
    let tip = v.tip.common.commit_seq;
    fake.set_window(Some(WindowFacts {
        authority_tip: tip,
        floor: tip,
    }));
    fail(true);
    for _ in 0..12 {
        pass(&mut v);
        fake.pump(Policy::Deleted);
        v.step().expect("stage C");
    }
    let gaps = retry_gaps(&mut v);
    assert!(gaps.len() >= 3, "state exists: {gaps:?}");
    assert!(
        gaps.first().is_some_and(|g| *g < Duration::from_secs(100)),
        "the pause starts small again after a success: {gaps:?}"
    );
    assert!(
        gaps.windows(2)
            .all(|w| w[1] + Duration::from_secs(20) >= w[0]),
        "and grows: {gaps:?}"
    );
    assert!(
        gaps.last().is_some_and(|g| *g >= Duration::from_secs(290)),
        "up to the cap: {gaps:?}"
    );
}

/// S14: the same for the HEAD thread of the `Gone` branch.
#[test]
fn a_dead_head_worker_is_reported_and_keeps_the_object_listed() {
    let (mut v, fake) = remote_vol(4);
    fake.fail_submit(Some(SubmitFail::Busy));
    let dead = dead_segment(&mut v);
    for _ in 0..6 {
        pass(&mut v);
    }
    assert!(
        v.gc.condemned().contains(&ObjectRef::Segment(dead)),
        "state exists"
    );
    SegmentStore::delete(&v.store, dead).expect("unlink");
    fake.close_heads(true);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(v.gc.remote_stats().expect("stats").heads_closed >= 1);
    assert!(fake.head_requests().is_empty());
    assert!(v.gc.condemned().contains(&ObjectRef::Segment(dead)));
}

/// What one byte of a run or pack asks for in the test below: large enough
/// that the small objects of the test volume wait far past the remote grace.
const SPAN_PER_BYTE: Duration = Duration::from_secs(1_000);

/// M17 c19: a run or a map pack may be uploaded in one long multipart upload,
/// so its DELETE waits the upload span of its own size, in the pipelined and
/// the whole pass and in the urgent pass. A segment waits only the remote
/// grace, as before.
#[test]
fn a_run_and_a_pack_wait_the_upload_span_of_their_size() {
    use lunix_gc::remote::queue::key_of;
    use lunix_iface::index::ChunkIndex;
    for (pipeline, urgently) in [(false, false), (true, false), (false, true)] {
        let case = format!("pipeline {pipeline}, urgent {urgently}");
        let (mut v, fake) = remote_vol(4);
        v.cfg.pipeline = pipeline;
        let half = remote_common::half_with_upload(
            &fake,
            Duration::ZERO,
            lunix_format::ObjId::new(1, 1).expect("id"),
            remote_common::config_with_rate(lunix_gc::remote::config::RemoteGetRate::SameAsGc),
            Arc::new(|n| SPAN_PER_BYTE * u32::try_from(n).expect("a small object")),
        );
        v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
        let dead = dead_segment(&mut v);
        let old_run = v.index.all_runs().expect("runs")[0];
        // A new manifest: every older run is dead once no FULL names it.
        let segs: Vec<_> = v.segments().into_iter().filter(|s| *s != dead).collect();
        v.index.rebuild(&segs, &v.store).expect("rebuild");
        for seed in 8..14 {
            v.write(0, seed);
            v.commit().expect("commit");
        }
        let run = ObjectRef::Run(old_run.id);
        let start = v.clock.monotonic();
        assert!(
            until(&mut v, 12, |v| v.gc.condemned().contains(&run)),
            "{case}: state exists: the run is condemned"
        );
        let pack =
            v.gc.condemned()
                .into_iter()
                .find(|o| matches!(o, ObjectRef::Pack(_)))
                .expect("a dead pack is condemned too");
        let ObjectRef::Pack(p) = pack else {
            unreachable!("matched above")
        };
        let pack_bytes = lunix_iface::store::PackRead::list_packs(&v.store)
            .expect("packs")
            .into_iter()
            .find(|x| x.pack == p)
            .expect("the pack's file")
            .size_bytes;
        let spans = [(run, old_run.size_bytes), (pack, pack_bytes)].map(|(o, n)| {
            let span = SPAN_PER_BYTE * u32::try_from(n).expect("small");
            assert!(
                span > REMOTE_GRACE * 4,
                "{case}: state exists: {o:?} of {n} bytes asks for more than the grace"
            );
            (key_of(o).expect("key").as_str().to_owned(), span)
        });
        let first = spans.iter().map(|s| s.1).min().expect("two");
        let last = spans.iter().map(|s| s.1).max().expect("two");
        // One pass of the kind under test after `dt`.
        let turn = |v: &mut Vol, dt: Duration| {
            v.clock.advance(dt);
            if urgently {
                urgent(v, 1).expect("urgent");
            } else {
                // A new tip, so that a whole pass runs too.
                v.write(0, 20);
                v.commit().expect("commit");
                pass(v);
            }
        };
        // Nothing was condemned before `start`: not one of the two may be
        // queued before `start + first`. A few passes up to just short of it.
        let short_of = start + first - Duration::from_secs(10_000);
        assert!(v.clock.monotonic() + REMOTE_GRACE * 4 < short_of, "{case}");
        turn(&mut v, REMOTE_GRACE * 2);
        turn(&mut v, REMOTE_GRACE * 2);
        let rest = short_of - v.clock.monotonic();
        turn(&mut v, rest);
        for (key, _) in &spans {
            assert!(
                !fake.queued().contains(key),
                "{case}: {key} queued early: {:?}",
                fake.queued()
            );
        }
        assert!(
            fake.queued().contains(&seg_key(dead)),
            "{case}: the segment waited only the remote grace: {:?}",
            fake.queued()
        );
        // Every grace started before now; past the longest span both go.
        turn(&mut v, last);
        for _ in 0..4 {
            turn(&mut v, REMOTE_GRACE * 2);
        }
        for (key, _) in &spans {
            assert!(
                fake.queued().contains(key),
                "{case}: {key} not queued after its span: {:?}",
                fake.queued()
            );
        }
    }
}

/// M17 c20: after a restart the list comes from disk, and a run waits the
/// span of the size stored in it. A stored size of 0 is unknown: the run is
/// never deleted, like one with no entry.
#[test]
fn a_loaded_run_waits_the_span_of_its_stored_size_and_zero_bytes_waits_for_ever() {
    use lunix_gc::condemned::CondemnedList;
    use lunix_gc::remote::queue::key_of;
    use lunix_iface::index::ChunkIndex;
    use lunix_iface::store::GcStateStore;
    for zero in [false, true] {
        let case = format!("zero bytes {zero}");
        let (mut v, fake) = remote_vol(4);
        let half = || {
            Arc::new(remote_common::half_with_upload(
                &fake,
                Duration::ZERO,
                lunix_format::ObjId::new(1, 1).expect("id"),
                remote_common::config_with_rate(lunix_gc::remote::config::RemoteGetRate::SameAsGc),
                Arc::new(|n| SPAN_PER_BYTE * u32::try_from(n).expect("a small object")),
            ))
        };
        v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(half());
        let dead = dead_segment(&mut v);
        let old_run = v.index.all_runs().expect("runs")[0];
        let segs: Vec<_> = v.segments().into_iter().filter(|s| *s != dead).collect();
        v.index.rebuild(&segs, &v.store).expect("rebuild");
        for seed in 8..14 {
            v.write(0, seed);
            v.commit().expect("commit");
        }
        let run = ObjectRef::Run(old_run.id);
        assert!(
            until(&mut v, 12, |v| v.gc.condemned().contains(&run)),
            "{case}: state exists: the run is condemned"
        );
        let stored = v.store.load_condemned().expect("loads").expect("a list");
        let mut list = CondemnedList::from_file(&stored).expect("decodes");
        let entry = list.entries.get_mut(&run).expect("the run is listed");
        assert_eq!(entry.bytes, old_run.size_bytes, "{case}: the stored size");
        if zero {
            entry.bytes = 0;
            v.store
                .store_condemned(&list.to_file().expect("encodes"))
                .expect("stores");
        }
        // The restart.
        v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(half());
        let span = SPAN_PER_BYTE * u32::try_from(old_run.size_bytes).expect("small");
        assert!(span > REMOTE_GRACE * 4, "{case}: state exists");
        let key = key_of(run).expect("key").as_str().to_owned();
        let turn = |v: &mut Vol, dt: Duration| {
            v.clock.advance(dt);
            v.write(0, 20);
            v.commit().expect("commit");
            pass(v);
        };
        turn(&mut v, REMOTE_GRACE * 2);
        turn(&mut v, REMOTE_GRACE * 2);
        assert!(
            fake.queued().contains(&seg_key(dead)),
            "{case}: state exists: the loaded segment waited the remote grace"
        );
        assert!(!fake.queued().contains(&key), "{case}: queued early");
        turn(&mut v, span);
        for _ in 0..4 {
            turn(&mut v, REMOTE_GRACE * 2);
        }
        assert_eq!(
            fake.queued().contains(&key),
            !zero,
            "{case}: {:?}",
            fake.queued()
        );
        if zero {
            turn(&mut v, span * 1000);
            turn(&mut v, REMOTE_GRACE * 2);
            assert!(!fake.queued().contains(&key), "{case}: {:?}", fake.queued());
            assert!(v.gc.condemned().contains(&run), "{case}: it stays listed");
        }
    }
}
