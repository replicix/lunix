//! Tamper matrix on a bucket image: every case is detected with its expected
//! finding code and exit 2 (the orphan is a warning, exit 1: GC's leftovers
//! are a cost, never an error). The lease is released in these cases, so no
//! owner's GC can be blamed (see `bucket_live.rs` for a live volume).

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use bucketfix::BucketFix;
use common::*;
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, CryptoMode, ObjId};
use lunix_fsck::code;
use lunix_fsck::Report;

fn spec(mode: CryptoMode) -> Spec {
    Spec::new(mode, 16 * 1024)
}

fn must_have(r: &Report, c: &str) {
    assert!(r.has(c), "expected {c}:\n{}", r.render_text());
}

fn exit2(r: &Report) {
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
}

/// The first segment of the volume: its extents start at offset 0.
fn first_segment(f: &BucketFix) -> ObjId {
    *f.built.known.segments.first().expect("a segment")
}

#[test]
fn bucket_deleted_segment() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&spec(mode));
        assert_eq!(f.check(&f.opts()).exit_code(), 0, "control: clean first");
        f.delete(&f.seg(first_segment(&f)));
        let r = f.check(&f.opts());
        must_have(&r, code::BUCKET_MISSING_OBJECT);
        exit2(&r);
    }
}

#[test]
fn bucket_truncated_segment() {
    for mode in ALL_MODES {
        // Cut into the trailer: the footer cannot be found.
        let f = BucketFix::dead(&spec(mode));
        let id = first_segment(&f);
        let len = f.get(&f.seg(id)).len();
        f.truncate(&f.seg(id), len - 10);
        let r = f.check(&f.opts());
        must_have(&r, code::CONTAINER_TRAILER);
        exit2(&r);
        // Cut into the extents: an entry needs more than the object holds.
        let f = BucketFix::dead(&spec(mode));
        let len = f.get(&f.seg(id)).len();
        f.truncate(&f.seg(id), len / 2);
        let r = f.check(&f.opts());
        must_have(&r, code::BUCKET_SIZE_MISMATCH);
        exit2(&r);
    }
}

#[test]
fn bucket_flipped_extent_deep() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&spec(mode));
        let id = first_segment(&f);
        let at = f.built.ovh() + 4;
        f.flip(&f.seg(id), at);
        let shallow = f.check(&f.opts());
        assert_eq!(
            shallow.exit_code(),
            0,
            "without --deep the footer still verifies:\n{}",
            shallow.render_text()
        );
        let r = f.check(&f.deep());
        must_have(&r, code::EXTENT_AUTH);
        must_have(&r, code::SEG_HASH);
        exit2(&r);
    }
}

#[test]
fn bucket_flipped_footer() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&spec(mode));
        let id = first_segment(&f);
        let obj = f.get(&f.seg(id));
        let tail = &obj[obj.len() - 64..];
        let footer_off = u64::from_le_bytes(tail[0..8].try_into().expect("8 bytes"));
        f.flip(&f.seg(id), usize::try_from(footer_off).expect("off") + 20);
        let r = f.check(&f.opts());
        // Plain volumes check a CRC only: the same flip is a corrupt footer.
        assert!(
            r.has(code::FOOTER_AUTH) || r.has(code::FOOTER_CORRUPT),
            "{}",
            r.render_text()
        );
        if mode != CryptoMode::Plain {
            must_have(&r, code::FOOTER_AUTH);
        }
        exit2(&r);
    }
}

#[test]
fn bucket_swapped_extents_deep() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&spec(mode));
        // Two extents of equal length in one segment, with different ids.
        let (seg, a, b) = f
            .built
            .known
            .segments
            .iter()
            .find_map(|&id| {
                let foot = f.footer_of(id);
                let e = &foot.body.entries;
                for i in 0..e.len() {
                    for j in i + 1..e.len() {
                        if e[i].clen == e[j].clen && e[i].chunk_id != e[j].chunk_id {
                            return Some((id, e[i].off as usize, e[j].off as usize));
                        }
                    }
                }
                None
            })
            .expect("a segment with two extents of one length");
        let len = f.built.ovh()
            + f.footer_of(seg)
                .body
                .entries
                .iter()
                .find(|e| e.off as usize == a)
                .map(|e| e.clen as usize)
                .expect("entry");
        let mut bytes = f.get(&f.seg(seg));
        let first = bytes[a..a + len].to_vec();
        let second = bytes[b..b + len].to_vec();
        bytes[a..a + len].copy_from_slice(&second);
        bytes[b..b + len].copy_from_slice(&first);
        f.put(&f.seg(seg), bytes);
        assert_eq!(
            f.check(&f.opts()).exit_code(),
            0,
            "the footer alone cannot see a swap"
        );
        let r = f.check(&f.deep());
        assert!(
            r.has(code::FOOTER_ENTRIES) || r.has(code::EXTENT_ID) || r.has(code::EXTENT_AUTH),
            "{}",
            r.render_text()
        );
        must_have(&r, code::SEG_HASH);
        exit2(&r);
    }
}

