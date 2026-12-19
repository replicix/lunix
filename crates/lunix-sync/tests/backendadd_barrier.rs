//! M9 C9, step 5 up to 5a: the barrier on the real engine. The hold stops
//! cuts, the last delta and the mark are made under it, the local commits go
//! to the bucket each confirmed, and every exit before the flip releases the
//! hold with the intent back at `Copying`.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use flip::*;
use lease_common::floor;
use lunix_engine::CommitOutcome;
use lunix_format::{paths, CommitSeq, CryptoMode};
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_s3::Backend;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{
    AddError, BarrierAbort, ClosureGap, IntentStore, LiveSet, LiveSetSource, MemIntentStore, Phase,
    Progress,
};
use lunix_sync::lease::AcquireMode;
use lunix_sync::publish::ObjRef;

fn bucket_commit(backend: &Backend, seq: u64) -> Option<Vec<u8>> {
    let key = backend
        .volume_key(&paths::commit(CommitSeq(seq)))
        .expect("key");
    backend.get(&key, 1 << 24).ok().map(|g| g.body.to_vec())
}

fn bucket_commit_seqs(backend: &Backend) -> Vec<u64> {
    let page = backend.list("commits", None, 1000).expect("list commits");
    let mut out: Vec<u64> = page
        .entries
        .iter()
        .map(|e| {
            let name = e.key.rsplit('/').next().expect("a name");
            u64::from_str_radix(name, 16).expect("a commit number")
        })
        .collect();
    out.sort_unstable();
    out
}

fn is_busy(ctl: &dyn ControlCommits) -> bool {
    matches!(ctl.hold(), Err(e) if e.kind() == ErrorKind::Busy)
}

fn intent_phase(intents: &MemIntentStore) -> Phase {
    intents.load().expect("load").expect("an intent").phase()
}

/// The barrier holds the coordinator, marks the tip, and puts every commit of
/// the chain on the bucket, byte for byte, with nothing above the tip.
#[test]
fn add_barrier_holds_and_puts_the_window_in_every_mode() {
    for mode in all_modes() {
        let (l, mut r) = Local::with_data(mode);
        let host = l.rig.host("a");
        let (mut add, intents) = session(&l, &r, &host);
        let steps = run_barrier(&mut add, &l.eng(&r.engine)).expect("the barrier");
        let Some(&Progress::CommitsPut { tip_n, commits }) = steps.last() else {
            panic!("{mode:?}: {steps:?}");
        };
        let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
        assert_eq!(tip_n, tip.0, "{mode:?}");
        assert!(tip.0 >= 3, "{mode:?}: genesis and three FULLs: {tip:?}");
        // The engine is held: no second hold, no cut.
        assert!(is_busy(&r.engine), "{mode:?}");
        assert_eq!(
            r.engine.commit_now(true).expect("held"),
            CommitOutcome::Held,
            "{mode:?}"
        );
        let st = add.status();
        assert!(st.held && st.hold_age_ms.is_some(), "{mode:?}: {st:?}");
        assert!(st.barrier_mark_ms.is_some(), "{mode:?}");
        // The intent holds the mark the barrier fixed.
        let Phase::Barrier(mark) = intent_phase(&intents) else {
            panic!("{mode:?}: the intent is Barrier");
        };
        let bytes = CommitStore::get(&r.store, tip).expect("tip bytes");
        assert_eq!(mark.tip_n, tip.0, "{mode:?}");
        assert_eq!(mark.epoch_slot, tip.0 + 1, "{mode:?}");
        assert_eq!(mark.tip_hash, l.codec().object_hash(&bytes), "{mode:?}");
        // S-8: the pins stop at the mark.
        assert_eq!(l.holds().window_hi(), tip.0, "{mode:?}");
        // 5a: every commit from the chain floor to the tip, equal bytes.
        let on_bucket = bucket_commit_seqs(&host.backend);
        assert_eq!(
            u32::try_from(on_bucket.len()).expect("small"),
            commits,
            "{mode:?}"
        );
        assert_eq!(on_bucket.last().copied(), Some(tip.0), "{mode:?}");
        for s in &on_bucket {
            assert_eq!(
                bucket_commit(&host.backend, *s).as_deref(),
                Some(
                    CommitStore::get(&r.store, CommitSeq(*s))
                        .expect("local")
                        .as_slice()
                ),
                "{mode:?}: commit {s}"
            );
        }
        // The delta: what the live set needs is on the bucket already.
        let deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
        assert_eq!(data_keys(&host.backend), expected_keys(&deps), "{mode:?}");
        for p in [
            "barrier.paused",
            "barrier.after_delta",
            "backendadd.after_intent_barrier",
            "backendadd.after_commits",
        ] {
            assert_eq!(l.points.count(p), 1, "{mode:?} {p}");
        }
        drop(add);
        // The hold went with the session (before EpochPut a drop releases it).
        drop(r.engine.hold().expect("released"));
        let _ = &mut r;
    }
}

