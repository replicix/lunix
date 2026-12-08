//! Plan 02 M8 item 6 (`ControlCommits for Engine`) with the stage 2 rulings:
//! the hold and the initial hold, seal, install and adopt, an open behind the
//! rollback floor (M-1), `Engine::abandon` (M-2), `CommitOutcome::Held` (S-2),
//! the id base of an own EPOCH installed live (S-3), no checkpoint write at
//! install (N-2) and the seal memory (N-8).
//!
//! The iface contract suite for `ControlCommits` (`lunix_iface::contract::sync`)
//! runs against the real engine below, one test per function.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use lunix_engine::{CommitOutcome, Engine, EngineConfig, OpenError};
use lunix_format::commit::{
    Commit, CommitKind, CommonHeader, Delta, EpochCommit, Full, RecordsCodec, TransferCommit,
    TransferReason,
};
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, Epoch, TimeMs, WriteSeq};
use lunix_iface::block::BlockEngine;
use lunix_iface::chain::Link;
use lunix_iface::contract::sync as contract;
use lunix_iface::contract::sync::{ControlFixture, Foreign};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CheckpointStore, CommitStore, VolumeDir};
use lunix_iface::sync::{
    AuthorityState, ConfigSpec, ControlCommits, ControlKind, FenceState, SealedControl,
};
use lunix_iface::ErrorKind;
use lunix_sync::chain::{raise_pins, PinRaise, Verified};
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, PlainCodec};

const CS: u32 = 16 << 10;
/// The epoch of the newest commit of a fixture chain.
const P: u64 = 2;
/// The lease epoch of an attach on a fixture chain.
const L: u64 = 4;

fn held(c: &mut EngineConfig) {
    c.start_held = true;
}

/// Held, with the background coordinator on and eager: any hold that ends
/// lets a cut start within a millisecond.
fn held_eager(c: &mut EngineConfig) {
    c.start_held = true;
    c.background = true;
    c.background_period = Duration::from_millis(1);
    c.commit_interval = Duration::ZERO;
}

fn eager(c: &mut EngineConfig) {
    c.commit_interval = Duration::ZERO;
}

/// A volume whose chain is genesis and an EPOCH of epoch `P`, opened at the
/// lease epoch `lease`.
fn chain_vol(lease: u64) -> (Vol, Arc<FakeAuthority>) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    v.put_control(false, P);
    let a = Arc::new(FakeAuthority::new(lease));
    v.authority = a.clone();
    // These tests make the control commits themselves.
    v.no_auto_epoch = true;
    (v, a)
}

fn open(v: &Vol) -> Running {
    v.open().map_err(|e| e.0).expect("open")
}

fn store_tip(store: &MemStore) -> CommitSeq {
    CommitStore::tip(store).expect("tip").expect("a commit")
}

fn commit_at(store: &MemStore, seq: CommitSeq) -> (Commit, Vec<u8>) {
    let bytes = CommitStore::get(store, seq).expect("commit bytes");
    let c = PlainCodec::new()
        .open_commit(seq, &bytes)
        .expect("commit opens");
    (c, bytes)
}

fn hash_of(bytes: &[u8]) -> [u8; 32] {
    PlainCodec::new().object_hash(bytes)
}

fn put(r: &mut Running, n: u64) -> Vec<u8> {
    let d = pattern(n, CS as usize);
    let off = (n % 8) * u64::from(CS);
    assert!(r.write((n % 2) as usize, off, &d, true).is_ok());
    d
}

fn cut(r: &Running) -> CommitSeq {
    own_epoch(r);
    match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { commit_seq, .. } => commit_seq,
        other => panic!("not committed: {other:?}"),
    }
}

fn epoch_kind(slot: CommitSeq, epoch: u64) -> ControlKind {
    ControlKind::Epoch {
        slot,
        epoch: Epoch(epoch),
        authority: None,
    }
}

fn spec(version: u64) -> ConfigSpec {
    ConfigSpec {
        config_version: version,
        detached: true,
        authority: String::new(),
        policy_ver: 0,
        backends: Vec::new(),
        policy: Vec::new(),
    }
}

// ------------------------------------------------- the contract fixture

/// The real engine over a stopped-and-reopened volume, as the contract suite
/// of `ControlCommits` wants it.
struct Fix {
    v: Vol,
    auth: Arc<FakeAuthority>,
    r: Option<Running>,
    seed: u64,
}

