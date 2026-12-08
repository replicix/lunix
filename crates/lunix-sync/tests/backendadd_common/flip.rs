//! A local volume on the real engine, opened with the four switch wrappers,
//! plus a bucket, a virtual clock and one lease host: what the flip of the
//! add runs on. Included by path next to `mod chain_common;`,
//! `mod lease_common;`, the engine bench as `mod common;` and the engine's
//! `async_common/stack.rs` as `mod stack;`.
#![allow(dead_code)] // each test binary uses a part of the bench

use std::sync::Arc;

use crate::chain_common::{volume_uuid, Env, Vol as Keys};
use crate::common::*;
use crate::lease_common::Rig;
use crate::stack::long_lease;
use lunix_format::{CommitSeq, CryptoMode, IdLen};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, PinUnion};
use lunix_iface::sync::ControlKind;
use lunix_sync::backendadd::{
    AddDeps, EngineAdmitted, HoldPins, LeaseDeps, MemIntentStore, NoPoints as NoAddPoints, Ports,
    SwitchAuthority, SwitchObserver, SwitchPins, SwitchPressure,
};
use lunix_sync::chain::ReconciledTip;
use lunix_sync::lease::Owner;
use lunix_testkit::{JournalMode, MemStore, PlainCodec};

pub const CS: u32 = 16 << 10;
const SEGMENT_TARGET: u64 = 256 << 10;

/// The wrappers one process opens its volume with.
pub struct Wrappers {
    pub authority: Arc<SwitchAuthority>,
    pub observer: Arc<SwitchObserver>,
    pub pressure: Arc<SwitchPressure>,
    pub pins: Arc<SwitchPins>,
    pub admitted: Arc<EngineAdmitted>,
}

impl Wrappers {
    /// Fresh, unarmed wrappers; `held` for the open of a resume.
    pub fn new(held: bool) -> Self {
        Self {
            authority: Arc::new(if held {
                SwitchAuthority::held_open()
            } else {
                SwitchAuthority::new()
            }),
            observer: Arc::new(SwitchObserver::new()),
            pressure: Arc::new(SwitchPressure::new()),
            pins: Arc::new(SwitchPins::new(Arc::new(PinUnion::default()))),
            admitted: Arc::new(EngineAdmitted::new()),
        }
    }
}

/// A local volume of one crypto mode and its bucket.
pub struct Local {
    pub rig: Rig,
    pub mode: CryptoMode,
    pub v: Vol,
    pub w: Wrappers,
    /// Where the copy window starts at the next open (the intent's value;
    /// inert for none).
    pub window_lo: u64,
    /// The holds of the last open, over the engine's own commit store.
    pub holds: std::sync::Mutex<Option<Arc<HoldPins>>>,
}

impl Local {
    /// A local volume of `chunks` chunks of [`CS`]: genesis only, epoch 0.
    pub fn new(mode: CryptoMode, chunks: u64, lanes: u16) -> Self {
        let keys = Keys::new(mode, 21);
        let codec: Arc<dyn CommitCodec> = keys.crypto.meta().clone();
        let mut v = Vol::create_with_commits(
            CS,
            chunks,
            lanes,
            JournalMode::Immediate,
            PlainCodec::new(),
            IdLen::Sixteen,
            SEGMENT_TARGET,
            codec,
            volume_uuid(),
        );
        v.store_floor = true;
        v.no_auto_epoch = true;
        let rig = Rig {
            vol: keys,
            env: Env::new(),
            clock: v.clock.clone(),
        };
        let mut l = Self {
            rig,
            mode,
            v,
            w: Wrappers::new(false),
            window_lo: u64::MAX,
            holds: std::sync::Mutex::new(None),
        };
        l.rewire(false);
        l
    }

    /// New wrappers on the volume (a new process), `held` for a resume.
    pub fn rewire(&mut self, held: bool) {
        self.w = Wrappers::new(held);
        self.v.authority = self.w.authority.clone();
        self.v.observer = self.w.observer.clone();
        self.v.pressure = Some(self.w.pressure.clone());
        self.v.extra_pins = Some(self.w.pins.clone());
        self.v.tweak = if held { held_tweak } else { default_tweak };
    }

