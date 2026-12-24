//! Carry 37 and the `EngineDeps.packs` note of review 54, over the
//! fault-store bucket: the collector reads the tier in its `gc()` class, and a
//! pack delete of the engine's pack store reaches the tier.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::gcviews`

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_engine::MapOpener;
use lunix_format::commit::{Commit, Full};
use lunix_format::Hint;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::GcControl;
use lunix_iface::gc::{
    Collector, DeadSince, GcBudget, GcParams, GcPassSummary, GcProgress, GcState, GcStats, GcView,
    TipInfo,
};
use lunix_iface::map::NodeSource;
use lunix_iface::store::{PackRead, PackStore, SegmentStore};
use lunix_map::{MapConfig, RadixMap};

use lunix_s3fault::OpKind;

use super::super::attach::tests::{attach_ok, world_data, World};
use super::super::{BackendAttached, RadixOpener};
use super::*;
use crate::testsupport::KeyKind;

struct Nodes(Arc<dyn PackRead>);

impl NodeSource for Nodes {
    fn reject_node(&self, loc: lunix_format::node::NodeLoc) {
        self.0.reject_node(loc);
    }

    fn load_node(&self, loc: lunix_format::node::NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        self.0.read_node(loc, out)
    }
}

/// Runs `f` with a `GcView` over `a`'s own stores (the engine's wrappers), as
/// the engine builds one for `with_collector`.
fn with_view<R>(a: &BackendAttached, f: impl FnOnce(&GcView<'_>) -> R) -> R {
    let s = &a.stack;
    let codec: Arc<dyn CommitCodec> = s.crypto.meta().clone();
    let mut fulls: Vec<Full> = Vec::new();
    for info in lunix_iface::store::CommitStore::list(&s.store).expect("commits") {
        let bytes = lunix_iface::store::CommitStore::get(&s.store, info.seq).expect("commit");
        if let Commit::Full(x) = codec.open_commit(info.seq, &bytes).expect("opens") {
            fulls.push(x);
        }
    }
    fulls.sort_by_key(|x| x.common.commit_seq);
    let tip = fulls.last().expect("a FULL").clone();
    let retained: Vec<Commit> = fulls.iter().cloned().map(Commit::Full).collect();
    let extents: Arc<dyn ExtentCodec> = s.crypto.extents().clone();
    let map = RadixMap::open(
        extents.clone(),
        Arc::new(Nodes(s.tier_switches.packs.clone())),
        &tip.map_root,
        tip.size / u64::from(s.desc.chunk_size),
        MapConfig::new(s.desc.map_fanout, s.desc.id_len),
    )
    .expect("the map opens");
    let params = GcParams {
        retain_last: s.json.retain_last,
        grace: Duration::from_millis(s.json.gc_grace_ms),
        read_timeout: Duration::from_millis(s.json.read_timeout_ms),
        rate_bytes_per_s: s.json.gc_rate,
        live_threshold: s.json.gc_live_threshold,
        chunk_size: s.desc.chunk_size,
        id_len: s.desc.id_len,
    };
    let view = GcView {
        retained: &retained,
        tip: TipInfo {
            commit_seq: tip.common.commit_seq,
            map_root: tip.map_root,
            chain_floor: tip.chain_floor,
            high_water_mark: 0,
            newest_config: None,
        },
        pins: &s.store,
        map: &map,
        index: &*s.index,
        segments: &*s.tier_switches.segments,
        packs: &*s.tier_switches.pack_store,
        commits: &s.store,
        commit_codec: &*codec,
        extents: &*extents,
        state: &s.store,
        space: &*s.space,
        clock: &*s.clock,
        params,
    };
    f(&view)
}

/// A collector that reads one extent through whatever segment store its view
/// names, the way a compaction of a bucket-only source does.
struct Reader {
    hint: Hint,
    ran: Arc<AtomicBool>,
}

impl Collector for Reader {
    fn step(&mut self, view: &GcView<'_>, _budget: GcBudget) -> lunix_iface::Result<GcProgress> {
        let mut out = Vec::new();
        view.segments.read_extent(&self.hint, &mut out)?;
        self.ran.store(true, Ordering::SeqCst);
        Ok(GcProgress {
            moved: Vec::new(),
            freed: 0,
            state: GcState::Idle,
            done: true,
            cut_wanted: false,
        })
    }

    fn urgent(&mut self, view: &GcView<'_>, _want: u64) -> lunix_iface::Result<GcProgress> {
        self.step(
            view,
            GcBudget {
                max_duration: Duration::from_millis(50),
                max_bytes: 1 << 20,
            },
        )
    }

    fn dry_run(&mut self, _view: &GcView<'_>) -> lunix_iface::Result<GcPassSummary> {
        Ok(GcPassSummary::default())
    }

    fn stats(&self) -> GcStats {
        GcStats::default()
    }
}

/// The GC map opener as the stack wires it: the pack store wrapper is the
/// GC-class reader.
fn gc_maps(a: &BackendAttached) -> Arc<dyn MapOpener> {
    let s = &a.stack;
    Arc::new(RadixOpener {
        codec: s.crypto.extents().clone(),
        packs: s.tier_switches.pack_store.clone(),
        cfg: MapConfig::new(s.desc.map_fanout, s.desc.id_len),
    })
}

/// An attached volume with data in the bucket, and one extent that only the
/// bucket still holds (its local file is gone).
struct Fixture {
    a: BackendAttached,
    hint: Hint,
    _w: World,
}

fn fixture(name: &str) -> Fixture {
    let w = world_data(name);
    let a = attach_ok(&w);
    let store = &a.stack.store;
    let seg = *SegmentStore::list_local(store)
        .expect("list")
        .iter()
        .map(|i| &i.seg)
        .next()
        .expect("a local segment");
    let footer = SegmentStore::footer(store, seg).expect("footer");
    let e = footer.entries.first().expect("an extent");
    let hint = Hint {
        seg,
        off: e.off,
        clen: e.clen,
    };
    let tier = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .tier()
        .expect("tier");
    tier.unlink_local(seg).expect("the local file goes");
    assert!(
        SegmentStore::list_local(store)
            .expect("list")
            .iter()
            .all(|i| i.seg != seg),
        "the segment is bucket-only now"
    );
    Fixture { a, hint, _w: w }
}

/// Waits (bounded) until the tier has no flight: a fetch's slab insert is
/// part of its flight.
fn settle(t: &lunix_cache::tier::TieredSegments) {
    let t0 = std::time::Instant::now();
    while t.in_flight() > 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "flights never ended"
        );
        std::thread::yield_now();
    }
}