impl Fix {
    fn new() -> Self {
        let (v, auth) = chain_vol(L);
        let r = Some(open(&v));
        Self {
            v,
            auth,
            r,
            seed: 0,
        }
    }

    fn running(&self) -> &Running {
        self.r.as_ref().expect("a running engine")
    }

    fn restart(&mut self) {
        let r = self.r.take().expect("a running engine");
        self.seed += 1;
        self.v.absorb(r.stop(), self.seed);
        self.r = Some(open(&self.v));
    }

    fn tip_common(&self) -> (CommitSeq, CommonHeader, [u8; 32]) {
        let store = &self.running().store;
        let tip = store_tip(store);
        let (c, bytes) = commit_at(store, tip);
        (tip, *c.common(), hash_of(&bytes))
    }

    fn next_config_version(&self) -> u64 {
        let store = &self.running().store;
        let newest = (0..=store_tip(store).0)
            .rev()
            .find_map(|s| match commit_at(store, CommitSeq(s)).0 {
                Commit::Config(c) => Some(c.config_version),
                _ => None,
            })
            .unwrap_or(0);
        newest + 1
    }
}

fn seal_plain(c: &Commit) -> Vec<u8> {
    PlainCodec::new().seal_commit(c).expect("seal").bytes
}

impl ControlFixture for Fix {
    type Commits = Engine;

    fn commits(&self) -> &Engine {
        &self.running().engine
    }

    fn local_tip(&self) -> CommitSeq {
        store_tip(&self.running().store)
    }

    fn stored(&self, seq: CommitSeq) -> Option<Vec<u8>> {
        match CommitStore::get(&self.running().store, seq) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => panic!("reading commit {seq}: {e}"),
        }
    }

    fn lease_epoch(&self) -> Epoch {
        self.auth.epoch()
    }

    fn kind_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind {
        ControlKind::Epoch {
            slot,
            epoch,
            authority: None,
        }
    }

    fn config_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind {
        ControlKind::Config {
            slot,
            epoch,
            config: spec(self.next_config_version()),
        }
    }

    fn reopen(&mut self) {
        self.restart();
    }

    fn reopen_next_tenure(&mut self) {
        self.auth.set_epoch(self.auth.epoch().0 + 1);
        self.restart();
    }

    fn foreign(&self, which: Foreign, slot: CommitSeq) -> Vec<u8> {
        let (_, parent, parent_hash) = self.tip_common();
        let lease = self.auth.epoch().0;
        let header = |kind, epoch: u64, parent_hash| CommonHeader {
            kind,
            commit_seq: slot,
            epoch: Epoch(epoch),
            parent_hash,
            created_at: TimeMs(parent.created_at.0 + 1),
        };
        let epoch_commit = |epoch: u64, parent_hash, seq: CommitSeq| {
            let mut common = header(CommitKind::Epoch, epoch, parent_hash);
            common.commit_seq = seq;
            Commit::Epoch(EpochCommit {
                common,
                claim_nonce: [3; 16],
                authority: None,
            })
        };
        let lower = parent.epoch.0.max(lease - 1);
        match which {
            Foreign::HigherEpoch => seal_plain(&epoch_commit(lease + 1, parent_hash, slot)),
            Foreign::SameEpochRival => seal_plain(&epoch_commit(lease, parent_hash, slot)),
            Foreign::LowerEpoch => seal_plain(&epoch_commit(lower, parent_hash, slot)),
            Foreign::BelowParentEpoch => {
                assert!(parent.epoch.0 > 0, "the fixture chain has a positive epoch");
                seal_plain(&epoch_commit(parent.epoch.0 - 1, parent_hash, slot))
            }
            Foreign::WrongParent => seal_plain(&epoch_commit(lower, [9; 32], slot)),
            Foreign::WrongSlot => {
                seal_plain(&epoch_commit(lower, parent_hash, CommitSeq(slot.0 + 1)))
            }
            Foreign::BadMac => {
                let mut bytes = seal_plain(&epoch_commit(lower, parent_hash, slot));
                let last = bytes.len() - 1;
                bytes[last] ^= 0x55;
                bytes
            }
            Foreign::Full => {
                let mut g = Full::genesis([0; 32], u64::from(CS) * 16, [0; 32], TimeMs(1));
                g.common = header(CommitKind::Full, lower, parent_hash);
                seal_plain(&Commit::Full(g))
            }
            Foreign::Transfer => seal_plain(&Commit::Transfer(TransferCommit {
                common: header(CommitKind::Transfer, lower, parent_hash),
                config_version: 2,
                reason: TransferReason::Planned,
                to: "b2".into(),
            })),
            Foreign::Delta => seal_plain(&Commit::Delta(Delta {
                common: header(CommitKind::Delta, lower, parent_hash),
                prev_cut_seq: WriteSeq(0),
                cut_seq: WriteSeq(1),
                size: u64::from(CS) * 16,
                records_codec: RecordsCodec::Raw,
                records_ulen: 0,
                records: Vec::new(),
                refs: Vec::new(),
            })),
        }
    }

    fn try_cut(&self) -> bool {
        match self.commits().commit_now(true).expect("commit_now") {
            CommitOutcome::Committed { .. } => true,
            CommitOutcome::Held => false,
            other => panic!("unexpected outcome {other:?}"),
        }
    }
}

