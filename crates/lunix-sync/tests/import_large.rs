//! M17 c19: a chain that names an index run above 32 MiB imports on a second
//! host, which warms its index from that run by ranged reads and reads the
//! device back.

mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
mod lease_common;
mod publish_common;

#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/reconcile.rs"]
mod fx;
#[path = "import_common/attach.rs"]
mod host;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/real.rs"]
mod real;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::segment::{ContainerKind, FooterBody, FooterEntry};
use lunix_format::{ChunkId, Codec, CryptoMode, WriteSeq};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::SegmentStore;
use lunix_index::LsmIndex;
use lunix_sync::reconcile::NoReconcilePoints;
use lunix_testkit::MemStore;

use common::pattern;
use real::*;

const CHUNKS: u64 = 24;
/// Entries of the large run: at 48 bytes each, above 32 MiB.
const ENTRIES: u64 = 750_000;

#[test]
fn a_run_above_32_mib_is_imported_warmed_and_read() {
    let mut o = Origin::new(CryptoMode::Integrity, 16_384, CHUNKS);
    // The origin's index, kept at hand.
    let handle: Arc<Mutex<Option<Arc<LsmIndex>>>> = Arc::default();
    let (keep, root) = (Arc::clone(&handle), o.index_root().to_path_buf());
    let id_len = o.w.desc.id_len;
    o.vol.index_override = Some(Arc::new(move |s: &MemStore| {
        let index = Arc::new(LsmIndex::open(&root, s.mem_ids(), id_len).expect("index"));
        *lock(&keep) = Some(Arc::clone(&index));
        index as Arc<dyn ChunkIndex>
    }));
    o.step(1);
    let seg = SegmentStore::list(&MemStore::from_image(&o.vol.store)).expect("segments")[0].seg;
    let cs = usize::try_from(o.w.chunk).expect("cs");
    let mut written = o.oracle.clone();
    o.write_session(2, |r| {
        // Entries for chunks no one holds: hints, confirmed before any use.
        let entries = (0..ENTRIES)
            .map(|i| {
                let mut id = [0u8; 32];
                id[..8].copy_from_slice(&i.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes());
                id[8..16].copy_from_slice(&i.to_be_bytes());
                FooterEntry {
                    chunk_id: ChunkId(id),
                    off: 0,
                    clen: 1,
                    ulen: 1,
                    codec: Codec::Raw,
                }
            })
            .collect();
        let footer = FooterBody {
            container_kind: ContainerKind::Segment,
            object_id: seg,
            extents_len: 0,
            write_seq_lo: WriteSeq(0),
            write_seq_hi: WriteSeq(0),
            seg_hash: [0; 32],
            dict_ids: Vec::new(),
            entries,
        };
        let index = lock(&handle).clone().expect("the open index");
        index.absorb(&[(seg, footer)]).expect("absorb");
        let data = pattern(99, cs);
        assert!(r.write(0, 0, &data, false).is_ok(), "a write");
        written[..cs].copy_from_slice(&data);
    });
    o.oracle = written;
    let big: Vec<u64> = std::fs::read_dir(o.index_root().join("index"))
        .expect("runs")
        .flatten()
        .map(|e| e.metadata().expect("metadata").len())
        .filter(|&n| n > lunix_s3::MAX_PUT_BYTES)
        .collect();
    assert!(!big.is_empty(), "state exists: a run above 32 MiB");

    let dir = o.import();
    let mut h = host_for(&o, &dir, "b");
    let at = attach_real(&mut h, &NoReconcilePoints).expect("attach");
    assert_eq!(h.read_all(), o.oracle, "before the warm");
    let status = h.warm_to_end(&at.auth, Duration::from_secs(300));
    assert!(done(&status), "warm ended {status:?}");
    assert_eq!(h.engine_index().mode(), IndexMode::Complete);
    assert_eq!(h.read_all(), o.oracle, "after the warm");
    let mut id = [0u8; 32];
    let last = ENTRIES - 1;
    id[..8].copy_from_slice(&last.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes());
    id[8..16].copy_from_slice(&last.to_be_bytes());
    assert!(
        h.engine_index()
            .get_for_dedup(&ChunkId(id))
            .expect("lookup")
            .is_some(),
        "an entry of the large run is in the warmed index"
    );
    h.give_up_lease();
    h.close();
}
