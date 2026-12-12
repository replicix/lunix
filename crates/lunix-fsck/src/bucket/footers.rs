//! Segment and pack footers by ranged GET (R3), and the `--deep` scan.
//!
//! A container's footer is read as its last 64 bytes (the trailer, checked
//! against the size the LIST gave) and then the footer envelope, which is
//! opened through the volume's `MetaCodec` under the object's bucket name.
//! A footer that does not authenticate counts the container as absent.

use std::collections::hash_map::Entry;
use std::collections::HashMap;

use lunix_cache::tier::footer::{open_footer, parse_trailer, FooterError};
use lunix_format::extent::CCH1_MAGIC;
use lunix_format::segment::{ContainerKind, MAX_NODE_ULEN, TRAILER_LEN};
use lunix_format::{paths, ExtentKind, ObjId};
use lunix_iface::crypto::{MetaCodec, OpenExpect, OpenOutput};
use lunix_iface::ErrorKind;

use super::io::{not_found, read_failed};
use super::{Ctx, Out, Scan};
use crate::code;
use crate::containers::Container;
use crate::report::Finding;

/// An opened container.
pub(super) struct Foot {
    pub(super) container: Container,
    pub(super) seg_hash: [u8; 32],
}

/// Containers whose footer was read, by kind and id; `None` is one that was
/// reported (missing, damaged) and counts as absent.
#[derive(Default)]
pub(super) struct Footers {
    segs: HashMap<ObjId, Option<Foot>>,
    packs: HashMap<ObjId, Option<Foot>>,
}

pub(super) fn rel(kind: ContainerKind, id: ObjId) -> String {
    match kind {
        ContainerKind::Segment => paths::segment(id),
        ContainerKind::MapPack => paths::map_pack(id),
    }
}

impl Footers {
    /// The footer of `kind`/`id`, whose LIST size is `listed` (`None`: not in
    /// the listing, which is `bucket_missing_object`, reported once).
    pub(super) fn get(
        &mut self,
        cx: &Ctx<'_>,
        kind: ContainerKind,
        id: ObjId,
        listed: Option<u64>,
        out: &mut Out,
    ) -> Option<&Foot> {
        let map = match kind {
            ContainerKind::Segment => &mut self.segs,
            ContainerKind::MapPack => &mut self.packs,
        };
        let slot = match map.entry(id) {
            Entry::Occupied(o) => o.into_mut(),
            Entry::Vacant(v) => v.insert(match listed {
                Some(size) => open(cx, kind, id, size, out),
                None => {
                    let (word, code) = match kind {
                        ContainerKind::Segment => ("segment", code::BUCKET_MISSING_OBJECT),
                        ContainerKind::MapPack => ("map pack", code::MAP_NODE_MISSING),
                    };
                    out.push(Finding::new(
                        code,
                        rel(kind, id),
                        format!("a retained root names this {word}; the bucket does not hold it"),
                    ));
                    None
                }
            }),
        };
        slot.as_ref()
    }

    fn all(&self) -> impl Iterator<Item = (ContainerKind, ObjId, &Foot)> {
        let segs = self
            .segs
            .iter()
            .filter_map(|(id, f)| f.as_ref().map(|f| (ContainerKind::Segment, *id, f)));
        let packs = self
            .packs
            .iter()
            .filter_map(|(id, f)| f.as_ref().map(|f| (ContainerKind::MapPack, *id, f)));
        segs.chain(packs)
    }
}

