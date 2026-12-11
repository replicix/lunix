//! M14 run F2: zombies on the real publisher and the real engine.
//!
//! * `zombie_publisher_stops_at_epoch_slot`: a zombie's publisher cannot
//!   publish past the EPOCH slot of its successor (R9, review 21 R-2).
//! * `retain_floor_monotone_assumption`: the engine never writes a FULL whose
//!   `chain_floor` is below an earlier FULL's (`coord.rs`, `chain_floor_for`),
//!   which is what lets the bucket's commit deletes rest on the floors they
//!   read.

mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
mod lease_common;
mod publish_common;

#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/reconcile.rs"]
mod fx;
#[path = "import_common/attach.rs"]
mod host;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/real.rs"]
mod real;

use std::sync::Arc;

use lunix_format::commit::{Commit, CommitKind, CommonHeader, EpochCommit};
use lunix_format::{CommitSeq, CryptoMode, Epoch, TimeMs};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_sync::publish::PublishState;
use publish_common::*;
use real::Origin;

/// The successor's EPOCH commit at `parent + 1`: a child of the bucket's
/// commit `parent`, of lease epoch `epoch`.
fn successor_epoch(w: &World, parent: u64, epoch: u64) -> Vec<u8> {
    let pb = w.rig.env.stored(parent).expect("parent on the bucket");
    let pc = w
        .codec()
        .open_commit(CommitSeq(parent), &pb)
        .expect("opens");
    let e = Commit::Epoch(EpochCommit {
        common: CommonHeader {
            kind: CommitKind::Epoch,
            commit_seq: CommitSeq(parent + 1),
            epoch: Epoch(epoch),
            parent_hash: w.codec().object_hash(&pb),
            created_at: TimeMs(pc.common().created_at.0 + 7),
        },
        claim_nonce: [0xa5; 16],
        authority: None,
    });
    w.codec().seal_commit(&e).expect("seal").bytes
}

fn commit_seqs(keys: &std::collections::HashSet<String>) -> Vec<u64> {
    let mut v: Vec<u64> = keys
        .iter()
        .filter_map(|k| k.rsplit_once("commits/"))
        .filter_map(|(_, n)| u64::from_str_radix(n, 16).ok())
        .collect();
    v.sort_unstable();
    v
}

/// R9 and review 21 R-2: the successor's EPOCH commit is the first commit
/// above the zombie's confirmed tip. The zombie's next FULL meets it in its
/// slot, the publisher is fenced and stops for good: nothing of the zombie
/// lands above the slot, the successor's EPOCH is untouched, and no commit of
/// the zombie names anything a root of the successor reads.
#[test]
fn zombie_publisher_stops_at_epoch_slot() {
    for mode in [CryptoMode::Integrity, CryptoMode::Plain] {
        let mut w = World::new(mode, 16_384);
        // The claim is not needed: the test drives the publisher the attach started.
        let _claimed = w.attach_live();
        let e = w.epoch();
        let epoch_bytes = successor_epoch(&w, 4, e + 1);
        {
            let (_h, b) = w.rig.env.other_backend("successor");
            chain_common::Env::put_with(&b, 5, &epoch_bytes);
        }
        let before = commit_seqs(&w.bucket_keys());
        assert!(
            before.contains(&5),
            "state exists: the EPOCH is in its slot"
        );
        let _s = w.feed(Feed::default());
        w.wait_state("fenced", |st| *st == PublishState::Fenced);
        assert_eq!(w.auth().fence(), FenceState::Fenced, "{mode:?}");
        w.publisher.take(); // joins every thread
        assert_eq!(
            w.rig.env.stored(5),
            Some(epoch_bytes),
            "{mode:?}: the successor's EPOCH is untouched"
        );
        let after = commit_seqs(&w.bucket_keys());
        assert_eq!(
            after.iter().copied().max(),
            Some(5),
            "{mode:?}: nothing of the zombie above the EPOCH slot: {after:?}"
        );
    }
}

/// `chain_floor_for` (`coord.rs`) takes the larger of the new FULL's own
/// floor and the tip's: a FULL never records a floor below an earlier one's,
/// whatever `retain_last` the tenure runs with. Tenures that run with 2, then
/// 6, then 3 retained FULLs write a chain whose floors only rise; the rule the
/// bucket's commit deletes and the window rest on. The test pins the output of
/// the engine, not the guard: no mutant removes `.max(co.tip.chain_floor)`
/// alone, because the retained history already bounds the floor from below
/// (the mutant that makes floors stay put is killed).
#[test]
fn retain_floor_monotone_assumption() {
    let mut o = Origin::new(CryptoMode::Plain, 16_384, 24);
    let mut seed = 1u64;
    for retain in [2u32, 6, 3] {
        o.vol.tweak_more = Some(Arc::new(move |c: &mut lunix_engine::EngineConfig| {
            c.retain_last = retain;
        }));
        for _ in 0..4 {
            o.step(seed);
            seed += 1;
        }
    }
    let store = lunix_testkit::MemStore::from_image(&o.vol.store);
    let codec = o.w.crypto.meta().clone();
    let mut floors: Vec<(u64, u64)> = Vec::new();
    for info in CommitStore::list(&store).expect("commits") {
        let bytes = CommitStore::get(&store, info.seq).expect("bytes");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            floors.push((info.seq.0, f.chain_floor.0));
        }
    }
    floors.sort_unstable();
    assert!(floors.len() >= 8, "state exists: {floors:?}");
    let highest = floors.iter().map(|f| f.1).max().expect("floors");
    assert!(highest > 0, "the floors moved: {floors:?}");
    for pair in floors.windows(2) {
        assert!(
            pair[1].1 >= pair[0].1,
            "commit {} records floor {} below the floor {} of commit {}",
            pair[1].0,
            pair[1].1,
            pair[0].1,
            pair[0].0
        );
    }
}