fn slab_entries(a: &BackendAttached) -> u64 {
    let t = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .tier()
        .expect("tier");
    settle(&t);
    tier_slab(&t)
}

/// The collector's reads of a bucket-only segment never fill the slab, while
/// the same read in the guest's class does (so the check can fail).
#[test]
fn gc_never_inserts_into_the_slab() {
    let fx = fixture("f-gc-views");
    assert_eq!(slab_entries(&fx.a), 0, "nothing cached yet");

    // The collector through `GcViews` over the engine's own view.
    let ran = Arc::new(AtomicBool::new(false));
    let mut gc = GcViews::new(
        Box::new(Reader {
            hint: fx.hint,
            ran: ran.clone(),
        }),
        fx.a.stack.tier_switches.segments.gc_side(),
        fx.a.stack.tier_switches.pack_store.clone(),
        gc_maps(&fx.a),
        None,
    );
    with_view(&fx.a, |v| {
        gc.step(
            v,
            GcBudget {
                max_duration: Duration::from_millis(50),
                max_bytes: 1 << 20,
            },
        )
    })
    .expect("the pass reads the bucket-only extent");
    assert!(ran.load(Ordering::SeqCst), "the collector read the extent");
    assert_eq!(
        slab_entries(&fx.a),
        0,
        "a GC read inserted into the slab (the engine's own Demand view was passed through)"
    );

    // The guest's class fills it: the read is the same, only the class differs.
    let mut out = Vec::new();
    SegmentStore::read_extent(&*fx.a.stack.tier_switches.segments, &fx.hint, &mut out)
        .expect("a demand read");
    assert_eq!(slab_entries(&fx.a), 1, "a Demand read fills the slab");
}

