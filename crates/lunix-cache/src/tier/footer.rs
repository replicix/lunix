//! Opening and checking a container's trailer and footer, pure over bytes
//! (R3).
//!
//! A footer is authenticated every time it is used, wherever the bytes came
//! from: the bucket, a sidecar (untrusted disk) or a whole-object GET. The
//! steps are fixed: the trailer decodes and names this object, the envelope
//! opens under the object's own bucket name (so a footer moved to another
//! name fails), the frame decodes against the trailer, and the extents tile
//! the region. `seg_hash` is checked only over a whole region that was
//! actually read.

use lunix_format::paths;
use lunix_format::segment::{
    decode_footer_frame, footer_body_cap, split_container, ContainerKind, FooterBody, Trailer,
    TRAILER_LEN,
};
use lunix_format::{FormatError, ObjId, ObjectKind};
use lunix_iface::crypto::MetaCodec;
use lunix_iface::Error;

/// `TRAILER_LEN` as the `u64` of the size arithmetic (a constant, widening).
const TRAILER_BYTES: u64 = TRAILER_LEN as u64;

/// Why a trailer or a footer is refused.
#[derive(Debug, thiserror::Error)]
pub enum FooterError {
    /// The trailer does not decode (its own crc, magic, ranges).
    #[error("trailer is bad: {0}")]
    Trailer(#[source] FormatError),
    /// `footer_off + footer_len + 64` is not the object's size.
    #[error("trailer does not match the object size")]
    Size,
    /// The trailer names another object or another kind of container.
    #[error("trailer names another object")]
    Identity,
    /// The envelope's length is not the trailer's `footer_len`.
    #[error("footer envelope length differs from the trailer")]
    EnvelopeLen,
    /// The envelope is longer than any footer of this region can be.
    #[error("footer envelope is longer than the limit")]
    TooLong,
    /// The envelope does not authenticate under this object's name.
    #[error("footer does not authenticate")]
    Open(#[source] Error),
    /// The frame does not decode.
    #[error("footer frame is bad: {0}")]
    Frame(#[source] FormatError),
    /// The footer disagrees with the trailer, or the extents do not tile.
    #[error("footer disagrees with the trailer: {0}")]
    Layout(#[source] FormatError),
    /// A whole container does not split at its trailer.
    #[error("container is bad: {0}")]
    Container(#[source] FormatError),
    /// The extent region does not hash to the footer's `seg_hash`.
    #[error("extent region does not match the footer's seg_hash")]
    SegHash,
}

impl From<FooterError> for Error {
    fn from(e: FooterError) -> Self {
        match e {
            FooterError::Open(e) => e,
            FooterError::Trailer(e)
            | FooterError::Frame(e)
            | FooterError::Layout(e)
            | FooterError::Container(e) => Error::Format(e),
            FooterError::Size => Error::Corrupt {
                what: "footer",
                detail: "trailer does not match the object size",
            },
            FooterError::Identity => Error::Corrupt {
                what: "footer",
                detail: "trailer names another object",
            },
            FooterError::EnvelopeLen => Error::Corrupt {
                what: "footer",
                detail: "envelope length differs from the trailer",
            },
            FooterError::TooLong => Error::Corrupt {
                what: "footer",
                detail: "envelope longer than the limit",
            },
            FooterError::SegHash => Error::Corrupt {
                what: "segment",
                detail: "extent region does not match the footer hash",
            },
        }
    }
}

/// A container's trailer and its authenticated, cross-checked footer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Footer {
    /// The trailer the footer was checked against.
    pub trailer: Trailer,
    /// The footer body.
    pub body: FooterBody,
}

/// The bucket-relative name of a container; the footer is bound to it.
pub fn object_name(kind: ContainerKind, id: ObjId) -> String {
    match kind {
        ContainerKind::Segment => paths::segment(id),
        ContainerKind::MapPack => paths::map_pack(id),
    }
}

/// The longest envelope a footer for an extent region of `footer_off` bytes can
/// have: the decoded body cap, plus what a zstd frame of an incompressible
/// body adds (the bound `lunix-store` uses for a local file).
pub(crate) fn envelope_cap(footer_off: u64) -> Result<u64, FooterError> {
    let cap = u64::try_from(footer_body_cap(footer_off).map_err(FooterError::Trailer)?)
        .map_err(|_| FooterError::TooLong)?;
    cap.checked_add(cap / 128)
        .and_then(|v| v.checked_add(1024))
        .ok_or(FooterError::TooLong)
}

/// Decodes the 64 trailer bytes read from the end of container `kind`/`id`.
/// `object_size` is the object's size when known (a HEAD, the inventory, or the
/// whole object): the trailer must then end exactly at it.
///
/// # Errors
/// Any deviation; nothing in the bytes is trusted.
pub fn parse_trailer(
    bytes: &[u8],
    object_size: Option<u64>,
    kind: ContainerKind,
    id: ObjId,
) -> Result<Trailer, FooterError> {
    let t = Trailer::decode(bytes).map_err(FooterError::Trailer)?;
    if t.container_kind != kind || t.object_id != id {
        return Err(FooterError::Identity);
    }
    if let Some(size) = object_size {
        let end = t
            .footer_off
            .checked_add(u64::from(t.footer_len))
            .and_then(|v| v.checked_add(TRAILER_BYTES));
        if end != Some(size) {
            return Err(FooterError::Size);
        }
    }
    if u64::from(t.footer_len) > envelope_cap(t.footer_off)? {
        return Err(FooterError::TooLong);
    }
    Ok(t)
}

/// Authenticates `envelope` as the footer of container `kind`/`id` and checks
/// it against `trailer` and the tiling rule (`ovh` is the volume's extent
/// overhead).
///
/// # Errors
/// Any deviation. An envelope moved from another object fails to open (the
/// name is bound) and, in plain mode where the checksum does not bind the
/// name, fails the identity checks.
pub fn open_footer(
    meta: &dyn MetaCodec,
    ovh: u32,
    kind: ContainerKind,
    id: ObjId,
    trailer: &Trailer,
    envelope: &[u8],
) -> Result<Footer, FooterError> {
    if trailer.container_kind != kind || trailer.object_id != id {
        return Err(FooterError::Identity);
    }
    if u64::try_from(envelope.len()).ok() != Some(u64::from(trailer.footer_len)) {
        return Err(FooterError::EnvelopeLen);
    }
    if u64::from(trailer.footer_len) > envelope_cap(trailer.footer_off)? {
        return Err(FooterError::TooLong);
    }
    let frame = meta
        .open(ObjectKind::Footer, &object_name(kind, id), envelope)
        .map_err(FooterError::Open)?;
    let body = decode_footer_frame(&frame, trailer.footer_off).map_err(FooterError::Frame)?;
    body.check_trailer(trailer).map_err(FooterError::Layout)?;
    body.check_tiling(ovh).map_err(FooterError::Layout)?;
    Ok(Footer {
        trailer: *trailer,
        body,
    })
}

/// Opens a whole container (a whole-segment GET): its footer, and the extent
/// region. The region is **not** hashed here: the caller decides what a
/// `seg_hash` failure means ([`check_seg_hash`]).
///
/// # Errors
/// Any deviation of the trailer or the footer.
pub fn open_whole<'a>(
    meta: &dyn MetaCodec,
    ovh: u32,
    kind: ContainerKind,
    id: ObjId,
    object: &'a [u8],
) -> Result<(Footer, &'a [u8]), FooterError> {
    let start = object
        .len()
        .checked_sub(TRAILER_LEN)
        .ok_or(FooterError::Size)?;
    let size = u64::try_from(object.len()).map_err(|_| FooterError::Size)?;
    let trailer = parse_trailer(&object[start..], Some(size), kind, id)?;
    let parts = split_container(object).map_err(FooterError::Container)?;
    let footer = open_footer(meta, ovh, kind, id, &trailer, parts.footer)?;
    Ok((footer, parts.extents))
}

/// BLAKE3-256 of an extent region: the footer's `seg_hash`.
pub fn seg_hash(region: &[u8]) -> [u8; 32] {
    *blake3::hash(region).as_bytes()
}

/// Checks a whole extent region against the authenticated footer.
///
/// # Errors
/// `SegHash` when the length or the hash differs.
pub fn check_seg_hash(footer: &Footer, region: &[u8]) -> Result<(), FooterError> {
    if u64::try_from(region.len()).ok() != Some(footer.body.extents_len)
        || seg_hash(region) != footer.body.seg_hash
    {
        return Err(FooterError::SegHash);
    }
    Ok(())
}
