//! M9 C11, steps 5c and 5d on the real engine, publisher, lease and bucket:
//! the CONFIG under `Claiming`, then the confirmation, `begin` and `confirm`,
//! the hold and the copy's pins dropped, the intent cleared, and the hand-over
//! of the lease and the publisher.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
#[path = "backendadd_common/import.rs"]
mod import;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use chain_common::{Builder, Vol as Keys};
use flip::*;
use import::import_device;
use lunix_engine::CommitOutcome;
use lunix_format::commit::{BackendRole, BackendState, Commit};
use lunix_format::{paths, CommitSeq, CryptoMode};
use lunix_iface::block::IoOp;
use lunix_iface::space::PressureLevel;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_s3::Backend;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{
    AddError, BackendAdd, Finished, IntentStore, MemIntentStore, Phase, Progress, StuckReason,
};
use lunix_sync::chain::discover_and_verify;
use lunix_sync::publish::{Drained, PublishError, PublishState};

fn bucket_commit(backend: &Backend, seq: u64) -> Option<Vec<u8>> {
    let key = backend
        .volume_key(&paths::commit(CommitSeq(seq)))
        .expect("key");
    backend.get(&key, 1 << 24).ok().map(|g| g.body.to_vec())
}

fn is_busy(ctl: &dyn ControlCommits) -> bool {
    matches!(ctl.hold(), Err(e) if e.kind() == ErrorKind::Busy)
}

/// Steps the session until `Done`; a typed stop is no way on.
fn run_done(add: &mut BackendAdd, l: &Local, r: &common::Running) -> u64 {
    for _ in 0..256 {
        match add.step_with(&l.eng(&r.engine)).expect("step") {
            Progress::Done { config_slot } => return config_slot,
            Progress::Stuck { reason } => panic!("stuck: {reason:?}"),
            _ => {}
        }
    }
    panic!("the add did not end in 256 steps");
}

fn to_claiming(add: &mut BackendAdd, l: &Local, r: &common::Running) -> u64 {
    for _ in 0..256 {
        if let Progress::EpochClaimed { seq } = add.step_with(&l.eng(&r.engine)).expect("step") {
            return seq;
        }
    }
    panic!("the flip did not end");
}

/// What a finished add leaves, ended: the publisher stopped on virtual time and
/// the renewer stopped.
fn end(l: &Local, f: Finished) {
    let Finished {
        authority,
        publisher,
        ..
    } = f;
    stack::with_clock_kick(&l.rig.clock, || publisher.shutdown());
    l.pumped(|| authority.stop_renewer());
}