macro_rules! contract_tests {
    ($($name:ident),* $(,)?) => {$(
        #[test]
        fn $name() {
            contract::$name(&mut Fix::new());
        }
    )*};
}

contract_tests!(
    seal_has_no_local_effect,
    two_seals_of_one_slot_differ,
    seal_refuses_a_wrong_slot_or_epoch,
    seal_config_needs_an_epoch_of_the_lease_below_it,
    install_stores_the_sealed_bytes,
    install_survives_a_restart,
    install_refuses_what_is_not_ours,
    install_of_an_overtaken_slot_is_invalid,
    a_wrong_slot_is_invalid_not_refused,
    a_restart_adopts_the_predecessors_epoch_then_claims_its_own,
    adopt_takes_earlier_tenures_control_commits,
    adopt_refuses_what_is_not_a_lower_tenures_control_commit,
    a_hold_keeps_cuts_out,
);

// ------------------------------------------------- the hold

#[test]
fn hold_is_busy_while_held_and_free_after_the_drop() {
    let (v, _a) = chain_vol(L);
    let r = open(&v);
    let hold = r.engine.hold().expect("hold");
    assert_eq!(
        r.engine.hold().expect_err("second hold").kind(),
        ErrorKind::Busy
    );
    drop(hold);
    drop(r.engine.hold().expect("a hold after the drop"));
}

#[test]
fn a_hold_of_another_engine_or_an_old_one_is_invalid() {
    let (v1, _a1) = chain_vol(L);
    let (v2, _a2) = chain_vol(L);
    let (r1, r2) = (open(&v1), open(&v2));
    let h1 = r1.engine.hold().expect("hold");
    let slot = CommitSeq(store_tip(&r2.store).0 + 1);
    let h2 = r2.engine.hold().expect("hold");
    let err = r2
        .engine
        .seal(&h1, epoch_kind(slot, L))
        .expect_err("another engine's hold");
    assert_eq!(err.kind(), ErrorKind::Invalid);
    drop(h2);
    let h2b = r2.engine.hold().expect("hold again");
    assert!(r2.engine.seal(&h2b, epoch_kind(slot, L)).is_ok());
    drop(h2b);
    drop(h1);
}

#[test]
fn hold_refuses_fenced_and_closed() {
    let (v, a) = chain_vol(L);
    let r = open(&v);
    a.set_fence(FenceState::Fenced);
    assert_eq!(
        r.engine.hold().expect_err("fenced").kind(),
        ErrorKind::ReadOnly
    );
    a.set_fence(FenceState::Live);
    r.engine.quiesce().expect("quiesce");
    assert_eq!(
        r.engine.hold().expect_err("closed").kind(),
        ErrorKind::Closed
    );
}

/// S-2: a held engine answers `Held`, never `Idle`, to every way of asking for
/// a cut, and `grow` (a FULL carries the new size) is refused as busy.
#[test]
fn held_engine_answers_held_not_idle() {
    let (mut v, _a) = chain_vol(L);
    v.tweak = eager;
    let mut r = open(&v);
    put(&mut r, 1);
    let hold = r.engine.hold().expect("hold");
    let tip = r.engine.tip();
    assert_eq!(
        r.engine.commit_now(true).expect("forced"),
        CommitOutcome::Held
    );
    assert_eq!(
        r.engine.commit_now(false).expect("plain"),
        CommitOutcome::Held
    );
    assert_eq!(
        r.engine.commit_bounded(false).expect("bounded"),
        CommitOutcome::Held
    );
    assert_eq!(r.engine.tick().expect("tick"), CommitOutcome::Held);
    let err = r
        .engine
        .grow(u64::from(CS) * 32)
        .expect_err("grow under a hold");
    assert_eq!(err.kind(), ErrorKind::Busy);
    assert_eq!(r.engine.tip(), tip, "nothing was cut");
    drop(hold);
    own_epoch(&r);
    assert!(matches!(
        r.engine.commit_now(false).expect("cut"),
        CommitOutcome::Committed { .. }
    ));
}