/// Review runF S1, through the production wiring: a real `gc` request through
/// the engine on a volume whose segments and map packs are all bucket-only
/// reads them in the GC class, so the slab stays empty. (A bare collector in
/// `EngineDeps`, or a pack store armed with the guest view, fills it.)
#[test]
fn a_gc_request_through_the_engine_never_fills_the_slab() {
    let fx = fixture("f-gc-request");
    let s = &fx.a.stack;
    let tier = s.remote.as_ref().expect("remote").tier().expect("tier");
    // Every local file goes: the segments through the tier's local store, the
    // map packs through the volume's own.
    for info in SegmentStore::list_local(&s.store).expect("list") {
        tier.unlink_local(info.seg).expect("a local segment goes");
    }
    let packs = PackRead::list_packs(&s.store).expect("packs");
    assert!(!packs.is_empty(), "the volume has map packs");
    for p in &packs {
        PackStore::delete_pack(&s.store, p.pack).expect("a local pack goes");
    }
    assert!(SegmentStore::list_local(&s.store).expect("list").is_empty());
    assert_eq!(slab_entries(&fx.a), 0, "nothing cached yet");
    let gets = |w: &World| {
        [KeyKind::Packs, KeyKind::Segments]
            .into_iter()
            .map(|k| {
                w.bucket
                    .ops_of(k)
                    .iter()
                    .filter(|r| matches!(r.kind, OpKind::Get | OpKind::GetRange))
                    .count()
            })
            .sum::<usize>()
    };
    let before = gets(&fx._w);

    fx.a.stack.engine.run_pass(true).expect("a dry-run pass");

    assert!(
        gets(&fx._w) > before,
        "the pass read the bucket (else the check below proves nothing)"
    );
    assert_eq!(
        slab_entries(&fx.a),
        0,
        "the pass inserted into the slab: a read went through the guest class"
    );
}

/// Every `Collector` method; a method added to the trait without a row here
/// fails [`the_method_list_is_the_trait`].
const COLLECTOR_METHODS: [&str; 15] = [
    "step",
    "urgent",
    "expedite",
    "drain_remote",
    "dry_run",
    "stats",
    "request_pass",
    "status",
    "take_moved",
    "set_pressure",
    "set_segment_grace",
    "set_tip_refs",
    "set_shadow_judge",
    "take_mark_report",
    "propose_dead",
];

/// A collector that records every call and answers something other than the
/// trait's default, so a method [`GcViews`] does not forward is seen either as
/// a missing record or as the default answer.
struct Probe {
    calls: Arc<std::sync::Mutex<Vec<&'static str>>>,
    hint: Hint,
}

impl Probe {
    fn note(&self, m: &'static str) {
        self.calls.lock().expect("probe lock").push(m);
    }

    fn progress() -> lunix_iface::Result<GcProgress> {
        Ok(GcProgress {
            moved: Vec::new(),
            freed: 0,
            state: GcState::Idle,
            done: true,
            cut_wanted: false,
        })
    }
}

impl Collector for Probe {
    fn step(&mut self, _v: &GcView<'_>, _b: GcBudget) -> lunix_iface::Result<GcProgress> {
        self.note("step");
        Self::progress()
    }

    fn urgent(&mut self, _v: &GcView<'_>, _w: u64) -> lunix_iface::Result<GcProgress> {
        self.note("urgent");
        Self::progress()
    }

    fn expedite(
        &mut self,
        _v: &GcView<'_>,
        _w: u64,
        _b: GcBudget,
    ) -> lunix_iface::Result<GcProgress> {
        self.note("expedite");
        Self::progress()
    }

    fn drain_remote(&mut self, _v: &GcView<'_>) -> lunix_iface::Result<()> {
        self.note("drain_remote");
        Ok(())
    }