/// The whole add on an idle volume of six commits (genesis and five FULLs): the
/// bucket is a volume another host can discover (the chain verifies up to the
/// CONFIG) and **import** (the imported device reads as the local one, which
/// no oracle built from the add's own mark can promise), the CONFIG names the
/// backend and the authority, the EPOCH none, the local chain has the same
/// bytes, and what the add held is let go.
#[test]
fn add_finishes_and_the_bucket_is_a_volume_in_every_mode() {
    for mode in all_modes() {
        let l = Local::new(mode, 64, 2);
        let mut r = l.open();
        for k in 0..5 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let (mut add, intents) = session(&l, &r, &host);
        let config_slot = run_done(&mut add, &l, &r);
        // The session let go of the hold itself, not by being dropped.
        drop(r.engine.hold().expect("the hold is free before finish"));
        let f = add.finish().expect("the add is done");
        assert_eq!(f.config_slot, CommitSeq(config_slot));
        let epoch = f.authority.epoch();
        let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
        assert_eq!(tip.0, config_slot, "{mode:?}: the CONFIG is the local tip");
        assert_eq!(config_slot, 7, "{mode:?}: five FULLs, EPOCH 6, CONFIG 7");

        // The CONFIG: bytes equal on both sides, and what it says.
        let local = CommitStore::get(&r.store, tip).expect("local CONFIG");
        assert_eq!(
            bucket_commit(&host.backend, config_slot).as_deref(),
            Some(&local[..])
        );
        let Commit::Config(c) = l.codec().open_commit(tip, &local).expect("opens") else {
            panic!("{mode:?}: a CONFIG");
        };
        assert_eq!(c.common.epoch, epoch, "{mode:?}");
        assert_eq!(c.config_version, 1, "{mode:?}: the first CONFIG");
        assert!(!c.detached);
        assert_eq!(
            c.authority, "s3-main",
            "{mode:?}: the CONFIG names it (S-6)"
        );
        assert_eq!(c.backends.len(), 1);
        let b = &c.backends[0];
        assert_eq!(
            (b.id.as_str(), b.url.as_str()),
            ("s3-main", "s3://bucket/vol")
        );
        assert_eq!(
            (b.role, b.state),
            (BackendRole::Authority, BackendState::InSync)
        );
        assert_eq!(b.since_seq, tip, "{mode:?}");
        assert!(c.policy.is_empty(), "{mode:?}");

        // A bucket another host discovers and verifies.
        let volume_hash = l.codec().object_hash(&descriptor_bytes(mode));
        let (found, verified) =
            discover_and_verify(&l.rig.env.fresh_store(), &*l.codec(), &volume_hash)
                .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
        assert_eq!(
            (found.seq.0, verified.tip.seq.0),
            (config_slot, config_slot)
        );
        assert_eq!(verified.tip_epoch(), epoch);
        // Its objects are all there, and enough: another host imports the
        // bucket and reads what this volume reads.
        let deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
        assert_eq!(data_keys(&host.backend), expected_keys(&deps), "{mode:?}");
        assert!(
            import_device(&l, 64, 2) == r.read_all(),
            "{mode:?}: the imported device differs from the local one"
        );

        // What the add held is let go.
        assert!(
            intents.load().expect("load").is_none(),
            "{mode:?}: intent cleared"
        );
        drop(r.engine.hold().expect("the hold is free"));
        assert!(!l.w.pins.has_holds(), "{mode:?}: the copy's pins are gone");
        assert_eq!(l.w.authority.fence(), FenceState::Live, "{mode:?}");
        assert_eq!(f.publisher.state(), PublishState::Live, "{mode:?}");
        assert!(f.status.barrier_time.is_some(), "{mode:?}");
        for p in [
            "backendadd.after_intent_config",
            "backendadd.after_config_put",
            "backendadd.after_config",
            "backendadd.after_confirm",
            "backendadd.after_mode",
            "backendadd.after_done",
        ] {
            assert_eq!(l.points.count(p), 1, "{mode:?} {p}");
        }
        // The baseline was read under the hold, every time.
        assert_eq!(l.unheld_reads.load(Ordering::SeqCst), 0, "{mode:?}");
        end(&l, f);
    }
}

