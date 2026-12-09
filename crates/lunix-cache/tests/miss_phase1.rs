//! Phase 1 reads are unchanged: with no backend the tier is a pure pass-through
//! to the local store. It passes the store contract suite of `lunix-iface`
//! (the suite every `SegmentStore` must pass) and the engine's round trip over
//! it, and it creates no `cache/` and asks no bucket.

#[path = "miss_common/engine.rs"]
mod bench;
mod miss_common;

use std::sync::Arc;

use bench::*;
use lunix_cache::tier::{TierConfig, TierDeps, TieredSegments};
use lunix_format::{ChunkId, Codec, ExtentKind, IdLen, Level, TimeMs, VolumeUuid};
use lunix_iface::clock::ManualClock;
use lunix_iface::contract::store::StoreFixture;
use lunix_iface::crypto::{EncodingDesc, ExtentCodec, MetaCodec};
use lunix_iface::store::{
    CheckpointStore, CommitStore, GcStateStore, PackStore, SegmentStore, VolumeDir,
};
use lunix_testkit::space::{MemSpace, MemSpaceConfig};
use lunix_testkit::{FakeAuthority, MemStore, PlainCodec};
use miss_common::real::cells;
use miss_common::tier::Opts;
use miss_common::MemDisk;

/// The contract fixture of the testkit store, with the tier (no backend) in
/// front of its segments.
struct Fix {
    store: MemStore,
    tier: TieredSegments,
    rt: tokio::runtime::Runtime,
    codec: PlainCodec,
}

fn tier_over(store: &MemStore, rt: &tokio::runtime::Runtime, codec: PlainCodec) -> TieredSegments {
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    TieredSegments::new(
        TierDeps {
            local: Arc::new(store.clone()),
            local_packs: Arc::new(store.clone()),
            backend: None,
            volume: VolumeUuid([9; 16]),
            runtime: rt.handle().clone(),
            codec: Arc::new(codec) as Arc<dyn ExtentCodec>,
            meta: Arc::new(codec) as Arc<dyn MetaCodec>,
            space: MemSpace::new(MemSpaceConfig::new(1 << 40), clock.clone()),
            authority: Arc::new(FakeAuthority::new(0)),
            clock,
            io: Arc::new(MemDisk::new()),
            dir: "vol".into(),
        },
        TierConfig {
            chunk_size: 16 << 10,
            id_len: IdLen::ThirtyTwo,
            read_timeout: std::time::Duration::from_secs(10),
            remote_grace: std::time::Duration::from_secs(240),
            pending_max: 64,
            slab_file_len: 8 << 20,
        },
    )
    .expect("a tier with no backend")
}

impl Fix {
    fn new() -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let store = MemStore::new();
        let codec = PlainCodec::new();
        let tier = tier_over(&store, &rt, codec);
        Self {
            store,
            tier,
            rt,
            codec,
        }
    }

    fn extent(&self, kind: ExtentKind, id: &ChunkId, payload_len: usize) -> Vec<u8> {
        let payload = vec![0x5au8; payload_len];
        let desc = EncodingDesc {
            codec: Codec::Raw,
            level: Level(0),
            ulen: u32::try_from(payload_len).expect("small"),
            dict_id: None,
        };
        let mut out = Vec::new();
        ExtentCodec::seal(&self.codec, kind, id, &desc, &payload, &mut out).expect("seal");
        out
    }
}

impl StoreFixture for Fix {
    fn segments(&self) -> &dyn SegmentStore {
        &self.tier
    }
    fn packs(&self) -> &dyn PackStore {
        &self.store
    }
    fn commits(&self) -> &dyn CommitStore {
        &self.store
    }
    fn checkpoint(&self) -> &dyn CheckpointStore {
        &self.store
    }
    fn gc_state(&self) -> &dyn GcStateStore {
        &self.store
    }
    fn volume(&self) -> &dyn VolumeDir {
        &self.store
    }
    fn data_extent(&self, id: &ChunkId, payload_len: usize) -> Vec<u8> {
        self.extent(ExtentKind::Data, id, payload_len)
    }
    fn node_extent(&self, hash: &[u8; 32], payload_len: usize) -> Vec<u8> {
        self.extent(ExtentKind::Node, &ChunkId(*hash), payload_len)
    }
    fn reopen(&mut self) {
        let image = self.store.close();
        self.store = MemStore::from_image(&image);
        self.tier = tier_over(&self.store, &self.rt, self.codec);
    }
}

mod phase1_contract_with_no_backend {
    use super::Fix;

    lunix_iface::contract::store!(Fix::new);
}

#[test]
fn phase1_engine_roundtrip_with_tier() {
    for f in cells() {
        let cs = usize::try_from(f.chunk_size).expect("chunk size");
        let mut b = Bench::new(
            &f,
            16,
            3,
            Opts {
                backend: false,
                ..Opts::default()
            },
        );
        let mut r = b.open();
        let want = |c: u64| pattern(100 + c, cs);
        for c in 0..8u64 {
            assert!(r
                .write(0, c * u64::from(f.chunk_size), &want(c), false)
                .is_ok());
        }
        r.engine.commit_now(false).expect("commit");
        for c in 0..8u64 {
            assert_eq!(
                r.read(0, c * u64::from(f.chunk_size), f.chunk_size).1,
                want(c)
            );
        }
        b.stop(r, 1);
        let mut r = b.open();
        for c in 0..8u64 {
            assert_eq!(
                r.read(0, c * u64::from(f.chunk_size), f.chunk_size).1,
                want(c),
                "after a restart ({f:?})"
            );
        }
        // A partial overwrite reads its base from the local store.
        assert!(r.write(0, 4096, &pattern(7, 4096), false).is_ok());
        r.engine.commit_now(false).expect("commit");
        let mut w = want(0);
        w[4096..8192].copy_from_slice(&pattern(7, 4096));
        assert_eq!(r.read(0, 0, f.chunk_size).1, w, "{f:?}");
        let tier = b.parts.tier();
        assert!(tier.slab().is_none(), "no cache files without a backend");
        assert!(
            b.parts.disk.names().iter().all(|n| !n.contains("cache")),
            "{f:?}: nothing was created"
        );
        assert!(b.parts.bucket.ops().is_empty(), "{f:?}: no request");
        let st = tier.stats();
        assert_eq!(
            (st.remote_reads, st.flights_started, st.slab_hits),
            (0, 0, 0)
        );
    }
}
