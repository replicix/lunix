//! What eviction asks of the bucket (M12 run E2, design section 10): one HEAD
//! for each victim the policy chose and nothing else. A segment a commit above
//! the tip names is not a victim and gets no request. The slab pass sends
//! none. Nothing is read ahead and nothing is read back after a write. The
//! same code runs in all three modes and at both chunk sizes (rule 7).

mod evict_common;
mod miss_common;

use std::sync::Arc;

use evict_common::*;
use lunix_cache::evict::{CacheConfig, CacheEvictor, SegmentConfig};
use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::slab::{InsertOutcome, Origin};
use lunix_cache::tier::footer::object_name;
use lunix_format::segment::ContainerKind;
use lunix_format::{CommitSeq, SegId};
use lunix_iface::space::Freed;
use lunix_iface::store::SegmentStore;
use lunix_s3fault::{OpKind, OpRecord};
use miss_common::real::{cells, Fixture};
use miss_common::MemDisk;

const SEGS: u64 = 5;

fn ops_since(b: &EvictBed, seen: usize) -> Vec<OpRecord> {
    b.bucket.ops().split_off(seen)
}

fn names(ops: &[OpRecord]) -> Vec<String> {
    ops.iter()
        .map(|o| format!("{:?} {}", o.kind, o.key))
        .collect()
}

/// One cell: `SEGS` uploaded segments, the first named by a commit above the
/// tip (pinned), a pass over all of them, then the slab pass, a second
/// segment pass and a demand read of an evicted segment.
fn cell(f: &Fixture, batch: usize) {
    let dir = scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let c = Commits::new();
    let segs: Vec<SegId> = (1..=SEGS)
        .map(|i| {
            let s = b.seal(f, i, 2);
            b.upload(s);
            s
        })
        .collect();
    let named = segs[0];
    // The hint of a victim, taken while its file is still here.
    let hint = b.hint(segs[1], 0);
    c.put_full(1, &[named]);
    b.auth.set_published(Some(CommitSeq(0)), None);

    // The slab holds clean entries of a segment the pass will not evict.
    let slab = b.tier.slab().expect("slab");
    let ovh = f.mode.extent_ovh();
    for i in 0..4u32 {
        let k = Key {
            kind: Kind::Data,
            seg: 900,
            off: i * 4096,
            clen: 100,
        };
        let len = usize::try_from(k.payload_len(ovh).expect("len")).expect("len");
        assert_eq!(
            slab.insert_as(k, &vec![7u8; len], Origin::Demand),
            InsertOutcome::Stored,
            "{f:?}"
        );
    }

    // Before eviction nothing but the seeding PUTs happened.
    let seen = b.bucket.ops().len();
    assert_eq!(
        b.bucket.ops().len(),
        usize::try_from(SEGS).expect("n"),
        "{f:?}: one PUT each"
    );
    assert!(
        b.bucket.ops().iter().all(|o| o.kind == OpKind::Put),
        "{f:?}"
    );

    // (1) The segment pass: one HEAD for each victim, none for the named one.
    let cfg = SegmentConfig {
        batch,
        ..pass_cfg()
    };
    let pass = c.evictor(&b, cfg);
    let Freed(freed) = pass.evict(u64::MAX, &|| true).expect("the pass");
    assert!(freed > 0, "{f:?}");
    let evicted: Vec<SegId> = segs.iter().copied().filter(|s| !b.is_local(*s)).collect();
    assert_eq!(
        evicted.len(),
        segs.len() - 1,
        "{f:?}: every unpinned segment went"
    );
    assert!(b.is_local(named), "{f:?}: the named one stayed");
    let ops = ops_since(&b, seen);
    assert!(
        ops.iter().all(|o| o.kind == OpKind::Head),
        "{f:?} batch {batch}: only HEADs, got {:?}",
        names(&ops)
    );
    assert_eq!(
        ops.len(),
        evicted.len(),
        "{f:?} batch {batch}: one HEAD per victim: {:?}",
        names(&ops)
    );
    for s in &evicted {
        let name = object_name(ContainerKind::Segment, *s);
        let n = ops.iter().filter(|o| o.key.ends_with(&name)).count();
        assert_eq!(n, 1, "{f:?}: {s} got {n} HEADs");
    }
    let name = object_name(ContainerKind::Segment, named);
    assert!(
        ops.iter().all(|o| !o.key.ends_with(&name)),
        "{f:?}: the named segment got a request"
    );
    let st = pass.stats();
    assert_eq!(
        st.evicted,
        u64::try_from(evicted.len()).expect("n"),
        "{f:?}"
    );
    assert_eq!(b.tier.stats().prefetch_issued, 0, "{f:?}: no read ahead");

    // (2) The slab pass sends nothing, and drops the entries it was asked to.
    let seen = b.bucket.ops().len();
    let ce = CacheEvictor::new(b.tier.clone(), CacheConfig { batch_bytes: 1 }).expect("cache pass");
    let Freed(got) = ce
        .evict(u64::MAX, &|| Ok(std::collections::BTreeSet::new()), &|| {
            true
        })
        .expect("slab pass");
    assert!(got > 0, "{f:?}: the slab pass freed something");
    assert!(ce.stats().evicted >= 4, "{f:?}");
    assert!(
        ops_since(&b, seen).is_empty(),
        "{f:?}: the slab pass sent {:?}",
        names(&ops_since(&b, seen))
    );

    // (3) A second segment pass: the named one is still pinned, so it gets no
    // HEAD; the evicted ones are not tracked any more.
    let seen = b.bucket.ops().len();
    assert_eq!(
        pass.evict(u64::MAX, &|| true).expect("second pass"),
        Freed(0),
        "{f:?}"
    );
    assert!(
        ops_since(&b, seen).is_empty(),
        "{f:?}: {:?}",
        names(&ops_since(&b, seen))
    );

    // (4) A demand read of an evicted segment is one ranged GET: the sidecar
    // gives the footer, so nothing else is fetched and nothing is read ahead.
    let seen = b.bucket.ops().len();
    assert!(!b.is_local(hint.seg), "{f:?}");
    let mut out = Vec::new();
    b.tier
        .read_extent(&hint, &mut out)
        .expect("read from the bucket");
    let ops = ops_since(&b, seen);
    assert_eq!(
        ops.iter()
            .filter(|o| matches!(o.kind, OpKind::Get | OpKind::GetRange))
            .count(),
        1,
        "{f:?}: {:?}",
        names(&ops)
    );
    assert!(
        ops.iter()
            .all(|o| matches!(o.kind, OpKind::Get | OpKind::GetRange)),
        "{f:?}: the read sent {:?}",
        names(&ops)
    );
    assert!(
        ops.iter().all(|o| !o.kind.is_mutation()),
        "{f:?}: nothing was written to the bucket"
    );
    assert_evict_invariant(&b, &segs);
}

#[test]
fn evict_integrity_requests() {
    for f in cells() {
        for batch in [1, 3] {
            cell(&f, batch);
        }
    }
}