// ------------------------------------------------- the initial hold

#[test]
fn start_held_gives_one_token_and_cuts_nothing() {
    let (mut v, _a) = chain_vol(L);
    v.tweak = held;
    let mut r = open(&v);
    assert_eq!(
        r.engine.hold().expect_err("held from the open").kind(),
        ErrorKind::Busy,
        "the hold exists before the token is taken"
    );
    let tip = r.engine.tip();
    let data = put(&mut r, 1);
    assert_eq!(r.engine.commit_now(true).expect("cut"), CommitOutcome::Held);
    assert_eq!(
        r.engine.tip(),
        tip,
        "writes enter the journal, no cut starts"
    );
    let hold = r.engine.take_initial_hold().expect("the initial hold");
    assert!(r.engine.take_initial_hold().is_none(), "exactly one token");
    assert_eq!(r.engine.hold().expect_err("busy").kind(), ErrorKind::Busy);
    drop(hold);
    drop(r.engine.hold().expect("free after the token's drop"));
    let seq = cut(&r);
    assert_eq!(seq.0, store_tip(&r.store).0);
    let mut r2 = r;
    assert_eq!(&r2.read(0, u64::from(CS), CS).1[..16], &data[..16]);
}

#[test]
fn no_initial_hold_without_start_held() {
    let (v, _a) = chain_vol(L);
    let r = open(&v);
    assert!(r.engine.take_initial_hold().is_none());
}

// ------------------------------------------------- control under load

#[test]
fn control_commit_under_load() {
    let (mut v, a) = chain_vol(L);
    let mut r = open(&v);
    let mut oracle = vec![0u8; 16 * CS as usize];
    let mut write = |r: &mut Running, n: u64| {
        let d = put(r, n);
        let off = ((n % 8) * u64::from(CS)) as usize;
        oracle[off..off + d.len()].copy_from_slice(&d);
    };
    for n in 1..=4 {
        write(&mut r, n);
    }
    let chain_before = store_tip(&r.store);
    let tip_before = r.engine.tip();
    let hold = r.engine.hold().expect("hold");
    let slot = CommitSeq(chain_before.0 + 1);
    let sealed = r
        .engine
        .seal(&hold, epoch_kind(slot, L))
        .expect("seal EPOCH");
    // Writes keep entering the journal while the hold lives.
    write(&mut r, 5);
    assert_eq!(r.engine.install(&hold, &sealed).expect("install"), slot);
    let config_slot = CommitSeq(slot.0 + 1);
    let cfg = r
        .engine
        .seal(
            &hold,
            ControlKind::Config {
                slot: config_slot,
                epoch: Epoch(L),
                config: spec(1),
            },
        )
        .expect("seal CONFIG");
    write(&mut r, 6);
    r.engine.install(&hold, &cfg).expect("install CONFIG");
    assert_eq!(r.engine.tip(), tip_before, "no FULL between hold and drop");
    assert_eq!(store_tip(&r.store), config_slot);
    drop(hold);
    let seq = cut(&r);
    assert_eq!(
        seq.0,
        config_slot.0 + 1,
        "the first FULL takes the slot after"
    );
    let (full, _) = commit_at(&r.store, seq);
    assert_eq!(
        full.common().parent_hash,
        hash_of(cfg.bytes()),
        "and links to the CONFIG"
    );
    assert_eq!(r.read_all(), oracle, "no lost write");
    a.set_epoch(L + 1);
    v.absorb(r.stop(), 1);
    let mut r2 = open(&v);
    assert_eq!(r2.read_all(), oracle, "and after a reopen");
}

// ------------------------------------------------- seal memory (N-8)

