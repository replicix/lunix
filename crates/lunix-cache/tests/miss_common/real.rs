//! The real codecs of the three volume modes and containers sealed with them:
//! what the footer, verify and sidecar tests run against.
#![allow(dead_code, reason = "every test target uses a different part")]

use std::sync::Arc;

use lunix_cache::tier::footer::object_name;
use lunix_crypto::{Root, VolumeCrypto};
use lunix_format::keyring::RootKind;
use lunix_format::segment::{
    assemble_container, footer_frame, ContainerKind, FooterBody, FooterEntry, FrameCompression,
};
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{
    ChunkId, Codec, CryptoMode, DekGen, ExtentKind, FamilyId, IdLen, Level, ObjId, ObjectKind,
    Profile, TimeMs, VolumeUuid, WriteSeq,
};
use lunix_iface::crypto::{EncodingDesc, ExtentCodec, MetaCodec};

/// One volume mode with its codecs.
#[derive(Clone)]
pub struct Fixture {
    pub mode: CryptoMode,
    pub chunk_size: u32,
    pub ovh: u32,
    pub extents: Arc<dyn ExtentCodec>,
    pub meta: Arc<dyn MetaCodec>,
}

impl std::fmt::Debug for Fixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}/{}", self.mode, self.chunk_size)
    }
}

fn root_bytes(seed: u8) -> [u8; 32] {
    let mut b = [0u8; 32];
    for (i, x) in b.iter_mut().enumerate() {
        *x = seed.wrapping_add(u8::try_from(i).expect("small").wrapping_mul(13)) ^ 0xa5;
    }
    b
}

/// The codecs of one mode; `seed` picks the keys, so two seeds are two volumes.
pub fn fixture(mode: CryptoMode, chunk_size: u32, seed: u8) -> Fixture {
    let desc = VolumeDescriptor {
        crypto_mode: mode,
        profile: Profile::Default,
        block_size: 4096,
        chunk_size,
        map_fanout: 512,
        id_len: IdLen::ThirtyTwo,
        codec_policy: CodecPolicy::Auto,
        codec_level: 1,
        volume_uuid: VolumeUuid([seed ^ 0x55; 16]),
        family_id: FamilyId([seed; 16]),
        kmk_fingerprint: [0; 16],
        created_at: TimeMs(0),
        lineage: Vec::new(),
        mac: [0; 32],
    };
    let root = match mode {
        CryptoMode::Plain => None,
        CryptoMode::Integrity => Some(Root::from_bytes(RootKind::Ik, &root_bytes(seed))),
        CryptoMode::Encrypted => Some(Root::from_bytes(RootKind::Kmk, &root_bytes(seed))),
    };
    let v = VolumeCrypto::new(&desc, root, DekGen(0)).expect("volume keys");
    Fixture {
        mode,
        chunk_size,
        ovh: mode.extent_ovh(),
        extents: Arc::clone(v.extents()),
        meta: v.meta().clone(),
    }
}

/// The three modes at one chunk size.
pub fn modes(chunk_size: u32) -> Vec<Fixture> {
    [
        CryptoMode::Plain,
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
    ]
    .into_iter()
    .map(|m| fixture(m, chunk_size, 3))
    .collect()
}

/// The matrix of the miss tests: three modes, 16 KiB and 64 KiB chunks.
pub fn cells() -> Vec<Fixture> {
    [16 << 10, 64 << 10].into_iter().flat_map(modes).collect()
}

/// `len` incompressible bytes seeded by `seed`.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[3]
        })
        .collect()
}

fn desc_of(len: usize) -> EncodingDesc {
    EncodingDesc {
        codec: Codec::Raw,
        level: Level(0),
        ulen: u32::try_from(len).expect("len"),
        dict_id: None,
    }
}

/// Seals `plain` raw as a `kind` extent under its own id.
pub fn seal(f: &Fixture, kind: ExtentKind, plain: &[u8]) -> (ChunkId, Vec<u8>) {
    let id = f.extents.chunk_id(kind, plain);
    (id, seal_as(f, kind, &id, plain))
}

/// Seals `plain` raw under any `id` (a valid tag, maybe a wrong id).
pub fn seal_as(f: &Fixture, kind: ExtentKind, id: &ChunkId, plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    f.extents
        .seal(kind, id, &desc_of(plain.len()), plain, &mut out)
        .expect("seal");
    out
}

