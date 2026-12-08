//! What another host sees of the bucket: the chain discovered and verified
//! through M5's `discover_and_verify`, every object of the bucket downloaded
//! into a fresh local store, and a volume opened on it; M13's import until it
//! merges. Included by path next to `mod flip;` (it needs the engine bench as
//! `mod common;` and the bench's `Local`).
#![allow(dead_code)] // each test binary uses a part of the bench

use std::sync::Arc;

use crate::backendadd_common::descriptor_bytes;
use crate::chain_common::volume_uuid;
use crate::common::Vol;
use crate::flip::{data_keys, Local, CS};
use lunix_format::IdLen;
use lunix_iface::crypto::ExtentCodec;
use lunix_iface::store::CommitStore;
use lunix_sync::chain::discover_and_verify;
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, MemStoreConfig, PlainCodec};

const SEGMENT_TARGET: u64 = 256 << 10;

/// The whole device of the volume as the bucket holds it, imported at the
/// epoch after the chain's newest.
pub fn import_device(l: &Local, chunks: u64, lanes: u16) -> Vec<u8> {
    let codec = l.codec();
    let remote = l.rig.env.fresh_store();
    let hash = codec.object_hash(&descriptor_bytes(l.mode));
    let (_, verified) = discover_and_verify(&remote, &*codec, &hash)
        .unwrap_or_else(|e| panic!("the bucket's chain verifies: {e}"));
    let ms = MemStore::with_config(MemStoreConfig {
        mode: PlainCodec::new().mode(),
        segment_target: SEGMENT_TARGET,
        uuid: volume_uuid(),
        ..MemStoreConfig::default()
    });
    assert!(!verified.window.is_empty(), "the chain has commits");
    for (seq, bytes) in &verified.window {
        CommitStore::put(&ms, *seq, bytes).expect("put the commit");
    }
    let backend = &l.rig.env.backend;
    let keys = data_keys(backend);
    assert!(!keys.is_empty(), "the bucket holds objects");
    for key in keys.keys() {
        // The index is rebuilt by the open; segments and map packs are fetched.
        if key.starts_with("index") {
            continue;
        }
        let k = backend.volume_key(key).expect("key");
        let got = backend
            .get(&k, 1 << 30)
            .unwrap_or_else(|e| panic!("object {key}: {e}"));
        ms.install_container_file(&got.body).expect("installs");
    }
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
    v.store = ms.close();
    v.authority = Arc::new(FakeAuthority::new(verified.tip_epoch().0 + 1));
    let mut r = v
        .open()
        .map_err(|e| e.0)
        .expect("the imported volume opens");
    r.read_all()
}
