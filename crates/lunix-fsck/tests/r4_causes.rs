//! R4's walk below `chain_floor` (M5 review M2): each cause the shared walk
//! reports keeps fsck's phase 1 finding. Every cause but a hash mismatch is
//! `FORK_UNVERIFIABLE`; only a hash mismatch at the floor's height is `FORK`.

mod common;

use common::*;
use lunix_format::commit::Commit;
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_fsck::code;
use lunix_iface::crypto::CommitCodec;

fn small(mode: CryptoMode) -> Built {
    let mut s = Spec::new(mode, 16 * 1024);
    s.chunks = 4096;
    s.blobs = 300;
    s.per_commit = 300;
    build(&s)
}

fn modes() -> [CryptoMode; 3] {
    [
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
        CryptoMode::Plain,
    ]
}

/// The floor is the genesis commit with a hash the chain does not have, so a
/// walk that completes is a `Fork`; every other outcome is the walk failing.
fn floor_at_genesis(b: &Built) {
    set_floor(
        b,
        Some(RollbackFloor {
            max_commit_seq: CommitSeq(0),
            tip_hash: [9; 32],
        }),
    );
}

fn run(b: &Built) -> lunix_fsck::Report {
    let r = b.fsck(&b.opts());
    assert_eq!(r.exit_code(), 2, "{}", r.render_text());
    r
}

#[test]
fn a_hash_mismatch_at_the_floor_is_fork() {
    for mode in modes() {
        let b = small(mode);
        floor_at_genesis(&b);
        let r = run(&b);
        assert!(
            r.has(code::FORK) && !r.has(code::FORK_UNVERIFIABLE),
            "{}",
            r.render_text()
        );
    }
}

#[test]
fn a_missing_commit_on_the_walk_is_unverifiable() {
    for mode in modes() {
        let b = small(mode);
        floor_at_genesis(&b);
        std::fs::remove_file(b.path(&b.commit_rel(1))).expect("remove");
        let r = run(&b);
        assert!(
            r.has(code::FORK_UNVERIFIABLE) && !r.has(code::FORK),
            "{}",
            r.render_text()
        );
    }
}

#[test]
fn a_commit_that_does_not_authenticate_on_the_walk_is_unverifiable_in_fsck() {
    for mode in modes() {
        let b = small(mode);
        floor_at_genesis(&b);
        let rel = b.commit_rel(1);
        let at = b.read(&rel).len() - 1;
        b.flip(&rel, at);
        let r = run(&b);
        assert!(
            r.has(code::FORK_UNVERIFIABLE) && !r.has(code::FORK),
            "{}",
            r.render_text()
        );
    }
}

#[test]
fn an_authentic_commit_that_does_not_link_is_unverifiable_in_fsck() {
    for mode in modes() {
        let b = small(mode);
        floor_at_genesis(&b);
        let rel = b.commit_rel(1);
        let meta = b.crypto.meta();
        let Commit::Full(mut f) = meta
            .open_commit(CommitSeq(1), &b.read(&rel))
            .expect("commit 1")
        else {
            panic!("commit 1 is a FULL")
        };
        f.common.parent_hash = [0xee; 32];
        let sealed = meta.seal_commit(&Commit::Full(f)).expect("seal");
        b.write(&rel, &sealed.bytes);
        let r = run(&b);
        assert!(
            r.has(code::FORK_UNVERIFIABLE) && !r.has(code::FORK),
            "{}",
            r.render_text()
        );
    }
}

#[test]
fn a_commit_that_cannot_be_read_on_the_walk_is_unverifiable_in_fsck() {
    for mode in modes() {
        let b = small(mode);
        floor_at_genesis(&b);
        // A directory where the commit file belongs: the read fails with a host error.
        let path = b.path(&b.commit_rel(1));
        std::fs::remove_file(&path).expect("remove");
        std::fs::create_dir(&path).expect("directory in its place");
        let r = run(&b);
        assert!(
            r.has(code::FORK_UNVERIFIABLE) && !r.has(code::FORK),
            "{}",
            r.render_text()
        );
    }
}
