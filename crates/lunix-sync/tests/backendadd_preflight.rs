//! M9 step 0: every refusal of the preflight, the notices, the resume of an
//! earlier intent and the crash point `backendadd.begin`.

mod backendadd_common;
mod chain_common;

use std::sync::Arc;

use backendadd_common::*;
use lunix_format::commit::Commit;
use lunix_format::CryptoMode;
use lunix_iface::space::ThrottleState;
use lunix_s3::doctor::Verdict;
use lunix_sync::backendadd::preflight::run;
use lunix_sync::backendadd::{
    AddError, IntentError, IntentStore, Notice, Phase, PreflightDeps, UrlRefused,
};

fn deps<'a>(
    ports: &'a lunix_sync::backendadd::Ports,
    probe: &'a FixedProbe,
    space: &'a lunix_testkit::MemSpace,
) -> PreflightDeps<'a> {
    PreflightDeps {
        ports,
        probe,
        space,
    }
}

fn pass() -> FixedProbe {
    FixedProbe(Ok(Verdict::Authority))
}

/// Runs step 0 on a fresh rig and returns the outcome with the intent still in
/// the store.
fn try_run(
    rig: &Rig,
    cfg: &lunix_sync::backendadd::AddConfig,
    probe: &FixedProbe,
) -> Result<lunix_sync::backendadd::Preflight, AddError> {
    let space = open_space();
    let ports = rig.ports();
    run(cfg, &deps(&ports, probe, &space))
}

fn assert_nothing_started(rig: &Rig) {
    assert_eq!(
        rig.intents.load().expect("load"),
        None,
        "a refused preflight leaves no intent"
    );
    assert_eq!(rig.points.count("backendadd.begin"), 0);
}

#[test]
fn a_local_volume_passes_and_the_begun_intent_is_durable_in_every_mode() {
    for mode in all_modes() {
        let rig = Rig::new(mode, 3);
        let pf = try_run(&rig, &rig.config(), &pass()).expect("preflight");
        assert!(!pf.resumed, "{mode:?}");
        assert_eq!(pf.url, "s3://bucket/vol");
        assert_eq!(pf.volume_bytes(), rig.descriptor.as_slice());
        let stored = rig.intents.load().expect("load").expect("intent");
        assert_eq!(stored.phase(), Phase::Begun);
        assert_eq!(stored.backend_id(), "s3-main");
        assert_eq!(stored.volume_hash(), &rig.volume_hash());
        assert_eq!(rig.points.count("backendadd.begin"), 1);
    }
}

#[test]
fn add_refuses_a_url_with_userinfo_query_or_fragment() {
    let rig = Rig::new(CryptoMode::Encrypted, 2);
    for (url, want) in [
        ("s3://AKIAEXAMPLE:secret@bucket/vol", UrlRefused::Userinfo),
        ("s3://bucket/vol?endpoint=http://x", UrlRefused::Query),
        ("s3://bucket/vol#frag", UrlRefused::Fragment),
    ] {
        let mut cfg = rig.config();
        cfg.url = url.to_owned();
        let err = try_run(&rig, &cfg, &pass()).expect_err(url);
        assert!(
            matches!(&err, AddError::Url(u) if *u == want),
            "{url}: {err:?}"
        );
        assert_nothing_started(&rig);
    }
}

#[test]
fn add_refuses_an_unsynced_cap_of_zero() {
    let rig = Rig::new(CryptoMode::Integrity, 2);
    let mut cfg = rig.config();
    cfg.unsynced_max = 0;
    let err = try_run(&rig, &cfg, &pass()).expect_err("no cap");
    assert!(matches!(err, AddError::UnsyncedMaxZero), "{err:?}");
    assert_nothing_started(&rig);
}