/// A clock that moves at a named point, so the hold budget runs out
/// deterministically.
fn advance_at(l: &Local, point: &'static str, by: Duration, always: bool) {
    let clock = l.rig.clock.clone();
    let fired = Arc::new(AtomicBool::new(false));
    l.points.set_hook(Some(Arc::new(move |name, _| {
        if name == point && (always || !fired.swap(true, Ordering::SeqCst)) {
            clock.advance(by);
        }
    })));
}

/// Over the hold budget the barrier is abandoned: the intent says `Copying`,
/// the hold is dropped, writes and cuts go on without an error, and a later
/// barrier completes with the new tip.
#[test]
fn add_barrier_over_budget_aborts_and_retries() {
    let (l, mut r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut cfg = l.add_config();
    cfg.hold_budget = Duration::from_secs(1);
    let mut add = open_run(&l, cfg, deps);
    advance_at(&l, "barrier.paused", Duration::from_secs(2), false);
    let steps = loop {
        let p = add.step_with(&l.eng(&r.engine)).expect("step");
        if matches!(p, Progress::BarrierAborted { .. }) {
            break p;
        }
    };
    assert_eq!(
        steps,
        Progress::BarrierAborted {
            cause: BarrierAbort::Budget
        }
    );
    // The hold is gone and the intent says so before it was dropped.
    assert!(!add.status().held);
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    assert_eq!(l.holds().window_hi(), u64::MAX, "the bound is lifted");
    assert_eq!(add.status().barrier_aborts, 1);
    // The volume writes and cuts as before.
    write_and_cut(&mut r, 24, 4, 700);
    let tip_after_cut = CommitStore::tip(&r.store).expect("tip").expect("commit");
    // The retry completes and carries the new FULL.
    l.points.set_hook(None);
    let steps = run_barrier(&mut add, &l.eng(&r.engine)).expect("the second barrier");
    let Some(&Progress::CommitsPut { tip_n, .. }) = steps.last() else {
        panic!("{steps:?}");
    };
    assert_eq!(tip_n, tip_after_cut.0);
    assert_eq!(
        bucket_commit_seqs(&host.backend).last().copied(),
        Some(tip_after_cut.0)
    );
    assert_eq!(l.points.count("backendadd.after_commits"), 1);
}

/// S-7: five abandoned barriers are tolerated, the sixth stops the add typed
/// with the hold dropped and the intent `Copying`.
#[test]
fn add_barrier_aborts_are_capped_at_five() {
    for mode in all_modes() {
        cap_add_barrier_aborts_are_capped_at_five(mode);
    }
}

fn cap_add_barrier_aborts_are_capped_at_five(mode: CryptoMode) {
    let (l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut cfg = l.add_config();
    assert_eq!(cfg.barrier_aborts_max, 5, "the lead's default");
    cfg.hold_budget = Duration::from_secs(1);
    let mut add = open_run(&l, cfg, deps);
    advance_at(&l, "barrier.paused", Duration::from_secs(2), true);
    let mut aborted = 0u32;
    let err = loop {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(Progress::BarrierAborted { .. }) => aborted += 1,
            Ok(_) => {}
            Err(e) => break e,
        }
        assert!(aborted <= 6, "the cap never fired");
    };
    assert_eq!(aborted, 5, "five are tolerated");
    assert!(
        matches!(err, AddError::BarrierNeverConverges { aborts: 6 }),
        "{err:?}"
    );
    assert!(!add.status().held);
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    drop(r.engine.hold().expect("the hold is free"));
}

/// Review 28 M2: the cap counts every barrier that ends before the flip, not
/// the budget ones only. A lease that never has the validity the flip needs
/// (every flip declines with `Validity`) stops the add typed after five, with
/// the hold dropped, instead of looping to the driver's step bound.
#[test]
fn add_barrier_aborts_for_validity_are_capped_at_five() {
    for mode in all_modes() {
        cap_add_barrier_aborts_for_validity_are_capped_at_five(mode);
    }
}

fn cap_add_barrier_aborts_for_validity_are_capped_at_five(mode: CryptoMode) {
    let (l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut cfg = l.add_config();
    // More than any lease can have left after its own renewal.
    cfg.min_validity = Some(Duration::from_secs(1 << 30));
    let mut add = open_run(&l, cfg, deps);
    let mut aborted = 0u32;
    let err = loop {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(Progress::BarrierAborted { cause }) => {
                assert_eq!(cause, BarrierAbort::Validity);
                aborted += 1;
            }
            Ok(_) => {}
            Err(e) => break e,
        }
        assert!(aborted <= 6, "the cap never fired");
    };
    assert_eq!(aborted, 5, "five are tolerated");
    assert!(
        matches!(err, AddError::BarrierNeverConverges { aborts: 6 }),
        "{err:?}"
    );
    assert!(!add.status().held);
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    drop(r.engine.hold().expect("the hold is free"));
}

/// Review 28 M2: a typed error that comes back at every barrier counts too:
/// the bucket refuses the commits' PUTs with a status no retry lifts, each
/// barrier ends `Store` with the hold dropped, and the sixth stops typed.
#[test]
fn add_barrier_typed_errors_are_capped_at_five() {
    for mode in all_modes() {
        cap_add_barrier_typed_errors_are_capped_at_five(mode);
    }
}

fn cap_add_barrier_typed_errors_are_capped_at_five(mode: CryptoMode) {
    let (l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut add = open_run(&l, l.add_config(), deps);
    host.handle.script(
        Select::Kind(OpKind::Put),
        "commits/",
        Calls::Every,
        Fault::Status(403),
    );
    let mut stores = 0u32;
    let err = loop {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(_) => {}
            Err(AddError::Store(_)) => {
                stores += 1;
                assert!(!add.status().held, "each failed barrier let go");
            }
            Err(e) => break e,
        }
        assert!(stores <= 6, "the cap never fired");
    };
    assert_eq!(stores, 5, "five are tolerated");
    assert!(
        matches!(err, AddError::BarrierNeverConverges { aborts: 6 }),
        "{err:?}"
    );
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    drop(r.engine.hold().expect("the hold is free"));
}

/// Review 28 S10: when a typed error ends the barrier and the release itself
/// fails (the `Copying` record cannot be written), the caller gets the error
/// that ended the barrier, not the intent's; the barrier is kept and the next
/// call goes on.
#[test]
fn add_barrier_release_failure_keeps_the_original_error() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let flaky = FlakyIntents::new(intents.clone());
    let mut deps = l.add_deps(&r, intents.clone(), &host, open_space());
    deps.ports.intents = flaky.clone();
    let mut add = open_run(&l, l.add_config(), deps);
    run_copy(&mut add).expect("the copy");
    host.handle.script(
        Select::Kind(OpKind::Put),
        "commits/",
        Calls::Every,
        Fault::Status(403),
    );
    // The mark's store goes through; the rewrite to `Copying` does not.
    flaky.script(&[StoreFate::Pass, StoreFate::FailBefore]);
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("the commits are refused");
    assert!(matches!(err, AddError::Store(_)), "{err:?}");
    assert!(add.status().held, "nothing was released");
    assert!(matches!(intent_phase(&intents), Phase::Barrier(_)));
    // The next call releases it, still with the commits' own error.
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("the commits are still refused");
    assert!(matches!(err, AddError::Store(_)), "{err:?}");
    assert!(!add.status().held);
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
}

