//! Carry 37 and the `EngineDeps.packs` note of review 54, over the
//! fault-store bucket: the collector reads the tier in its `gc()` class, and a
//! pack delete of the engine's pack store reaches the tier.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::gcviews`

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::{Commit, Full};
use lunix_format::Hint;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{
    Collector, GcBudget, GcParams, GcPassSummary, GcProgress, GcState, GcStats, GcView, TipInfo,
};
use lunix_iface::map::NodeSource;
use lunix_iface::store::{PackRead, PackStore, SegmentStore};
use lunix_map::{MapConfig, RadixMap};

use super::super::attach::tests::{attach_ok, world_data, World};
use super::super::BackendAttached;
use super::*;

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
