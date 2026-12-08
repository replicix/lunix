//! M9 C12: what the resume driver does besides the matrix: a class A resume
//! ends with a live publisher that publishes the next FULL (M-1), `abandon`
//! (S-4: before the flip and in class A only), a lower-epoch occupant at the
//! CONFIG slot, and a resumed lease that cannot carry the claim.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use flip::*;
use lunix_format::commit::{decode_object, Commit, CommitKind, CommonHeader};
use lunix_format::{paths, CommitSeq, CryptoMode, Epoch};
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{
    AddError, Finished, HeldClass, IntentStore, MemIntentStore, OpenPlan, Phase, Progress,
    StuckReason,
};
use lunix_sync::chain::discover_and_verify;
use lunix_sync::publish::PublishState;

fn is_busy(ctl: &dyn ControlCommits) -> bool {
    matches!(ctl.hold(), Err(e) if e.kind() == ErrorKind::Busy)
}

/// A volume whose first process dies at the `nth` hit of `point`.
fn die_at(
    mode: CryptoMode,
    point: &str,
    nth: u64,
) -> (
    Local,
    common::Running,
    lease_common::Host,
    Arc<MemIntentStore>,
) {
    let (l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    l.points.kill_at(point, nth);
    {
        let deps = l.add_deps(&r, intents.clone(), &host, open_space());
        let mut add = open_run(&l, l.add_config(), deps);
        let mut died = false;
        for _ in 0..256 {
            match add.step_with(&l.eng(&r.engine)) {
                Ok(Progress::Done { .. }) => break,
                Ok(_) => {}
                Err(AddError::Point(_)) => {
                    died = true;
                    break;
                }
                Err(e) => panic!("{point}#{nth}: {e}"),
            }
        }
        assert!(died, "{point}#{nth}: the kill never fired");
    }
    l.points.disarm();
    (l, r, host, intents)
}

fn end(l: &Local, f: Finished) {
    let Finished {
        authority,
        publisher,
        ..
    } = f;
    stack::with_clock_kick(&l.rig.clock, || publisher.shutdown());
    l.pumped(|| authority.stop_renewer());
}

fn run_to_done(add: &mut lunix_sync::backendadd::BackendAdd, l: &Local, r: &common::Running) {
    for _ in 0..256 {
        match add.step_with(&l.eng(&r.engine)).expect("step") {
            Progress::Done { .. } => return,
            Progress::Stuck { reason } => panic!("stuck: {reason:?}"),
            _ => {}
        }
    }
    panic!("the add did not end");
}

/// M-1: a class A resume (the dead tenure's EPOCH is on the bucket, nothing is
/// local) adopts it, claims, writes the CONFIG, and the publisher begins at
/// the adopted EPOCH: it is `Live`, and the first FULL cut after the resume is
/// published and verifies.
#[test]
fn add_resume_class_a_publisher_goes_live() {
    for mode in all_modes() {
        let (mut l, r, host, intents) = die_at(mode, "epoch.after_put", 1);
        let mut re = reopen(&mut l, r, &host, &intents);
        assert!(
            matches!(
                re.plan,
                OpenPlan::Held {
                    class: HeldClass::A,
                    ..
                }
            ),
            "{mode:?}: {:?}",
            re.plan
        );
        let r = {
            let l: &Local = &l;
            let mut add = resumed_session(l, &mut re, &host, &intents);
            run_to_done(&mut add, l, &re.r);
            let f = add.finish().expect("done");
            // The chain: 3 FULLs, the dead tenure's EPOCH (adopted), the own
            // EPOCH, the CONFIG.
            assert_eq!(f.config_slot, CommitSeq(6), "{mode:?}");
            assert_eq!(f.publisher.state(), PublishState::Live, "{mode:?}");
            let mut r = re.r;
            write_and_cut(&mut r, 20, 2, 700);
            let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
            assert_eq!(tip.0, 7, "{mode:?}: the first FULL follows the CONFIG");
            assert_eq!(
                wait_tip(l, &f.publisher, tip),
                Ok(()),
                "{mode:?}: the FULL was published"
            );
            let volume_hash = l.codec().object_hash(&descriptor_bytes(mode));
            let (found, _) =
                discover_and_verify(&l.rig.env.fresh_store(), &*l.codec(), &volume_hash)
                    .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            assert_eq!(found.seq, tip, "{mode:?}");
            end(l, f);
            r
        };
        let _ = r.stop();
    }
}

/// S-4, before the flip: the intent goes, the hold and the lease are given
/// back, the bucket keeps what was uploaded, and the next fresh start refuses
/// that prefix (M-4a) until the operator empties it.
#[test]
fn abandon_before_the_flip_leaves_the_bucket_and_the_next_start_refuses() {
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    run_copy_rounds(&mut add);
    assert!(!data_keys(&host.backend).is_empty(), "the copy uploaded");
    l.pumped(|| add.abandon()).expect("abandon before the flip");
    assert!(intents.load().expect("load").is_none(), "intent removed");
    assert!(add.authority().is_none(), "the lease was given back");
    drop(add);
    // A fresh start finds a prefix that holds objects.
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut again = open_run(&l, l.add_config(), deps);
    let err = loop {
        match again.step() {
            Ok(_) => {}
            Err(e) => break e,
        }
    };
    assert!(matches!(err, AddError::BucketNotEmpty { .. }), "{err:?}");
}

fn run_copy_rounds(add: &mut lunix_sync::backendadd::BackendAdd) {
    for _ in 0..64 {
        if matches!(add.step().expect("step"), Progress::CopyDone { .. }) {
            return;
        }
    }
    panic!("the copy did not end");
}

/// S-4, class A: the resumed session is held with no local commit of epoch
/// > 0; `abandon` removes the intent and gives the hold back.
#[test]
fn abandon_is_allowed_in_class_a() {
    let (mut l, r, host, intents) = die_at(CryptoMode::Integrity, "epoch.before_put", 1);
    let mut re = reopen(&mut l, r, &host, &intents);
    assert!(matches!(
        re.plan,
        OpenPlan::Held {
            class: HeldClass::A,
            ..
        }
    ));
    {
        let l: &Local = &l;
        let mut add = resumed_session(l, &mut re, &host, &intents);
        assert!(is_busy(&re.r.engine), "held");
        add.abandon().expect("class A may be abandoned");
        assert!(intents.load().expect("load").is_none());
        assert!(!is_busy(&re.r.engine), "the hold is given back");
        assert!(matches!(
            add.step_with(&l.eng(&re.r.engine)),
            Err(AddError::Aborted)
        ));
    }
    let _ = re.r.stop();
}

/// S-4, class B: an EPOCH of the dead tenure is local; the bucket may hold
/// the CONFIG after it. `abandon` is refused and nothing changes.
#[test]
fn abandon_is_refused_in_class_b_and_from_config_put_on() {
    let (mut l, r, host, intents) = die_at(CryptoMode::Encrypted, "backendadd.after_epoch", 1);
    let mut re = reopen(&mut l, r, &host, &intents);
    assert!(matches!(
        re.plan,
        OpenPlan::Held {
            class: HeldClass::B,
            ..
        }
    ));
    {
        let l: &Local = &l;
        let mut add = resumed_session(l, &mut re, &host, &intents);
        let before = intents.load().expect("load").expect("intent");
        // `pumped`: a mutant that lets it through releases the lease, which
        // joins a renewer asleep on virtual time; the test must fail, not hang.
        let err = l.pumped(|| add.abandon()).expect_err("refused in class B");
        assert!(matches!(err, AddError::AbandonRefused { .. }), "{err:?}");
        assert_eq!(intents.load().expect("load"), Some(before), "unchanged");
        assert!(is_busy(&re.r.engine), "the hold is kept");
    }
    let _ = re.r.stop();

    // `ConfigPut` in a live session: refused too.
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    l.points.kill_at("backendadd.after_intent_config", 1);
    let (mut add, intents) = session(&l, &r, &host);
    let died = loop {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(Progress::Done { .. }) => panic!("the kill never fired"),
            Ok(_) => {}
            Err(e) => break e,
        }
    };
    assert!(matches!(died, AddError::Point(_)));
    assert!(matches!(
        intents.load().expect("load").map(|i| i.phase()),
        Some(Phase::ConfigPut { .. })
    ));
    let err = l
        .pumped(|| add.abandon())
        .expect_err("refused from ConfigPut on");
    assert!(matches!(err, AddError::AbandonRefused { .. }), "{err:?}");
}

