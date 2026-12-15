//! The newest FULL's index runs (its `index_packs` names the whole manifest
//! at the cut): each in the bucket, its trailer consistent with its size and
//! its BLAKE3 `run_hash` equal to the hash of everything before the trailer.
//! Runs are checksummed, not authenticated (on-disk-formats section 17).
//!
//! The runs of every other retained FULL get a membership check only, in the
//! same `index/` LIST (no extra request). Snapshot, reader and hold roots are
//! not checked.

use std::collections::HashSet;

use lunix_format::index_run::{BLOCK_LEN, MAGIC, MAX_BLOCKS, MAX_COVERED, TRAILER_LEN};
use lunix_format::ObjId;

use super::commits::Chain;
use super::io::{not_found, read_failed};
use super::listing::Listing;
use super::{Ctx, Out};
use crate::code;
use crate::report::Finding;

fn bad(out: &mut Out, obj: &str, why: &str) {
    out.push(Finding::new(code::BUCKET_RUN, obj, why.to_owned()));
}

pub(super) fn check(cx: &Ctx<'_>, chain: &Chain, listing: &Listing, out: &mut Out) {
    let max = cx.rd.range_max();
    for &id in &chain.newest_runs {
        let obj = lunix_format::paths::index_run(id);
        let Some(&size) = listing.runs.get(&id) else {
            out.push(Finding::new(
                code::BUCKET_MISSING_OBJECT,
                obj,
                "the newest FULL names this index run; the bucket does not hold it",
            ));
            continue;
        };
        check_one(cx, id, &obj, size, max, out);
    }
    let mut seen: HashSet<ObjId> = chain.newest_runs.iter().copied().collect();
    for &(seq, id) in &chain.older_runs {
        if !seen.insert(id) || listing.runs.contains_key(&id) {
            continue;
        }
        out.push(Finding::new(
            code::BUCKET_MISSING_OBJECT,
            lunix_format::paths::index_run(id),
            format!(
                "this index run is named by retained FULL {}; the bucket does not hold it",
                seq.0
            ),
        ));
    }
}

fn check_one(cx: &Ctx<'_>, id: ObjId, obj: &str, size: u64, max: u64, out: &mut Out) {
    let Some(body_len) = size.checked_sub(TRAILER_LEN as u64) else {
        bad(out, obj, "the object is shorter than a trailer");
        return;
    };
    let tail = match cx.rd.range(obj, body_len..size) {
        Ok(b) => b,
        Err(e) if not_found(&e) => {
            out.push(Finding::new(
                code::BUCKET_MISSING_OBJECT,
                obj,
                "listed, then gone when its trailer was read",
            ));
            return;
        }
        Err(e) => {
            out.push(read_failed(obj, "read the trailer", &e));
            return;
        }
    };
    // The trailer is read by hand because `IndexRun::decode` takes the whole
    // run and a run is streamed here; the layout and the bounds are its.
    let field = |a: usize, n: usize| tail.get(a..a + n);
    let u64_at = |a: usize| {
        field(a, 8)
            .and_then(|v| <[u8; 8]>::try_from(v).ok())
            .map(u64::from_le_bytes)
    };
    let u32_at = |a: usize| {
        field(a, 4)
            .and_then(|v| <[u8; 4]>::try_from(v).ok())
            .map(u32::from_le_bytes)
    };
    let (Some(run_id), Some(nblocks), Some(ncovered), Some(want)) = (
        u64_at(8),
        u32_at(16),
        u32_at(20),
        field(24, 32).and_then(|v| <[u8; 32]>::try_from(v).ok()),
    ) else {
        bad(out, obj, "the trailer is truncated");
        return;
    };
    if field(60, 4) != Some(&MAGIC[..]) || field(56, 1) != Some(&[1][..]) {
        bad(out, obj, "the trailer has no run magic or version");
        return;
    }
    if field(57, 3) != Some(&[0, 0, 0][..]) {
        bad(out, obj, "the trailer's reserved bytes are not zero");
        return;
    }
    if nblocks == 0 || nblocks > MAX_BLOCKS || ncovered > MAX_COVERED {
        bad(
            out,
            obj,
            "the trailer's block or covered count is out of range",
        );
        return;
    }
    if run_id != id.raw() {
        bad(out, obj, "the trailer names another run");
        return;
    }
    let prefix = u64::from(nblocks)
        .checked_mul(BLOCK_LEN as u64 + 32)
        .zip(u64::from(ncovered).checked_mul(8))
        .and_then(|(a, b)| a.checked_add(b));
    if prefix != Some(body_len) {
        bad(
            out,
            obj,
            "the trailer's counts do not match the object's size",
        );
        return;
    }
    let mut hasher = blake3::Hasher::new();
    let mut at = 0u64;
    while at < body_len {
        let end = body_len.min(at.saturating_add(max));
        match cx.rd.range(obj, at..end) {
            Ok(b) => {
                hasher.update(&b);
            }
            Err(e) if not_found(&e) => {
                out.push(Finding::new(
                    code::BUCKET_MISSING_OBJECT,
                    obj,
                    "listed, then gone while it was read",
                ));
                return;
            }
            Err(e) => {
                out.push(read_failed(obj, "read the run", &e));
                return;
            }
        }
        at = end;
    }
    if *hasher.finalize().as_bytes() != want {
        bad(out, obj, "the run does not hash to the trailer's run_hash");
    }
}