/// One extent of a built container.
#[derive(Clone, Debug)]
pub struct Ext {
    pub off: u32,
    pub len: usize,
    pub clen: u32,
    pub plain: Vec<u8>,
    pub id: ChunkId,
}

/// A sealed container and what is in it.
#[derive(Clone, Debug)]
pub struct Built {
    pub kind: ContainerKind,
    pub id: ObjId,
    pub object: Vec<u8>,
    pub extents: Vec<Ext>,
    pub region_len: usize,
}

impl Built {
    pub fn trailer_bytes(&self) -> &[u8] {
        &self.object[self.object.len() - 64..]
    }

    pub fn region(&self) -> &[u8] {
        &self.object[..self.region_len]
    }

    pub fn envelope(&self) -> &[u8] {
        &self.object[self.region_len..self.object.len() - 64]
    }

    pub fn extent_bytes(&self, i: usize) -> &[u8] {
        let e = &self.extents[i];
        let start = usize::try_from(e.off).expect("off");
        &self.object[start..start + e.len]
    }
}

/// A container of `count` extents of one chunk each (map nodes of a pack are
/// `chunk_size` bytes too), its footer sealed under `name` (the object's own
/// name when `None`).
pub fn build_as(
    f: &Fixture,
    kind: ContainerKind,
    id: ObjId,
    seed: u64,
    count: usize,
    name: Option<&str>,
) -> Built {
    let ek = match kind {
        ContainerKind::Segment => ExtentKind::Data,
        ContainerKind::MapPack => ExtentKind::Node,
    };
    let chunk = usize::try_from(f.chunk_size).expect("chunk");
    let mut region = Vec::new();
    let mut extents = Vec::new();
    for i in 0..count {
        let plain = noise(seed.wrapping_mul(1000).wrapping_add(i as u64), chunk);
        let (cid, bytes) = seal(f, ek, &plain);
        extents.push(Ext {
            off: u32::try_from(region.len()).expect("off"),
            len: bytes.len(),
            clen: u32::try_from(bytes.len()).expect("len") - f.ovh,
            plain,
            id: cid,
        });
        region.extend_from_slice(&bytes);
    }
    let mut entries: Vec<FooterEntry> = extents
        .iter()
        .map(|e| FooterEntry {
            chunk_id: e.id,
            off: e.off,
            clen: e.clen,
            ulen: f.chunk_size,
            codec: Codec::Raw,
        })
        .collect();
    entries.sort_by_key(|e| (e.chunk_id, e.off));
    let body = FooterBody {
        container_kind: kind,
        object_id: id,
        extents_len: u64::try_from(region.len()).expect("len"),
        write_seq_lo: WriteSeq(0),
        write_seq_hi: WriteSeq(0),
        seg_hash: *blake3::hash(&region).as_bytes(),
        entries,
        dict_ids: Vec::new(),
    };
    let frame = footer_frame(&body, FrameCompression::Raw).expect("frame");
    let own = object_name(kind, id);
    let env = f
        .meta
        .seal(ObjectKind::Footer, name.unwrap_or(&own), &frame)
        .expect("seal footer");
    let object = assemble_container(
        &region,
        &env,
        id,
        kind,
        u32::try_from(count).expect("count"),
    )
    .expect("container");
    Built {
        kind,
        id,
        object,
        extents,
        region_len: region.len(),
    }
}

pub fn build(f: &Fixture, kind: ContainerKind, id: ObjId, seed: u64, count: usize) -> Built {
    build_as(f, kind, id, seed, count, None)
}

pub fn obj(counter: u64) -> ObjId {
    ObjId::new(1, counter).expect("id")
}

/// The same footer sealed again: another valid envelope (a fresh nonce in the
/// keyed modes) with the same frame, so the same footer body.
pub fn reseal(f: &Fixture, b: &Built) -> Vec<u8> {
    let name = object_name(b.kind, b.id);
    let frame = f
        .meta
        .open(ObjectKind::Footer, &name, b.envelope())
        .expect("open footer");
    f.meta
        .seal(ObjectKind::Footer, &name, &frame)
        .expect("seal footer")
}
