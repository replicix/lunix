//! The stack of a backend add (M9, commit 12b) on a real volume directory, the
//! fault store as the bucket, and the real engine: one add end to end, and one
//! resume after the process died past the `EpochPut` intent.
//!
//! `cargo test -p lunixd --features testsupport --lib backendadd`

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunix_crypto::MetaSuite;
use lunix_format::commit::{Commit, Full};
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::clock::SystemClock;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{GcParams, GcView, TipInfo};
use lunix_iface::map::NodeSource;
use lunix_iface::store::{CommitStore, PackRead, PinKind, PinSource, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_map::{MapConfig, RadixMap};
use lunix_s3::doctor::Verdict;
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::Bucket;
use lunix_sync::backendadd::{
    AddConfig, AddError, AddPoints, AuthorityProbe, EvictionSwitch, HeldClass, IntentStore,
    LeaseDeps, LiveSet, LiveSetSource, OpenPlan, Phase, StoreRole,
};
use lunix_sync::chain::{discover_and_verify, RemoteCommitStore};
use lunix_sync::lease::{LeaseConfig, MemLeaseOwn, Owner};
use lunix_sync::publish::FsLocalObjects;

use super::{AddOpen, AddRequest, AddRunError};
use crate::stack::{OpenParams, VolumeStack};
use crate::testsupport::{close, payload, Driver, Scratch, TestVolume, VolumeBuilder};

/// The doctor answers `Authority`.
struct Probe;

impl AuthorityProbe for Probe {
    fn verdict(&self) -> lunix_iface::Result<Verdict> {
        Ok(Verdict::Authority)
    }
}

/// Kills the add (the process dies) at the first hit of one point.
struct KillAt(&'static str, Mutex<bool>);

impl AddPoints for KillAt {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        let mut fired = self.1.lock().unwrap_or_else(|p| p.into_inner());
        if name == self.0 && !*fired {
            *fired = true;
            return Err(lunix_iface::Error::Closed);
        }
        Ok(())
    }
}

/// The seam of step 6, counting its calls.
#[derive(Default)]
struct Seam(Mutex<Vec<StoreRole>>);

impl EvictionSwitch for Seam {
    fn enable(&self, role: StoreRole) -> lunix_iface::Result<()> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(role);
        Ok(())
    }
}