/// The mark under the hold fails closed (S-7): an object of the mark that the
/// local store does not have is damage here (a re-mark only in the rounds),
/// and the barrier is released.
#[test]
fn add_barrier_mark_fails_closed_and_releases() {
    struct Ghost {
        inner: Arc<dyn LiveSetSource>,
        on: AtomicBool,
    }
    impl LiveSetSource for Ghost {
        fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
            let mut s = self.inner.live_set(with_pins)?;
            if self.on.load(Ordering::SeqCst) {
                s.segments
                    .insert(lunix_format::ObjId::from_raw(9_999).expect("id"), 4096);
            }
            Ok(s)
        }
    }
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let mut deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let ghost = Arc::new(Ghost {
        inner: deps.live.clone(),
        on: AtomicBool::new(false),
    });
    deps.live = ghost.clone();
    let mut add = open_run(&l, l.add_config(), deps);
    loop {
        if matches!(
            add.step_with(&l.eng(&r.engine)).expect("step"),
            Progress::CopyDone { .. }
        ) {
            break;
        }
    }
    ghost.on.store(true, Ordering::SeqCst);
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("damage under the hold");
    assert!(
        matches!(err, AddError::LocalObjectMissing { .. }),
        "{err:?}"
    );
    assert!(!add.status().held, "released");
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    drop(r.engine.hold().expect("free"));
    // Every barrier that ends before the flip counts for the cap (review 28
    // M2), a typed error as well as a budget abort.
    assert_eq!(add.status().barrier_aborts, 1);
}