/// After the add the volume cuts again: the first FULL follows the CONFIG, its
/// ids are above the epoch base and every id before the flip is below it, and
/// the publisher takes it to the bucket.
#[test]
fn ids_after_the_flip_are_above_the_epoch_base() {
    let (l, mut r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let config_slot = run_done(&mut add, &l, &r);
    let f = add.finish().expect("done");
    let base = (f.authority.epoch().0 << 40) | 1;
    write_and_cut(&mut r, 30, 4, 4_000);
    let first = CommitSeq(config_slot + 1);
    // Segments the FULL created (the carried index runs and packs keep their
    // older ids, so only what the cut itself wrote is compared).
    let new_segments = |seq: CommitSeq| -> Vec<u64> {
        let bytes = CommitStore::get(&r.store, seq).expect("commit");
        match l.codec().open_commit(seq, &bytes).expect("opens") {
            Commit::Full(f) => f.new_segments.iter().map(|i| i.raw()).collect(),
            other => panic!("{seq:?} is not a FULL: {:?}", other.kind()),
        }
    };
    let after = new_segments(first);
    let before: Vec<Vec<u64>> = (1..=3).map(|s| new_segments(CommitSeq(s))).collect();
    // The publisher takes it up: the bucket's chain reaches it. (The checks
    // come after the session ends: a failed assertion with a live publisher on
    // virtual time would hang in its join.)
    let done = stack::with_clock_kick(&l.rig.clock, || {
        f.publisher.drain(first, Duration::from_secs(60))
    });
    let on_bucket = bucket_commit(&host.backend, first.0).is_some();
    end(&l, f);
    assert!(matches!(done, Ok(Drained::Done)), "{done:?}");
    assert!(on_bucket);
    assert!(!after.is_empty(), "the cut named segments");
    assert!(after.iter().all(|&i| i >= base), "{after:?} vs {base}");
    for (k, b) in before.iter().enumerate() {
        assert!(!b.is_empty(), "FULL {}", k + 1);
        assert!(b.iter().all(|&i| i < base), "FULL {}: {b:?}", k + 1);
    }
}

/// M-2: a volume that admitted more than `B_max` before the flip is not stalled
/// after it: `begin` is seeded with the baseline, and the P5 of the EPOCH and the
/// CONFIG stores the seeded figure.
#[test]
fn add_idle_then_first_write_is_not_stalled() {
    let l = Local::new(CryptoMode::Integrity, 256, 2);
    let mut r = l.open();
    for k in 0..4 {
        write_and_cut(&mut r, k * 64, 64, 100 * (k + 1));
    }
    write_tail(&mut r, 3, 900);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents, &host, open_space());
    let mut cfg = l.add_config();
    cfg.unsynced_max = 1 << 20;
    let mut add = open_run(&l, cfg, deps);
    let admitted = r.engine.admitted_bytes();
    assert!(admitted >= 4 << 20, "four MiB passed through: {admitted}");
    let config_slot = run_done(&mut add, &l, &r);
    let f = add.finish().expect("done");
    let pressure = f.publisher.pressure();
    let (cap, level_after_add, unsynced_after_add) = (
        pressure.unsynced_max(),
        pressure.level(),
        pressure.unsynced_bytes(),
    );
    let done = wait_tip(&l, &f.publisher, CommitSeq(config_slot));
    // After the P5 of the EPOCH and the CONFIG: the tail only.
    let (level, unsynced) = (pressure.level(), pressure.unsynced_bytes());
    // A write that would park for good is not issued: the assertions below
    // fail first.
    if level != PressureLevel::Stalled {
        write_and_cut(&mut r, 100, 4, 7_000);
    }
    let level_after_write = pressure.level();
    // Asserted after the end: a failed assertion with a live publisher on
    // virtual time would hang in its join.
    end(&l, f);
    assert_eq!(cap, 1 << 20);
    assert_ne!(
        level_after_add,
        PressureLevel::Stalled,
        "unsynced {unsynced_after_add} right after the add"
    );
    assert_eq!(
        done,
        Ok(()),
        "the publisher confirmed the EPOCH and the CONFIG"
    );
    assert!(unsynced < 1 << 20, "unsynced {unsynced}");
    assert_eq!(level, PressureLevel::Clear);
    assert_ne!(level_after_write, PressureLevel::Stalled);
}

