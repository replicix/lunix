//! The slab entry codec (design note 4 as amended by 10.2 N4, N6).
//!
//! An entry is a 36-byte header and the payload, the sealed extent exactly as
//! the bucket returned it (never plaintext). Little endian:
//!
//! ```text
//! 0   "LXSE"
//! 4   kind u8   0 data, 1 node; bit 0x80 set = dead (removed, see S5)
//! 5   ver  u8   1
//! 6   rsvd u16  0
//! 8   seg  u64
//! 16  off  u32
//! 20  clen u32  the hint's: data `clen`, node whole extent length
//! 24  len  u32  payload length: `OVH + clen` for data, `clen` for a node
//! 28  pcrc u32  crc32c of the payload
//! 32  hcrc u32  crc32c of bytes 0..32
//! ```
//!
//! The header carries its own crc so that a header-only scan validates what it
//! indexes, and the payload crc so that a torn or flipped payload is found on
//! the one read that serves it. Anything unknown (magic, version, reserved
//! bits, kind) is refused: the entry ends the scan of its file.

use lunix_format::Hint;

/// Bytes of an entry header.
pub const ENTRY_HEADER_LEN: usize = 36;

const MAGIC: [u8; 4] = *b"LXSE";
const VERSION: u8 = 1;
/// Set in the kind byte of a removed entry.
const DEAD: u8 = 0x80;
const CRC_COVERS: usize = 32;

/// What an entry holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A chunk extent, `OVH + clen` bytes.
    Data,
    /// A map node, the whole extent.
    Node,
}

impl Kind {
    fn code(self) -> u8 {
        match self {
            Self::Data => 0,
            Self::Node => 1,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Data),
            1 => Some(Self::Node),
            _ => None,
        }
    }
}

/// What an entry is keyed by: the hint of the extent (an extent never moves,
/// so the hint is exact; G25).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    /// Data or node.
    pub kind: Kind,
    /// The segment or map pack, as stored.
    pub seg: u64,
    /// Offset of the extent in its container.
    pub off: u32,
    /// Data: the hint's `clen`. Node: the whole extent length.
    pub clen: u32,
}

impl Key {
    /// The key of a chunk extent.
    pub fn data(hint: &Hint) -> Self {
        Self {
            kind: Kind::Data,
            seg: hint.seg.raw(),
            off: hint.off,
            clen: hint.clen,
        }
    }

    /// The key of a map node: `len` is the whole extent length.
    pub fn node(pack: u64, off: u32, len: u32) -> Self {
        Self {
            kind: Kind::Node,
            seg: pack,
            off,
            clen: len,
        }
    }

    /// The payload length this key implies (`ovh` is `CryptoMode::extent_ovh`),
    /// `None` when it does not fit a `u32`.
    pub fn payload_len(&self, ovh: u32) -> Option<u32> {
        match self.kind {
            Kind::Data => self.clen.checked_add(ovh),
            Kind::Node => Some(self.clen),
        }
    }
}

/// Why a header or an entry is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EntryError {
    /// The header crc does not match.
    #[error("slab entry header crc mismatch")]
    HeaderCrc,
    /// Wrong magic.
    #[error("slab entry magic is wrong")]
    Magic,
    /// A version this code does not know.
    #[error("slab entry version is unknown")]
    Version,
    /// Reserved bits are set.
    #[error("slab entry reserved bits are set")]
    Reserved,
    /// A kind this code does not know.
    #[error("slab entry kind is unknown")]
    KindUnknown,
    /// `len` does not follow from the key.
    #[error("slab entry length does not follow from its key")]
    Length,
    /// The payload crc does not match.
    #[error("slab entry payload crc mismatch")]
    PayloadCrc,
    /// The entry is a tombstone.
    #[error("slab entry is a tombstone")]
    Dead,
    /// The entry at this offset belongs to another key.
    #[error("slab entry belongs to another key")]
    WrongKey,
    /// The payload does not fit the 32-bit length field.
    #[error("slab entry payload is too long")]
    TooLong,
}

/// A decoded, crc-checked entry header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryHeader {
    key: Key,
    dead: bool,
    len: u32,
    pcrc: u32,
}

impl EntryHeader {
    /// The header of an entry that holds `payload` under `key`.
    ///
    /// # Errors
    /// `TooLong` when the payload does not fit `u32`.
    pub fn new(key: Key, payload: &[u8]) -> Result<Self, EntryError> {
        let len = u32::try_from(payload.len()).map_err(|_| EntryError::TooLong)?;
        Ok(Self {
            key,
            dead: false,
            len,
            pcrc: crc32c::crc32c(payload),
        })
    }