#[test]
fn add_plain_requires_ack() {
    let rig = Rig::new(CryptoMode::Plain, 2);
    let mut cfg = rig.config();
    cfg.ack_plain = false;
    let err = try_run(&rig, &cfg, &pass()).expect_err("no ack");
    assert!(matches!(err, AddError::PlainNeedsAck), "{err:?}");
    assert_nothing_started(&rig);
    cfg.ack_plain = true;
    try_run(&rig, &cfg, &pass()).expect("acknowledged");
    // The acknowledgement is for plain volumes only.
    let other = Rig::new(CryptoMode::Encrypted, 2);
    let mut cfg = other.config();
    cfg.ack_plain = false;
    try_run(&other, &cfg, &pass()).expect("encrypted needs none");
}

#[test]
fn add_doctor_fail_refuses() {
    let rig = Rig::new(CryptoMode::Encrypted, 2);
    for verdict in [Verdict::MirrorOnly, Verdict::NotCapable, Verdict::CannotRun] {
        let err = try_run(&rig, &rig.config(), &FixedProbe(Ok(verdict))).expect_err("refused");
        assert!(
            matches!(err, AddError::DoctorRefused { verdict: v } if v == verdict),
            "{verdict:?}: {err:?}"
        );
        assert_nothing_started(&rig);
    }
    let err = try_run(&rig, &rig.config(), &FixedProbe(Err("no network"))).expect_err("no run");
    assert!(matches!(err, AddError::DoctorFailed(_)), "{err:?}");
    assert_nothing_started(&rig);

    // Warnings need the operator's acceptance.
    let warn = FixedProbe(Ok(Verdict::AuthorityWithWarnings));
    let err = try_run(&rig, &rig.config(), &warn).expect_err("warnings");
    assert!(matches!(err, AddError::DoctorWarnings), "{err:?}");
    assert_nothing_started(&rig);
    let mut cfg = rig.config();
    cfg.accept_warnings = true;
    try_run(&rig, &cfg, &warn).expect("accepted");
}

#[test]
fn add_refuses_under_space_margin() {
    let rig = Rig::new(CryptoMode::Encrypted, 2);
    let ports = rig.ports();
    let probe = pass();
    for state in [
        ThrottleState::Slowdown,
        ThrottleState::Stop,
        ThrottleState::Full,
    ] {
        let space = open_space();
        space.set_throttle_state(state);
        let err = run(&rig.config(), &deps(&ports, &probe, &space)).expect_err("not open");
        assert!(
            matches!(err, AddError::SpaceNotOpen { state: s } if s == state),
            "{state:?}: {err:?}"
        );
        assert_nothing_started(&rig);
    }
    let space = open_space();
    run(&rig.config(), &deps(&ports, &probe, &space)).expect("open passes");
}

/// S-11: the retained chain of a local-only volume has no EPOCH, CONFIG or
/// commit of epoch > 0; a start (no intent) refuses each.
#[test]
fn add_refuses_a_local_chain_with_an_epoch_config_or_epoch_above_zero() {
    for mode in all_modes() {
        let chains: Vec<(&str, Rig, u64)> = vec![
            (
                "an EPOCH",
                Rig::with_chain(mode, |b| {
                    b.fulls(2, 0);
                    b.epoch(1);
                }),
                3,
            ),
            (
                "a CONFIG",
                Rig::with_chain(mode, |b| {
                    b.fulls(1, 0);
                    b.config(0);
                    b.fulls(2, 0);
                }),
                2,
            ),
            (
                "a FULL of epoch 2",
                Rig::with_chain(mode, |b| {
                    b.fulls(1, 0);
                    b.full(2, 0);
                    b.fulls(1, 2);
                }),
                3,
            ),
        ];
        for (what, rig, newest) in chains {
            let err = try_run(&rig, &rig.config(), &pass()).expect_err(what);
            assert!(
                matches!(err, AddError::NotLocalOnly { seq } if seq == newest),
                "{mode:?} {what}: {err:?}"
            );
            assert_nothing_started(&rig);
        }
    }
}

#[test]
fn a_chain_of_epoch_zero_commits_is_local_only_however_long() {
    let rig = Rig::with_chain(CryptoMode::Encrypted, |b| {
        b.fulls(5, 0);
        b.delta(0);
        b.fulls(3, 0);
    });
    try_run(&rig, &rig.config(), &pass()).expect("local only");
}