/// S-12: a commit slot that holds other bytes is `CommitSlotDiffers`, the barrier
/// is released and nothing is announced.
#[test]
fn add_barrier_refuses_a_slot_with_other_bytes() {
    let (l, r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    loop {
        if matches!(
            add.step_with(&l.eng(&r.engine)).expect("step"),
            Progress::CopyDone { .. }
        ) {
            break;
        }
    }
    l.rig.env.put(2, b"someone else's commit");
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("a foreign slot");
    assert!(matches!(err, AddError::CommitSlotDiffers { .. }), "{err:?}");
    assert!(!add.status().held);
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    assert_eq!(
        bucket_commit(&host.backend, 2).as_deref(),
        Some(&b"someone else's commit"[..]),
        "nothing was overwritten"
    );
}

/// A latched lease before the hold is taken: nothing is held, nothing sent,
/// and the next copy round decides (re-acquire or stop typed).
#[test]
fn add_barrier_fenced_before_the_flip_holds_nothing() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    loop {
        if matches!(
            add.step_with(&l.eng(&r.engine)).expect("step"),
            Progress::CopyDone { .. }
        ) {
            break;
        }
    }
    let a = add.authority().expect("lease").clone();
    l.pumped(|| a.stop_renewer());
    let thief = l.rig.host("b");
    let theirs = l
        .rig
        .acquirer(&thief)
        .acquire(
            floor(0, 0),
            AcquireMode::Steal,
            thief.own.clone(),
            &thief.audit,
        )
        .expect("steal");
    let _ = a.renew_once();
    assert_eq!(a.fence(), FenceState::Fenced);
    let p = add
        .step_with(&l.eng(&r.engine))
        .expect("the barrier declines");
    assert_eq!(
        p,
        Progress::BarrierAborted {
            cause: BarrierAbort::Fenced
        }
    );
    assert!(!add.status().held);
    assert!(bucket_commit_seqs(&host.backend).is_empty(), "nothing sent");
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    l.pumped(|| theirs.stop_renewer());
}

