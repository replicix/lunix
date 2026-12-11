//! A builder of a **real** volume directory for the M14 run F tests, without a
//! lingering `LOCK` (lead-todo: the M14 test builder held the lock briefly
//! after `build()`, and a fast `fsck` or a restart saw it busy).
//!
//! [`build`] makes the directory, seals its segments and **drops every handle
//! before it returns**: the flock is the kernel's, it goes with the last
//! `LocalVolume` clone, so a caller that opens the directory the next moment
//! (a restart, `fsck`) never meets a busy lock. [`open`] takes it again.
#![allow(dead_code, reason = "each test binary uses part of the rig")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lunix_format::local::VolumeJson;
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{
    Codec, CryptoMode, ExtentKind, FamilyId, IdLen, Level, Profile, SegId, TimeMs, VolumeUuid,
};
use lunix_iface::crypto::{EncodingDesc, ExtentCodec};
use lunix_iface::store::SegmentStore;
use lunix_store::{LocalVolume, StoreOptions};
use lunix_testkit::PlainCodec;

use super::common::{data_of, CHUNK};

/// What [`build`] made.
#[derive(Debug)]
pub struct Built {
    pub dir: PathBuf,
    /// The sealed segments, one per `build` argument, two extents each.
    pub segs: Vec<SegId>,
}

fn options() -> StoreOptions {
    StoreOptions {
        allow_tmpfs: true,
        ..StoreOptions::default()
    }
}

/// Opens the directory `build` made (takes the lock).
pub fn open(dir: &Path) -> LocalVolume {
    LocalVolume::open(dir, Arc::new(PlainCodec::unkeyed()), options()).expect("open the volume")
}

/// A plain-mode volume under `dir` with `segments` sealed segments of two
/// extents (`data_of(2 * n)` and `data_of(2 * n + 1)`), and no handle left.
pub fn build(dir: &Path, segments: u64) -> Built {
    let d = VolumeDescriptor {
        crypto_mode: CryptoMode::Plain,
        profile: Profile::Default,
        block_size: 4096,
        chunk_size: CHUNK,
        map_fanout: 512,
        id_len: IdLen::new(16).expect("id len"),
        codec_policy: CodecPolicy::Auto,
        codec_level: 3,
        volume_uuid: VolumeUuid([7; 16]),
        family_id: FamilyId([9; 16]),
        kmk_fingerprint: [0; 16],
        created_at: TimeMs(1_700_000_000_000),
        lineage: Vec::new(),
        mac: [0; 32],
    };
    let mut bytes = Vec::new();
    d.encode(&mut bytes).expect("descriptor");
    let json = VolumeJson::new("remote-rig", dir.to_str().expect("utf-8 dir"));
    let codec = PlainCodec::unkeyed();
    let vol = LocalVolume::create(
        dir,
        &bytes,
        &json,
        Arc::new(PlainCodec::unkeyed()),
        options(),
    )
    .expect("create the volume");
    let mut segs = Vec::new();
    for n in 0..segments {
        let mut w = vol.open_segment().expect("open a segment");
        for k in 0..2 {
            let data = data_of(2 * n + k);
            let id = ExtentCodec::chunk_id(&codec, ExtentKind::Data, &data);
            let mut ext = Vec::new();
            ExtentCodec::seal(
                &codec,
                ExtentKind::Data,
                &id,
                &EncodingDesc {
                    codec: Codec::Raw,
                    level: Level(0),
                    ulen: CHUNK,
                    dict_id: None,
                },
                &data,
                &mut ext,
            )
            .expect("seal an extent");
            w.append_extent(&id, None, &ext).expect("append");
        }
        segs.push(w.seal(None).expect("seal the segment").seg);
    }
    drop(vol);
    Built {
        dir: dir.to_path_buf(),
        segs,
    }
}
