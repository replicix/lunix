//! M7 G5: the real collector (`lunix-gc`) against the publisher's
//! `Unpublished` roots. The volume is the collector's own test volume (real
//! map, index, segments, packs and FULLs over the testkit store); the publisher
//! reads its commits from that store and uploads to the fault store.

mod chain_common;
#[path = "../../lunix-gc/tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod gcvol;
mod lease_common;
mod publish_common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, CryptoMode, Epoch, ObjId, TimeMs};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, GcStateStore, PackRead, SegmentStore};
use lunix_iface::sync::CommitPublished;
use lunix_iface::{Error, Result};
use lunix_s3fault::PartitionMode;
use lunix_sync::chain::ReconciledTip;
use lunix_sync::lease::AcquireMode;
use lunix_sync::publish::{
    Local, LocalObjects, MemSyncHint, NoPoints, ObjRef, PublishConfig, PublishDeps, Publisher,
};
use lunix_testkit::MemStore;
use publish_common::*;

use lease_common::{floor, Rig, BASE_WALL};

/// Local objects as the collector's store holds them: a segment or pack that
/// the collector deleted is gone (`NotFound`, which the publisher treats as
/// fatal); bytes are synthetic (the test checks existence and order).
struct StoreObjects(MemStore);

impl StoreObjects {
    fn size(&self, obj: ObjRef) -> Result<u64> {
        let gone = Error::NotFound {
            what: "local object",
        };
        match obj {
            ObjRef::Segment(id) => SegmentStore::size(&self.0, id)?.ok_or(gone),
            ObjRef::MapPack(id) => PackRead::list_packs(&self.0)?
                .into_iter()
                .find(|p| p.pack == id)
                .map(|p| p.size_bytes)
                .ok_or(gone),
            // Index runs live in the index, not in this store: always there.
            ObjRef::IndexRun(_) => Ok(64),
            ObjRef::Evidence(_) => Err(gone),
        }
    }
}

impl LocalObjects for StoreObjects {
    fn len(&self, obj: ObjRef) -> Result<u64> {
        self.size(obj)
    }
    fn open(&self, obj: ObjRef) -> Result<Local> {
        let len = usize::try_from(self.size(obj)?).expect("small");
        let mut x = match obj {
            ObjRef::Segment(i) | ObjRef::MapPack(i) | ObjRef::IndexRun(i) => i.raw(),
            ObjRef::Evidence(p) => p,
        } | 1;
        let mut b = vec![0u8; len];
        for v in &mut b {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *v = (x & 0xff) as u8;
        }
        Ok(Local::Bytes(Bytes::from(b)))
    }
}

/// The objects a commit names.
fn named(v: &gcvol::Vol, seq: u64) -> BTreeSet<ObjId> {
    let b = v.store.get(CommitSeq(seq)).expect("commit");
    match v
        .commit_codec
        .open_commit(CommitSeq(seq), &b)
        .expect("opens")
    {
        Commit::Full(f) => f.new_segments.iter().copied().collect(),
        _ => BTreeSet::new(),
    }
}

const ROUNDS: u64 = 6;

/// Six commits that each overwrite every chunk of the previous ones, so every
/// segment but the newest two commits' becomes dead once `retain_last = 2`
/// decides.
fn churn(v: &mut gcvol::Vol, mut after_commit: impl FnMut(&mut gcvol::Vol, u64)) {
    for r in 1..=ROUNDS {
        for c in 0..8u64 {
            v.write(c, r * 100 + c);
        }
        v.commit().expect("commit");
        after_commit(v, r);
    }
}

struct Pub {
    p: Publisher,
    rig: &'static Rig,
    host: lease_common::Host,
}

fn publisher(v: &gcvol::Vol) -> Pub {
    let rig: &'static Rig = Box::leak(Box::new(Rig {
        vol: vol_with_chunk(CryptoMode::Plain, 3, 16_384),
        env: chain_common::Env::new(),
        clock: Arc::new(lunix_iface::clock::ManualClock::new(TimeMs(BASE_WALL))),
    }));
    // The bucket holds the genesis commit; the local one is the same bytes.
    let genesis = v.store.get(CommitSeq(0)).expect("genesis");
    let host = rig.host("h0");
    chain_common::Env::put_with(&host.backend, 0, &genesis);
    let auth = rig
        .acquire(&host, floor(0, 0), AcquireMode::Normal)
        .expect("acquire");
    let deps = PublishDeps {
        backend: host.backend.clone(),
        auth,
        clock: rig.clock.clone(),
        commits: Arc::new(v.store.clone()),
        codec: v.commit_codec.clone(),
        dir: Arc::new(v.store.clone()),
        gc: Arc::new(v.store.clone()),
        local: Arc::new(StoreObjects(v.store.clone())),
        admitted: Arc::new(Admitted::default()),
        hint: Arc::new(MemSyncHint::new()),
        points: Arc::new(NoPoints),
    };
    let p = Publisher::open(
        deps,
        PublishConfig {
            unsynced_max: 0,
            inflight_budget: 32 << 20,
            workers: 2,
        },
    )
    .expect("open");
    let c = v
        .commit_codec
        .open_commit(CommitSeq(0), &genesis)
        .expect("opens");
    p.begin(
        &ReconciledTip::new(
            CommitSeq(0),
            *c.common(),
            v.commit_codec.object_hash(&genesis),
        ),
        0,
    )
    .expect("begin");
    Pub { p, rig, host }
}