    fn dry_run(&mut self, _v: &GcView<'_>) -> lunix_iface::Result<GcPassSummary> {
        self.note("dry_run");
        Ok(GcPassSummary::default())
    }

    fn stats(&self) -> GcStats {
        self.note("stats");
        GcStats {
            passes: 7,
            ..GcStats::default()
        }
    }

    fn request_pass(&mut self) -> bool {
        self.note("request_pass");
        true
    }

    fn status(&self) -> GcStatusSnapshot {
        self.note("status");
        GcStatusSnapshot {
            condemned_pending: 9,
            ..GcStatusSnapshot::default()
        }
    }

    fn take_moved(&mut self) -> Vec<Moved> {
        self.note("take_moved");
        vec![Moved {
            id: lunix_format::ChunkId::default(),
            old: self.hint,
            new: self.hint,
        }]
    }

    fn set_pressure(&mut self, raised: bool) {
        assert!(raised, "the argument is forwarded");
        self.note("set_pressure");
    }

    fn set_segment_grace(&mut self, grace: Option<Duration>) {
        assert_eq!(grace, Some(Duration::from_secs(3)), "the argument");
        self.note("set_segment_grace");
    }

    fn set_tip_refs(&mut self, on: bool) {
        assert!(on, "the argument is forwarded");
        self.note("set_tip_refs");
    }

    fn set_shadow_judge(&mut self, on: bool) {
        assert!(on, "the argument is forwarded");
        self.note("set_shadow_judge");
    }

    fn take_mark_report(&mut self) -> Option<MarkReport> {
        self.note("take_mark_report");
        Some(MarkReport::default())
    }

    fn propose_dead(&mut self, _v: &GcView<'_>, _d: &[DeadSince]) -> bool {
        self.note("propose_dead");
        false
    }
}

/// Review runF S2: [`GcViews`] forwards every `Collector` method; the trait's
/// defaults must never answer for the wrapped collector.
#[test]
fn gc_views_forwards_every_collector_method() {
    let fx = fixture("f-gc-forward");
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut gc = GcViews::new(
        Box::new(Probe {
            calls: Arc::clone(&calls),
            hint: fx.hint,
        }),
        fx.a.stack.tier_switches.segments.gc_side(),
        fx.a.stack.tier_switches.pack_store.clone(),
        gc_maps(&fx.a),
        None,
    );
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 1 << 20,
    };
    with_view(&fx.a, |v| {
        gc.step(v, budget).expect("step");
        gc.urgent(v, 1).expect("urgent");
        gc.expedite(v, 1, budget).expect("expedite");
        gc.dry_run(v).expect("dry_run");
        gc.drain_remote(v).expect("drain_remote");
        assert!(
            !gc.propose_dead(v, &[]),
            "propose_dead answered the default, not the collector's"
        );
    });
    assert_eq!(gc.stats().passes, 7, "stats");
    assert!(gc.request_pass(), "request_pass answered the default");
    assert_eq!(gc.status().condemned_pending, 9, "status");
    assert_eq!(gc.take_moved().len(), 1, "take_moved");
    gc.set_pressure(true);
    gc.set_segment_grace(Some(Duration::from_secs(3)));
    gc.set_tip_refs(true);
    gc.set_shadow_judge(true);
    assert!(gc.take_mark_report().is_some(), "take_mark_report");

    let seen = calls.lock().expect("calls").clone();
    for m in COLLECTOR_METHODS {
        assert!(
            seen.contains(&m),
            "{m} never reached the collector: {seen:?}"
        );
    }
}

/// The list above is the trait's: read from the trait's own source, so a
/// method added there without a row here fails this test.
#[test]
fn the_method_list_is_the_trait() {
    let src = include_str!("../../../lunix-iface/src/gc.rs");
    let start = src
        .find("pub trait Collector: Send {")
        .expect("the trait is in lunix-iface");
    let body = &src[start..];
    let end = body.find("\n}\n").expect("the trait ends");
    let mut found: Vec<&str> = body[..end]
        .lines()
        .filter_map(|l| l.strip_prefix("    fn "))
        .filter_map(|l| l.split(['(', '<']).next())
        .collect();
    found.sort_unstable();
    let mut want = COLLECTOR_METHODS.to_vec();
    want.sort_unstable();
    assert_eq!(found, want, "the trait and the forwarding test disagree");
}