#[test]
fn the_seal_memory_clears_where_the_note_says() {
    let (v, _a) = chain_vol(L);
    let r = open(&v);
    let e = &r.engine;
    let slot = CommitSeq(store_tip(&r.store).0 + 1);
    assert!(!e.pending_seal());
    let hold = e.hold().expect("hold");
    // A second seal of the slot replaces the first.
    let first = e.seal(&hold, epoch_kind(slot, L)).expect("seal");
    let second = e.seal(&hold, epoch_kind(slot, L)).expect("seal again");
    assert!(e.pending_seal());
    assert_eq!(
        e.install(&hold, &first).expect_err("replaced seal").kind(),
        ErrorKind::Refused
    );
    // install clears it.
    e.install(&hold, &second).expect("install");
    assert!(!e.pending_seal(), "cleared by install");
    // The end of the hold clears it too.
    let next = CommitSeq(slot.0 + 1);
    e.seal(&hold, epoch_kind(next, L)).expect("seal");
    assert!(e.pending_seal());
    drop(hold);
    assert!(!e.pending_seal(), "cleared when the hold ends");
}

#[test]
fn adopt_clears_the_seal_memory() {
    let (v, _a) = chain_vol(L);
    let r = open(&v);
    let e = &r.engine;
    let slot = CommitSeq(store_tip(&r.store).0 + 1);
    let hold = e.hold().expect("hold");
    e.seal(&hold, epoch_kind(slot, L)).expect("seal");
    assert!(e.pending_seal());
    let (c, tb) = commit_at(&r.store, store_tip(&r.store));
    let bytes = seal_plain(&Commit::Epoch(EpochCommit {
        common: CommonHeader {
            kind: CommitKind::Epoch,
            commit_seq: slot,
            epoch: Epoch(L - 1),
            parent_hash: hash_of(&tb),
            created_at: TimeMs(c.common().created_at.0 + 1),
        },
        claim_nonce: [1; 16],
        authority: None,
    }));
    e.adopt(&hold, slot, &bytes).expect("adopt");
    assert!(!e.pending_seal(), "cleared by adopt (N-8)");
}

#[test]
fn a_seal_does_not_outlive_its_hold() {
    let (v, _a) = chain_vol(L);
    let r = open(&v);
    let slot = CommitSeq(store_tip(&r.store).0 + 1);
    let hold = r.engine.hold().expect("hold");
    let sealed = r.engine.seal(&hold, epoch_kind(slot, L)).expect("seal");
    drop(hold);
    let hold = r.engine.hold().expect("a second hold");
    let err = r
        .engine
        .install(&hold, &sealed)
        .expect_err("a seal of an earlier hold");
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert_eq!(store_tip(&r.store).0 + 1, slot.0, "nothing was written");
}

// ------------------------------------------------- N-2: no checkpoint write

#[test]
fn install_writes_no_checkpoint() {
    let (v, _a) = chain_vol(L);
    let mut r = open(&v);
    put(&mut r, 1);
    let full = cut(&r);
    let before = CheckpointStore::load(&r.store)
        .expect("load")
        .expect("a hint after a cut");
    assert_eq!(before.last_commit_seq, full.0);
    let slot = CommitSeq(full.0 + 1);
    let hold = r.engine.hold().expect("hold");
    let sealed = r.engine.seal(&hold, epoch_kind(slot, L)).expect("seal");
    r.engine.install(&hold, &sealed).expect("install");
    let after = CheckpointStore::load(&r.store)
        .expect("load")
        .expect("the hint");
    assert_eq!(
        after.slot_seq, before.slot_seq,
        "no checkpoint slot written"
    );
    assert_eq!(after.last_commit_seq, full.0, "the old hint stays valid");
}

// ------------------------------------------------- S-3: the id base, live

#[test]
fn an_own_epoch_installed_live_moves_the_id_base() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let a = Arc::new(FakeAuthority::new(0));
    v.authority = a.clone();
    v.tweak = held;
    let mut r = open(&v);
    let first = r.engine.take_initial_hold().expect("hold");
    put(&mut r, 1);
    drop(first);
    let seq = cut(&r);
    let ids_of = |s: &MemStore, seq| match commit_at(s, seq).0 {
        Commit::Full(f) => f
            .new_segments
            .iter()
            .map(|i| i.raw() >> 40)
            .collect::<Vec<_>>(),
        other => panic!("not a FULL: {other:?}"),
    };
    let before = ids_of(&r.store, seq);
    assert!(!before.is_empty(), "the first cut named segments");
    assert!(
        before.iter().all(|e| *e == 0),
        "a local volume's ids: epoch 0"
    );
    // The live flip: the epoch goes 0 to 5 under the hold, then the own EPOCH
    // is installed.
    let hold = r.engine.hold().expect("hold");
    a.set_epoch(5);
    let slot = CommitSeq(store_tip(&r.store).0 + 1);
    let sealed = r.engine.seal(&hold, epoch_kind(slot, 5)).expect("seal");
    r.engine.install(&hold, &sealed).expect("install");
    drop(hold);
    put(&mut r, 2);
    let seq2 = cut(&r);
    let after = ids_of(&r.store, seq2);
    assert!(!after.is_empty(), "the second cut named segments");
    assert!(
        after.iter().all(|e| *e == 5),
        "every id of the new tenure carries its epoch: {after:?}"
    );
}

