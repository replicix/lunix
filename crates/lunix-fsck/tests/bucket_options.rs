//! `--deep --sample N%`, the rate limit, `--json`.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use std::time::Instant;

use bucketfix::BucketFix;
use common::*;
use lunix_format::CryptoMode;
use lunix_fsck::code;
use lunix_s3fault::OpKind;

fn spec() -> Spec {
    Spec::new(CryptoMode::Encrypted, 16 * 1024)
}

fn sampled(pct: u16, id: &lunix_format::ChunkId) -> bool {
    u16::from_le_bytes([id.0[0], id.0[1]]) % 100 < pct
}

#[test]
fn bucket_deep_sample_opens_a_share_of_the_extents() {
    let f = BucketFix::dead(&spec());
    let all = f.check(&f.deep());
    assert_eq!(all.exit_code(), 0, "{}", all.render_text());
    let mut o = f.deep();
    o.sample_percent = 20;
    let some = f.check(&o);
    assert_eq!(some.exit_code(), 0, "{}", some.render_text());
    assert!(
        some.stats.extents > 0 && some.stats.extents * 2 < all.stats.extents,
        "{} of {}",
        some.stats.extents,
        all.stats.extents
    );
    // The same share every time.
    assert_eq!(f.check(&o).stats.extents, some.stats.extents);
}

#[test]
fn bucket_deep_sample_finds_a_flip_in_the_sample_and_only_there() {
    let f = BucketFix::dead(&spec());
    // An extent of the first segment inside the 20% sample, and one outside.
    let id = *f.built.known.segments.first().expect("segment");
    let foot = f.footer_of(id);
    let outside = foot
        .body
        .entries
        .iter()
        .find(|e| !sampled(20, &e.chunk_id))
        .expect("out");
    let mut o = f.deep();
    o.sample_percent = 20;

    f.flip(&f.seg(id), outside.off as usize + f.built.ovh() + 3);
    let r = f.check(&o);
    assert_eq!(
        r.exit_code(),
        0,
        "an extent outside the sample is not opened:\n{}",
        r.render_text()
    );
    assert_eq!(f.check(&f.deep()).exit_code(), 2, "the full scan sees it");

    // A second image of the same volume (a new key file): flip inside.
    let g = BucketFix::dead(&spec());
    let mut o = g.deep();
    o.sample_percent = 20;
    let foot_g = g.footer_of(id);
    let inside_g = foot_g
        .body
        .entries
        .iter()
        .find(|e| sampled(20, &e.chunk_id))
        .expect("in");
    g.flip(&g.seg(id), inside_g.off as usize + g.built.ovh() + 3);
    let r = g.check(&o);
    assert!(r.has(code::EXTENT_AUTH), "{}", r.render_text());
    assert!(
        !r.has(code::SEG_HASH),
        "the region is hashed only when every extent is read"
    );
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn bucket_rate_limit_paces_the_reads() {
    let f = BucketFix::dead(&spec());
    let mut o = f.deep();
    let rate = 400_000u64;
    o.rate_bytes_per_sec = Some(rate);
    let t = Instant::now();
    let r = f.check(&o);
    let took = t.elapsed();
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    let bytes: u64 = f
        .bucket
        .ops()
        .iter()
        .filter(|op| &*op.handle == "fsck" && matches!(op.kind, OpKind::Get | OpKind::GetRange))
        .map(|op| op.bytes)
        .sum();
    assert!(bytes > rate / 4, "enough data to be paced: {bytes}");
    let floor = std::time::Duration::from_micros(bytes * 1_000_000 / rate).mul_f64(0.9);
    assert!(
        took >= floor,
        "{bytes} bytes in {took:?}, at {rate} B/s needs {floor:?}"
    );
}

#[test]
fn bucket_json_has_the_exit_code_and_the_codes() {
    let f = BucketFix::dead(&spec());
    f.delete(&f.seg(*f.built.known.segments.first().expect("segment")));
    let r = f.check(&f.opts());
    let v: serde_json::Value = serde_json::from_str(&r.to_json()).expect("json");
    assert_eq!(v["exit"], 2);
    assert_eq!(v["volume"], f.uuid.to_string());
    let codes: Vec<&str> = v["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .map(|x| x["code"].as_str().expect("code"))
        .collect();
    assert!(codes.contains(&code::BUCKET_MISSING_OBJECT), "{codes:?}");
}