/// `EngineDeps.packs` (review 54 nit): a delete of a pack through the
/// engine's pack store retires the tier's cache of it. Observed as the slab
/// entry of a node of that pack, which the delete must drop.
#[test]
fn a_pack_delete_through_the_engine_pack_store_reaches_the_tier() {
    let fx = fixture("f-pack-delete");
    let sw = &fx.a.stack.tier_switches;
    let tier =
        fx.a.stack
            .remote
            .as_ref()
            .expect("remote")
            .tier()
            .expect("tier");
    let root = with_tip_root(&fx.a);
    let pack = root.pack.expect("the map has a root pack");
    let loc = lunix_format::node::NodeLoc {
        pack,
        off: root.off,
        len: root.len,
    };
    // The local file goes without the tier knowing (the store's own delete),
    // so the node is read from the bucket and cached.
    PackStore::delete_pack(&fx.a.stack.store, pack).expect("the local pack goes");
    let mut node = Vec::new();
    PackRead::read_node(&*sw.packs, loc, &mut node).expect("a demand read of the node");
    settle(&tier);
    assert_eq!(tier_slab(&tier), 1, "the node is cached");

    PackStore::delete_pack(&*sw.pack_store, pack).expect("the delete");
    settle(&tier);
    assert_eq!(
        tier_slab(&tier),
        0,
        "the pack delete never reached the tier: its cache survived"
    );
}

fn tier_slab(t: &lunix_cache::tier::TieredSegments) -> u64 {
    t.status().slab.expect("a slab").entries
}

/// The root of the newest FULL.
fn with_tip_root(a: &BackendAttached) -> lunix_format::commit::MapRoot {
    let codec: Arc<dyn CommitCodec> = a.stack.crypto.meta().clone();
    let mut tip: Option<Full> = None;
    for info in lunix_iface::store::CommitStore::list(&a.stack.store).expect("commits") {
        let bytes = lunix_iface::store::CommitStore::get(&a.stack.store, info.seq).expect("commit");
        if let Commit::Full(x) = codec.open_commit(info.seq, &bytes).expect("opens") {
            tip = Some(x);
        }
    }
    tip.expect("a FULL").map_root
}

/// The address of the object a trait-object reference points at.
fn addr<T: ?Sized>(r: &T) -> usize {
    (r as *const T).cast::<()>() as usize
}

