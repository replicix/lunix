//! `gc/` evidence read by the bucket check, from objects the real GC wrote:
//! a `--repair --gc` of a churned volume writes the evidence objects, which
//! are mirrored into the bucket unchanged.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use bucketfix::BucketFix;
use common::*;
use lunix_format::gcfile::GcPassBody;
use lunix_format::{CryptoMode, ObjId, ObjectKind};
use lunix_fsck::{code, Options};
use lunix_iface::crypto::MetaCodec;

/// Four commits of 40 new chunks each, one extent per segment: what a later
/// commit discards leaves whole segments dead.
fn churn_spec() -> Spec {
    let mut s = Spec::new(CryptoMode::Integrity, 16 * 1024);
    s.chunks = 1024;
    s.blobs = 700;
    s.per_commit = 40;
    s.commits = 4;
    s.segment_target = 16 * 1024;
    s
}

/// `(pass number, its lines)` of every evidence object the volume holds.
fn real_passes(f: &BucketFix) -> Vec<(u64, Vec<String>)> {
    let mut v = Vec::new();
    for name in list(&f.built.dir, "gc") {
        let pass = u64::from_str_radix(&name, 16).expect("pass name");
        let rel = lunix_format::paths::gc_pass(pass).expect("name");
        let body = f
            .built
            .crypto
            .meta()
            .open(ObjectKind::Gc, &rel, &f.built.read(&format!("gc/{name}")))
            .expect("the GC's evidence authenticates");
        let body = GcPassBody::decode(&body).expect("body");
        let text = String::from_utf8(body.bytes).expect("utf-8");
        v.push((pass, text.lines().map(str::to_owned).collect()));
    }
    v
}

fn deleted_segment(passes: &[(u64, Vec<String>)]) -> ObjId {
    let line = passes
        .iter()
        .flat_map(|(_, l)| l)
        .find(|l| l.contains("\"action\":\"delete\"") && l.contains("\"kind\":\"segment\""))
        .expect("GC deleted a segment");
    let v: serde_json::Value = serde_json::from_str(line).expect("json");
    let raw = u64::from_str_radix(v["id"].as_str().expect("id"), 16).expect("hex");
    ObjId::from_raw(raw).expect("id")
}

#[test]
fn bucket_evidence_of_the_real_gc_is_read_and_its_condemned_ids_are_leftovers() {
    let built = build(&churn_spec());
    let opts = Options {
        repair: true,
        gc: true,
        ..built.opts()
    };
    let repaired = built.fsck(&opts);
    assert!(
        repaired.repairs.iter().any(|a| a.action == "gc"),
        "the real GC ran:\n{}",
        repaired.render_text()
    );
    let f = BucketFix::from_built(built, 1, u64::MAX / 2, false);
    let passes = real_passes(&f);
    let has = |what: &str| passes.iter().flat_map(|(_, l)| l).any(|l| l.contains(what));
    assert!(
        has("\"action\":\"condemn\"") && has("\"action\":\"delete\""),
        "the GC's evidence has both kinds of line: {passes:?}"
    );
    let gone = deleted_segment(&passes);

    // The evidence as written reads: a clean volume, no `bucket_evidence`.
    let r = f.check(&f.opts());
    assert!(!r.has(code::BUCKET_EVIDENCE), "{}", r.render_text());
    // Only the one index run no commit of the bucket names any more (the run
    // of the commit GC deleted; exactly that key) and the note about the
    // missing floor: nothing about segments.
    let tip = f.built.known.tip;
    let named: Vec<String> = (1..=tip)
        .filter(|&q| f.exists(&f.commit(q)))
        .flat_map(|q| {
            let bytes = f.get(&f.commit(q));
            match lunix_iface::crypto::CommitCodec::open_commit(
                &**f.built.crypto.meta(),
                lunix_format::CommitSeq(q),
                &bytes,
            ) {
                Ok(lunix_format::commit::Commit::Full(full)) => full.index_packs,
                _ => Vec::new(),
            }
        })
        .map(lunix_format::paths::index_run)
        .collect();
    assert!(!named.is_empty(), "the commits name index runs");
    let left: Vec<String> = f
        .built
        .known
        .runs
        .iter()
        .map(|&id| lunix_format::paths::index_run(id))
        .filter(|k| f.exists(k) && !named.contains(k))
        .collect();
    assert_eq!(left.len(), 1, "one run is named by no commit: {left:?}");
    let other: Vec<_> = r
        .findings
        .iter()
        .filter(|x| x.code != code::NO_FLOOR)
        .filter(|x| !(x.code == code::BUCKET_ORPHAN && x.object == left[0]))
        .map(|x| format!("{} {}", x.code, x.object))
        .collect();
    assert!(other.is_empty(), "{other:?}");

    // The deleted segment is back in the bucket: GC released it, so nothing
    // excuses it.
    f.put(&f.seg(gone), vec![0u8; 100]);
    let r = f.check(&f.opts());
    assert!(
        r.findings
            .iter()
            .any(|x| x.code == code::BUCKET_ORPHAN && x.object == f.seg(gone)),
        "{}",
        r.render_text()
    );

    // The same passes without their `delete` lines leave it condemned: an
    // expected leftover.
    for (pass, lines) in &passes {
        let kept: String = lines
            .iter()
            .filter(|l| !l.contains("\"action\":\"delete\""))
            .map(|l| format!("{l}\n"))
            .collect();
        f.put_evidence(*pass, &kept);
    }
    let r = f.check(&f.opts());
    assert!(
        !r.findings.iter().any(|x| x.object == f.seg(gone)),
        "{}",
        r.render_text()
    );
    assert!(!r.has(code::BUCKET_EVIDENCE), "{}", r.render_text());
}