fn open(cx: &Ctx<'_>, kind: ContainerKind, id: ObjId, size: u64, out: &mut Out) -> Option<Foot> {
    let obj = rel(kind, id);
    let trailer_bad = |out: &mut Out, why: String| {
        out.push(Finding::new(code::CONTAINER_TRAILER, &obj, why));
    };
    let Some(tail_off) = size.checked_sub(TRAILER_LEN as u64) else {
        trailer_bad(out, "the object is shorter than a trailer".to_owned());
        return None;
    };
    let tail = match cx.rd.range(&obj, tail_off..size) {
        Ok(b) => b,
        Err(e) if not_found(&e) => {
            out.push(Finding::new(
                code::BUCKET_MISSING_OBJECT,
                &obj,
                "listed, then gone when its trailer was read",
            ));
            return None;
        }
        Err(e) => {
            out.push(read_failed(&obj, "read the trailer", &e));
            return None;
        }
    };
    let trailer = match parse_trailer(&tail, Some(size), kind, id) {
        Ok(t) => t,
        Err(e) => {
            trailer_bad(out, format!("{e}"));
            return None;
        }
    };
    let footer_end = trailer
        .footer_off
        .saturating_add(u64::from(trailer.footer_len));
    if u64::from(trailer.footer_len) > cx.rd.range_max() {
        out.push(Finding::new(
            code::FOOTER_CORRUPT,
            &obj,
            "the footer is longer than one ranged read",
        ));
        return None;
    }
    let env = match cx.rd.range(&obj, trailer.footer_off..footer_end) {
        Ok(b) => b,
        Err(e) if not_found(&e) => {
            out.push(Finding::new(
                code::BUCKET_MISSING_OBJECT,
                &obj,
                "listed, then gone when its footer was read",
            ));
            return None;
        }
        Err(e) => {
            out.push(read_failed(&obj, "read the footer", &e));
            return None;
        }
    };
    let meta: &dyn MetaCodec = cx.crypto.meta().as_ref();
    match open_footer(meta, cx.ovh(), kind, id, &trailer, &env) {
        Ok(f) => {
            if kind == ContainerKind::Segment {
                out.stats.segments += 1;
            } else {
                out.stats.packs += 1;
            }
            Some(Foot {
                container: Container::from_footer(size, &f),
                seg_hash: f.body.seg_hash,
            })
        }
        Err(FooterError::Open(e)) if e.kind() == ErrorKind::Auth => {
            out.push(Finding::new(
                code::FOOTER_AUTH,
                &obj,
                "the footer does not authenticate under this name; the container is treated as absent",
            ));
            None
        }
        Err(
            e @ (FooterError::Trailer(_)
            | FooterError::Size
            | FooterError::Identity
            | FooterError::Container(_)),
        ) => {
            trailer_bad(out, format!("{e}"));
            None
        }
        Err(e) => {
            out.push(Finding::new(code::FOOTER_CORRUPT, &obj, format!("{e}")));
            None
        }
    }
}

/// Whether the extent with `id` is in the `--sample` (a deterministic share).
fn sampled(pct: u8, id: &lunix_format::ChunkId) -> bool {
    if pct >= 100 {
        return true;
    }
    let h = u16::from_le_bytes([id.0[0], id.0[1]]);
    h % 100 < u16::from(pct)
}