/// The call and the addresses of the pins, commits and packs of its view.
type Seen = Vec<(&'static str, usize, usize, usize)>;

/// A collector that records the ports of every view it is handed.
struct PortsProbe {
    seen: Arc<std::sync::Mutex<Seen>>,
}

impl PortsProbe {
    fn note(&self, m: &'static str, v: &GcView<'_>) {
        self.seen
            .lock()
            .expect("seen")
            .push((m, addr(v.pins), addr(v.commits), addr(v.packs)));
    }
}

impl Collector for PortsProbe {
    fn step(&mut self, v: &GcView<'_>, _b: GcBudget) -> lunix_iface::Result<GcProgress> {
        self.note("step", v);
        Probe::progress()
    }

    fn urgent(&mut self, v: &GcView<'_>, _w: u64) -> lunix_iface::Result<GcProgress> {
        self.note("urgent", v);
        Probe::progress()
    }

    fn expedite(
        &mut self,
        v: &GcView<'_>,
        _w: u64,
        _b: GcBudget,
    ) -> lunix_iface::Result<GcProgress> {
        self.note("expedite", v);
        Probe::progress()
    }

    fn dry_run(&mut self, v: &GcView<'_>) -> lunix_iface::Result<GcPassSummary> {
        self.note("dry_run", v);
        Ok(GcPassSummary::default())
    }

    fn stats(&self) -> GcStats {
        GcStats::default()
    }

    fn propose_dead(&mut self, v: &GcView<'_>, _d: &[DeadSince]) -> bool {
        self.note("propose_dead", v);
        false
    }
}

/// Design 4.3: once the volume's half is armed, every call into the collector
/// is made over the half's own ports (the roots, the bucket's commits and the
/// bucket's packs), not the engine's local ones; unarmed, over the engine's.
#[test]
fn the_armed_halfs_ports_reach_every_collector_call() {
    let fx = fixture("f-gc-ports");
    let half = fx.a.stack.remote.as_ref().expect("remote").shared().half();
    let t0 = std::time::Instant::now();
    while !half.is_armed() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the half was never armed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let ports = half.adopt_ports().expect("an armed half has ports");
    let want = (
        addr(&*ports.pins),
        addr(&*ports.commits),
        addr(&*ports.packs),
    );
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 1 << 20,
    };
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut gc = GcViews::new(
        Box::new(PortsProbe {
            seen: Arc::clone(&seen),
        }),
        fx.a.stack.tier_switches.segments.gc_side(),
        fx.a.stack.tier_switches.pack_store.clone(),
        gc_maps(&fx.a),
        Some(half.clone()),
    );
    let engines = with_view(&fx.a, |v| {
        gc.step(v, budget).expect("step");
        gc.urgent(v, 1).expect("urgent");
        gc.expedite(v, 1, budget).expect("expedite");
        gc.dry_run(v).expect("dry_run");
        gc.propose_dead(v, &[]);
        (addr(v.pins), addr(v.commits), addr(v.packs))
    });
    assert_ne!(engines.0, want.0, "state exists: the engine's pins differ");
    assert_ne!(engines.1, want.1, "and its commits");
    let seen = seen.lock().expect("seen").clone();
    let names: Vec<&str> = seen.iter().map(|s| s.0).collect();
    assert_eq!(
        names,
        ["step", "urgent", "expedite", "dry_run", "propose_dead"]
    );
    for (m, pins, commits, packs) in seen {
        assert_eq!((pins, commits, packs), want, "{m} read the engine's ports");
    }
}

// ------------------------------------------------------------ M2: adoption

/// A half that vouches, admits and deletes whatever it is asked (its closed
/// forms are the switch's, so an answer of this half is the proof that the
/// switch let the call through).
struct OpenHalf;

struct OpenSource;

impl lunix_gc::remote::ports::SourceReads for OpenSource {
    fn request(
        &self,
        _s: lunix_format::SegId,
        _g: Vec<Vec<Hint>>,
    ) -> lunix_gc::remote::ports::Asked {
        lunix_gc::remote::ports::Asked::Taken
    }
    fn take(&self, _s: lunix_format::SegId) -> Option<lunix_gc::remote::ports::SourceAnswer> {
        None
    }
    fn forget(&self, _s: lunix_format::SegId) {}
    fn progress(&self) -> u64 {
        1
    }
    fn take_dropped(&self) -> u64 {
        0
    }
}