/// The CONFIG's PUT stuck: the hold, the fence and the sealed bytes stay, a
/// write parks (never `ENOSPC`), and a retry puts the very bytes that landed.
#[test]
fn add_ambiguous_config_put_keeps_hold_and_bytes() {
    for landed_late in [false, true] {
        let (l, mut r) = Local::with_data(CryptoMode::Integrity);
        let host = l.rig.host("a");
        let (mut add, intents) = session(&l, &r, &host);
        let epoch_slot = to_claiming(&mut add, &l, &r);
        let config_slot = epoch_slot + 1;
        host.handle.script(
            Select::Kind(OpKind::Put),
            &paths::commit(CommitSeq(config_slot)),
            Calls::Every,
            if landed_late {
                Fault::LandsLater
            } else {
                Fault::Status(503)
            },
        );
        let p = add.step_with(&l.eng(&r.engine)).expect("stuck, not failed");
        assert_eq!(
            p,
            Progress::Stuck {
                reason: StuckReason::Ambiguous
            },
            "late {landed_late}"
        );
        // Held, claiming, the EPOCH installed and nothing after it.
        assert!(is_busy(&l.eng(&r.engine)));
        assert_eq!(l.w.authority.fence(), FenceState::Claiming);
        assert_eq!(
            r.engine.commit_now(true).expect("held"),
            CommitOutcome::Held
        );
        assert_eq!(
            CommitStore::tip(&r.store).expect("tip"),
            Some(CommitSeq(epoch_slot))
        );
        assert!(matches!(
            intents.load().expect("load").expect("intent").phase(),
            Phase::ConfigPut { .. }
        ));
        // A write parks.
        let t = r.submit(
            1,
            IoOp::Write,
            true,
            u64::from(CS),
            CS,
            &common::pattern(2, CS as usize),
        );
        for _ in 0..50 {
            r.pump();
            std::thread::yield_now();
        }
        assert!(!r.is_done(t), "a write under Claiming parks");
        // Heal; a late request lands first.
        if landed_late {
            assert!(host.handle.release_all() >= 1);
        }
        host.handle.clear();
        if landed_late {
            let mut seen = false;
            for _ in 0..1_000_000 {
                if bucket_commit(&host.backend, config_slot).is_some() {
                    seen = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(seen, "the parked PUT landed");
        }
        let first = bucket_commit(&host.backend, config_slot);
        let p = add.step_with(&l.eng(&r.engine)).expect("the retry");
        assert_eq!(p, Progress::ConfigInstalled { slot: config_slot });
        let installed = CommitStore::get(&r.store, CommitSeq(config_slot)).expect("installed");
        assert_eq!(
            bucket_commit(&host.backend, config_slot).as_deref(),
            Some(&installed[..])
        );
        if let Some(first) = first {
            assert_eq!(first, installed, "the first seal, never a second");
        }
        // The CONFIG still waits for the lease: Claiming until the end.
        assert_eq!(l.w.authority.fence(), FenceState::Claiming);
        run_done(&mut add, &l, &r);
    }
}

/// Review 27 M-1: `Publisher::begin` (its one GET of the base commit) runs
/// before the lease is confirmed. When that GET fails the fence still reads
/// `Claiming` (writes park), the hold is kept, no `Live` fence is left with a
/// hold in force, and the retry finishes the add.
#[test]
fn add_begin_failure_leaves_the_fence_claiming_and_the_retry_finishes() {
    let (l, mut r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    let epoch_slot = to_claiming(&mut add, &l, &r);
    let p = add.step_with(&l.eng(&r.engine)).expect("the CONFIG");
    assert_eq!(
        p,
        Progress::ConfigInstalled {
            slot: epoch_slot + 1
        }
    );
    // The base of the publisher: the parent of our own EPOCH.
    host.handle.script(
        Select::Kind(OpKind::Get),
        &paths::commit(CommitSeq(epoch_slot - 1)),
        Calls::Every,
        Fault::Status(503),
    );
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("begin's base GET fails");
    assert!(
        matches!(&err, AddError::Publish(PublishError::Store { .. })),
        "{err:?}"
    );
    assert_eq!(
        l.w.authority.fence(),
        FenceState::Claiming,
        "no Live fence with the hold in force"
    );
    assert!(is_busy(&l.eng(&r.engine)), "the hold is kept");
    assert_eq!(add.publisher_state(), Some(PublishState::Idle));
    assert_eq!(
        r.engine.commit_now(true).expect("held"),
        CommitOutcome::Held
    );
    let t = r.submit(
        1,
        IoOp::Write,
        true,
        u64::from(CS),
        CS,
        &common::pattern(3, CS as usize),
    );
    for _ in 0..50 {
        r.pump();
        std::thread::yield_now();
    }
    assert!(!r.is_done(t), "a write still parks, not admitted as Live");
    assert!(matches!(
        intents.load().expect("load").expect("intent").phase(),
        Phase::ConfigPut { .. }
    ));
    host.handle.clear();
    run_done(&mut add, &l, &r);
    let f = add.finish().expect("done");
    assert_eq!(f.publisher.state(), PublishState::Live);
    assert_eq!(l.w.authority.fence(), FenceState::Live);
    end(&l, f);
}

/// M-3: a session dropped with the CONFIG ambiguous cuts nothing, and the fence
/// still parks writes.
#[test]
fn add_session_dropped_with_config_ambiguous_cuts_nothing() {
    let (l, r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    let epoch_slot = to_claiming(&mut add, &l, &r);
    host.handle.script(
        Select::Kind(OpKind::Put),
        &paths::commit(CommitSeq(epoch_slot + 1)),
        Calls::Every,
        Fault::Status(503),
    );
    let p = add.step_with(&l.eng(&r.engine)).expect("stuck");
    assert!(matches!(
        p,
        Progress::Stuck {
            reason: StuckReason::Ambiguous
        }
    ));
    drop(add);
    assert!(is_busy(&l.eng(&r.engine)), "the hold is leaked");
    assert_eq!(
        r.engine.commit_now(true).expect("held"),
        CommitOutcome::Held
    );
    assert_eq!(l.w.authority.fence(), FenceState::Claiming);
    assert_eq!(
        CommitStore::tip(&r.store).expect("tip"),
        Some(CommitSeq(epoch_slot)),
        "no FULL took the slot"
    );
    assert!(matches!(
        intents.load().expect("load").expect("intent").phase(),
        Phase::ConfigPut { .. }
    ));
}

/// A rival's commit of an equal or higher epoch at the CONFIG slot: this
/// tenure lost. The lease is latched `Fenced`, the stop is typed, and the hold
/// is kept.
#[test]
fn add_config_slot_taken_by_a_rival_stops_typed() {
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let epoch_slot = to_claiming(&mut add, &l, &r);
    let ours = add.authority().expect("lease").epoch();
    // An authentic CONFIG of a higher epoch, at our CONFIG's slot.
    let keys = Keys::new(CryptoMode::Plain, 21);
    let mut b = Builder::new(keys.codec());
    b.fulls(epoch_slot, 0);
    let at = b.config(ours.0 + 1);
    assert_eq!(at as u64, epoch_slot + 1);
    l.rig.env.put(epoch_slot + 1, &b.get(epoch_slot + 1).bytes);
    let p = add.step_with(&l.eng(&r.engine)).expect("typed");
    assert_eq!(
        p,
        Progress::Stuck {
            reason: StuckReason::Fenced
        }
    );
    assert_eq!(add.authority().expect("lease").fence(), FenceState::Fenced);
    assert!(add.status().held);
    assert_eq!(
        CommitStore::tip(&r.store).expect("tip"),
        Some(CommitSeq(epoch_slot)),
        "nothing local was installed"
    );
}

/// `finish` before the end gives the session back unchanged, and it goes on.
#[test]
fn add_finish_before_the_end_returns_the_session() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    to_claiming(&mut add, &l, &r);
    let Err(session) = add.finish() else {
        panic!("finish before the end");
    };
    let mut again = Run::wrap(&l, *session);
    run_done(&mut again, &l, &r);
    let f = again.finish().expect("done now");
    end(&l, f);
}

/// S-9: after `finish` the lease is the caller's and its renewer runs on: the
/// session's end stopped nothing.
#[test]
fn add_finish_hands_over_a_lease_that_keeps_renewing() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    run_done(&mut add, &l, &r);
    let f = add.finish().expect("done");
    let a = f.authority.clone();
    let before = a.stats().renewals;
    // The clock moves once, by one renewal interval, while the renewer sleeps
    // on it; a renewer that the hand-over stopped would never renew. (A kick
    // that keeps moving the clock while the woken renewer is not scheduled yet
    // can run the lease past its grace: F-F1.)
    let mut spins = 0u64;
    while l.rig.clock.sleepers() == 0 {
        std::thread::yield_now();
        spins += 1;
        assert!(spins < 50_000_000, "the renewer never went to sleep");
    }
    l.rig
        .clock
        .advance(stack::long_lease().renew + Duration::from_secs(1));
    while a.stats().renewals == before {
        std::thread::yield_now();
        spins += 1;
        assert!(
            spins < 50_000_000,
            "the renewer is not running: {:?} {:?}",
            a.stats(),
            a.fence()
        );
    }
    assert_eq!(a.fence(), FenceState::Live);
    end(&l, f);
}

/// R-3: a released authority reads `Fenced` through the volume's wrapper: no
/// cut follows, wherever the add left the volume.
#[test]
fn add_released_authority_after_finish_cuts_nothing() {
    let (l, mut r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    run_done(&mut add, &l, &r);
    let f = add.finish().expect("done");
    write_and_cut(&mut r, 20, 2, 600);
    let tip = CommitStore::tip(&r.store).expect("tip").expect("commit");
    l.pumped(|| f.authority.release());
    assert_eq!(l.w.authority.fence(), FenceState::Fenced);
    // A write is refused (`EROFS`), and nothing is left to cut.
    let d = common::pattern(800, CS as usize);
    assert!(!r.write(0, 5 * u64::from(CS), &d, true).is_ok(), "EROFS");
    let out = r.engine.commit_now(true);
    assert!(
        !matches!(out, Ok(CommitOutcome::Committed { .. })),
        "{out:?}"
    );
    assert_eq!(
        CommitStore::tip(&r.store).expect("tip"),
        Some(tip),
        "no commit followed the release"
    );
    stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
}
