//! `--bucket`: a retained root names an object the bucket lacks (M17 A3).
//!
//! Runs of every retained FULL are checked for membership; a loss that stands
//! after `settle` is attributed to the owner's GC when the `gc/` evidence says
//! `delete`, or the object is condemned and not released, or (`--local-dir`)
//! the local condemned list holds it; `--local-dir` adds the repairability,
//! the lost-list warning, the I-R1 detail and the size comparison.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use bucketfix::BucketFix;
use common::*;
use lunix_format::commit::{Commit, CommitKind, CommonHeader};
use lunix_format::{CommitSeq, CryptoMode, Epoch, ObjId, TimeMs};
use lunix_fsck::{code, Finding, Report};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::GcStateStore;
use lunix_s3fault::{Calls, Fault, Select};

fn spec() -> Spec {
    Spec::new(CryptoMode::Encrypted, 16 * 1024)
}

/// A released lease: nobody runs GC, so no loss is excused.
fn dead() -> BucketFix {
    BucketFix::dead(&spec())
}

fn first_segment(f: &BucketFix) -> ObjId {
    *f.built.known.segments.first().expect("a segment")
}

fn evidence_line(action: &str, id: ObjId) -> String {
    evidence_of(action, "segment", id)
}

fn evidence_of(action: &str, kind: &str, id: ObjId) -> String {
    format!(
        "{{\"time\":1,\"action\":\"{action}\",\"kind\":\"{kind}\",\"id\":\"{:016x}\",\"bytes\":1,\"reason\":\"r\"}}\n",
        id.raw()
    )
}

fn about<'a>(r: &'a Report, code: &str, object: &str) -> Vec<&'a Finding> {
    r.findings
        .iter()
        .filter(|x| x.code == code && x.object == object)
        .collect()
}

fn local_seg(f: &BucketFix, id: ObjId) -> std::path::PathBuf {
    f.built.dir.join(f.built.seg_rel(id))
}

fn with_local(f: &BucketFix) -> lunix_fsck::BucketOptions {
    let mut o = f.opts();
    o.read_local(&f.built.dir).expect("local state");
    o
}

fn write_local(f: &BucketFix, rel: &str, bytes: &[u8]) {
    let path = f.built.dir.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, bytes).expect("write");
}

fn local_list(f: &BucketFix, ids: &[ObjId]) {
    let mut l = CondemnedList::default();
    for &id in ids {
        l.entries.insert(
            ObjectRef::Segment(id),
            CondemnedEntry {
                condemned_at: lunix_format::TimeMs(CREATED_AT),
                bytes: 1,
            },
        );
    }
    let mut bytes = Vec::new();
    l.to_file()
        .expect("list")
        .encode(&mut bytes)
        .expect("encode");
    write_local(f, "state/gc/condemned", &bytes);
}

#[test]
fn a_clean_bucket_with_its_local_copy_is_exit_0() {
    let f = dead();
    let r = f.check(&with_local(&f));
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    assert!(!r.has(code::GC_LIST_LOST) && !r.has(code::BUCKET_SIZE_DIFFERS_LOCAL));
}

#[test]
fn a_run_only_an_older_retained_full_names_is_checked_for_membership() {
    let f = dead();
    let runs = f.built.known.runs.clone();
    assert_eq!(runs.len(), 3, "one run per FULL");
    let (oldest, newest) = (runs[0], runs[2]);
    let r = f.check(&f.opts());
    assert_eq!(r.exit_code(), 0, "control: {}", r.render_text());

    let rel = lunix_format::paths::index_run(oldest);
    f.delete(&rel);
    let r = f.check(&f.opts());
    let got = about(&r, code::BUCKET_MISSING_OBJECT, &rel);
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("named by retained FULL 1;"),
        "{}",
        got[0].message
    );
    assert_eq!(r.exit_code(), 2);

    // The newest FULL's run keeps its own sentence.
    f.put(&rel, f.built.read(&format!("index/{:016x}", oldest.raw())));
    let rel = lunix_format::paths::index_run(newest);
    f.delete(&rel);
    let r = f.check(&f.opts());
    let got = about(&r, code::BUCKET_MISSING_OBJECT, &rel);
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(got[0].message.contains("newest FULL"), "{}", got[0].message);
}

