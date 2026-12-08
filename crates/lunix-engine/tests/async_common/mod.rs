//! What the `async_*` tests share: the attach driver (steps 3 to 5 of section 11
//! of the design note, as M13's wiring will do them around `Engine::open`) and
//! the `Behind` fixture (a bucket chain ahead of the local one, the rollback
//! floor raised by the real `raise_pins`).
//!
//! The reconcile decision and the publisher's `Raced` are scripted here (the
//! real ones are M13's and M7's; `stack.rs` runs the real publisher on the
//! fault store); the engine, the commit store, the journal replay, the rollback
//! floor and the lease states are real.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::common::*;
use lunix_engine::{CommitOutcome, CondemnOnCut, EngineConfig};
use lunix_format::commit::Commit;
use lunix_format::local::RollbackFloor;
use lunix_format::CommitSeq;
use lunix_format::IdLen;
use lunix_gc::{FloorSource, Gc, GcConfig};
use lunix_iface::chain::Link;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::gc::{GcBudget, GcParams};
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{ControlCommits, FenceState};
use lunix_iface::Result;
use lunix_sync::chain::{raise_pins, PinRaise, Verified};
use lunix_sync::publish::PublishError;
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, PlainCodec};

pub const CS: u32 = 16 << 10;
/// The epoch of the control commits the predecessor put on the bucket.
pub const P: u64 = 2;
/// The lease epoch of this attach.
pub const L: u64 = 4;

pub fn held_eager(c: &mut EngineConfig) {
    c.start_held = true;
    c.background = true;
    c.background_period = Duration::from_millis(1);
    c.commit_interval = Duration::ZERO;
}

pub fn store_tip(store: &MemStore) -> CommitSeq {
    CommitStore::tip(store).expect("tip").expect("a commit")
}

pub fn commit_at(store: &MemStore, seq: CommitSeq) -> (Commit, Vec<u8>) {
    let bytes = CommitStore::get(store, seq).expect("commit bytes");
    let c = PlainCodec::new()
        .open_commit(seq, &bytes)
        .expect("commit opens");
    (c, bytes)
}

pub fn hash_of(bytes: &[u8]) -> [u8; 32] {
    PlainCodec::new().object_hash(bytes)
}

pub fn put(r: &mut Running, n: u64) -> Vec<u8> {
    let d = pattern(n, CS as usize);
    assert!(r
        .write((n % 2) as usize, (n % 8) * u64::from(CS), &d, true)
        .is_ok());
    d
}

pub fn cut(r: &Running) -> CommitSeq {
    own_epoch(r);
    match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { commit_seq, .. } => commit_seq,
        other => panic!("not committed: {other:?}"),
    }
}

/// What step 4 of the attach found, as the engine sees it.
pub enum Step4<'a> {
    /// Reconcile (a) or (b): the local chain is the bucket's.
    InSync,
    /// Reconcile (c): the predecessor's control commits above the local tip,
    /// as the bucket holds them, in slot order.
    Adopt(&'a [(CommitSeq, Vec<u8>)]),
    /// `Publisher::begin` or `drain` reported `Raced` (or (d)/(e) applies).
    Raced(PublishError),
}

/// How an attach ended.
#[allow(clippy::large_enum_variant)] // a test value, moved once: boxing `Running` would touch every caller
pub enum Attached {
    /// The claim is confirmed, the hold is dropped, queues may admit.
    Live(Running),
    /// The engine was abandoned with its hold alive; the attach restarts at
    /// step 1 on the closed volume.
    Restart(Pieces, PublishError),
}