/// Review S-4 (M-6 on the live flip): the pressure source is fixed at open, so
/// a local volume opened without one, or with one that has no cap, cannot take
/// its first own EPOCH: no `B_max` bound would hold and nothing would say so.
/// Nothing is written and the epoch of the chain does not move.
#[test]
fn an_own_epoch_is_refused_without_a_capped_pressure_source() {
    let sources: [(&str, Option<Arc<dyn lunix_iface::space::SpacePressure>>); 2] = [
        ("none", None),
        ("no cap", Some(Arc::new(lunix_iface::space::NoPressure))),
    ];
    for (what, source) in sources {
        let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
        let a = Arc::new(FakeAuthority::new(0));
        v.authority = a.clone();
        v.pressure = source;
        v.tweak = held;
        let r = open(&v);
        drop(r.engine.take_initial_hold().expect("hold"));
        let hold = r.engine.hold().expect("hold");
        a.set_epoch(5);
        let tip = store_tip(&r.store);
        let slot = CommitSeq(tip.0 + 1);
        let sealed = r.engine.seal(&hold, epoch_kind(slot, 5)).expect("seal");
        let err = r
            .engine
            .install(&hold, &sealed)
            .expect_err("an own EPOCH needs a capped pressure source");
        assert!(
            matches!(err, lunix_iface::Error::Refused { .. }),
            "{what}: {err:?}"
        );
        assert_eq!(store_tip(&r.store), tip, "{what}: nothing was written");
    }
}

// ------------------------------------------------- M-1: opening behind

/// A volume whose local chain tip is `k` and whose bucket chain holds `extra`
/// more control commits (an EPOCH, then CONFIGs) of epoch `P`, with the
/// rollback floor raised to the bucket's tip by the real `raise_pins`.
struct Behind {
    v: Vol,
    auth: Arc<FakeAuthority>,
    /// The bucket-only commits `k + 1 ..`, as stored.
    missing: Vec<(CommitSeq, Vec<u8>)>,
    floor: RollbackFloor,
    local_tip: CommitSeq,
}

fn behind(extra: usize) -> Behind {
    assert!(extra >= 1);
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let mut r = open(&v);
    put(&mut r, 1);
    cut(&r);
    put(&mut r, 2);
    cut(&r);
    v.absorb(r.stop(), 1);
    let local = v.store.clone();
    let local_tip = store_tip(&MemStore::from_image(&local));
    v.put_control(false, P);
    for _ in 1..extra {
        v.put_control(true, P);
    }
    let bucket = MemStore::from_image(&v.store);
    let top = store_tip(&bucket);
    assert_eq!(top.0, local_tip.0 + extra as u64);
    let missing: Vec<_> = (local_tip.0 + 1..=top.0)
        .map(|s| {
            (
                CommitSeq(s),
                CommitStore::get(&bucket, CommitSeq(s)).expect("bytes"),
            )
        })
        .collect();
    // M5's attach raise, for real: a verified chain, `PinRaise`, `raise_pins`.
    let (tip_commit, tip_bytes) = commit_at(&bucket, top);
    let verified = Verified {
        tip: Link {
            seq: top,
            common: *tip_commit.common(),
            hash: hash_of(&tip_bytes),
        },
        newest_full: CommitSeq(local_tip.0),
        chain_floor: CommitSeq(0),
        chain_floor_common: *commit_at(&bucket, CommitSeq(0)).0.common(),
        window: BTreeMap::new(),
    };
    raise_pins(&bucket, &PinRaise::for_chain(&verified)).expect("raise_pins");
    let floor = bucket
        .rollback_floor()
        .expect("floor")
        .expect("a floor was raised");
    assert_eq!(floor.max_commit_seq, top);
    *lock(&v.floor.floor) = Some(floor);
    v.store = local;
    assert_eq!(store_tip(&MemStore::from_image(&v.store)), local_tip);
    let auth = Arc::new(FakeAuthority::new(L));
    auth.set_fence(FenceState::Claiming);
    v.authority = auth.clone();
    Behind {
        v,
        auth,
        missing,
        floor,
        local_tip,
    }
}

