//! The production [`LiveSetSource`] of a backend add: the collector's mark
//! (`lunix_gc::liveness`) over the open stack's own handles, so an add copies
//! exactly the objects a collection would keep (M9 S-10, F-E1; M16 carry 24).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::{Commit, Full};
use lunix_format::{CommitSeq, SegId};
use lunix_iface::clock::Clock;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{GcParams, GcView, TipInfo};
use lunix_iface::map::NodeSource;
use lunix_iface::store::{CommitStore, PackRead, PinSource};
use lunix_map::{MapConfig, RadixMap};
use lunix_sync::backendadd::{LiveSet, LiveSetSource, Unsettled};

use super::VolumeStack;

struct PackNodes(Arc<dyn PackRead>);

impl NodeSource for PackNodes {
    fn reject_node(&self, loc: lunix_format::node::NodeLoc) {
        self.0.reject_node(loc);
    }

    fn load_node(
        &self,
        loc: lunix_format::node::NodeLoc,
        out: &mut Vec<u8>,
    ) -> lunix_iface::Result<()> {
        self.0.read_node(loc, out)
    }
}

/// The live set of an open volume, read from its own store: every retained
/// FULL, the map under the tip, the index and the pins.
pub struct StackLiveSet {
    store: lunix_store::LocalVolume,
    index: Arc<lunix_index::LsmIndex>,
    space: Arc<lunix_space::LunixSpace>,
    crypto: Arc<lunix_crypto::VolumeCrypto>,
    desc: lunix_format::volume::VolumeDescriptor,
    json: lunix_format::local::VolumeJson,
    pins: Arc<dyn PinSource>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for StackLiveSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StackLiveSet")
            .field("uuid", &self.desc.volume_uuid)
            .finish_non_exhaustive()
    }
}

impl StackLiveSet {
    /// The source over `stack`'s handles; `with_pins` reads the add's own pin
    /// source (the local pins, the copy's holds, the publisher's).
    pub fn new(stack: &VolumeStack) -> Self {
        Self {
            store: stack.store.clone(),
            index: stack.index.clone(),
            space: stack.space.clone(),
            crypto: stack.crypto.clone(),
            desc: stack.desc.clone(),
            json: stack.json.clone(),
            pins: stack.add.switches.pins.clone(),
            clock: stack.clock.clone(),
        }
    }
}

impl LiveSetSource for StackLiveSet {
    fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
        let codec: Arc<dyn CommitCodec> = self.crypto.meta().clone();
        let mut fulls: Vec<Full> = Vec::new();
        let mut tip_seq = CommitSeq(0);
        for info in CommitStore::list(&self.store)? {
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
        // A count that does not fit keeps every FULL: the larger live set is
        // the safe side. The window the add publishes is not derived from this
        // count: the mark also walks every FULL down to the collector's
        // `keep_floor` (`retained_fulls`), the rule `local_window` copies, and
        // the barrier refuses a window FULL that is not a root of the mark.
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
            clock: &*self.clock,
            params,
        };
        // The collector's durability fact, read the way it reads it
        // (`Gc::observe_named`): a FULL names an id durably once it has a
        // successor, and a copy above the highest such id is a pending orphan
        // copy. The collector's unnamed compaction outputs are its own memory:
        // one below `named_high` is not known here (a carry of the c5 run).
        let (older, _) = fulls.split_at(fulls.len().saturating_sub(1));
        let named_high = older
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
        let live = lunix_gc::mark::liveness_with(
            &view,
            lunix_gc::GcConfig::default(),
            named_high,
            BTreeSet::new(),
        )?;
        let mut set = LiveSet {
            tip: tip_seq,
            chain_floor: tip.chain_floor,
            ..LiveSet::default()
        };
        let missing = || lunix_iface::Error::Corrupt {
            what: "live set",
            detail: "a live object is not listed",
        };
        // The sizes come from the mark's own listing: a `deps` or hold key is
        // a segment the mark found in it, so one that is not there is a bug,
        // named here (the typed error carries no id).
        let seg_size = |seg: SegId| {
            live.segment_size(seg).ok_or_else(|| {
                tracing::error!(
                    seg = seg.raw(),
                    "a segment of the live set is not in the mark's listing"
                );
                missing()
            })
        };
        // `orphan_deps` are the live copies of entries whose hinted segment is
        // gone: in `live.live`, so uploaded; a pending one refuses the add.
        // The upload set: the segments with a live extent; the `deps` keys
        // (segments that a retained or pinned root still hints into while the
        // live copy of the id is elsewhere, a compaction moved it: GC keeps
        // them by the R8 stale-hint gate and the add publishes those roots);
        // and the `orphan_holds` keys (the segments a pending orphan copy
        // waits on, the only durable holder of an id until the copy is named).
        for seg in live
            .live
            .keys()
            .chain(live.deps.keys())
            .chain(live.orphan_holds.keys())
        {
            set.segments.insert(*seg, seg_size(*seg)?);
        }
        for pack in &live.live_packs {
            set.packs
                .insert(*pack, live.pack_size(*pack).ok_or_else(missing)?);
        }
        for run in &live.runs {
            set.runs.insert(run.id, run.size_bytes);
        }
        set.roots = live.roots.iter().map(|r| r.seq).collect();
        set.durable_orphans = live.orphan_deps.clone();
        set.unsettled = Unsettled {
            pending_orphans: u64::try_from(live.orphan_holds.len())
                .unwrap_or(u64::MAX)
                .max(u64::from(live.hold_ran)),
            unresolved: live.unresolved,
        };
        Ok(set)
    }
}