/// Steps 3 to 5 of section 11 on `v`. Writes park while the lease is
/// `Claiming`: the journal tail the engine holds is the previous run's,
/// replayed by the open.
pub fn attach(v: &Vol, auth: &FakeAuthority, step4: Step4<'_>) -> Attached {
    let r = v.open().map_err(|e| e.0).expect("step 3: open held");
    let hold = r
        .engine
        .take_initial_hold()
        .expect("step 3: the open took a hold");
    match step4 {
        Step4::InSync => {}
        Step4::Adopt(commits) => {
            for (seq, bytes) in commits {
                r.engine
                    .adopt(&hold, *seq, bytes)
                    .expect("step 4: adopt the predecessor's commit");
            }
        }
        Step4::Raced(e) => {
            let Running {
                engine,
                store,
                journal,
                index,
                queues,
                ..
            } = r;
            drop(queues);
            engine.abandon(hold).expect("step 4: abandon");
            return Attached::Restart(
                Pieces {
                    store,
                    index,
                    journal,
                },
                e,
            );
        }
    }
    // Step 4's end: the claim is confirmed and the fence is `Live`; step 5.
    auth.set_fence(FenceState::Live);
    drop(hold);
    Attached::Live(r)
}

// ------------------------------------------------- the behind case

/// A volume whose local chain tip is `k` and whose bucket chain holds `extra`
/// more control commits of epoch `P`, with the rollback floor raised to the
/// bucket's tip by the real `raise_pins`; the lease is `Claiming`.
pub struct Behind {
    pub v: Vol,
    pub auth: Arc<FakeAuthority>,
    pub missing: Vec<(CommitSeq, Vec<u8>)>,
    pub floor: RollbackFloor,
    pub local_tip: CommitSeq,
    /// A write acknowledged after the last local cut: the journal tail.
    pub tail: Vec<u8>,
}

pub fn behind(extra: usize) -> Behind {
    assert!(extra >= 1);
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    put(&mut r, 1);
    cut(&r);
    let tail = put(&mut r, 5);
    v.absorb(r.stop(), 1);
    let local = v.store.clone();
    let local_tip = store_tip(&MemStore::from_image(&local));
    v.put_control(false, P);
    for _ in 1..extra {
        v.put_control(true, P);
    }
    let bucket = MemStore::from_image(&v.store);
    let top = store_tip(&bucket);
    let missing: Vec<_> = (local_tip.0 + 1..=top.0)
        .map(|s| {
            (
                CommitSeq(s),
                CommitStore::get(&bucket, CommitSeq(s)).expect("bytes"),
            )
        })
        .collect();
    assert_eq!(missing.len(), extra);
    let (tip_commit, tip_bytes) = commit_at(&bucket, top);
    let verified = Verified {
        tip: Link {
            seq: top,
            common: *tip_commit.common(),
            hash: hash_of(&tip_bytes),
        },
        newest_full: local_tip,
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
    let auth = Arc::new(FakeAuthority::new(L));
    auth.set_fence(FenceState::Claiming);
    v.authority = auth.clone();
    v.tweak = held_eager;
    Behind {
        v,
        auth,
        missing,
        floor,
        local_tip,
        tail,
    }
}

// ------------------------------------------------- the real collector

pub struct NoFloor;

impl FloorSource for NoFloor {
    fn current_floor(&self) -> Result<Option<RollbackFloor>> {
        Ok(None)
    }
}

/// The real collector, a pass whenever it is asked.
pub fn collector() -> Gc {
    Gc::new(
        Arc::new(NoFloor),
        GcConfig {
            pass_interval: Duration::ZERO,
            busy_interval: Duration::ZERO,
            ..GcConfig::default()
        },
    )
}

/// Two retained FULLs, the smallest grace, condemn-on-cut `mode`.
pub fn gc_cfg(c: &mut EngineConfig, mode: CondemnOnCut) {
    c.gc_budget = Some(GcBudget {
        max_duration: Duration::from_secs(1),
        max_bytes: 1 << 30,
    });
    c.gc_params = Some(GcParams {
        retain_last: 2,
        grace: Duration::from_secs(10),
        read_timeout: Duration::ZERO,
        rate_bytes_per_s: 1 << 30,
        live_threshold: 0.9,
        chunk_size: CS,
        id_len: IdLen::Sixteen,
    });
    c.retain_last = 2;
    c.gc_condemn_on_cut = mode;
}