#[test]
fn a_loss_with_a_delete_line_is_referenced_deleted() {
    let f = dead();
    let id = first_segment(&f);
    f.put_evidence(1, &evidence_line("delete", id));
    f.delete(&f.seg(id));
    let r = f.check(&f.opts());
    let got = about(&r, code::BUCKET_REFERENCED_DELETED, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("GC deleted it"),
        "{}",
        got[0].message
    );
    assert!(
        got[0].message.contains("repairable: unknown"),
        "no --local-dir: {}",
        got[0].message
    );
    assert!(about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id)).is_empty());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

#[test]
fn a_loss_condemned_and_not_released_is_referenced_deleted_without_a_delete_line() {
    let f = dead();
    let id = first_segment(&f);
    f.put_evidence(1, &evidence_line("condemn", id));
    f.delete(&f.seg(id));
    let r = f.check(&f.opts());
    let got = about(&r, code::BUCKET_REFERENCED_DELETED, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("condemned it and has not released"),
        "{}",
        got[0].message
    );
    assert_eq!(r.exit_code(), 2);

    // Released again by a later pass: nothing attributes it.
    f.put_evidence(2, &evidence_line("uncondemn", id));
    let r = f.check(&f.opts());
    assert!(
        !r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert_eq!(about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id)).len(), 1);
}

#[test]
fn a_loss_nothing_explains_stays_a_missing_object() {
    let f = dead();
    let id = first_segment(&f);
    // Evidence about another segment must not attribute this one.
    let other = f.built.known.segments[1];
    f.put_evidence(1, &evidence_line("delete", other));
    f.delete(&f.seg(id));
    let r = f.check(&f.opts());
    assert_eq!(
        about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id)).len(),
        1,
        "{}",
        r.render_text()
    );
    assert!(
        !r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn a_live_lease_with_a_delete_line_and_a_tip_that_stood_still_is_an_error() {
    // The excuse of a live owner needs the tip to have advanced: here it did
    // not, so the loss stands and is attributed, never a warning.
    let f = BucketFix::new(&spec());
    let id = first_segment(&f);
    f.put_evidence(1, &evidence_line("delete", id));
    f.delete(&f.seg(id));
    let r = f.check(&f.opts());
    assert!(
        r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert!(!r.has(code::BUCKET_LIVE_RACE), "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn local_dir_says_whether_the_local_copy_can_repair_the_loss() {
    let f = dead();
    let id = first_segment(&f);
    f.put_evidence(1, &evidence_line("delete", id));
    f.delete(&f.seg(id));
    let o = with_local(&f);
    assert!(local_seg(&f, id).is_file(), "the local copy exists");
    let r = f.check(&o);
    let got = about(&r, code::BUCKET_REFERENCED_DELETED, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("repairable: true"),
        "{}",
        got[0].message
    );

    std::fs::remove_file(local_seg(&f, id)).expect("remove the local copy");
    let r = f.check(&o);
    let got = about(&r, code::BUCKET_REFERENCED_DELETED, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("repairable: false"),
        "{}",
        got[0].message
    );
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn a_local_list_entry_attributes_only_with_local_dir() {
    let f = dead();
    let id = first_segment(&f);
    f.delete(&f.seg(id));
    local_list(&f, &[id]);
    // Without --local-dir the entry is not read (not even one a caller put
    // into `condemned` by hand, which only spares an orphan).
    let mut o = f.opts();
    o.condemned.insert(id);
    let r = f.check(&o);
    assert!(
        !r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert_eq!(about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id)).len(), 1);
    // With it the entry is the evidence.
    let r = f.check(&with_local(&f));
    let got = about(&r, code::BUCKET_REFERENCED_DELETED, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("local condemned list"),
        "{}",
        got[0].message
    );
    assert!(got[0].message.contains("repairable: true"));
    assert!(about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id)).is_empty());
}

#[test]
fn an_undecodable_list_is_a_warning_not_an_error() {
    let f = dead();
    write_local(&f, "state/gc/condemned", b"this is not a condemned list");
    let mut o = f.opts();
    o.read_local(&f.built.dir)
        .expect("an undecodable list does not fail read_local");
    assert!(o.condemned.is_empty());
    let r = f.check(&o);
    let got: Vec<_> = r.with_code(code::GC_LIST_LOST).collect();
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("does not decode"),
        "{}",
        got[0].message
    );
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
}

