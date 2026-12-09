//! The checks an extent fetched from the bucket passes before anything is
//! cached or served, pure over bytes (ADR-6: "an extent fetched from a backend
//! is still verified by recomputing it").
//!
//! Data: the length is exactly `OVH + clen`, the `CCH1` header parses, the
//! codec opens it in scan mode (the tag, and the chunk id **recomputed** from
//! the plaintext and compared with the header's), and the plaintext is exactly
//! one chunk. Node: the length, the header, the tag (the codec ignores
//! `verify_id` for a node: its hash input is not its stored encoding) and
//! codec 0. The leaf's id prefix (R1) and the parent's `child_hash` (R2) are
//! the engine's and the map's: the tier cannot see them.

use lunix_format::extent::Cch1Header;
use lunix_format::{Codec, ExtentKind};
use lunix_iface::crypto::{ExtentCodec, OpenExpect, OpenOutput, OpenedMeta};
use lunix_iface::Error;

/// Why an extent is refused.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// The bytes are not `OVH + clen` long.
    #[error("extent length differs from the hint")]
    Length,
    /// The `CCH1` header does not parse.
    #[error("extent header is bad: {0}")]
    Header(#[source] lunix_format::FormatError),
    /// The codec refused it: the tag, the recomputed id, the structure.
    #[error("extent does not open: {0}")]
    Open(#[source] Error),
    /// A data extent whose plaintext is not one chunk.
    #[error("extent plaintext is not one chunk")]
    PlaintextLen,
    /// A node extent that is not codec 0.
    #[error("map node extent is not stored raw")]
    NodeCodec,
}

impl From<VerifyError> for Error {
    fn from(e: VerifyError) -> Self {
        match e {
            VerifyError::Open(e) => e,
            VerifyError::Header(e) => Error::Format(e),
            VerifyError::Length => Error::Corrupt {
                what: "extent",
                detail: "length differs from the hint",
            },
            VerifyError::PlaintextLen => Error::Corrupt {
                what: "extent",
                detail: "plaintext is not one chunk",
            },
            VerifyError::NodeCodec => Error::Corrupt {
                what: "map node",
                detail: "not stored raw",
            },
        }
    }
}

fn expect(chunk_size: u32) -> OpenExpect<'static> {
    OpenExpect {
        chunk_size,
        chunk_id: None,
        id_prefix: None,
        verify_id: true,
        output: OpenOutput::Plaintext,
    }
}

/// Checks the bytes of the data extent a hint with `clen` names.
///
/// # Errors
/// Any deviation; the bytes must not be cached or served.
pub fn check_data(
    codec: &dyn ExtentCodec,
    chunk_size: u32,
    clen: u32,
    bytes: &[u8],
) -> Result<OpenedMeta, VerifyError> {
    let want = u64::from(codec.mode().extent_ovh()) + u64::from(clen);
    if u64::try_from(bytes.len()).ok() != Some(want) {
        return Err(VerifyError::Length);
    }
    Cch1Header::parse(bytes).map_err(VerifyError::Header)?;
    let mut plain = Vec::new();
    let meta = codec
        .open(ExtentKind::Data, bytes, &expect(chunk_size), &mut plain)
        .map_err(VerifyError::Open)?;
    if u64::try_from(plain.len()).ok() != Some(u64::from(chunk_size)) {
        return Err(VerifyError::PlaintextLen);
    }
    Ok(meta)
}

/// Checks the bytes of the map node extent a node location of whole length
/// `len` names. The node's id is not recomputed here (the map does, R2).
///
/// # Errors
/// Any deviation; the bytes must not be cached or served.
pub fn check_node(
    codec: &dyn ExtentCodec,
    len: u32,
    bytes: &[u8],
) -> Result<OpenedMeta, VerifyError> {
    if u64::try_from(bytes.len()).ok() != Some(u64::from(len)) {
        return Err(VerifyError::Length);
    }
    Cch1Header::parse(bytes).map_err(VerifyError::Header)?;
    let mut plain = Vec::new();
    // The chunk size is ignored for a node: its own cap applies.
    let meta = codec
        .open(ExtentKind::Node, bytes, &expect(0), &mut plain)
        .map_err(VerifyError::Open)?;
    if meta.desc.codec != Codec::Raw {
        return Err(VerifyError::NodeCodec);
    }
    Ok(meta)
}
