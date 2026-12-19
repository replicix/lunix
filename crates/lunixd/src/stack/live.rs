//! The production [`LiveSetSource`] of a backend add: the collector's mark
//! (`lunix_gc::liveness`) over the open stack's own handles, so an add copies
//! exactly the objects a collection would keep (M9 S-10, F-E1; M16 carry 24).

use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::{Commit, Full};
use lunix_format::CommitSeq;
use lunix_iface::clock::Clock;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{GcParams, GcView, TipInfo};
use lunix_iface::map::NodeSource;
use lunix_iface::store::{CommitStore, PackRead, PinSource};
use lunix_map::{MapConfig, RadixMap};
use lunix_sync::backendadd::{LiveSet, LiveSetSource};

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
        // A count that does not fit keeps every FULL: the larger live set is
        // the safe side.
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
        // The `deps` keys are segments that a retained or pinned root still
        // hints into while the live copy of the id is elsewhere (a compaction
        // moved it). GC keeps them while any root hints them (R8 stale-hint
        // gate), and the add publishes those roots, so the bucket needs them:
        // the set is a superset of what a collection keeps. `orphan_deps` are
        // the live copies themselves, already in `live.live`.
        for seg in live.live.keys().chain(live.deps.keys()) {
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
