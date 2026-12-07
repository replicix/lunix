//! Contract tests for the phase 2 seams (plan 02, M0): the defaults a volume
//! with no backend runs with, and the rules of the small value types.

use std::sync::Arc;
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, TimeMs, WriteSeq};
use lunix_iface::gc::{DeleteFence, DeleteReport, RemoteKey};
use lunix_iface::space::{NoPressure, PressureLevel, SpacePressure};
use lunix_iface::store::{PinKind, PinRoot, PinSource, PinUnion};
use lunix_iface::sync::{
    AuthorityState, CommitObserver, CommitPublished, ConfigSpec, ControlKind, FenceState,
    NoAuthority, NoObserver,
};
use lunix_iface::ErrorKind;

fn published() -> CommitPublished {
    CommitPublished {
        commit_seq: CommitSeq(7),
        cut_seq: WriteSeq(42),
        epoch: Epoch(0),
        created_at: TimeMs(1),
        new_segments: Vec::new(),
        map_packs: Vec::new(),
        index_runs: Vec::new(),
        commit_bytes: 100,
        object_bytes: 0,
        bytes_admitted: 4096,
    }
}

#[test]
fn no_authority_is_a_live_volume_with_nothing_published() {
    let a = NoAuthority;
    assert_eq!(a.epoch(), Epoch(0), "a local-only volume has epoch 0");
    assert_eq!(a.fence(), FenceState::Live);
    assert!(a.fence().admits_writes());
    assert!(!a.fence().is_fenced());
    assert_eq!(a.valid_until(), None);
    assert_eq!(a.authority_tip(), None);
    assert_eq!(a.published_cut_seq(), None);
}

#[test]
fn no_authority_is_usable_as_a_trait_object() {
    let a: Box<dyn AuthorityState> = Box::new(NoAuthority);
    assert_eq!(a.epoch(), Epoch(0));
}

#[test]
fn fence_states_admit_writes_only_when_live() {
    let fencing = FenceState::Fencing {
        since: Duration::from_secs(3),
    };
    assert!(FenceState::Live.admits_writes());
    assert!(!fencing.admits_writes(), "Fencing parks writes");
    assert!(
        !FenceState::Claiming.admits_writes(),
        "Claiming parks writes"
    );
    assert!(
        !FenceState::Claiming.is_fenced(),
        "Claiming is not terminal: it leaves for Live"
    );
    assert!(!FenceState::Fenced.admits_writes());
    assert!(!fencing.is_fenced(), "Fencing can return to Live");
    assert!(FenceState::Fenced.is_fenced());
}

#[test]
fn no_observer_accepts_commits_and_is_a_trait_object() {
    let o: Box<dyn CommitObserver> = Box::new(NoObserver);
    o.committed(&published());
}

#[test]
fn control_kind_reports_its_slot() {
    let epoch = ControlKind::Epoch {
        slot: CommitSeq(9),
        epoch: Epoch(2),
        authority: Some("main".to_owned()),
    };
    let config = ControlKind::Config {
        slot: CommitSeq(11),
        epoch: Epoch(2),
        config: ConfigSpec {
            config_version: 1,
            detached: false,
            authority: "main".to_owned(),
            policy_ver: 0,
            backends: Vec::new(),
            policy: Vec::new(),
        },
    };
    assert_eq!(epoch.slot(), CommitSeq(9));
    assert_eq!(config.slot(), CommitSeq(11));
    assert_eq!(epoch.epoch(), Epoch(2));
    assert_eq!(config.epoch(), Epoch(2));
}

#[test]
fn unpublished_is_a_distinct_pin_kind() {
    let root = PinRoot {
        kind: PinKind::Unpublished,
        name: CommitSeq(7).to_string(),
        commit_seq: CommitSeq(7),
        deadline: None,
    };
    for other in [PinKind::Snapshot, PinKind::Reader, PinKind::Hold] {
        assert_ne!(root.kind, other);
    }
    assert_eq!(root.name, "0000000000000007");
}

struct Fixed {
    used: u64,
    max: u64,
}

impl SpacePressure for Fixed {
    fn unsynced_bytes(&self) -> u64 {
        self.used
    }
    fn unsynced_max(&self) -> u64 {
        self.max
    }
    fn drain_rate(&self) -> Option<u64> {
        None
    }
}

#[test]
fn no_pressure_is_always_clear() {
    assert_eq!(NoPressure.unsynced_bytes(), 0);
    assert_eq!(NoPressure.unsynced_max(), 0);
    assert_eq!(NoPressure.drain_rate(), None);
    assert_eq!(NoPressure.level(), PressureLevel::Clear);
}

#[test]
fn pressure_levels_follow_the_three_quarter_band() {
    let at = |used: u64, max: u64| Fixed { used, max }.level();
    assert_eq!(at(0, 400), PressureLevel::Clear);
    assert_eq!(at(299, 400), PressureLevel::Clear, "just below 3/4");
    assert_eq!(
        at(300, 400),
        PressureLevel::Paced,
        "3/4 is the band's start"
    );
    assert_eq!(at(399, 400), PressureLevel::Paced);
    assert_eq!(at(400, 400), PressureLevel::Stalled, "the cap stalls");
    assert_eq!(at(u64::MAX, 400), PressureLevel::Stalled);
    assert_eq!(at(u64::MAX, 0), PressureLevel::Clear, "no cap, no pressure");
    assert_eq!(
        at(u64::MAX - 1, u64::MAX),
        PressureLevel::Paced,
        "no overflow"
    );
    assert!(PressureLevel::Clear < PressureLevel::Paced);
    assert!(PressureLevel::Paced < PressureLevel::Stalled);
}