/// S-4, class A in a live session: before the wrappers are armed `abandon`
/// works; once they are, it does not (the engine cannot be un-switched).
#[test]
fn abandon_in_a_live_session_stops_at_the_arm() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    l.points.kill_at("backendadd.after_intent_epoch", 1);
    let (mut add, intents) = session(&l, &r, &host);
    let died = loop {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(Progress::Done { .. }) => panic!("the kill never fired"),
            Ok(_) => {}
            Err(e) => break e,
        }
    };
    assert!(matches!(died, AddError::Point(_)));
    assert!(matches!(
        intents.load().expect("load").map(|i| i.phase()),
        Some(Phase::EpochPut { .. })
    ));
    assert!(!add.is_armed());
    l.pumped(|| add.abandon()).expect("class A, not armed");
    assert!(intents.load().expect("load").is_none());
    assert!(!is_busy(&r.engine), "the hold is given back");
    drop(add);

    // Armed: the EPOCH is local, refused.
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    l.points.kill_at("backendadd.after_epoch", 1);
    let (mut add, intents) = session(&l, &r, &host);
    let died = loop {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(Progress::Done { .. }) => panic!("the kill never fired"),
            Ok(_) => {}
            Err(e) => break e,
        }
    };
    assert!(matches!(died, AddError::Point(_)));
    assert!(add.is_armed());
    assert!(matches!(
        l.pumped(|| add.abandon()),
        Err(AddError::AbandonRefused { .. })
    ));
    assert!(intents.load().expect("load").is_some());
}