#[test]
fn a_standing_marker_or_a_list_absent_after_a_tenure_is_reported() {
    let f = dead();
    // The fixture's local list, if it wrote one, is not the case under test.
    let _ = std::fs::remove_file(f.built.dir.join("state/gc/condemned"));
    assert!(!f.built.dir.join("state/gc/condemned").exists());
    let r = f.check(&with_local(&f));
    assert!(
        !r.has(code::GC_LIST_LOST),
        "no list, no tenure: a new volume"
    );

    write_local(&f, "state/gc/tenure", b"");
    let r = f.check(&with_local(&f));
    let got: Vec<_> = r.with_code(code::GC_LIST_LOST).collect();
    assert_eq!(got.len(), 1, "absent after a tenure: {}", r.render_text());
    assert!(got[0].message.contains("is absent"), "{}", got[0].message);
    assert_eq!(r.exit_code(), 1);

    std::fs::remove_file(f.built.dir.join("state/gc/tenure")).expect("rm");
    write_local(&f, "state/gc/lost", b"");
    let r = f.check(&with_local(&f));
    let got: Vec<_> = r.with_code(code::GC_LIST_LOST).collect();
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("state/gc/lost stands"),
        "{}",
        got[0].message
    );
}

#[test]
fn named_missing_with_a_local_copy_no_entry_and_no_marker_is_an_i_r1_violation() {
    let f = dead();
    let id = first_segment(&f);
    f.delete(&f.seg(id));
    let r = f.check(&with_local(&f));
    let got = about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("I-R1 violation"),
        "{}",
        got[0].message
    );
    assert!(got[0].message.contains("repairable: true"));
    assert!(!r.has(code::BUCKET_REFERENCED_DELETED));
    assert_eq!(r.exit_code(), 2);

    // Without a local copy there is nothing to say beyond the loss.
    std::fs::remove_file(local_seg(&f, id)).expect("rm local");
    let r = f.check(&with_local(&f));
    let got = about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id));
    assert_eq!(got.len(), 1);
    assert!(!got[0].message.contains("I-R1"), "{}", got[0].message);
}

