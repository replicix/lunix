//! `--rebuild-index` on volumes that came from a bucket (M13 review S5): it
//! would rebuild from local footers only, call a partial index whole, and the
//! next FULL would name only the rebuilt runs.

mod common;

use common::*;
use lunix_format::commit::{
    Backend, BackendRole, BackendState, Commit, CommitKind, CommonHeader, ConfigCommit,
};
use lunix_format::{CommitSeq, CryptoMode, Epoch, ObjId, TimeMs};
use lunix_fsck::{code, Options};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::CommitStore;
use lunix_index::LsmIndex;

fn built() -> Built {
    let mut s = Spec::new(CryptoMode::Integrity, 16 * 1024);
    s.chunks = 2048;
    s.blobs = 100;
    s.per_commit = 100;
    build(&s)
}

fn rebuild(b: &Built) -> Options {
    Options {
        repair: true,
        rebuild_index: true,
        ..b.opts()
    }
}

fn open_index(b: &Built) -> LsmIndex {
    let store = b.open_store();
    LsmIndex::open(
        &b.dir,
        lunix_iface::store::VolumeDir::ids(&store),
        b.desc.id_len,
    )
    .expect("open index")
}

/// A CONFIG that names a backend at `tip + 1`.
fn put_backend_config(b: &Built) {
    let store = b.open_store();
    let codec = b.crypto.meta();
    let tip = CommitSeq(b.known.tip);
    let tip_bytes = store.get(tip).expect("tip");
    let seq = CommitSeq(tip.0 + 1);
    let config = Commit::Config(ConfigCommit {
        common: CommonHeader {
            kind: CommitKind::Config,
            commit_seq: seq,
            epoch: Epoch(0),
            parent_hash: codec.object_hash(&tip_bytes),
            created_at: TimeMs(CREATED_AT + seq.0 * 1000),
        },
        config_version: 1,
        detached: false,
        authority: "b1".into(),
        policy_ver: 0,
        backends: vec![Backend {
            id: "b1".into(),
            url: "s3://test/bucket".into(),
            role: BackendRole::Authority,
            state: BackendState::InSync,
            since_seq: seq,
        }],
        policy: Vec::new(),
    });
    let sealed = codec.seal_commit(&config).expect("seal");
    store.put(seq, &sealed.bytes).expect("put");
}

#[test]
fn rebuild_index_refuses_when_a_config_names_a_backend() {
    let b = built();
    put_backend_config(&b);
    let before = b.read("index/manifest");
    let r = b.fsck(&rebuild(&b));
    assert!(r.has(code::REPAIR_REFUSED), "{}", r.render_text());
    assert!(
        r.render_text()
            .contains("the index repairs itself from the chain"),
        "{}",
        r.render_text()
    );
    assert_eq!(
        b.read("index/manifest"),
        before,
        "the index was not touched"
    );
}

#[test]
fn rebuild_index_refuses_a_lazy_index() {
    let b = built();
    drop(open_index(&b));
    // The volume's own runs are replaced by a lazy state: runs to fetch.
    open_index(&b)
        .replace_pending(&[ObjId::new(0, 3).expect("run")], &[])
        .expect("lazy");
    let before = b.read("index/manifest");
    let r = b.fsck(&rebuild(&b));
    assert!(r.has(code::REPAIR_REFUSED), "{}", r.render_text());
    assert_eq!(b.read("index/manifest"), before);
    assert_eq!(open_index(&b).mode(), IndexMode::Lazy);
}

#[test]
fn rebuild_index_repairs_a_lost_local_volume() {
    // A plain volume whose manifest was damaged: the rebuild still works (the
    // open's doubt is cleared by catch_up first).
    let b = built();
    b.flip("index/manifest", 30);
    let r = b.fsck(&rebuild(&b));
    assert!(
        r.repairs.iter().any(|a| a.action == "rebuild_index"),
        "{}",
        r.render_text()
    );
    assert!(!open_index(&b).lost_state());
}