/// `--deep`: opens the extents of every container whose footer was read,
/// over ranged GETs of adjacent extents. With every extent selected the
/// region is hashed on the way and compared with the footer's `seg_hash`.
pub(super) fn deep(cx: &Ctx<'_>, footers: &Footers, scan: Scan<'_>, out: &mut Out) {
    let ovh = u64::from(cx.ovh());
    let pct = cx.opts.sample_percent.clamp(1, 100);
    let max = cx.rd.range_max();
    let (xk_cap_data, xk_cap_node) = (cx.desc.chunk_size, MAX_NODE_ULEN);
    let mut plain = Vec::new();
    for (kind, id, foot) in footers.all() {
        let obj = rel(kind, id);
        if !scan.wants(&obj) {
            continue;
        }
        let (xk, cap) = match kind {
            ContainerKind::Segment => (ExtentKind::Data, xk_cap_data),
            ContainerKind::MapPack => (ExtentKind::Node, xk_cap_node),
        };
        let expect = OpenExpect {
            chunk_size: cap,
            chunk_id: None,
            id_prefix: None,
            verify_id: kind == ContainerKind::Segment,
            output: OpenOutput::Plaintext,
        };
        let c = &foot.container;
        let all = pct >= 100;
        let mut hasher = all.then(blake3::Hasher::new);
        let mut hashed = 0u64;
        let mut i = 0;
        let mut failed = false;
        while i < c.exts.len() && !failed {
            let Some(first) = c.exts.get(i) else { break };
            if !sampled(pct, &first.id) {
                i += 1;
                continue;
            }
            // A batch: adjacent selected extents, at most one ranged read.
            let start = u64::from(first.off);
            let mut end = start + ovh + u64::from(first.clen);
            let mut j = i + 1;
            while let Some(next) = c.exts.get(j) {
                let next_end = u64::from(next.off) + ovh + u64::from(next.clen);
                if u64::from(next.off) != end || !sampled(pct, &next.id) || next_end - start > max {
                    break;
                }
                end = next_end;
                j += 1;
            }
            let bytes = match cx.rd.range(&obj, start..end) {
                Ok(b) => b,
                Err(e) if not_found(&e) => {
                    out.push(Finding::new(
                        code::BUCKET_MISSING_OBJECT,
                        &obj,
                        "listed, then gone while its extents were read",
                    ));
                    failed = true;
                    break;
                }
                Err(e) => {
                    out.push(read_failed(&obj, "read extents", &e));
                    failed = true;
                    break;
                }
            };
            if let Some(h) = hasher.as_mut() {
                h.update(&bytes);
                hashed += end - start;
            }
            for e in c.exts.get(i..j).unwrap_or_default() {
                let at = u64::from(e.off) - start;
                let len = ovh + u64::from(e.clen);
                let slice = usize::try_from(at)
                    .ok()
                    .zip(usize::try_from(at + len).ok())
                    .and_then(|(a, b)| bytes.get(a..b));
                out.stats.extents += 1;
                let range = (u64::from(e.off), u64::from(e.off) + len);
                let Some(b) = slice else {
                    out.push(short_read(&obj, range));
                    failed = true;
                    break;
                };
                let header_ok = b.get(0..4) == Some(&CCH1_MAGIC[..])
                    && b.get(4) == Some(&1)
                    && b.get(5..7)
                        .is_some_and(|v| u16::from_le_bytes([v[0], v[1]]) == e.codec.id())
                    && b.get(8..16).is_some_and(|v| {
                        v.try_into()
                            .is_ok_and(|a: [u8; 8]| u64::from_le_bytes(a) == u64::from(e.ulen))
                    })
                    && b.get(16..48) == Some(&e.id.0[..])
                    && b.get(48..52).is_some_and(|v| {
                        v.try_into()
                            .is_ok_and(|a: [u8; 4]| u32::from_le_bytes(a) == e.clen)
                    });
                if !header_ok {
                    out.push(
                        Finding::new(
                            code::FOOTER_ENTRIES,
                            &obj,
                            "the extent found at this offset differs from its footer entry",
                        )
                        .with_range(range.0, range.1),
                    );
                    continue;
                }
                plain.clear();
                match cx.crypto.extents().open(xk, b, &expect, &mut plain) {
                    Ok(meta) => {
                        if meta.chunk_id != e.id {
                            out.push(
                                Finding::new(
                                    code::EXTENT_ID,
                                    &obj,
                                    "the extent's header id differs from its footer entry",
                                )
                                .with_range(range.0, range.1),
                            );
                        }
                    }
                    Err(err) => {
                        let why = if err.kind() == ErrorKind::Auth {
                            "the tag does not verify, or the recomputed id differs from the header id"
                        } else {
                            "the extent does not decode"
                        };
                        out.push(
                            Finding::new(code::EXTENT_AUTH, &obj, why).with_range(range.0, range.1),
                        );
                    }
                }
            }
            i = j;
        }
        if let (Some(h), false) = (hasher, failed) {
            if let Some(f) = region_verdict(
                &obj,
                hashed,
                foot.container.extents_len,
                h.finalize().as_bytes(),
                &foot.seg_hash,
            ) {
                out.push(f);
            }
        }
    }
}

/// An extent the ranged read did not fully return, though the footer says the
/// object holds it: the scan of the container stops, and says so.
fn short_read(obj: &str, range: (u64, u64)) -> Finding {
    Finding::new(
        code::FOOTER_ENTRIES,
        obj,
        "a ranged read returned fewer bytes than the footer's entries need; the rest of the container is not opened",
    )
    .with_range(range.0, range.1)
}

/// What the hash of the extent region says. The region was read whole
/// (`hashed` bytes) and must be exactly what the footer says it is
/// (`extents_len`): entries that do not tile it leave bytes no entry covers,
/// and the hash then is not judged without a finding.
fn region_verdict(
    obj: &str,
    hashed: u64,
    extents_len: u64,
    got: &[u8; 32],
    want: &[u8; 32],
) -> Option<Finding> {
    if hashed != extents_len {
        return Some(Finding::new(
            code::FOOTER_ENTRIES,
            obj,
            format!(
                "the footer's entries cover {hashed} bytes of the extent region, which is {extents_len} bytes: bytes no entry covers are not checked and seg_hash is not judged"
            ),
        ));
    }
    (got != want).then(|| {
        Finding::new(
            code::SEG_HASH,
            obj,
            "the extent region does not hash to the footer's seg_hash",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_untiled_region_is_a_finding_and_a_wrong_hash_is_another() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        assert!(region_verdict("o", 10, 10, &a, &a).is_none());
        let f = region_verdict("o", 10, 10, &a, &b).expect("seg_hash");
        assert_eq!(f.code, code::SEG_HASH);
        let f = region_verdict("o", 9, 10, &a, &a).expect("untiled");
        assert_eq!(f.code, code::FOOTER_ENTRIES);
    }

    #[test]
    fn a_short_read_names_its_range() {
        let f = short_read("o", (4, 9));
        assert_eq!(f.code, code::FOOTER_ENTRIES);
        assert_eq!(f.range, Some((4, 9)));
    }
}
