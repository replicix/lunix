//! The live set of a test volume, from the collector's own mark
//! (`lunix_gc::liveness`) over the handles of the real engine bench: what the
//! stack's `LiveSetSource` does over its own, in a few lines. Included by path
//! with the engine bench as `mod common;` (this file needs only what the engine
//! exposes through `Running`).
#![allow(dead_code)] // each test binary uses a part of the bench

use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, IdLen};
use lunix_iface::clock::Clock;
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{GcParams, GcView, TipInfo};
use lunix_iface::space::SpaceGate;
use lunix_iface::store::{CommitStore, PackRead, PinSource, PinUnion};
use lunix_iface::{Error, Result};
use lunix_sync::backendadd::{LiveSet, LiveSetSource, Unsettled};
use lunix_testkit::{FlatMap, MemIndex, MemStore, PlainCodec};

/// The mark over a running test volume.
pub struct GcLiveSet {
    pub store: MemStore,
    pub index: Arc<MemIndex>,
    pub space: Arc<dyn SpaceGate>,
    pub clock: Arc<dyn Clock>,
    pub codec: Arc<dyn CommitCodec>,
    pub cs: u32,
    pub id_len: IdLen,
    /// FULL commits the engine retains (`retain_last`).
    pub retain: usize,
    /// The pin source with the copy's holds (the volume's own).
    pub pins: Arc<dyn PinSource>,
}

fn corrupt(detail: &'static str) -> Error {
    Error::Corrupt {
        what: "live set",
        detail,
    }
}

impl LiveSetSource for GcLiveSet {
    fn live_set(&self, with_pins: bool) -> Result<LiveSet> {
        let mut fulls = Vec::new();
        let mut tip_seq = CommitSeq(0);
        for info in self.store.list()? {
            let bytes = self.store.get(info.seq)?;
            tip_seq = tip_seq.max(info.seq);
            if let Commit::Full(f) = self.codec.open_commit(info.seq, &bytes)? {
                fulls.push(f);
            }
        }
        fulls.sort_by_key(|f| f.common.commit_seq);
        let tip = fulls.last().ok_or(corrupt("no FULL commit"))?.clone();
        let keep = fulls.len().saturating_sub(self.retain);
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
        let ext: Arc<dyn ExtentCodec> = Arc::new(PlainCodec::new());
        let packs: Arc<dyn PackRead> = Arc::new(self.store.clone());
        let chunks = tip.size / u64::from(self.cs);
        let map = FlatMap::open(ext.clone(), packs, &tip.map_root, chunks, self.id_len)?;
        let pins: Arc<dyn PinSource> = if with_pins {
            self.pins.clone()
        } else {
            Arc::new(PinUnion::new(vec![Arc::new(self.store.clone())]))
        };
        let params = GcParams {
            retain_last: u32::try_from(self.retain).unwrap_or(2),
            grace: Duration::from_secs(10),
            read_timeout: Duration::ZERO,
            rate_bytes_per_s: 1 << 30,
            live_threshold: 0.9,
            chunk_size: self.cs,
            id_len: self.id_len,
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
            commit_codec: &*self.codec,
            extents: &*ext,
            state: &self.store,
            space: &*self.space,
            clock: &*self.clock,
            params,
        };
        // The collector's facts as the stack reads them: a FULL names an id
        // durably once it has a successor (no unnamed outputs in this bench).
        let named_high = fulls[..fulls.len() - 1]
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
            std::collections::BTreeSet::new(),
        )?;
        let mut set = LiveSet {
            tip: tip_seq,
            chain_floor: tip.chain_floor,
            ..LiveSet::default()
        };
        for seg in live.live.keys() {
            let size = live
                .segment_size(*seg)
                .ok_or(corrupt("a live segment is not listed"))?;
            set.segments.insert(*seg, size);
        }
        for pack in &live.live_packs {
            let size = live
                .pack_size(*pack)
                .ok_or(corrupt("a live pack is not listed"))?;
            set.packs.insert(*pack, size);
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