#[test]
fn restart_adopts_lower_epoch_epoch_commit() {
    let mut b = behind(1);
    // The control: without a held open the floor above the tip is a rollback.
    let err = b.v.open().map_err(|e| e.0).err().expect("an unheld open");
    assert!(
        matches!(err, OpenError::Rollback { floor, tip } if floor == b.floor.max_commit_seq && tip == b.local_tip),
        "{err:?}"
    );
    b.v.tweak = held;
    let r = open(&b.v);
    let hold = r.engine.take_initial_hold().expect("hold");
    assert_eq!(r.engine.recovery_report().chain_tip, b.local_tip);
    let tip = r.engine.tip();
    // Behind: nothing but `adopt`.
    let slot = CommitSeq(b.local_tip.0 + 1);
    assert_eq!(
        r.engine
            .seal(&hold, epoch_kind(slot, L))
            .expect_err("seal")
            .kind(),
        ErrorKind::Invalid
    );
    let junk = SealedControl::new(slot, b.missing[0].1.clone());
    assert_eq!(
        r.engine.install(&hold, &junk).expect_err("install").kind(),
        ErrorKind::Invalid
    );
    // A commit at the floor's height that is not the recorded one is a fork:
    // nothing is written.
    let fork = {
        let (c, tb) = commit_at(&r.store, b.local_tip);
        seal_plain(&Commit::Epoch(EpochCommit {
            common: CommonHeader {
                kind: CommitKind::Epoch,
                commit_seq: slot,
                epoch: Epoch(P),
                parent_hash: hash_of(&tb),
                created_at: TimeMs(c.common().created_at.0 + 1),
            },
            claim_nonce: [0xee; 16],
            authority: None,
        }))
    };
    assert_ne!(fork, b.missing[0].1);
    let err = r.engine.adopt(&hold, slot, &fork).expect_err("a fork");
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert!(err.to_string().contains("fork"), "{err}");
    assert_eq!(store_tip(&r.store), b.local_tip, "a fork writes nothing");
    // The right commit: adopted byte for byte, and the engine is no longer behind.
    assert_eq!(
        r.engine.adopt(&hold, slot, &b.missing[0].1).expect("adopt"),
        slot
    );
    assert_eq!(
        CommitStore::get(&r.store, slot).expect("adopted"),
        b.missing[0].1
    );
    b.auth.set_fence(FenceState::Live);
    drop(hold);
    assert_eq!(r.engine.tip(), tip, "adopting cut nothing");
    let seq = cut(&r);
    // The attach's own EPOCH takes the next slot (the engine cuts no FULL of
    // an epoch the chain has no EPOCH for); the FULL links to it.
    assert_eq!(seq.0, slot.0 + 2);
    let (epoch, eb) = commit_at(&r.store, CommitSeq(slot.0 + 1));
    assert_eq!(epoch.common().parent_hash, hash_of(&b.missing[0].1));
    let (full, _) = commit_at(&r.store, seq);
    assert_eq!(full.common().parent_hash, hash_of(&eb));
}

#[test]
fn behind_adopts_several_and_stays_held_until_the_floor() {
    let b = behind(3);
    let mut v = b.v;
    v.tweak = held;
    let r = open(&v);
    let hold = r.engine.take_initial_hold().expect("hold");
    let slot = |i: usize| CommitSeq(b.local_tip.0 + 1 + i as u64);
    r.engine
        .adopt(&hold, slot(0), &b.missing[0].1)
        .expect("first");
    // Dropping the hold does not let a cut through while behind.
    drop(hold);
    b.auth.set_fence(FenceState::Live);
    assert_eq!(
        r.engine.commit_now(true).expect("cut"),
        CommitOutcome::Held,
        "behind: no cut, hold or not"
    );
    let hold = r.engine.hold().expect("a new hold is allowed to adopt");
    // The next slot is mid-way: a wrong-hash commit there is not yet a fork
    // check, but a slot that skips ahead is invalid.
    assert_eq!(
        r.engine
            .adopt(&hold, slot(2), &b.missing[2].1)
            .expect_err("skips a slot")
            .kind(),
        ErrorKind::Invalid
    );
    r.engine
        .adopt(&hold, slot(1), &b.missing[1].1)
        .expect("second");
    assert_eq!(
        r.engine.commit_now(true).expect("cut"),
        CommitOutcome::Held,
        "still short of the floor"
    );
    r.engine
        .adopt(&hold, slot(2), &b.missing[2].1)
        .expect("third: the floor's own commit");
    drop(hold);
    let seq = cut(&r);
    assert_eq!(
        seq.0,
        slot(2).0 + 2,
        "the attach's own EPOCH, then the FULL"
    );
    // The chain on disk is the bucket's, byte for byte.
    for (s, bytes) in &b.missing {
        assert_eq!(&CommitStore::get(&r.store, *s).expect("stored"), bytes);
    }
}

