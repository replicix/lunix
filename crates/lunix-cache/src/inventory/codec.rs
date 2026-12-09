//! The layout of `cache/inventory` (design note 4, FZ4). Little endian:
//!
//! ```text
//! 0   "LXIV"
//! 4   ver    u8   1
//! 5   listed u8   0 or 1
//! 6   rsvd   u16  0
//! 8   n      u32  records
//! 12  n x { seg u64, size u64, state u8 }   17 bytes each, ascending by seg
//!     crc    u32  crc32c of everything before it
//! ```
//!
//! The file is a hint. A file that does not decode exactly is no inventory:
//! the caller starts empty and asks for a rebuild.

use std::collections::BTreeMap;

use lunix_format::ObjId;

use super::{Entry, State};

const MAGIC: [u8; 4] = *b"LXIV";
const VERSION: u8 = 1;
const HEAD_LEN: usize = 12;
const REC_LEN: usize = 17;
const CRC_LEN: usize = 4;
const STATE_EVICTED: u8 = 1;
const STATE_REMOTE: u8 = 2;

/// Why an inventory file is refused (or cannot be written).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    /// Shorter than its header, or the record count does not match the length.
    #[error("inventory file has the wrong length")]
    Length,
    /// The crc does not match.
    #[error("inventory file crc mismatch")]
    Crc,
    /// Wrong magic, version, flag or reserved bytes.
    #[error("inventory file header is unknown")]
    Header,
    /// An unknown state, an invalid id, or ids that are not strictly ascending.
    #[error("inventory file content is inconsistent")]
    Content,
    /// More records than the count field holds.
    #[error("inventory has too many records")]
    TooMany,
}

/// The bytes of an inventory.
///
/// # Errors
/// `TooMany` when the count does not fit the header.
pub(super) fn encode(
    listed: bool,
    entries: &BTreeMap<ObjId, Entry>,
) -> Result<Vec<u8>, CodecError> {
    let n = u32::try_from(entries.len()).map_err(|_| CodecError::TooMany)?;
    let mut out = Vec::with_capacity(HEAD_LEN + entries.len() * REC_LEN + CRC_LEN);
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.push(u8::from(listed));
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&n.to_le_bytes());
    for (seg, e) in entries {
        out.extend_from_slice(&seg.raw().to_le_bytes());
        out.extend_from_slice(&e.size.to_le_bytes());
        out.push(match e.state {
            State::Evicted => STATE_EVICTED,
            State::Remote => STATE_REMOTE,
        });
    }
    let crc = crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Decodes a whole inventory file: `(listed, entries)`.
///
/// # Errors
/// Any deviation from the layout.
pub(super) fn decode(b: &[u8]) -> Result<(bool, BTreeMap<ObjId, Entry>), CodecError> {
    if b.len() < HEAD_LEN + CRC_LEN {
        return Err(CodecError::Length);
    }
    let (body, crc) = b.split_at(b.len() - CRC_LEN);
    let stored = u32::from_le_bytes(crc.try_into().map_err(|_| CodecError::Length)?);
    if crc32c::crc32c(body) != stored {
        return Err(CodecError::Crc);
    }
    let n = u32::from_le_bytes(body[8..12].try_into().map_err(|_| CodecError::Length)?);
    let want = u64::from(n)
        .checked_mul(REC_LEN as u64)
        .and_then(|v| v.checked_add(HEAD_LEN as u64))
        .ok_or(CodecError::Length)?;
    if u64::try_from(body.len()).map_err(|_| CodecError::Length)? != want {
        return Err(CodecError::Length);
    }
    if body[..4] != MAGIC || body[4] != VERSION || body[5] > 1 || body[6..8] != [0, 0] {
        return Err(CodecError::Header);
    }
    let mut entries = BTreeMap::new();
    let mut prev: Option<ObjId> = None;
    let (recs, rest) = body[HEAD_LEN..].as_chunks::<REC_LEN>();
    if !rest.is_empty() {
        return Err(CodecError::Length);
    }
    for rec in recs {
        let seg = u64::from_le_bytes(rec[..8].try_into().map_err(|_| CodecError::Length)?);
        let size = u64::from_le_bytes(rec[8..16].try_into().map_err(|_| CodecError::Length)?);
        let state = match rec[16] {
            STATE_EVICTED => State::Evicted,
            STATE_REMOTE => State::Remote,
            _ => return Err(CodecError::Content),
        };
        let seg = ObjId::from_raw(seg).map_err(|_| CodecError::Content)?;
        if prev.is_some_and(|p| p >= seg) {
            return Err(CodecError::Content);
        }
        prev = Some(seg);
        entries.insert(seg, Entry { size, state });
    }
    Ok((body[5] == 1, entries))
}