impl lunix_gc::remote::ports::RemoteHalf for OpenHalf {
    fn config(&self) -> lunix_gc::remote::config::RemoteConfig {
        lunix_gc::remote::config::RemoteConfig::default()
    }
    fn source_reads(&self) -> Arc<dyn lunix_gc::remote::ports::SourceReads> {
        Arc::new(OpenSource)
    }
    fn verify_source_ids(&self) -> bool {
        true
    }
    fn authority(&self) -> lunix_gc::remote::gate::Authority {
        lunix_gc::remote::gate::Authority::Confirmed
    }
    fn orphan_rule(
        &self,
        _m: lunix_gc::remote::epoch::HighWaterMark,
    ) -> Option<lunix_gc::remote::epoch::OrphanRule> {
        None
    }
    fn admit(
        &self,
        _o: lunix_gc::condemned::ObjectRef,
        _i: &lunix_gc::remote::gate::Inputs,
    ) -> lunix_gc::remote::ports::Admit {
        lunix_gc::remote::ports::Admit::Queued
    }
    fn token_epoch(&self) -> lunix_format::Epoch {
        lunix_format::Epoch(7)
    }
    fn mark_start(&self, _s: Duration) -> lunix_gc::remote::vouch::MarkStart {
        lunix_gc::remote::vouch::MarkStart::AfterEpochConfirmed
    }
    fn window(&self) -> Option<lunix_gc::remote::ports::WindowFacts> {
        None
    }
    fn commits_listed(&self) -> bool {
        true
    }
    fn kinds_closed(&self) -> bool {
        false
    }
    fn commit_kind(&self, _s: lunix_format::CommitSeq) -> lunix_gc::remote::ports::KindAnswer {
        lunix_gc::remote::ports::KindAnswer::Gone
    }
    fn forget_commit(&self, _s: lunix_format::CommitSeq) {}
    fn cancel(&self, _o: lunix_gc::condemned::ObjectRef) {}
    fn settled_elsewhere(&self, _o: lunix_gc::condemned::ObjectRef) {}
    fn drain(&self) -> Vec<lunix_gc::remote::ports::Drained> {
        Vec::new()
    }
    fn finish_segment(&self, _s: lunix_format::SegId) -> lunix_iface::Result<u64> {
        Ok(0)
    }
    fn clear_mark(&self, _o: lunix_gc::condemned::ObjectRef) -> bool {
        true
    }
    fn confirm_gone(&self, _s: lunix_format::SegId) -> lunix_gc::remote::ports::Gone {
        lunix_gc::remote::ports::Gone::Absent
    }
    fn forget_scanned(&self, _o: lunix_gc::condemned::ObjectRef) {}
    fn repair(
        &self,
        _obj: lunix_gc::ObjectRef,
        _gen: lunix_gc::remote::ports::Gen,
        _not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        lunix_gc::remote::ports::RepairAnswer::Pending
    }
    fn head_object(
        &self,
        _obj: lunix_gc::ObjectRef,
        _not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        lunix_gc::remote::ports::ObjHead::Pending
    }
    fn repair_floor(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    fn upload_floor(&self, _bytes: u64) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    fn stats(&self) -> lunix_gc::remote::ports::RemoteStats {
        lunix_gc::remote::ports::RemoteStats::default()
    }
}

/// What a probe saw in one call: a mark that began after the clock moved, and
/// an admit.
type Seen2 = (
    lunix_gc::remote::vouch::MarkStart,
    lunix_gc::remote::ports::Admit,
);

/// A collector whose first `step` arms the half in the middle of the call
/// (the driver's `arm`), moves the clock and asks what a mark that begins
/// then may do.
struct ArmProbe {
    half: Arc<SwitchHalf>,
    clock: Arc<lunix_iface::clock::ManualClock>,
    set: Option<lunix_sync::reap::switch::RemoteSet>,
    seen: Arc<std::sync::Mutex<Vec<Seen2>>>,
    /// The instant the first call's mark began.
    first: Option<Duration>,
    /// What the half says of that first mark when it is asked again in the
    /// later calls.
    replayed: Arc<std::sync::Mutex<Vec<lunix_gc::remote::vouch::MarkStart>>>,
}

impl Collector for ArmProbe {
    fn step(&mut self, _v: &GcView<'_>, _b: GcBudget) -> lunix_iface::Result<GcProgress> {
        use lunix_iface::clock::Clock;
        if let Some(set) = self.set.take() {
            self.half.arm(set).expect("arms in the middle of the call");
        }
        self.clock.advance(Duration::from_secs(1));
        let started = self.clock.monotonic();
        let mark = lunix_gc::remote::ports::RemoteHalf::mark_start(&*self.half, started);
        match self.first {
            None => self.first = Some(started),
            // The first call's mark, asked about again once the half is
            // adopted: it began before the adoption, so it never vouches.
            Some(first) => {
                let again = lunix_gc::remote::ports::RemoteHalf::mark_start(&*self.half, first);
                self.replayed.lock().expect("replayed").push(again);
            }
        }
        let admit = lunix_gc::remote::ports::RemoteHalf::admit(
            &*self.half,
            lunix_gc::condemned::ObjectRef::Segment(
                lunix_format::SegId::from_raw(1).expect("an id"),
            ),
            &lunix_gc::remote::gate::Inputs {
                authority: lunix_gc::remote::gate::Authority::Confirmed,
                listing: lunix_gc::remote::gate::Listing::Condemned,
                grace: lunix_gc::remote::gate::GraceState::Done,
                recheck: lunix_gc::remote::gate::Recheck::BeganAfterGraceEnd,
                index: lunix_iface::index::IndexMode::Complete,
                subject: lunix_gc::remote::gate::Subject::Segment {
                    above: lunix_gc::remote::epoch::AboveMark::NotAbove,
                    hints: lunix_gc::remote::gate::Hints::Free,
                },
            },
        );
        self.seen.lock().expect("seen").push((mark, admit));
        Probe::progress()
    }