#[test]
fn an_intent_of_this_operation_is_adopted_and_another_is_refused() {
    let rig = Rig::new(CryptoMode::Encrypted, 3);
    let first = try_run(&rig, &rig.config(), &pass()).expect("first");
    // Same backend, same URL (typed differently): the resume adopts it.
    let mut cfg = rig.config();
    cfg.url = "s3://bucket/vol/".to_owned();
    let again = try_run(
        &rig,
        &cfg,
        &FixedProbe(Err("a resume does not run the doctor")),
    )
    .expect("resume");
    assert!(again.resumed);
    assert_eq!(again.intent, first.intent);
    assert_eq!(rig.points.count("backendadd.begin"), 1, "no second begin");

    // Another backend id, or another URL, is another operation.
    for (id, url) in [
        ("other", "s3://bucket/vol"),
        ("s3-main", "s3://bucket/other"),
    ] {
        let mut cfg = rig.config();
        cfg.backend_id = id.to_owned();
        cfg.url = url.to_owned();
        let err = try_run(&rig, &cfg, &pass()).expect_err("other operation");
        assert!(
            matches!(&err, AddError::OtherAddInProgress { backend_id } if backend_id == "s3-main"),
            "{id} {url}: {err:?}"
        );
    }
}

#[test]
fn an_intent_of_another_volume_or_a_damaged_one_is_refused_never_ignored() {
    let rig = Rig::new(CryptoMode::Encrypted, 3);
    let foreign =
        lunix_sync::backendadd::Intent::begun("s3-main", "s3://bucket/vol", false, [9; 32])
            .expect("intent");
    rig.intents.store(&foreign).expect("store");
    let err = try_run(&rig, &rig.config(), &pass()).expect_err("foreign");
    assert!(
        matches!(err, AddError::Intent(IntentError::OtherVolume)),
        "{err:?}"
    );
    rig.intents.set_raw(Some(b"garbage".to_vec()));
    let err = try_run(&rig, &rig.config(), &pass()).expect_err("damaged");
    assert!(
        matches!(err, AddError::Intent(IntentError::Damaged { .. })),
        "{err:?}"
    );
}

#[test]
fn an_intent_past_the_flip_is_the_resume_drivers_not_step_0() {
    let rig = Rig::with_chain(CryptoMode::Encrypted, |b| {
        b.fulls(2, 0);
        b.epoch(1);
    });
    let mark = lunix_sync::backendadd::Mark::new(0, 2, [1; 32]).expect("mark");
    let i = lunix_sync::backendadd::Intent::begun(
        "s3-main",
        "s3://bucket/vol",
        false,
        rig.volume_hash(),
    )
    .expect("intent")
    .with_phase(Phase::EpochPut {
        mark,
        lease_epoch: 1,
    })
    .expect("phase");
    rig.intents.store(&i).expect("store");
    let err = try_run(&rig, &rig.config(), &pass()).expect_err("past the flip");
    assert!(matches!(err, AddError::PastTheFlip), "{err:?}");
}