#[test]
fn bucket_old_commit_replayed_as_tip() {
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let tip = f.built.known.tip;
    f.delete(&f.commit(tip));
    // No floor: the older chain is self-consistent and no error remains; what
    // only the dropped commit named is now unnamed (warnings) and a notice
    // says that nothing could have detected the rollback.
    let r = f.check(&f.opts());
    assert!(r.exit_code() <= 1, "{}", r.render_text());
    must_have(&r, code::NO_FLOOR);
    assert_eq!(r.tip, Some(tip - 1));
    // With the floor of a local copy that saw the real tip: rollback.
    let mut o = f.opts();
    o.floor = Some(RollbackFloor {
        max_commit_seq: CommitSeq(tip),
        tip_hash: f.built.known.tip_hash,
    });
    let r = f.check(&o);
    must_have(&r, code::ROLLBACK);
    exit2(&r);
}

#[test]
fn bucket_spliced_chains() {
    // Plain volumes authenticate by checksum alone, so a commit of another
    // chain of the same volume authenticates and only the links give it away.
    let f = BucketFix::dead(&spec(CryptoMode::Plain));
    let mut other_spec = spec(CryptoMode::Plain);
    other_spec.blobs = 300;
    other_spec.per_commit = 300;
    let other = build(&other_spec);
    let tip = f.built.known.tip;
    assert_eq!(other.known.tip, tip);
    assert_ne!(other.known.tip_hash, f.built.known.tip_hash);
    f.put(&f.commit(tip), other.read(&other.commit_rel(tip)));
    let r = f.check(&f.opts());
    must_have(&r, code::CHAIN_BROKEN);
    exit2(&r);
}

#[test]
fn bucket_extra_object_orphan() {
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let id = ObjId::new(0, 987_654).expect("id");
    f.put(&f.seg(id), vec![0u8; 100]);
    let r = f.check(&f.opts());
    must_have(&r, code::BUCKET_ORPHAN);
    assert_eq!(
        r.exit_code(),
        1,
        "an orphan is a warning:\n{}",
        r.render_text()
    );
    assert_eq!(r.counts.get(code::BUCKET_ORPHAN), Some(&1));
    // After a takeover the object's epoch is below the chain's.
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    f.append_epoch(2);
    f.put(&f.seg(id), vec![0u8; 100]);
    f.put_lease(2, 1, true);
    let r = f.check(&f.opts());
    let orphan = r.with_code(code::BUCKET_ORPHAN).next().expect("orphan");
    assert!(orphan.message.contains("past owner"), "{}", orphan.message);
    // The local GC condemned it: an expected leftover, nothing is reported.
    let mut o = f.opts();
    o.condemned.insert(id);
    let r = f.check(&o);
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
}

#[test]
fn bucket_stale_lease_replay() {
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    f.append_epoch(2);
    // A lease of epoch 1 replayed over a chain that has seen epoch 2.
    f.put_lease(1, u64::MAX / 2, false);
    let r = f.check(&f.opts());
    must_have(&r, code::LEASE_STALE);
    exit2(&r);
    // Its successor is fine.
    f.put_lease(2, u64::MAX / 2, false);
    let r = f.check(&f.opts());
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
}

#[test]
fn bucket_missing_commit_in_window_gap() {
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let tip = f.built.known.tip;
    // The window is [chain_floor .. tip]: take its bottom commit away.
    f.delete(&f.commit(tip - 1));
    let r = f.check(&f.opts());
    must_have(&r, code::COMMIT_MISSING);
    exit2(&r);
}