    fn urgent(&mut self, v: &GcView<'_>, _w: u64) -> lunix_iface::Result<GcProgress> {
        self.step(
            v,
            GcBudget {
                max_duration: Duration::from_millis(50),
                max_bytes: 1 << 20,
            },
        )
    }

    fn dry_run(&mut self, _v: &GcView<'_>) -> lunix_iface::Result<GcPassSummary> {
        Ok(GcPassSummary::default())
    }

    fn stats(&self) -> GcStats {
        GcStats::default()
    }
}

/// M2: a half armed in the middle of a collector call is not the half of that
/// call: the view was built without its ports, so a mark that begins later in
/// the call reads `Before` and its admit is `Later`; the next call adopts the
/// half (sampling `confirmed_at` there) and its marks vouch and admit.
#[test]
fn a_half_armed_in_the_middle_of_a_call_is_adopted_by_the_next_call() {
    use lunix_gc::remote::ports::Admit;
    use lunix_gc::remote::vouch::MarkStart;
    let fx = fixture("f-gc-adopt");
    let clock = Arc::new(lunix_iface::clock::ManualClock::new(lunix_format::TimeMs(
        0,
    )));
    let half = SwitchHalf::new(
        lunix_gc::remote::config::RemoteConfig::default(),
        clock.clone(),
    );
    let store = fx.a.stack.store.clone();
    let set = lunix_sync::reap::switch::RemoteSet {
        half: Arc::new(OpenHalf),
        ports: GcPorts {
            pins: Arc::new(store.clone()),
            commits: Arc::new(store),
            packs: fx.a.stack.tier_switches.pack_store.clone(),
        },
        not_before: Duration::ZERO,
        marks: Arc::new(lunix_sync::reap::switch::NoMarks),
    };
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let replayed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut gc = GcViews::new(
        Box::new(ArmProbe {
            half: half.clone(),
            clock,
            set: Some(set),
            seen: Arc::clone(&seen),
            first: None,
            replayed: Arc::clone(&replayed),
        }),
        fx.a.stack.tier_switches.segments.gc_side(),
        fx.a.stack.tier_switches.pack_store.clone(),
        gc_maps(&fx.a),
        Some(half.clone()),
    );
    let budget = GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 1 << 20,
    };
    with_view(&fx.a, |v| gc.step(v, budget).expect("the first call"));
    assert!(half.is_armed(), "state exists: the probe armed the half");
    assert!(!half.is_adopted(), "no collector call has adopted it yet");
    with_view(&fx.a, |v| gc.step(v, budget).expect("the second call"));
    assert!(half.is_adopted(), "the next call adopted it");
    let seen = seen.lock().expect("seen").clone();
    assert_eq!(
        seen,
        vec![
            (MarkStart::Before, Admit::Later),
            (MarkStart::AfterEpochConfirmed, Admit::Queued)
        ],
        "the call that armed it, then the call that adopted it"
    );
    // The mark of the first call, asked about in the second: the instant
    // `confirmed_at` was sampled at (the adoption) is later than that mark's
    // start, so it is `Before`; a `confirmed_at` taken at the arm would be
    // earlier and vouch for it.
    assert_eq!(
        *replayed.lock().expect("replayed"),
        vec![MarkStart::Before],
        "a mark that began before the adoption vouched after it"
    );
}