/// A CONFIG of an older epoch whose parent is our EPOCH, sealed for the slot
/// after it.
fn lower_epoch_config(
    l: &Local,
    r: &common::Running,
    epoch_slot: u64,
    ours: Epoch,
) -> lunix_iface::crypto::SealedCommit {
    let codec = l.codec();
    let parent_bytes = CommitStore::get(&r.store, CommitSeq(epoch_slot)).expect("EPOCH");
    let parent = *codec
        .open_commit(CommitSeq(epoch_slot), &parent_bytes)
        .expect("opens")
        .common();
    let golden = decode_object(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../lunix-format/tests/golden/06-commit-config.bin"
    )))
    .expect("golden config")
    .commit;
    let Commit::Config(mut c) = golden else {
        panic!("golden is a config")
    };
    c.common = CommonHeader {
        kind: CommitKind::Config,
        commit_seq: CommitSeq(epoch_slot + 1),
        epoch: Epoch(ours.0 - 1),
        parent_hash: codec.object_hash(&parent_bytes),
        created_at: parent.created_at,
    };
    codec.seal_commit(&Commit::Config(c)).expect("seal")
}

/// A lower-epoch commit that links to our EPOCH sits at the CONFIG slot: the
/// driver reads it, tries to `adopt` it, and the engine refuses (an epoch
/// below the local tip's cannot extend the chain): a typed stop, the hold and
/// the local chain as they were, and the same answer on a retry.
#[test]
fn add_config_slot_taken_by_a_lower_epoch_commit_is_adopted_or_stops_typed() {
    for mode in all_modes() {
        let (l, r) = Local::with_data(mode);
        let host = l.rig.host("a");
        let (mut add, _) = session(&l, &r, &host);
        let epoch_slot = loop {
            if let Progress::EpochClaimed { seq } = add.step_with(&l.eng(&r.engine)).expect("step")
            {
                break seq;
            }
        };
        let ours = add.authority().expect("lease").epoch();
        let sealed = lower_epoch_config(&l, &r, epoch_slot, ours);
        l.rig.env.put(epoch_slot + 1, &sealed.bytes);
        let tip = CommitStore::tip(&r.store).expect("tip");
        for round in 0..2 {
            let err = add
                .step_with(&l.eng(&r.engine))
                .expect_err("the engine refuses the adoption");
            assert!(
                matches!(&err, AddError::Control { op, .. } if op.contains("adopt")),
                "{mode:?} round {round}: {err:?}"
            );
            assert!(add.status().held, "{mode:?}: the hold is kept");
            assert!(is_busy(&r.engine), "{mode:?}");
            assert_eq!(CommitStore::tip(&r.store).expect("tip"), tip, "{mode:?}");
        }
        // The occupant's bytes were never replaced.
        let key = host
            .backend
            .volume_key(&paths::commit(CommitSeq(epoch_slot + 1)))
            .expect("key");
        assert_eq!(
            host.backend
                .get(&key, 1 << 24)
                .expect("occupant")
                .body
                .to_vec(),
            sealed.bytes
        );
    }
}