fn report(v: &gcvol::Vol, p: &Publisher, seq: u64) {
    let b = v.store.get(CommitSeq(seq)).expect("commit");
    let Commit::Full(f) = v.commit_codec.open_commit(CommitSeq(seq), &b).expect("o") else {
        panic!("full")
    };
    p.observer().committed(&CommitPublished {
        commit_seq: CommitSeq(seq),
        cut_seq: f.cut_seq,
        epoch: Epoch(0),
        created_at: f.common.created_at,
        new_segments: f.new_segments,
        map_packs: f.map_packs,
        index_runs: Vec::new(),
        commit_bytes: b.len() as u64,
        object_bytes: 0,
        bytes_admitted: seq,
    });
}

#[test]
fn lagging_publication_pins_everything_against_the_real_collector() {
    // Control: the same history with no pins. It must delete.
    let mut ctl = gcvol::Vol::new(4);
    let mut all = BTreeSet::new();
    churn(&mut ctl, |v, r| all.extend(named(v, r)));
    ctl.passes(4).expect("passes");
    let kept_ctl = ctl.segments();
    let freed_ctl: BTreeSet<ObjId> = all.difference(&kept_ctl).copied().collect();
    assert!(
        !freed_ctl.is_empty(),
        "without pins the collector frees the segments of the old commits (it does try to delete)"
    );

    // The same history, the bucket away, the publisher's roots handed to the
    // collector before every pass.
    let mut v = gcvol::Vol::new(4);
    // A volume with a backend: the engine raises no floor at commit (FZ6), the
    // publisher does at P5. A floor at the local tip would be "publishing
    // below the floor" and the publisher stops (N-7).
    v.floor_at_commit = false;
    let pb = publisher(&v);
    let h = &pb.host.handle;
    let now = h.now();
    h.partition(now, now + Duration::from_secs(3600), PartitionMode::Before);
    let pins = pb.p.pins();
    churn(&mut v, |v, r| {
        report(v, &pb.p, r);
        v.store.set_pins(pins.roots().expect("roots"));
        v.passes(2).expect("passes");
    });
    v.store.set_pins(pins.roots().expect("roots"));
    assert_eq!(
        pins.roots().expect("roots").len(),
        usize::try_from(ROUNDS).expect("small"),
        "all six FULLs are unpublished roots"
    );
    v.passes(4).expect("passes");
    let kept = v.segments();
    for r in 1..=ROUNDS {
        let lost: Vec<_> = named(&v, r).difference(&kept).copied().collect();
        assert!(
            lost.is_empty(),
            "commit {r} lost {lost:?} to the collector while unpublished"
        );
    }
    for seq in 1..=ROUNDS {
        assert!(
            v.store.get(CommitSeq(seq)).is_ok(),
            "commit object {seq} survives"
        );
    }

    // Heal: it drains in order, the roots go, the collector frees again.
    h.heal();
    pb.rig.clock.advance(Duration::from_secs(0));
    let start = std::time::Instant::now();
    while pb.p.status().authority_tip.is_none_or(|t| t.0 < ROUNDS) {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{:?}",
            pb.p.status()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(pins.roots().expect("roots").is_empty());
    v.store.set_pins(Vec::new());
    v.store.seed_pass_floor(500);
    v.passes(4).expect("passes");
    let freed: BTreeSet<ObjId> = all.difference(&v.segments()).copied().collect();
    assert_eq!(
        freed, freed_ctl,
        "after publication the collector frees what the control freed"
    );
    let ev = v.evidence();
    assert!(
        ev.last().is_some_and(|&p| p > 500),
        "G12: a pass after seed_pass_floor(500) numbers above it: {ev:?}"
    );
    // The bucket holds the whole chain; what the collector left locally is byte-equal.
    let mut compared = 0;
    for s in 0..=ROUNDS {
        let on_bucket = pb.rig.env.stored(s);
        assert!(on_bucket.is_some(), "commit {s} on the bucket");
        if let Ok(local) = v.store.get(CommitSeq(s)) {
            assert_eq!(on_bucket, Some(local), "commit {s}");
            compared += 1;
        }
    }
    assert!(compared >= 2, "the retained window was compared");
}