/// `step` without the engine's control calls answers typed, never panics, and
/// the session is unchanged.
#[test]
fn add_step_without_control_calls_is_typed() {
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    run_copy(&mut add).expect("the copy");
    let err = add.step().expect_err("needs the engine");
    assert!(matches!(err, AddError::NotWired { .. }), "{err:?}");
    assert!(matches!(
        add.step_with(&l.eng(&r.engine)).expect("the barrier"),
        Progress::CommitsPut { .. }
    ));
}

/// A pin source with no pins and a fixed authority tip: what `PublishRoots`
/// needs to read the window the add leaves behind.
struct TipOnly(CommitSeq);

impl lunix_iface::store::PinSource for TipOnly {
    fn roots(&self) -> lunix_iface::Result<Vec<lunix_iface::store::PinRoot>> {
        Ok(Vec::new())
    }
}

impl AuthorityState for TipOnly {
    fn epoch(&self) -> lunix_format::Epoch {
        lunix_format::Epoch(1)
    }
    fn fence(&self) -> FenceState {
        FenceState::Live
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        Some(self.0)
    }
    fn published_cut_seq(&self) -> Option<lunix_format::WriteSeq> {
        None
    }
}

/// A local store that holds nothing: the window must be read from the bucket.
struct NoLocal;

impl CommitStore for NoLocal {
    fn put(&self, _: CommitSeq, _: &[u8]) -> lunix_iface::Result<()> {
        Err(lunix_iface::Error::Refused { why: "no local" })
    }
    fn get(&self, _: CommitSeq) -> lunix_iface::Result<Vec<u8>> {
        Err(lunix_iface::Error::NotFound { what: "commit" })
    }
    fn list(&self) -> lunix_iface::Result<Vec<lunix_iface::store::CommitInfo>> {
        Ok(Vec::new())
    }
    fn tip(&self) -> lunix_iface::Result<Option<CommitSeq>> {
        Ok(None)
    }
    fn delete(&self, _: CommitSeq, _: CommitSeq) -> lunix_iface::Result<u64> {
        Err(lunix_iface::Error::Refused { why: "no local" })
    }
    fn set_aside(&self, _: CommitSeq) -> lunix_iface::Result<()> {
        Err(lunix_iface::Error::Refused { why: "no local" })
    }
}

/// A volume of `fulls` cuts with the collector retaining `retain` FULLs.
fn retained_volume(mode: CryptoMode, retain: u32, fulls: u64) -> (Local, common::Running) {
    let mut l = Local::new(mode, 64, 2);
    l.v.tweak_more = Some(Arc::new(move |c| c.retain_last = retain));
    l.retain = retain as usize;
    let mut r = l.open();
    for k in 0..fulls {
        write_and_cut(&mut r, (k % 6) * 8, 8, 100 * (k + 1));
    }
    (l, r)
}