#[test]
fn remote_keys_are_normalised_or_refused() {
    for ok in ["segments/000001", "commits/0000000000000007", "volume"] {
        assert_eq!(RemoteKey::new(ok).expect("valid key").as_str(), ok);
    }
    let too_long = "a".repeat(1025);
    for bad in [
        "",
        "/segments/1",
        "segments//1",
        "segments/1/",
        "segments/../x",
        "./x",
        "a\0b",
        "a\nb",
        "a\\b",
        too_long.as_str(),
    ] {
        let err = RemoteKey::new(bad).expect_err("must be refused");
        assert_eq!(err.kind(), ErrorKind::Invalid, "key {bad:?}");
    }
    RemoteKey::new("a".repeat(1024)).expect("1024 bytes is the limit");
}

#[test]
fn delete_fence_expires_at_valid_until() {
    let f = DeleteFence {
        epoch: Epoch(2),
        valid_until: Duration::from_secs(10),
    };
    let none = Duration::ZERO;
    assert!(f.permits(Duration::ZERO, none));
    assert!(f.permits(Duration::from_millis(9_999), none));
    assert!(
        !f.permits(Duration::from_secs(10), none),
        "valid_until itself is expired"
    );
    assert!(!f.permits(Duration::from_secs(11), none));
    let margin = Duration::from_secs(5);
    assert!(f.permits(Duration::from_millis(4_999), margin));
    assert!(
        !f.permits(Duration::from_secs(5), margin),
        "the margin is kept"
    );
    assert!(
        !f.permits(Duration::ZERO, Duration::from_secs(60)),
        "a margin beyond the fence"
    );
}

#[test]
fn delete_report_default_accounts_for_nothing() {
    let r = DeleteReport::default();
    assert_eq!(r.total(), 0);
    let k = RemoteKey::new("segments/1").expect("valid key");
    let r = DeleteReport {
        deleted: vec![k.clone()],
        unsent: vec![k.clone(), k],
        ..DeleteReport::default()
    };
    assert_eq!(r.total(), 3);
    let k2 = RemoteKey::new("segments/2").expect("valid key");
    let all = vec![RemoteKey::new("segments/1").expect("valid key"), k2.clone()];
    let ok = DeleteReport {
        deleted: vec![k2],
        ambiguous: vec![all[0].clone()],
        ..DeleteReport::default()
    };
    assert!(ok.accounts_for(&all));
    assert!(!ok.accounts_for(&all[..1]), "an extra key in the report");
    assert!(!DeleteReport::default().accounts_for(&all), "a missing key");
    let twice = DeleteReport {
        deleted: all.clone(),
        unsent: all.clone(),
        ..DeleteReport::default()
    };
    assert!(!twice.accounts_for(&all), "a key in two lists");
}

struct FixedPins(Vec<PinRoot>);

impl PinSource for FixedPins {
    fn roots(&self) -> lunix_iface::Result<Vec<PinRoot>> {
        Ok(self.0.clone())
    }
}

struct Broken;

impl PinSource for Broken {
    fn roots(&self) -> lunix_iface::Result<Vec<PinRoot>> {
        Err(lunix_iface::Error::Corrupt {
            what: "pin",
            detail: "undecodable",
        })
    }
}

fn pin(kind: PinKind, seq: u64) -> PinRoot {
    PinRoot {
        kind,
        name: CommitSeq(seq).to_string(),
        commit_seq: CommitSeq(seq),
        deadline: None,
    }
}

#[test]
fn pin_union_holds_a_pin_from_either_source() {
    let local: Arc<dyn PinSource> = Arc::new(FixedPins(vec![pin(PinKind::Snapshot, 3)]));
    let unpublished: Arc<dyn PinSource> = Arc::new(FixedPins(vec![pin(PinKind::Unpublished, 9)]));
    let union = PinUnion::new(vec![local, unpublished]);
    let roots = union.roots().expect("roots");
    assert!(
        roots.contains(&pin(PinKind::Snapshot, 3)),
        "pin of the first source"
    );
    assert!(
        roots.contains(&pin(PinKind::Unpublished, 9)),
        "pin of the second source"
    );
    assert_eq!(roots.len(), 2);
}

#[test]
fn pin_union_of_nothing_has_no_pins_and_a_broken_source_fails_it() {
    assert!(PinUnion::default().roots().expect("roots").is_empty());
    let ok: Arc<dyn PinSource> = Arc::new(FixedPins(vec![pin(PinKind::Hold, 1)]));
    let bad: Arc<dyn PinSource> = Arc::new(Broken);
    let err = PinUnion::new(vec![ok, bad]).roots().expect_err("must fail");
    assert_eq!(
        err.kind(),
        ErrorKind::Corrupt,
        "GC must not run past an unreadable pin"
    );
}