#[test]
fn behind_open_without_a_backend_is_still_a_rollback() {
    let b = behind(1);
    let mut v = b.v;
    v.tweak = held;
    // Epoch 0: a local volume. Held does not excuse a floor above the tip.
    v.authority = Arc::new(FakeAuthority::new(0));
    let err = v.open().map_err(|e| e.0).err().expect("must not open");
    assert!(matches!(err, OpenError::Rollback { .. }), "{err:?}");
}

// ------------------------------------------------- M-2: abandon

/// How many cuts got past C1 on this volume's hooks.
fn cuts_started(v: &Vol) -> u64 {
    lock(&v.hooks.hits)
        .get("engine.c1.waited")
        .copied()
        .unwrap_or(0)
}

/// The abandon order is raced against an eager 1 ms background coordinator, so
/// the scenario runs many times: a hold dropped before the threads stop would
/// let a tick reach C1 in some run. No sleeps: the evidence is the hook's
/// count of cuts past C1 (review S7), and the replayed tail and the second
/// open below are checked every time.
#[test]
fn raced_after_open_reopens_clean() {
    for _ in 0..20 {
        raced_after_open_once();
    }
}

fn raced_after_open_once() {
    let (mut v, a) = chain_vol(L);
    v.tweak = held_eager;
    let mut r = open(&v);
    let hold = r.engine.take_initial_hold().expect("hold");
    let mut oracle = vec![0u8; 16 * CS as usize];
    for n in 1..=3 {
        let d = put(&mut r, n);
        let off = ((n % 8) * u64::from(CS)) as usize;
        oracle[off..off + d.len()].copy_from_slice(&d);
    }
    let tip_before = store_tip(&r.store);
    let (_, tip_bytes) = commit_at(&r.store, tip_before);
    // A reconcile outcome that is not (a), (b) or (c): the engine goes, the
    // hold outlives it, nothing is cut. The background coordinator is eager:
    // a cut started the moment the hold dropped first would show.
    let Running {
        engine,
        store,
        journal,
        index,
        queues,
        ..
    } = r;
    drop(queues);
    engine.abandon(hold).expect("abandon");
    assert_eq!(cuts_started(&v), 0, "no cut reached C1 around the abandon");
    assert_eq!(store_tip(&store), tip_before, "abandon cuts nothing");
    v.absorb(
        Pieces {
            store,
            index,
            journal,
        },
        7,
    );
    // Attach restarts at step 1: a new open at the next epoch, held again.
    a.set_epoch(L + 1);
    v.tweak = held;
    let mut r2 = open(&v);
    assert_eq!(
        r2.read_all(),
        oracle,
        "the journal tail is replayed: no write lost"
    );
    let hold = r2.engine.take_initial_hold().expect("hold");
    assert_eq!(
        r2.engine.commit_now(true).expect("held"),
        CommitOutcome::Held
    );
    drop(hold);
    let seq = cut(&r2);
    assert_eq!(
        seq.0,
        tip_before.0 + 2,
        "the first FULL follows the old chain (after the attach's own EPOCH)"
    );
    let (full, _) = commit_at(&r2.store, seq);
    let (own, own_bytes) = commit_at(&r2.store, CommitSeq(seq.0 - 1));
    assert_eq!(own.common().parent_hash, hash_of(&tip_bytes));
    assert_eq!(full.common().parent_hash, hash_of(&own_bytes));
    assert_eq!(r2.read_all(), oracle);
}

#[test]
fn abandon_with_a_wrong_hold_is_invalid() {
    let (v1, _a1) = chain_vol(L);
    let (v2, _a2) = chain_vol(L);
    let (r1, r2) = (open(&v1), open(&v2));
    let h2 = r2.engine.hold().expect("hold");
    let tip = store_tip(&r1.store);
    let Running { engine, store, .. } = r1;
    let err = engine.abandon(h2).expect_err("another engine's hold");
    assert_eq!(err.kind(), ErrorKind::Invalid);
    assert_eq!(store_tip(&store), tip, "and still no cut");
}