/// R9 and the window of `PublishRoots`: the retained FULLs' floors are lower
/// than the newest FULL's, so the window floor is below `c1`. The add publishes
/// every commit from that floor, and the window reads (from the bucket alone).
#[test]
fn add_publishes_the_two_level_window_floor() {
    for mode in all_modes() {
        let (l, r) = retained_volume(mode, 3, 8);
        let (tip, floor) = lunix_sync::backendadd::testsupport::local_window(&r.store, &*l.codec())
            .expect("the window");
        let newest_c1 = {
            let bytes = CommitStore::get(&r.store, tip).expect("tip bytes");
            match l.codec().open_commit(tip, &bytes).expect("opens") {
                lunix_format::commit::Commit::Full(f) => f.chain_floor,
                other => panic!("{mode:?}: the tip is a FULL: {other:?}"),
            }
        };
        assert!(
            floor < newest_c1,
            "{mode:?}: an older retained FULL has a lower floor ({floor:?} vs {newest_c1:?})"
        );
        let host = l.rig.host("a");
        let (mut add, _) = session(&l, &r, &host);
        let steps = run_barrier(&mut add, &l.eng(&r.engine)).expect("the barrier");
        assert!(
            matches!(steps.last(), Some(Progress::CommitsPut { .. })),
            "{mode:?}: {steps:?}"
        );
        let on_bucket = bucket_commit_seqs(&host.backend);
        let want: Vec<u64> = (floor.0..=tip.0).collect();
        assert_eq!(on_bucket, want, "{mode:?}: [floor, tip] and nothing else");
        let roots = lunix_sync::reap::window::PublishRoots::new(
            Arc::new(TipOnly(tip)),
            Arc::new(TipOnly(tip)),
            Arc::new(NoLocal),
            Arc::new(lunix_sync::chain::RemoteCommitStore::new(
                host.backend.clone(),
            )),
            l.codec(),
        );
        let read = roots
            .read()
            .expect("the window reads from the bucket alone");
        let window = read.window.expect("a window");
        assert_eq!(
            window.floor, floor,
            "{mode:?}: the add's floor is the window's"
        );
        drop(add);
    }
}

/// The add's floor is a copy of the window's rule: equal to what
/// `PublishRoots` computes over several histories.
#[test]
fn add_window_floor_equals_the_roots_window() {
    for (retain, fulls) in [(2u32, 3u64), (2, 6), (3, 5), (3, 9), (4, 9), (16, 4)] {
        let (l, r) = retained_volume(CryptoMode::Integrity, retain, fulls);
        let (tip, floor) = lunix_sync::backendadd::testsupport::local_window(&r.store, &*l.codec())
            .expect("the window");
        let roots = lunix_sync::reap::window::PublishRoots::new(
            Arc::new(TipOnly(tip)),
            Arc::new(TipOnly(tip)),
            Arc::new(r.store.clone()),
            Arc::new(NoLocal),
            l.codec(),
        );
        let window = roots.read().expect("the window").window.expect("a window");
        assert_eq!(window.tip, tip, "retain {retain} fulls {fulls}");
        assert_eq!(window.floor, floor, "retain {retain} fulls {fulls}");
    }
}

/// A commit of `[floor, c1)` that is gone locally fails the barrier typed; the
/// window is never silently smaller.
#[test]
fn add_barrier_fails_closed_for_a_missing_window_commit() {
    let (l, r) = retained_volume(CryptoMode::Integrity, 3, 8);
    let (tip, floor) = lunix_sync::backendadd::testsupport::local_window(&r.store, &*l.codec())
        .expect("the window");
    assert!(floor < tip, "a window of several commits");
    CommitStore::delete(&r.store, floor, tip).expect("the floor commit is removed");
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let err = run_barrier(&mut add, &l.eng(&r.engine)).expect_err("a hole in the window");
    assert!(
        matches!(&err, AddError::Local(e) if e.kind() == ErrorKind::Corrupt),
        "{err:?}"
    );
}

/// A mark the test edits while `on`: the closure checks of the barrier run on
/// what the source says, so a source that lies is how each one is shown.
struct Edited {
    inner: Arc<dyn LiveSetSource>,
    on: AtomicBool,
    edit: Box<dyn Fn(&mut LiveSet) + Send + Sync>,
}

impl LiveSetSource for Edited {
    fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
        let mut s = self.inner.live_set(with_pins)?;
        if self.on.load(Ordering::SeqCst) {
            (self.edit)(&mut s);
        }
        Ok(s)
    }
}

/// The rig of a session whose mark `edit` changes while the source is `on`.
fn edited_rig(
    edit: impl Fn(&mut LiveSet) + Send + Sync + 'static,
) -> (
    Local,
    common::Running,
    Arc<Edited>,
    Arc<MemIntentStore>,
    lease_common::Host,
    lunix_sync::backendadd::AddDeps,
) {
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let mut deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let src = Arc::new(Edited {
        inner: deps.live.clone(),
        on: AtomicBool::new(false),
        edit: Box::new(edit),
    });
    deps.live = src.clone();
    (l, r, src, intents, host, deps)
}