/// Review 27 N-1: a class B session holds its lease armed (the engine's wrapper
/// has it since the open): the add cannot replace it, whatever it reads.
#[test]
fn add_resume_class_b_lease_is_armed_and_never_replaced() {
    let (mut l, r, host, intents) = die_at(CryptoMode::Plain, "backendadd.after_epoch", 1);
    let mut re = reopen(&mut l, r, &host, &intents);
    assert!(matches!(
        re.plan,
        OpenPlan::Held {
            class: HeldClass::B,
            ..
        }
    ));
    {
        let l: &Local = &l;
        let mut add = resumed_session(l, &mut re, &host, &intents);
        assert!(add.is_armed(), "the lease is the engine's");
        let err = add
            .reacquire_if_fenced()
            .expect_err("not the add's to replace");
        assert!(matches!(err, AddError::ReacquireAfterArming), "{err:?}");
        run_to_done(&mut add, l, &re.r);
        let f = add.finish().expect("done");
        end(l, f);
    }
    let _ = re.r.stop();
}

/// Review 27 N-2: an add that ends before the flip takes the barrier's bound
/// off the pins with it.
#[test]
fn add_abort_lifts_the_pins_bound_of_the_barrier() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let mut ended = false;
    for _ in 0..64 {
        if matches!(
            add.step_with(&l.eng(&r.engine)).expect("step"),
            Progress::CommitsPut { .. }
        ) {
            ended = true;
            break;
        }
    }
    assert!(ended, "the barrier ran");
    let holds = l.holds();
    assert_ne!(holds.window_hi(), u64::MAX, "the barrier bounded the pins");
    l.pumped(|| add.abort()).expect("abort before the flip");
    assert_eq!(holds.window_hi(), u64::MAX, "the bound is lifted");
}

/// Review 28 S7: an occupant of the CONFIG slot that does not decode is a
/// foreign occupant: a typed stop with the hold kept and the bytes untouched,
/// not a bucket call that failed.
#[test]
fn add_config_slot_taken_by_undecodable_bytes_is_a_typed_stop() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let epoch_slot = loop {
        if let Progress::EpochClaimed { seq } = add.step_with(&l.eng(&r.engine)).expect("step") {
            break seq;
        }
    };
    let junk = vec![0xAB; 96];
    l.rig.env.put(epoch_slot + 1, &junk);
    let p = add.step_with(&l.eng(&r.engine)).expect("a typed stop");
    assert_eq!(
        p,
        Progress::Stuck {
            reason: StuckReason::OccupantNotChild
        }
    );
    assert!(add.status().held);
    assert!(is_busy(&r.engine));
    let key = host
        .backend
        .volume_key(&paths::commit(CommitSeq(epoch_slot + 1)))
        .expect("key");
    assert_eq!(
        host.backend.get(&key, 1 << 24).expect("occupant").body,
        junk
    );
}

/// Review 28 S7: a lower-epoch occupant that is gone again when the driver
/// reads it to adopt it reads as `Ambiguous` (as the first read of the same
/// slot does), not as a failed bucket call; the retry decides.
#[test]
fn add_config_occupant_that_vanishes_before_the_adoption_is_ambiguous() {
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let epoch_slot = loop {
        if let Progress::EpochClaimed { seq } = add.step_with(&l.eng(&r.engine)).expect("step") {
            break seq;
        }
    };
    let ours = add.authority().expect("lease").epoch();
    let sealed = lower_epoch_config(&l, &r, epoch_slot, ours);
    l.rig.env.put(epoch_slot + 1, &sealed.bytes);
    // The first read (the judgement) finds the occupant, the second (the
    // adoption) finds nothing.
    host.handle.script(
        Select::Kind(OpKind::Get),
        &paths::commit(CommitSeq(epoch_slot + 1)),
        Calls::Nth(2),
        Fault::Status(404),
    );
    let p = add.step_with(&l.eng(&r.engine)).expect("a typed stop");
    assert_eq!(
        p,
        Progress::Stuck {
            reason: StuckReason::Ambiguous
        }
    );
    assert!(add.status().held);
    host.handle.clear();
    // The retry reads it again and the engine's own answer follows.
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("the engine refuses the adoption");
    assert!(
        matches!(&err, AddError::Control { op, .. } if op.contains("adopt")),
        "{err:?}"
    );
}

