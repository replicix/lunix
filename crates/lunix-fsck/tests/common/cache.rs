//! The cache role of a test volume: `tier = cache`, and what the evictor leaves
//! when it drops a segment (a footer sidecar, an `evicted` record). Included
//! with `#[path]` by the tests that need `lunix-cache`; `common/mod.rs` is also
//! built by crates that do not depend on it.

use std::sync::Arc;

use lunix_cache::inventory::{sidecar, Inventory};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::footer::parse_trailer;
use lunix_format::segment::{ContainerKind, TRAILER_LEN};
use lunix_format::ObjId;

use crate::common::Built;

pub fn set_cache(b: &Built) {
    let mut v: serde_json::Value = serde_json::from_slice(&b.read("volume.json")).expect("json");
    v["tier"] = "cache".into();
    b.write(
        "volume.json",
        &serde_json::to_vec_pretty(&v).expect("encode"),
    );
}

/// What eviction leaves, then the file is gone.
pub fn evict(b: &Built, id: ObjId, with_sidecar: bool, with_inventory: bool) {
    let rel = b.seg_rel(id);
    let bytes = b.read(&rel);
    if with_sidecar {
        let tail = &bytes[bytes.len() - TRAILER_LEN..];
        let size = u64::try_from(bytes.len()).expect("size");
        let t = parse_trailer(tail, Some(size), ContainerKind::Segment, id).expect("trailer");
        let off = usize::try_from(t.footer_off).expect("off");
        let env = &bytes[off..off + t.footer_len as usize];
        let file = sidecar::encode(&t, env).expect("sidecar");
        let dir = b.path("cache/foot");
        std::fs::create_dir_all(&dir).expect("cache dir");
        std::fs::write(dir.join(id.to_string()), file).expect("write sidecar");
    }
    if with_inventory {
        let inv = Inventory::open(Arc::new(OsIo), &b.dir).expect("inventory");
        inv.mark_evicted(id, u64::try_from(bytes.len()).expect("size"))
            .expect("mark evicted");
    }
    std::fs::remove_file(b.path(&rel)).expect("evict");
}