#[test]
fn a_standing_marker_explains_a_loss_with_a_local_copy() {
    let f = dead();
    let id = first_segment(&f);
    f.delete(&f.seg(id));
    write_local(&f, "state/gc/lost", b"");
    let r = f.check(&with_local(&f));
    let got = about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(!got[0].message.contains("I-R1"), "{}", got[0].message);
    assert!(
        got[0].message.contains("gc_list_lost"),
        "{}",
        got[0].message
    );
    assert!(r.has(code::GC_LIST_LOST));
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn a_bucket_size_that_differs_from_the_local_file_is_an_error() {
    let f = dead();
    let id = first_segment(&f);
    let len = std::fs::metadata(local_seg(&f, id)).expect("meta").len();
    assert_eq!(
        usize::try_from(len).expect("len"),
        f.get(&f.seg(id)).len(),
        "the mirror is exact"
    );
    f.built
        .truncate(&f.built.seg_rel(id), usize::try_from(len).expect("len") - 1);
    let r = f.check(&with_local(&f));
    let got = about(&r, code::BUCKET_SIZE_DIFFERS_LOCAL, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
    // No --local-dir, no comparison.
    let r = f.check(&f.opts());
    assert!(!r.has(code::BUCKET_SIZE_DIFFERS_LOCAL));
}

#[test]
fn exit_codes_stay_0_1_2() {
    let f = dead();
    assert_eq!(f.check(&with_local(&f)).exit_code(), 0);
    write_local(&f, "state/gc/lost", b"");
    assert_eq!(f.check(&with_local(&f)).exit_code(), 1, "warning only");
    f.delete(&f.seg(first_segment(&f)));
    assert_eq!(f.check(&with_local(&f)).exit_code(), 2, "an error");
}

// ---------------------------------------------------------------------------
// M1: the lost-list rule is the daemon's (`LocalVolume::condemned_list_lost`).

/// Records a backend tenure the way the daemon does.
fn record_tenure(f: &BucketFix) {
    let vol = f.built.open_store();
    vol.mark_backend_tenure().expect("tenure");
}

#[test]
fn a_tenure_with_a_decoded_empty_list_is_exit_0() {
    let f = dead();
    record_tenure(&f);
    assert!(f.built.dir.join("state/gc/tenure").is_file());
    let list = std::fs::read(f.built.dir.join("state/gc/condemned")).expect("the fixture's list");
    assert!(!list.is_empty(), "a list file stands (empty entries)");
    let o = with_local(&f);
    assert!(o.condemned.is_empty(), "decoded, and nothing condemned");
    let r = f.check(&o);
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    assert!(!r.has(code::GC_LIST_LOST));
}

#[test]
fn a_tenure_after_the_daemon_drained_every_entry_is_exit_0() {
    // What the daemon leaves once everything it condemned is released: the
    // file stays, rewritten by `store_condemned` with no entries. The volume
    // has had a tenure; nothing is lost.
    let f = dead();
    record_tenure(&f);
    local_list(&f, &[first_segment(&f)]);
    {
        let vol = f.built.open_store();
        let drained = CondemnedList::default().to_file().expect("empty list");
        vol.store_condemned(&drained).expect("the daemon's write");
    }
    assert!(f.built.dir.join("state/gc/condemned").is_file());
    assert!(
        !f.built.dir.join("state/gc/lost").exists(),
        "a drain sets no marker"
    );
    let o = with_local(&f);
    assert!(o.condemned.is_empty());
    let r = f.check(&o);
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    assert!(!r.has(code::GC_LIST_LOST));
}

#[test]
fn a_tenure_with_an_absent_list_is_lost_because_the_daemon_says_so() {
    // The same rule decides in the store: replacing an absent list after a
    // tenure writes the marker, so fsck calling it lost is not a guess.
    let f = dead();
    record_tenure(&f);
    std::fs::remove_file(f.built.dir.join("state/gc/condemned")).expect("remove the list");
    let r = f.check(&with_local(&f));
    let got: Vec<_> = r.with_code(code::GC_LIST_LOST).collect();
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    {
        let vol = f.built.open_store();
        assert!(!vol.list_lost().expect("marker"));
        let empty = CondemnedList::default().to_file().expect("empty list");
        vol.store_condemned(&empty).expect("the daemon's write");
        assert!(
            vol.list_lost().expect("marker"),
            "the store marks the same state lost"
        );
    }
}

#[test]
fn a_list_the_gc_decoder_rejects_is_lost_like_the_engine_says() {
    // The engine's open treats an envelope the GC decoder rejects as lost
    // (`the_open_agrees_with_the_shared_lost_rule`, shape 3); fsck must say
    // the same, with no marker and no tenure record, or an operator reads a
    // clean report for a list the daemon distrusts.
    let f = dead();
    let rejected = lunix_format::gcfile::Condemned {
        body_ver: 1,
        body: b"x".to_vec(),
    };
    assert!(
        CondemnedList::from_file(&rejected).is_none(),
        "the GC decoder rejects this body"
    );
    {
        let vol = f.built.open_store();
        vol.store_condemned(&rejected).expect("an envelope store");
    }
    assert!(!f.built.dir.join("state/gc/tenure").exists(), "no tenure");
    let r = f.check(&with_local(&f));
    assert_eq!(
        r.with_code(code::GC_LIST_LOST).count(),
        1,
        "{}",
        r.render_text()
    );
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
}

#[test]
fn a_hand_filled_condemned_set_does_not_attribute_over_an_absent_list() {
    // N3: only a decoded local list is evidence.
    let f = dead();
    let id = first_segment(&f);
    f.delete(&f.seg(id));
    std::fs::remove_file(f.built.dir.join("state/gc/condemned")).expect("remove the list");
    let mut o = with_local(&f);
    o.condemned.insert(id);
    let r = f.check(&o);
    assert!(
        !r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert_eq!(about(&r, code::BUCKET_MISSING_OBJECT, &f.seg(id)).len(), 1);
}

// ---------------------------------------------------------------------------
// S1: packs and older FULLs' runs are attributed too.

fn first_pack(f: &BucketFix) -> ObjId {
    *f.built
        .known
        .packs
        .first()
        .expect("the fixture has a map pack")
}

#[test]
fn a_pack_deleted_with_a_delete_line_is_referenced_deleted() {
    let f = dead();
    let id = first_pack(&f);
    f.put_evidence(1, &evidence_of("delete", "pack", id));
    f.delete(&f.pack(id));
    let r = f.check(&f.opts());
    let got = about(&r, code::BUCKET_REFERENCED_DELETED, &f.pack(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("GC deleted it"),
        "{}",
        got[0].message
    );
    assert!(about(&r, code::MAP_NODE_MISSING, &f.pack(id)).is_empty());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    // Without the line the same loss stays what it is.
    f.put_evidence(
        1,
        &evidence_of("delete", "pack", ObjId::new(0, 0x77).expect("id")),
    );
    let r = f.check(&f.opts());
    assert!(
        !r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert!(
        r.findings.iter().any(|x| x.object == f.pack(id)),
        "{}",
        r.render_text()
    );
    assert_eq!(r.exit_code(), 2);
}

#[test]
fn a_listed_pack_with_a_corrupt_footer_is_damage_not_a_deletion() {
    let f = dead();
    let id = first_pack(&f);
    f.put_evidence(1, &evidence_of("delete", "pack", id));
    let len = f.get(&f.pack(id)).len();
    f.flip(&f.pack(id), len - 10);
    assert!(f.exists(&f.pack(id)), "the pack is listed");
    let r = f.check(&f.opts());
    assert!(
        r.findings.iter().any(|x| x.object == f.pack(id)),
        "the damage is reported: {}",
        r.render_text()
    );
    assert!(
        !r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

#[test]
fn an_older_fulls_run_deleted_with_a_delete_line_is_referenced_deleted() {
    let f = dead();
    let oldest = f.built.known.runs[0];
    let rel = lunix_format::paths::index_run(oldest);
    f.put_evidence(1, &evidence_of("delete", "run", oldest));
    f.delete(&rel);
    let r = f.check(&f.opts());
    let got = about(&r, code::BUCKET_REFERENCED_DELETED, &rel);
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        got[0].message.contains("named by retained FULL 1;"),
        "the loss keeps the FULL that names it: {}",
        got[0].message
    );
    assert!(about(&r, code::BUCKET_MISSING_OBJECT, &rel).is_empty());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

// ---------------------------------------------------------------------------
// S2: the local copy is byte-identical to the bucket object, in every mode.

#[test]
fn a_clean_bucket_with_its_local_copy_is_exit_0_in_every_crypto_mode() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&Spec::new(mode, 16 * 1024));
        let k = &f.built.known;
        assert!(
            !k.segments.is_empty() && !k.packs.is_empty() && !k.runs.is_empty(),
            "{}: segments, packs and runs are all compared",
            mode_name(mode)
        );
        for id in &k.packs {
            assert!(
                f.built.dir.join(f.built.pack_rel(*id)).is_file(),
                "{}: the pack has a local copy",
                mode_name(mode)
            );
        }
        for id in &k.runs {
            assert!(
                f.built
                    .dir
                    .join(lunix_format::paths::local::index_run(*id))
                    .is_file(),
                "{}: the run has a local copy",
                mode_name(mode)
            );
        }
        let r = f.check(&with_local(&f));
        assert_eq!(r.exit_code(), 0, "{}: {}", mode_name(mode), r.render_text());
        assert!(!r.has(code::BUCKET_SIZE_DIFFERS_LOCAL));
    }
}

#[test]
fn a_pack_and_a_run_whose_local_size_differs_are_errors() {
    let f = dead();
    let pack = first_pack(&f);
    let run = f.built.known.runs[0];
    let o = with_local(&f);
    let pack_rel = f.built.pack_rel(pack);
    let len = f.built.read(&pack_rel).len();
    f.built.truncate(&pack_rel, len - 1);
    let r = f.check(&o);
    let got = about(&r, code::BUCKET_SIZE_DIFFERS_LOCAL, &f.pack(pack));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);

    f.built.write(&pack_rel, &f.get(&f.pack(pack)));
    let run_rel = lunix_format::paths::local::index_run(run);
    let len = f.built.read(&run_rel).len();
    f.built.truncate(&run_rel, len - 1);
    let r = f.check(&o);
    let got = about(
        &r,
        code::BUCKET_SIZE_DIFFERS_LOCAL,
        &lunix_format::paths::index_run(run),
    );
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert_eq!(r.exit_code(), 2);
}

// ---------------------------------------------------------------------------
// S3: the owner's GC race before `settle` stays a warning with a delete line.

/// FULL `tip + 1`: the tip FULL again with `chain_floor` raised to the tip,
/// so the oldest retained FULL drops out of the retained set (what a GC
/// of the live owner leaves).
fn next_full(f: &BucketFix) -> Vec<u8> {
    let tip = f.built.known.tip;
    let codec = f.built.crypto.meta();
    let tip_bytes = f.get(&f.commit(tip));
    let Commit::Full(mut full) = codec
        .open_commit(CommitSeq(tip), &tip_bytes)
        .expect("open the tip")
    else {
        panic!("the fixture's tip is a FULL");
    };
    full.common = CommonHeader {
        kind: CommitKind::Full,
        commit_seq: CommitSeq(tip + 1),
        epoch: Epoch(0),
        parent_hash: codec.object_hash(&tip_bytes),
        created_at: TimeMs(full.common.created_at.0 + 1000),
    };
    full.chain_floor = CommitSeq(tip);
    full.new_segments = Vec::new();
    codec.seal_commit(&Commit::Full(full)).expect("seal").bytes
}

fn churn_spec() -> Spec {
    let mut s = Spec::new(CryptoMode::Integrity, 16 * 1024);
    s.chunks = 1024;
    s.blobs = 700;
    s.per_commit = 40;
    s.commits = 3;
    s.segment_target = 16 * 1024;
    s
}

#[test]
fn a_live_owners_race_with_a_delete_line_stays_a_warning_end_to_end() {
    let f = BucketFix::new(&churn_spec());
    let next = f.commit(f.built.known.tip + 1);
    let sealed = next_full(&f);

    // Which segment does only the oldest FULL name? The ones that are
    // orphans once the next FULL stands.
    f.put(&next, sealed.clone());
    let r = f.check(&f.opts());
    let gone: Vec<ObjId> = f
        .built
        .known
        .segments
        .iter()
        .copied()
        .filter(|id| about(&r, code::BUCKET_ORPHAN, &f.seg(*id)).len() == 1)
        .collect();
    assert!(
        !gone.is_empty(),
        "a segment only the dropped FULL names: {}",
        r.render_text()
    );
    let id = gone[0];
    f.delete(&next);
    let r = f.check(&f.opts());
    assert_eq!(
        r.exit_code(),
        0,
        "control, before the race: {}",
        r.render_text()
    );

    // The race: round 1 (tip T) meets a 404, the owner's GC advances the tip
    // and deletes the object (its `delete` line is in the evidence).
    f.put_evidence(1, &evidence_line("delete", id));
    let r = f.check_between_rounds(
        &f.opts(),
        &next,
        |h| {
            h.script(
                Select::AnyGet,
                &format!("segments/{:016x}", id.raw()),
                Calls::First(1),
                Fault::Status(404),
            );
        },
        |f| {
            f.delete(&f.seg(id));
            f.put(&f.commit(f.built.known.tip + 1), sealed.clone());
        },
    );
    assert_eq!(r.tip, Some(f.built.known.tip + 1), "round 2 read at T+1");
    let got = about(&r, code::BUCKET_LIVE_RACE, &f.seg(id));
    assert_eq!(got.len(), 1, "{}", r.render_text());
    assert!(
        !r.has(code::BUCKET_REFERENCED_DELETED),
        "{}",
        r.render_text()
    );
    assert!(!r.has(code::BUCKET_MISSING_OBJECT), "{}", r.render_text());
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
}

// ---------------------------------------------------------------------------
// S4: the older FULLs' run membership against the real GC's retention.

#[test]
fn bucket_after_the_real_gc_with_retain_last_2_has_no_error_and_only_allowed_warnings() {
    // Every run of every retained FULL survives the real GC and its index
    // rebuild, so the membership check raises no false error on a volume GC
    // has been through. A fourth commit makes whole segments dead.
    let mut spec = churn_spec();
    spec.commits = 4;
    assert_eq!(spec.retain_last, 2);
    let built = build(&spec);
    let before = list(&built.dir, "segments").len();
    let repaired = built.fsck(&lunix_fsck::Options {
        repair: true,
        gc: true,
        ..built.opts()
    });
    assert!(
        repaired.repairs.iter().any(|a| a.action == "gc"),
        "the real GC ran:\n{}",
        repaired.render_text()
    );
    assert!(
        list(&built.dir, "segments").len() < before,
        "GC deleted segments"
    );
    // A released lease: no race excuses anything.
    let f = BucketFix::from_built(built, 1, 1, true);
    assert!(!list(&f.built.dir, "gc").is_empty(), "GC wrote evidence");
    let mut o = f.opts();
    o.retain_last = 2;
    o.read_local(&f.built.dir).expect("local state");
    let r = f.check(&o);
    let allowed = [code::BUCKET_ORPHAN, code::NO_FLOOR];
    let outside: Vec<_> = r
        .findings
        .iter()
        .filter(|x| !allowed.contains(&x.code))
        .map(|x| format!("{} {}", x.code, x.object))
        .collect();
    assert!(outside.is_empty(), "{outside:?}\n{}", r.render_text());
    assert!(r.exit_code() <= 1, "{}", r.render_text());
}