    /// The key.
    pub fn key(&self) -> Key {
        self.key
    }

    /// True for a removed entry (a tombstone).
    pub fn is_dead(&self) -> bool {
        self.dead
    }

    /// The payload length.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// True when the payload is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The whole entry: header plus payload.
    pub fn entry_len(&self) -> u64 {
        ENTRY_HEADER_LEN as u64 + u64::from(self.len)
    }

    /// This header as a tombstone.
    #[must_use]
    pub fn into_dead(mut self) -> Self {
        self.dead = true;
        self
    }

    /// Encodes the header.
    pub fn encode(&self) -> [u8; ENTRY_HEADER_LEN] {
        let mut b = [0u8; ENTRY_HEADER_LEN];
        b[0..4].copy_from_slice(&MAGIC);
        b[4] = self.key.kind.code() | if self.dead { DEAD } else { 0 };
        b[5] = VERSION;
        // b[6..8] reserved, zero.
        b[8..16].copy_from_slice(&self.key.seg.to_le_bytes());
        b[16..20].copy_from_slice(&self.key.off.to_le_bytes());
        b[20..24].copy_from_slice(&self.key.clen.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..32].copy_from_slice(&self.pcrc.to_le_bytes());
        let crc = crc32c::crc32c(&b[..CRC_COVERS]);
        b[32..36].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// Decodes a header. The crc is checked first, so the fields below it are
    /// read only from bytes that were written whole.
    ///
    /// # Errors
    /// Any `EntryError` except `Length` and `PayloadCrc`.
    pub fn decode(b: &[u8; ENTRY_HEADER_LEN]) -> Result<Self, EntryError> {
        let stored = u32::from_le_bytes([b[32], b[33], b[34], b[35]]);
        if crc32c::crc32c(&b[..CRC_COVERS]) != stored {
            return Err(EntryError::HeaderCrc);
        }
        if b[0..4] != MAGIC {
            return Err(EntryError::Magic);
        }
        if b[5] != VERSION {
            return Err(EntryError::Version);
        }
        if b[6] != 0 || b[7] != 0 {
            return Err(EntryError::Reserved);
        }
        let dead = b[4] & DEAD != 0;
        let kind = Kind::from_code(b[4] & !DEAD).ok_or(EntryError::KindUnknown)?;
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let seg = u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
        Ok(Self {
            key: Key {
                kind,
                seg,
                off: u32_at(16),
                clen: u32_at(20),
            },
            dead,
            len: u32_at(24),
            pcrc: u32_at(28),
        })
    }

    /// Checks that `len` is what the key implies (N6). A scan and a read both
    /// call it before they trust `len` for a payload read.
    ///
    /// # Errors
    /// `Length`.
    pub fn check_len(&self, ovh: u32) -> Result<(), EntryError> {
        if self.key.payload_len(ovh) == Some(self.len) {
            Ok(())
        } else {
            Err(EntryError::Length)
        }
    }

    /// Checks the payload crc.
    ///
    /// # Errors
    /// `Length` when the slice is not `len` long, `PayloadCrc`.
    pub fn check_payload(&self, payload: &[u8]) -> Result<(), EntryError> {
        if u32::try_from(payload.len()) != Ok(self.len) {
            return Err(EntryError::Length);
        }
        if crc32c::crc32c(payload) != self.pcrc {
            return Err(EntryError::PayloadCrc);
        }
        Ok(())
    }
}

/// Encodes a whole entry: header then payload.
///
/// # Errors
/// `TooLong`.
pub fn encode_entry(key: Key, payload: &[u8]) -> Result<Vec<u8>, EntryError> {
    let h = EntryHeader::new(key, payload)?;
    let mut out = Vec::with_capacity(ENTRY_HEADER_LEN.saturating_add(payload.len()));
    out.extend_from_slice(&h.encode());
    out.extend_from_slice(payload);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVH: u32 = 68;

    fn key() -> Key {
        Key {
            kind: Kind::Data,
            seg: 0x0102_0304_0506_0708,
            off: 4096,
            clen: 100,
        }
    }

    fn payload() -> Vec<u8> {
        (0..168u32).map(|i| (i % 251) as u8).collect()
    }

    fn header_bytes(h: &EntryHeader) -> [u8; ENTRY_HEADER_LEN] {
        h.encode()
    }

    #[test]
    fn roundtrip_and_layout() {
        let p = payload();
        let e = encode_entry(key(), &p).expect("encode");
        assert_eq!(e.len(), ENTRY_HEADER_LEN + p.len());
        assert_eq!(&e[..4], b"LXSE");
        assert_eq!(e[4], 0);
        assert_eq!(e[5], 1);
        assert_eq!(&e[8..16], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&e[16..20], &4096u32.to_le_bytes());
        assert_eq!(&e[20..24], &100u32.to_le_bytes());
        assert_eq!(&e[24..28], &168u32.to_le_bytes());
        let head: [u8; ENTRY_HEADER_LEN] = e[..ENTRY_HEADER_LEN].try_into().expect("36");
        let h = EntryHeader::decode(&head).expect("decode");
        assert_eq!(h.key(), key());
        assert!(!h.is_dead());
        assert_eq!(h.len(), 168);
        h.check_len(OVH).expect("len");
        h.check_payload(&e[ENTRY_HEADER_LEN..]).expect("payload");
        assert_eq!(h.entry_len(), e.len() as u64);
    }

    #[test]
    fn node_len_is_clen() {
        let k = Key::node(9, 0, 200);
        let p = vec![7u8; 200];
        let h = EntryHeader::new(k, &p).expect("header");
        h.check_len(OVH).expect("node len");
        let wrong = EntryHeader::new(k, &p[..199]).expect("header");
        assert_eq!(wrong.check_len(OVH), Err(EntryError::Length));
    }

    #[test]
    fn data_len_must_be_ovh_plus_clen() {
        let p = payload();
        let h = EntryHeader::new(key(), &p[..167]).expect("header");
        assert_eq!(h.check_len(OVH), Err(EntryError::Length));
        let h = EntryHeader::new(key(), &p).expect("header");
        assert_eq!(h.check_len(OVH + 1), Err(EntryError::Length));
    }

    #[test]
    fn every_single_bit_flip_of_the_header_is_refused() {
        let p = payload();
        let h = EntryHeader::new(key(), &p).expect("header");
        let good = header_bytes(&h);
        for byte in 0..ENTRY_HEADER_LEN {
            for bit in 0..8 {
                let mut b = good;
                b[byte] ^= 1 << bit;
                assert!(
                    EntryHeader::decode(&b).is_err(),
                    "flip of byte {byte} bit {bit} was accepted"
                );
            }
        }
    }

    #[test]
    fn header_crc_is_the_first_check() {
        let h = EntryHeader::new(key(), &payload()).expect("header");
        let mut b = header_bytes(&h);
        b[32] ^= 1;
        assert_eq!(EntryHeader::decode(&b), Err(EntryError::HeaderCrc));
    }

    #[test]
    fn unknown_fields_with_a_valid_crc_are_refused() {
        let h = EntryHeader::new(key(), &payload()).expect("header");
        let reseal = |mut b: [u8; ENTRY_HEADER_LEN]| {
            let crc = crc32c::crc32c(&b[..CRC_COVERS]);
            b[32..36].copy_from_slice(&crc.to_le_bytes());
            b
        };
        let good = header_bytes(&h);
        let mut b = good;
        b[0] = b'X';
        assert_eq!(EntryHeader::decode(&reseal(b)), Err(EntryError::Magic));
        let mut b = good;
        b[5] = 2;
        assert_eq!(EntryHeader::decode(&reseal(b)), Err(EntryError::Version));
        let mut b = good;
        b[6] = 1;
        assert_eq!(EntryHeader::decode(&reseal(b)), Err(EntryError::Reserved));
        let mut b = good;
        b[4] = 2;
        assert_eq!(
            EntryHeader::decode(&reseal(b)),
            Err(EntryError::KindUnknown)
        );
        let mut b = good;
        b[4] = DEAD | 2;
        assert_eq!(
            EntryHeader::decode(&reseal(b)),
            Err(EntryError::KindUnknown)
        );
    }

    #[test]
    fn payload_flip_is_refused() {
        let p = payload();
        let h = EntryHeader::new(key(), &p).expect("header");
        for i in 0..p.len() {
            let mut q = p.clone();
            q[i] ^= 0x01;
            assert_eq!(h.check_payload(&q), Err(EntryError::PayloadCrc), "byte {i}");
        }
        assert_eq!(h.check_payload(&p[1..]), Err(EntryError::Length));
    }

    #[test]
    fn tombstone_keeps_a_valid_header() {
        let h = EntryHeader::new(key(), &payload()).expect("header");
        let dead = h.into_dead();
        let back = EntryHeader::decode(&dead.encode()).expect("decode");
        assert!(back.is_dead());
        assert_eq!(back.key(), key());
        assert_eq!(back.len(), h.len());
        assert_eq!(back.entry_len(), h.entry_len());
        assert_ne!(dead.encode(), h.encode());
    }
}