    /// Opens the engine over the volume's images and binds the admission view.
    pub fn open(&self) -> Running {
        // As the stack does: the holds exist before the engine opens, over the
        // engine's own store handle, and sit in the pin source from then on.
        let store = MemStore::from_image(&self.v.store);
        let holds = Arc::new(HoldPins::new(
            Arc::new(store.clone()),
            self.codec(),
            self.window_lo,
        ));
        self.w.pins.set_holds(holds.clone());
        *self.holds.lock().expect("lock") = Some(holds);
        let r = self
            .v
            .open_with(store)
            .map_err(|e| e.0)
            .expect("open the local volume");
        self.w
            .admitted
            .bind(r.engine.admitted_view())
            .expect("bind the admission view");
        r
    }

    /// The holds of the last open.
    pub fn holds(&self) -> Arc<HoldPins> {
        self.holds
            .lock()
            .expect("lock")
            .clone()
            .expect("the volume was opened")
    }

    pub fn codec(&self) -> Arc<dyn CommitCodec> {
        self.rig.vol.crypto.meta().clone()
    }

    /// The link of local commit `seq` as the claim and the publisher want it.
    pub fn tip_link(&self, store: &MemStore, seq: CommitSeq) -> ReconciledTip {
        let codec = self.codec();
        let bytes = CommitStore::get(store, seq).expect("a commit of the chain");
        let c = codec.open_commit(seq, &bytes).expect("opens");
        ReconciledTip::new(seq, *c.common(), codec.object_hash(&bytes))
    }

    /// Puts local commits `0..=tip` on the bucket (the barrier's 5a).
    pub fn put_commits(&self, store: &MemStore, tip: CommitSeq) {
        for s in 0..=tip.0 {
            let bytes = CommitStore::get(store, CommitSeq(s)).expect("local commit");
            self.rig.env.put(s, &bytes);
        }
    }

    /// The deps of a session over the engine's own store: `intents` is the
    /// durable record, `host` the lease host of the rig.
    pub fn add_deps(
        &self,
        store: &MemStore,
        intents: Arc<MemIntentStore>,
        host: &crate::lease_common::Host,
        space: Arc<dyn lunix_iface::space::SpaceGate>,
    ) -> AddDeps {
        AddDeps {
            ports: Ports {
                dir: Arc::new(store.clone()),
                commits: Arc::new(store.clone()),
                codec: self.codec(),
                intents,
                points: Arc::new(NoAddPoints),
            },
            probe: Arc::new(crate::backendadd_common::FixedProbe(Ok(
                lunix_s3::doctor::Verdict::Authority,
            ))),
            space,
            lease: LeaseDeps {
                lease: host.backend.clone(),
                data: host.backend.clone(),
                codec: self.rig.vol.crypto.meta().clone(),
                clock: self.rig.clock.clone(),
                owner: Owner {
                    host: host.name.clone(),
                    cluster: String::new(),
                },
                config: self.lease_config(),
                own: host.own.clone(),
                audit: Arc::new(crate::backendadd_common::NullAudit),
            },
            holds: self.holds(),
            pins: self.w.pins.clone(),
        }
    }

    pub fn lease_config(&self) -> lunix_sync::lease::LeaseConfig {
        long_lease()
    }
}

fn held_tweak(c: &mut lunix_engine::EngineConfig) {
    c.start_held = true;
}

/// `ControlKind` of a first EPOCH, as the claim seals it.
pub fn epoch_kind(slot: CommitSeq, epoch: lunix_format::Epoch) -> ControlKind {
    ControlKind::Epoch {
        slot,
        epoch,
        authority: None,
    }
}

/// Writes `chunks` chunks of [`CS`] at `base` (fresh patterns) and cuts a
/// FULL: a local commit of epoch 0.
pub fn write_and_cut(r: &mut Running, base: u64, chunks: u64, seed: u64) {
    for c in 0..chunks {
        let d = pattern(seed + c, CS as usize);
        assert!(
            r.write((c % 2) as usize, (base + c) * u64::from(CS), &d, false)
                .is_ok(),
            "write chunk {}",
            base + c
        );
    }
    match r.engine.commit_now(true).expect("a local cut") {
        lunix_engine::CommitOutcome::Committed { .. } => {}
        other => panic!("not committed: {other:?}"),
    }
}

/// Leaves a journal tail: written, acknowledged, not in a FULL.
pub fn write_tail(r: &mut Running, chunk: u64, seed: u64) {
    let d = pattern(seed, CS as usize);
    assert!(r.write(0, chunk * u64::from(CS), &d, true).is_ok());
}