/// The real doctor against the fault store, through `Target::new`: a bucket
/// with no conditional writes is refused, one whose skew cannot be measured
/// (no signed client) passes only with the warnings accepted.
#[test]
fn the_real_doctor_on_the_fault_store_decides_the_verdict() {
    use lunix_iface::clock::ManualClock;
    use lunix_s3::doctor::{run as doctor_run, Options, Target};
    use lunix_s3fault::{Bucket, Preset};

    struct OnFaultStore(Preset);
    impl lunix_sync::backendadd::AuthorityProbe for OnFaultStore {
        fn verdict(&self) -> lunix_iface::Result<Verdict> {
            let bucket = Bucket::builder().preset(self.0).seed(11).build();
            let target = Target::new(
                bucket.handle("doctor"),
                "pfx",
                None,
                Arc::new(ManualClock::new(lunix_format::TimeMs(1_800_000_000_000))),
                "fault store",
            );
            let report =
                chain_common::shared_rt().block_on(doctor_run(&target, &Options::default()));
            Ok(report.verdict)
        }
    }

    let rig = Rig::new(CryptoMode::Encrypted, 2);
    let space = open_space();
    let ports = rig.ports();
    let run_with = |preset, accept| {
        let mut cfg = rig.config();
        cfg.accept_warnings = accept;
        let probe = OnFaultStore(preset);
        run(
            &cfg,
            &PreflightDeps {
                ports: &ports,
                probe: &probe,
                space: &*space,
            },
        )
    };
    let err = run_with(Preset::NoConditional, true).expect_err("mirror only");
    assert!(
        matches!(
            err,
            AddError::DoctorRefused {
                verdict: Verdict::MirrorOnly | Verdict::NotCapable
            }
        ),
        "{err:?}"
    );
    assert_nothing_started(&rig);
    let err = run_with(Preset::MinioLike, false).expect_err("warnings");
    assert!(matches!(err, AddError::DoctorWarnings), "{err:?}");
    assert_nothing_started(&rig);
    run_with(Preset::MinioLike, true).expect("accepted warnings");
}

#[test]
fn integrity_with_only_a_key_file_slot_gets_the_notice() {
    let rig = Rig::new(CryptoMode::Integrity, 2);
    rig.write_keyring(&keyring_bytes(CryptoMode::Integrity, false, 1));
    let pf = try_run(&rig, &rig.config(), &pass()).expect("preflight");
    assert_eq!(pf.notices, vec![Notice::IntegrityKeyFileOnly]);

    let rig = Rig::new(CryptoMode::Integrity, 2);
    // `Rig::new` writes a keyring with a passphrase slot too.
    let pf = try_run(&rig, &rig.config(), &pass()).expect("preflight");
    assert!(pf.notices.is_empty(), "{:?}", pf.notices);

    for mode in [CryptoMode::Encrypted, CryptoMode::Plain] {
        let rig = Rig::new(mode, 2);
        let pf = try_run(&rig, &rig.config(), &pass()).expect("preflight");
        assert!(pf.notices.is_empty());
    }
}

/// Crash point `backendadd.begin`: the intent is durable before the hit, a
/// restart adopts it.
#[test]
fn a_crash_at_begin_leaves_the_intent_and_the_restart_adopts_it() {
    let rig = Rig::new(CryptoMode::Encrypted, 3);
    rig.points.kill_at("backendadd.begin", 1);
    let err = try_run(&rig, &rig.config(), &pass()).expect_err("killed");
    assert!(matches!(err, AddError::Point(_)), "{err:?}");
    assert!(rig.points.killed.load(std::sync::atomic::Ordering::SeqCst));
    let i = rig
        .intents
        .load()
        .expect("load")
        .expect("durable before the point");
    assert_eq!(i.phase(), Phase::Begun);
    rig.points.disarm();
    let again = try_run(&rig, &rig.config(), &pass()).expect("restart");
    assert!(again.resumed);
    assert_eq!(again.intent, i);
}

#[test]
fn the_chain_scan_reads_the_newest_config_and_marker() {
    // Pins the scan the refusals above rest on: the facts, not just the verdict.
    let rig = Rig::with_chain(CryptoMode::Encrypted, |b| {
        b.fulls(1, 0);
        b.config(0);
        b.fulls(1, 0);
    });
    let Commit::Config(c) = local_commit(&rig, 2) else {
        panic!("seq 2 is the CONFIG");
    };
    let facts = lunix_sync::backendadd::ChainFacts::scan(&rig.dir.inner, rig.vol.codec(), None)
        .expect("scan")
        .expect("chain");
    assert_eq!(facts.tip_seq.0, 3);
    assert_eq!(facts.marker.map(|m| m.seq.0), Some(2));
    let ids: Vec<String> = c.backends.iter().map(|b| b.id.clone()).collect();
    assert_eq!(facts.newest_config, Some(ids));
    let _ = Arc::new(());
}