#[test]
fn bucket_garbage_in_gc_evidence_and_runs() {
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    f.put("gc/0000000000000001", vec![1, 2, 3]);
    let r = f.check(&f.opts());
    must_have(&r, code::BUCKET_EVIDENCE);
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let tip = f.built.known.tip;
    let tip_bytes = f.get(&f.commit(tip));
    let lunix_format::commit::Commit::Full(full) = lunix_iface::crypto::CommitCodec::open_commit(
        &**f.built.crypto.meta(),
        CommitSeq(tip),
        &tip_bytes,
    )
    .expect("tip") else {
        panic!("the tip is a FULL");
    };
    let run = *full
        .index_packs
        .first()
        .expect("the tip's FULL names a run");
    let name = lunix_format::paths::index_run(run);
    f.flip(&name, 20);
    let r = f.check(&f.opts());
    must_have(&r, code::BUCKET_RUN);
    exit2(&r);
}

/// The root node of FULL `seq` lives in a pack no younger root shares: damage
/// there is found only by a walk that starts from that root.
fn flip_root_node(f: &BucketFix, seq: u64) -> ObjId {
    let bytes = f.get(&f.commit(seq));
    let lunix_format::commit::Commit::Full(full) = lunix_iface::crypto::CommitCodec::open_commit(
        &**f.built.crypto.meta(),
        CommitSeq(seq),
        &bytes,
    )
    .expect("commit") else {
        panic!("commit {seq} is a FULL");
    };
    let pack = full.map_root.pack.expect("a root pack");
    f.flip(
        &f.pack(pack),
        full.map_root.off as usize + f.built.ovh() + 2,
    );
    pack
}

#[test]
fn bucket_walk_reaches_every_retained_root() {
    let tip = BucketFix::dead(&spec(CryptoMode::Encrypted))
        .built
        .known
        .tip;
    // tip - 1 is in the window above chain_floor; tip - 2 is below it and
    // kept by GC's retained set.
    for seq in [tip, tip - 1, tip - 2] {
        let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
        assert_eq!(f.check(&f.opts()).exit_code(), 0, "control for {seq}");
        flip_root_node(&f, seq);
        let r = f.check(&f.opts());
        assert!(
            r.has(code::MAP_NODE_AUTH) || r.has(code::MAP_NODE_ID) || r.has(code::MAP_NODE_HASH),
            "root of commit {seq}:\n{}",
            r.render_text()
        );
        exit2(&r);
    }
}

#[test]
fn bucket_retained_full_below_chain_floor_lost_or_spliced() {
    // GC keeps the FULLs below chain_floor: the commit of tip - 2 is a root
    // the walk must not lose without a word.
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let tip = f.built.known.tip;
    assert_eq!(f.check(&f.opts()).exit_code(), 0, "control: clean first");
    f.delete(&f.commit(tip - 2));
    let r = f.check(&f.opts());
    must_have(&r, code::COMMIT_MISSING);
    exit2(&r);
    // A commit of another chain of the volume in its place does not link.
    let f = BucketFix::dead(&spec(CryptoMode::Plain));
    let mut other_spec = spec(CryptoMode::Plain);
    other_spec.blobs = 300;
    other_spec.per_commit = 300;
    let other = build(&other_spec);
    f.put(&f.commit(tip - 2), other.read(&other.commit_rel(tip - 2)));
    let r = f.check(&f.opts());
    must_have(&r, code::CHAIN_BROKEN);
    exit2(&r);
}

#[test]
fn bucket_retained_full_below_chain_floor_tampered_is_an_error() {
    // A retained FULL below chain_floor is a GC root like one above it: a
    // flipped byte is `commit_auth`, not the warning of an unretained leftover.
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let tip = f.built.known.tip;
    assert_eq!(f.check(&f.opts()).exit_code(), 0, "control: clean first");
    let name = f.commit(tip - 2);
    let obj = f.get(&name);
    f.flip(&name, obj.len() / 2);
    let r = f.check(&f.opts());
    must_have(&r, code::COMMIT_AUTH);
    assert!(!r.has(code::COMMIT_BELOW_FLOOR), "{}", r.render_text());
    exit2(&r);
}