/// Fable S-2: a class A resume whose lease latched between the build of its
/// publisher and the retry does not keep that publisher. The intent store
/// fails once after the publisher was built (the first step ends in an error),
/// the lease latches by grace, the retry re-acquires, and the add finishes
/// with a publisher built on the new lease (the old one could never confirm
/// the new tenure's EPOCH).
#[test]
fn add_resume_class_a_replaced_lease_gets_a_new_publisher() {
    let (mut l, r, host, intents) = die_at(CryptoMode::Plain, "epoch.before_put", 1);
    let mut re = reopen(&mut l, r, &host, &intents);
    assert!(matches!(
        re.plan,
        OpenPlan::Held {
            class: HeldClass::A,
            ..
        }
    ));
    {
        let l: &Local = &l;
        let flaky = FlakyIntents::new(intents.clone());
        let mut deps = l.add_deps(&re.r, intents.clone(), &host, open_space());
        deps.ports.intents = flaky.clone();
        let add = lunix_sync::backendadd::BackendAdd::resume(
            l.add_config(),
            deps,
            &re.plan,
            re.hold.take().expect("hold"),
            re.auth.take(),
        )
        .expect("resume");
        let mut add = Run::wrap(l, add);
        flaky.script(&[StoreFate::FailBefore]);
        let err = add
            .step_with(&l.eng(&re.r.engine))
            .expect_err("the intent store fails");
        assert!(matches!(err, AddError::Intent(_)), "{err:?}");
        assert!(add.publisher_state().is_some(), "the publisher was built");
        // The lease latches by grace before the retry.
        let old = add.authority().expect("lease").clone();
        l.pumped(|| old.stop_renewer());
        // The test lease lives 10 000 s, plus the skew and the grace.
        l.rig.clock.advance(Duration::from_secs(10_100));
        assert_eq!(old.fence(), FenceState::Fenced);
        run_to_done(&mut add, l, &re.r);
        let f = add.finish().expect("done");
        assert!(f.authority.epoch() > old.epoch(), "a new tenure");
        assert_eq!(f.publisher.state(), PublishState::Live);
        end(l, f);
    }
    let _ = re.r.stop();
}

/// A resumed lease that would not carry the claim is a typed stop, not an
/// abort: the hold is kept, the intent still announces the claim, and nothing
/// is armed.
#[test]
fn a_resumed_lease_that_cannot_carry_the_claim_stops_typed() {
    let (mut l, r, host, intents) = die_at(CryptoMode::Plain, "epoch.before_put", 1);
    let mut re = reopen(&mut l, r, &host, &intents);
    {
        let l: &Local = &l;
        let deps = l.add_deps(&re.r, intents.clone(), &host, open_space());
        let mut cfg = l.add_config();
        // More validity than a lease can have.
        cfg.min_validity = Some(Duration::from_secs(1_000_000));
        let add = lunix_sync::backendadd::BackendAdd::resume(
            cfg,
            deps,
            &re.plan,
            re.hold.take().expect("hold"),
            re.auth.take(),
        )
        .expect("resume");
        let mut add = Run::wrap(l, add);
        let p = add.step_with(&l.eng(&re.r.engine)).expect("typed");
        assert_eq!(
            p,
            Progress::Stuck {
                reason: StuckReason::LeaseUnfit
            }
        );
        assert!(add.status().held);
        assert!(!add.is_armed());
        assert!(is_busy(&re.r.engine));
        assert!(matches!(
            intents.load().expect("load").map(|i| i.phase()),
            Some(Phase::EpochPut { .. })
        ));
    }
    let _ = re.r.stop();
}