/// Steps to the end of the copy; the mark is then edited and the barrier
/// refused with `gap`, released, counted and retryable.
fn assert_barrier_refused(
    edit: impl Fn(&mut LiveSet) + Send + Sync + 'static,
    gap: impl Fn(&ClosureGap) -> bool,
) {
    let (l, r, src, intents, host, deps) = edited_rig(edit);
    let mut add = open_run(&l, l.add_config(), deps);
    while !matches!(
        add.step_with(&l.eng(&r.engine)).expect("step"),
        Progress::CopyDone { .. }
    ) {}
    src.on.store(true, Ordering::SeqCst);
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("the barrier refuses");
    assert!(matches!(&err, AddError::NotClosed(g) if gap(g)), "{err:?}");
    // Nothing was published and nothing stays held.
    assert!(!add.status().held, "released");
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    assert!(
        bucket_commit_seqs(&host.backend).is_empty(),
        "no commit went up"
    );
    drop(r.engine.hold().expect("free"));
    assert_eq!(add.status().barrier_aborts, 1);
    // Retryable: the mark is right again and the same session goes through.
    src.on.store(false, Ordering::SeqCst);
    let steps = run_barrier(&mut add, &l.eng(&r.engine)).expect("the retry");
    assert!(
        matches!(steps.last(), Some(Progress::CommitsPut { .. })),
        "{steps:?}"
    );
}

/// F2 (c4 review): a FULL of the published window that is not a root of the
/// final mark would put objects on the bucket the mark never named. Refused.
/// Mutation: drop the roots check in `closure::closed`.
#[test]
fn add_barrier_refuses_a_window_full_the_mark_did_not_walk() {
    assert_barrier_refused(
        |s| {
            let first = s.roots.iter().next_back().copied().expect("a root");
            s.roots.remove(&first);
        },
        |g| matches!(g, ClosureGap::WindowRootNotMarked { .. }),
    );
}

/// F2: the final mark is at the barrier's tip. Mutation: drop the tip check in
/// `closure::closed` (and in `write_mark`).
#[test]
fn add_barrier_refuses_a_mark_at_another_tip() {
    assert_barrier_refused(
        |s| s.tip = CommitSeq(s.tip.0 - 1),
        |g| matches!(g, ClosureGap::MarkAtOtherTip { .. }),
    );
}

/// Ruling A (c5 review): a root that hints a segment that cannot carry its
/// dependency is never published, whichever FULL names the live copy; the
/// refusal is structural. An entry without an extent is refused too, and
/// that one is retryable. Mutation: drop `closure::settled` from `last_delta`.
#[test]
fn add_barrier_refuses_a_mark_with_an_orphan_hint_or_an_unresolved_entry() {
    let gap_of = |hinted: u64, copy: u64| ClosureGap::OrphanCopy {
        hinted: ObjRef::Segment(lunix_format::ObjId::from_raw(hinted).expect("id"))
            .key()
            .expect("key"),
        copy: ObjRef::Segment(lunix_format::ObjId::from_raw(copy).expect("id"))
            .key()
            .expect("key"),
    };
    let want = gap_of(9_998, 9_999);
    assert!(want.is_structural());
    assert_barrier_refused(
        |s| {
            s.orphans
                .entry(lunix_format::ObjId::from_raw(9_998).expect("id"))
                .or_default()
                .insert(lunix_format::ObjId::from_raw(9_999).expect("id"));
        },
        |g| *g == want,
    );
    assert_barrier_refused(
        |s| s.unresolved = 2,
        |g| matches!(g, ClosureGap::Unresolved { entries: 2 }),
    );
}