#[test]
fn bucket_unreadable_history_below_the_window_is_not_judged() {
    // retain_last 3 reaches below chain_floor: a commit there that cannot be
    // read is not the end of history, and the floor is then not judged.
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let tip = f.built.known.tip;
    let mut o = f.opts();
    o.retain_last = 3;
    let control = f.check(&o);
    must_have(&control, code::CHAIN_FLOOR);
    let r = f.check_with(&o, |h| {
        h.script(
            lunix_s3fault::Select::AnyGet,
            &f.commit(tip - 2),
            lunix_s3fault::Calls::Every,
            lunix_s3fault::Fault::Status(403),
        );
    });
    must_have(&r, code::IO);
    assert!(!r.has(code::CHAIN_FLOOR), "{}", r.render_text());
    assert!(
        r.uncovered
            .iter()
            .any(|u| u.contains("chain_floor against retain_last")),
        "{:?}",
        r.uncovered
    );
    exit2(&r);
}

#[test]
fn bucket_deleted_map_pack_and_index_run() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&spec(mode));
        let pack = *f.built.known.packs.first().expect("a map pack");
        f.delete(&f.pack(pack));
        let r = f.check(&f.opts());
        must_have(&r, code::MAP_NODE_MISSING);
        exit2(&r);
        let f = BucketFix::dead(&spec(mode));
        let tip = f.built.known.tip;
        let tip_bytes = f.get(&f.commit(tip));
        let lunix_format::commit::Commit::Full(full) =
            lunix_iface::crypto::CommitCodec::open_commit(
                &**f.built.crypto.meta(),
                CommitSeq(tip),
                &tip_bytes,
            )
            .expect("tip")
        else {
            panic!("the tip is a FULL");
        };
        let run = *full.index_packs.first().expect("the tip names a run");
        f.delete(&lunix_format::paths::index_run(run));
        let r = f.check(&f.opts());
        must_have(&r, code::BUCKET_MISSING_OBJECT);
        exit2(&r);
    }
}

#[test]
fn bucket_flipped_pack_footer() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&spec(mode));
        let pack = *f.built.known.packs.first().expect("a map pack");
        let obj = f.get(&f.pack(pack));
        let tail = &obj[obj.len() - 64..];
        let footer_off = u64::from_le_bytes(tail[0..8].try_into().expect("8 bytes"));
        f.flip(
            &f.pack(pack),
            usize::try_from(footer_off).expect("off") + 20,
        );
        let r = f.check(&f.opts());
        assert!(
            r.has(code::FOOTER_AUTH) || r.has(code::FOOTER_CORRUPT),
            "{}",
            r.render_text()
        );
        exit2(&r);
    }
}

#[test]
fn bucket_run_trailer_reserved_bytes_are_checked() {
    // The trailer is not covered by run_hash: a flip in its reserved bytes
    // is found by the trailer's own checks.
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let tip = f.built.known.tip;
    let tip_bytes = f.get(&f.commit(tip));
    let lunix_format::commit::Commit::Full(full) = lunix_iface::crypto::CommitCodec::open_commit(
        &**f.built.crypto.meta(),
        CommitSeq(tip),
        &tip_bytes,
    )
    .expect("tip") else {
        panic!("the tip is a FULL");
    };
    let run = *full.index_packs.first().expect("the tip names a run");
    let name = lunix_format::paths::index_run(run);
    assert_eq!(f.check(&f.opts()).exit_code(), 0, "control");
    let len = f.get(&name).len();
    f.flip(&name, len - 7);
    let r = f.check(&f.opts());
    must_have(&r, code::BUCKET_RUN);
    exit2(&r);
}

#[test]
fn bucket_evidence_condemned_ids_are_expected_leftovers() {
    let f = BucketFix::dead(&spec(CryptoMode::Encrypted));
    let id = ObjId::new(0, 987_654).expect("id");
    f.put(&f.seg(id), vec![0u8; 100]);
    let line = |action: &str| {
        format!(
            "{{\"time\":1,\"action\":\"{action}\",\"kind\":\"segment\",\"id\":\"{:016x}\",\"bytes\":100,\"reason\":\"unreferenced\"}}\n",
            id.raw()
        )
    };
    f.put_evidence(1, &line("condemn"));
    let r = f.check(&f.opts());
    assert_eq!(r.exit_code(), 0, "{}", r.render_text());
    assert!(!r.has(code::BUCKET_ORPHAN));
    // A later pass un-condemned it: it is an orphan again.
    f.put_evidence(2, &line("uncondemn"));
    let r = f.check(&f.opts());
    must_have(&r, code::BUCKET_ORPHAN);
    assert_eq!(r.exit_code(), 1, "{}", r.render_text());
}