impl Seam {
    fn calls(&self) -> Vec<StoreRole> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

struct PackNodes(Arc<dyn PackRead>);

impl NodeSource for PackNodes {
    fn load_node(
        &self,
        loc: lunix_format::node::NodeLoc,
        out: &mut Vec<u8>,
    ) -> lunix_iface::Result<()> {
        self.0.read_node(loc, out)
    }
}

/// The collector's mark over the stack's own handles (`lunix_gc::liveness`):
/// what the production source of M16 does, in a few lines.
struct StackLive {
    store: lunix_store::LocalVolume,
    index: Arc<lunix_index::LsmIndex>,
    space: Arc<lunix_space::LunixSpace>,
    crypto: Arc<lunix_crypto::VolumeCrypto>,
    desc: lunix_format::volume::VolumeDescriptor,
    json: lunix_format::local::VolumeJson,
    pins: Arc<dyn PinSource>,
}

impl LiveSetSource for StackLive {
    fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
        let codec: Arc<dyn CommitCodec> = self.crypto.meta().clone();
        let mut fulls: Vec<Full> = Vec::new();
        let mut tip_seq = CommitSeq(0);
        for info in self.store.list()? {
            let bytes = self.store.get(info.seq)?;
            tip_seq = tip_seq.max(info.seq);
            if let Commit::Full(f) = codec.open_commit(info.seq, &bytes)? {
                fulls.push(f);
            }
        }
        fulls.sort_by_key(|f| f.common.commit_seq);
        let tip = fulls
            .last()
            .ok_or(lunix_iface::Error::Corrupt {
                what: "live set",
                detail: "no FULL commit",
            })?
            .clone();
        let retain = usize::try_from(self.json.retain_last).unwrap_or(usize::MAX);
        let keep = fulls.len().saturating_sub(retain);
        let retained: Vec<Commit> = fulls[keep..].iter().cloned().map(Commit::Full).collect();
        let high = fulls
            .iter()
            .flat_map(|f| {
                f.new_segments
                    .iter()
                    .chain(&f.map_packs)
                    .chain(&f.index_packs)
                    .copied()
                    .chain(f.map_root.pack)
            })
            .map(|id| id.raw())
            .max()
            .unwrap_or(0);
        let extents: Arc<dyn ExtentCodec> = self.crypto.extents().clone();
        let packs: Arc<dyn PackRead> = Arc::new(self.store.clone());
        let chunks = tip.size / u64::from(self.desc.chunk_size);
        let map = RadixMap::open(
            extents.clone(),
            Arc::new(PackNodes(packs)),
            &tip.map_root,
            chunks,
            MapConfig::new(self.desc.map_fanout, self.desc.id_len),
        )?;
        let pins: Arc<dyn PinSource> = if with_pins {
            self.pins.clone()
        } else {
            Arc::new(self.store.clone())
        };
        let params = GcParams {
            retain_last: self.json.retain_last,
            grace: Duration::from_millis(self.json.gc_grace_ms),
            read_timeout: Duration::from_millis(self.json.read_timeout_ms),
            rate_bytes_per_s: self.json.gc_rate,
            live_threshold: self.json.gc_live_threshold,
            chunk_size: self.desc.chunk_size,
            id_len: self.desc.id_len,
        };
        let clock = SystemClock;
        let view = GcView {
            retained: &retained,
            tip: TipInfo {
                commit_seq: tip.common.commit_seq,
                map_root: tip.map_root,
                chain_floor: tip.chain_floor,
                high_water_mark: high,
                newest_config: None,
            },
            pins: &*pins,
            map: &map,
            index: &*self.index,
            segments: &self.store,
            packs: &self.store,
            commits: &self.store,
            commit_codec: &*codec,
            extents: &*extents,
            state: &self.store,
            space: &*self.space,
            clock: &clock,
            params,
        };
        let live = lunix_gc::liveness(&view, lunix_gc::GcConfig::default())?;
        let mut set = LiveSet {
            tip: tip_seq,
            chain_floor: tip.chain_floor,
            ..LiveSet::default()
        };
        let missing = || lunix_iface::Error::Corrupt {
            what: "live set",
            detail: "a live object is not listed",
        };
        for seg in live.live.keys() {
            set.segments
                .insert(*seg, live.segment_size(*seg).ok_or_else(missing)?);
        }
        for pack in &live.live_packs {
            set.packs
                .insert(*pack, live.pack_size(*pack).ok_or_else(missing)?);
        }
        for run in &live.runs {
            set.runs.insert(run.id, run.size_bytes);
        }
        Ok(set)
    }
}

/// A bucket on the fault store and what two processes share of it.
struct World {
    bucket: Arc<Bucket>,
    rt: tokio::runtime::Runtime,
    own: Arc<MemLeaseOwn>,
}

impl World {
    fn new() -> Self {
        Self {
            bucket: Bucket::new(),
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime"),
            own: Arc::new(MemLeaseOwn::new()),
        }
    }

    fn backend(&self, tv: &TestVolume) -> Backend {
        let cfg = BackendConfig {
            call_cap: Duration::from_secs(5),
            backoff_base: Duration::from_millis(5),
            backoff_max: Duration::from_millis(20),
            request_timeout: Duration::from_secs(4),
            ..BackendConfig::default()
        };
        Backend::from_store(
            "stack",
            "stack-test",
            self.bucket.handle("daemon"),
            self.rt.handle().clone(),
            cfg,
        )
        .expect("backend")
        .for_volume(&tv.uuid)
    }

    fn lease(&self, tv: &TestVolume, codec: Arc<MetaSuite>) -> LeaseDeps {
        let backend = self.backend(tv);
        LeaseDeps {
            lease: backend.clone(),
            data: backend,
            codec,
            clock: Arc::new(SystemClock),
            owner: Owner {
                host: "stack-test".to_owned(),
                cluster: String::new(),
            },
            config: LeaseConfig::default(),
            own: self.own.clone(),
            audit: Arc::new(NullAudit),
        }
    }
}

struct NullAudit;