/// Ruling A in the rounds: an orphan hint does not go away by copying more,
/// so the copy that would ask for the barrier refuses typed first, with no
/// hold taken and no barrier counted. Mutation: drop `closure::no_orphans`
/// from `copy_round`.
#[test]
fn add_copy_refuses_an_orphan_hint_before_it_asks_for_the_barrier() {
    let (l, r, src, _intents, _host, deps) = edited_rig(|s| {
        s.orphans
            .entry(lunix_format::ObjId::from_raw(9_998).expect("id"))
            .or_default()
            .insert(lunix_format::ObjId::from_raw(9_999).expect("id"));
    });
    let mut add = open_run(&l, l.add_config(), deps);
    src.on.store(true, Ordering::SeqCst);
    let err = loop {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(Progress::CopyDone { .. }) => panic!("the copy ended over an orphan hint"),
            Ok(_) => {}
            Err(e) => break e,
        }
    };
    assert!(
        matches!(&err, AddError::NotClosed(ClosureGap::OrphanCopy { .. })),
        "{err:?}"
    );
    assert!(!add.status().held, "no hold was taken");
    assert_eq!(add.status().barrier_aborts, 0, "no barrier was run");
    // The cause gone, the same session finishes its copy.
    src.on.store(false, Ordering::SeqCst);
    while !matches!(
        add.step_with(&l.eng(&r.engine)).expect("step"),
        Progress::CopyDone { .. }
    ) {}
}

/// Q2 in the rounds: a mark with an entry that resolves to no extent is not
/// converged, so the copy goes on and marks again. Mutation: drop the
/// `unresolved` term from the `converged` rule of `copy_round`.
#[test]
fn add_copy_round_does_not_converge_on_an_unresolved_entry() {
    let (l, r, src, _intents, _host, deps) = edited_rig(|s| s.unresolved = 1);
    let mut cfg = l.add_config();
    cfg.barrier_bytes = u64::MAX;
    let mut add = open_run(&l, cfg, deps);
    src.on.store(true, Ordering::SeqCst);
    let p = loop {
        let p = add.step_with(&l.eng(&r.engine)).expect("step");
        if !matches!(
            p,
            Progress::Preflighted { .. } | Progress::BucketReady | Progress::Leased
        ) {
            break p;
        }
    };
    assert!(matches!(p, Progress::Copied { round: 1, .. }), "{p:?}");
    src.on.store(false, Ordering::SeqCst);
    assert!(matches!(
        add.step_with(&l.eng(&r.engine)).expect("round 2"),
        Progress::CopyDone { rounds: 2, .. }
    ));
}

/// F2: the tip the intent's mark records is the tip the final mark and delta
/// were made at. A commit that lands between them (the hold forbids it) is
/// refused, not published over objects the mark never saw. Mutation: drop the
/// `marked_tip` check of `write_mark`.
#[test]
fn add_barrier_refuses_a_tip_that_moved_after_the_final_mark() {
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    while !matches!(
        add.step_with(&l.eng(&r.engine)).expect("step"),
        Progress::CopyDone { .. }
    ) {}
    let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
    let bytes = CommitStore::get(&r.store, tip).expect("tip bytes");
    let store = r.store.clone();
    let fired = Arc::new(AtomicBool::new(false));
    l.points.set_hook(Some(Arc::new(move |name, _| {
        if name == "barrier.after_delta" && !fired.swap(true, Ordering::SeqCst) {
            CommitStore::put(&store, CommitSeq(tip.0 + 1), &bytes).expect("a later commit");
        }
    })));
    let err = add.step_with(&l.eng(&r.engine)).expect_err("the tip moved");
    assert!(
        matches!(
            &err,
            AddError::NotClosed(ClosureGap::MarkAtOtherTip { mark, tip: t })
                if *mark == tip.0 && *t == tip.0 + 1
        ),
        "{err:?}"
    );
    assert!(!add.status().held, "released");
    assert!(matches!(intent_phase(&intents), Phase::Copying { .. }));
    assert!(bucket_commit_seqs(&host.backend).is_empty());
}