impl lunix_sync::lease::AuditSink for NullAudit {
    fn record(&self, _event: &lunix_sync::lease::AuditEvent) -> lunix_iface::Result<()> {
        Ok(())
    }
}

fn config() -> AddConfig {
    AddConfig::new("s3-main", "s3://bucket/vol", 1 << 20)
}

fn builder(parent: &std::path::Path) -> VolumeBuilder {
    VolumeBuilder::new(parent)
        .mode(CryptoMode::Integrity)
        .chunk_size(16 << 10)
        .size_bytes(4 << 20)
        .small_journal(4)
        .manual()
}

fn request(
    w: &World,
    tv: &TestVolume,
    stack: &VolumeStack,
    points: Option<Arc<dyn AddPoints>>,
    seam: &Arc<Seam>,
) -> AddRequest {
    let live = StackLive {
        store: stack.store.clone(),
        index: stack.index.clone(),
        space: stack.space.clone(),
        crypto: stack.crypto.clone(),
        desc: stack.desc.clone(),
        json: stack.json.clone(),
        pins: stack.add.switches.pins.clone(),
    };
    let mut req = AddRequest::new(
        config(),
        w.lease(tv, stack.crypto.meta().clone()),
        Arc::new(Probe),
        Arc::new(live),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    if let Some(p) = points {
        req.points = p;
    }
    req.eviction = seam.clone();
    req
}

/// Three FULLs of eight chunks.
fn fill(stack: &VolumeStack) {
    let mut d = Driver::new(stack).expect("driver");
    for k in 0..3u64 {
        for c in 0..8u64 {
            let at = (k * 8 + c) * (16 << 10);
            let st = d.write(
                usize::try_from(c % 2).expect("small"),
                at,
                &payload(100 * (k + 1) + c, 16 << 10),
                false,
            );
            assert!(st.is_ok(), "write: {st:?}");
        }
        match stack.engine.commit_now(true).expect("cut") {
            lunix_engine::CommitOutcome::Committed { .. } => {}
            other => panic!("not committed: {other:?}"),
        }
    }
}

fn verify(w: &World, tv: &TestVolume, stack: &VolumeStack) -> (CommitSeq, CommitSeq) {
    let store = RemoteCommitStore::new(w.backend(tv));
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let volume_hash = codec.object_hash(&stack.store.volume_bytes().expect("descriptor"));
    let (found, verified) =
        discover_and_verify(&store, &*codec, &volume_hash).expect("the bucket verifies");
    (found.seq, verified.tip.seq)
}

fn wait_published(stack: &VolumeStack, seq: CommitSeq) {
    let start = Instant::now();
    loop {
        let tip = stack
            .add
            .with_finished(|f| f.publisher.status().authority_tip)
            .expect("the add finished");
        if tip >= Some(seq) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the publisher stopped at {tip:?}, wanted {seq:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One add, end to end, on a volume the stack opened with the wrappers: the
/// bucket is a volume that verifies up to the CONFIG, the lease and the
/// publisher stay alive in the stack, and the first FULL after the add is
/// published.
#[test]
fn stack_runs_one_add_end_to_end() {
    let scratch = Scratch::new("m9-stack-add");
    let tv = builder(scratch.path()).create().expect("volume");
    let w = World::new();
    let stack = tv.open().expect("open");
    assert_eq!(stack.add.plan, OpenPlan::NoAdd);
    assert_eq!(
        stack.add.switches.holds.window_lo(),
        lunix_sync::backendadd::holds::INERT,
        "no add: the holds are inert"
    );
    fill(&stack);

    let seam = Arc::new(Seam::default());
    let slot = stack
        .run_add(request(&w, &tv, &stack, None, &seam))
        .expect("the add");
    assert_eq!(seam.calls(), vec![StoreRole::Cache], "step 6 ran once");
    let tip = stack.store.tip().expect("tip").expect("a commit");
    assert_eq!(tip, slot, "the CONFIG is the local tip");
    assert_eq!(verify(&w, &tv, &stack), (slot, slot));
    assert!(stack.add.is_finished());
    assert!(
        stack.engine.hold().is_ok(),
        "the control hold is free after the add"
    );
    assert!(
        stack.add.intents.load().expect("load").is_none(),
        "the intent is cleared"
    );
    let live = stack
        .add
        .with_finished(|f| (f.authority.fence(), f.publisher.state()))
        .expect("finished");
    assert_eq!(live.0, FenceState::Live, "the lease is alive");
    assert_eq!(stack.add.switches.authority.fence(), FenceState::Live);
    assert!(matches!(
        stack.run_add(request(&w, &tv, &stack, None, &seam)),
        Err(AddRunError::NotRunnable(_))
    ));

    // The first FULL after the add reaches the bucket.
    {
        let mut d = Driver::new(&stack).expect("driver");
        let st = d.write(0, 40 * (16 << 10), &payload(900, 16 << 10), false);
        assert!(st.is_ok(), "write: {st:?}");
    }
    stack.engine.commit_now(true).expect("cut");
    let next = stack.store.tip().expect("tip").expect("a commit");
    assert!(next > slot, "a FULL follows the CONFIG");
    wait_published(&stack, next);
    stack.add.shutdown();
    close(stack).expect("close");
}

/// The process dies after the own EPOCH is installed (past the `EpochPut`
/// intent): the next open is class B, held, with the lease won before the
/// engine opened; the resume claims its own EPOCH, writes the CONFIG and ends
/// with a live lease and publisher.
#[test]
fn stack_resumes_after_a_crash_past_the_epoch_put() {
    let scratch = Scratch::new("m9-stack-resume");
    let tv = builder(scratch.path()).create().expect("volume");
    let w = World::new();
    let crypto;
    let restart;
    let seam = Arc::new(Seam::default());
    {
        let stack = tv.open().expect("open");
        crypto = stack.crypto.meta().clone();
        fill(&stack);
        let kill: Arc<dyn AddPoints> =
            Arc::new(KillAt("backendadd.after_epoch", Mutex::new(false)));
        let err = stack
            .run_add(request(&w, &tv, &stack, Some(kill), &seam))
            .expect_err("the process dies");
        assert!(
            matches!(err, AddRunError::Add(AddError::Point(_))),
            "{err:?}"
        );
        // The process ends here. The session's drop past the `EpochPut` intent
        // leaks the control hold, and with it the dead engine and its volume
        // lock (a real process end frees both): the next process starts from
        // a copy of the directory as it is on disk, and the dead one's lease
        // keeps renewing until the new one takes it over, as a zombie's does.
        restart = tv.copy_as("restart").expect("the directory as it was left");
        drop(stack);
    }

    let open = AddOpen {
        cfg: config(),
        lease: w.lease(&tv, crypto),
    };
    let stack = restart
        .open_with(|p: &mut OpenParams| p.add = Some(open))
        .expect("the held open");
    assert!(
        matches!(
            stack.add.plan,
            OpenPlan::Held {
                class: HeldClass::B,
                ..
            }
        ),
        "{:?}",
        stack.add.plan
    );
    assert!(matches!(
        stack.add.intents.load().expect("load").map(|i| i.phase()),
        Some(Phase::EpochPut { .. })
    ));
    // The copy's pins exist from the open, before the session: the window of
    // the mark, bounded at the barrier's tip.
    assert!(stack.add.switches.pins.has_holds());
    let roots = stack.add.switches.pins.roots().expect("pin roots");
    assert!(
        roots.iter().any(|r| r.kind == PinKind::Unpublished),
        "{roots:?}"
    );
    // Parked: nothing cuts, the lease is `Claiming`.
    assert_eq!(
        stack.engine.commit_now(true).expect("held"),
        lunix_engine::CommitOutcome::Held
    );
    let slot = stack
        .run_add(request(&w, &restart, &stack, None, &seam))
        .expect("the resumed add");
    assert_eq!(
        seam.calls(),
        vec![StoreRole::Cache],
        "step 6 ran once, after the resume"
    );
    assert_eq!(verify(&w, &restart, &stack), (slot, slot));
    assert!(stack.add.is_finished());
    assert!(stack.engine.hold().is_ok(), "the hold is free");
    let fence = stack
        .add
        .with_finished(|f| f.authority.fence())
        .expect("finished");
    assert_eq!(fence, FenceState::Live);
    stack.add.shutdown();
    close(stack).expect("close");
}
