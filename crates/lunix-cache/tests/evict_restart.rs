//! What eviction does at start (M12 run C3): the reconcile of a kill between
//! the inventory record and the unlink, and the policies rebuilt from disk.

mod evict_common;
mod miss_common;

use std::sync::Arc;

use evict_common::*;
use lunix_cache::evict::restart;
use lunix_cache::evict::{Policy, S3Fifo};
use lunix_cache::inventory::State;
use lunix_format::SegId;
use lunix_iface::store::SegmentStore;
use miss_common::real::{cells, Fixture};
use miss_common::MemDisk;

struct Rig {
    b: EvictBed,
    dir: tempfile::TempDir,
    disk: MemDisk,
    c: Commits,
}

fn rig(f: &Fixture) -> Rig {
    let dir = scratch();
    let root = dir.path().join("vol");
    let disk = MemDisk::new();
    let b = EvictBed::new(f, &root, Arc::new(disk.clone()));
    Rig {
        b,
        dir,
        disk,
        c: Commits::new(),
    }
}

impl Rig {
    fn published(&self, f: &Fixture, n: u64) -> Vec<SegId> {
        (1..=n)
            .map(|i| {
                let s = self.b.seal(f, i, 2);
                self.b.upload(s);
                s
            })
            .collect()
    }

    /// The process restarts: a new tier over the same volume, bucket and
    /// cache disk.
    fn restart(self, f: &Fixture) -> Rig {
        let root = self.dir.path().join("vol");
        let bucket = self.b.bucket.clone();
        let disk = self.disk.clone();
        drop(self.b);
        let vol = open_volume(&root, f);
        let b = EvictBed::over(f, vol, &root, bucket, Arc::new(disk.clone()));
        // The engine charges what is on the disk at start.
        for s in b.tier.list_local().expect("local") {
            b.charge_segment(s.seg);
        }
        Rig {
            b,
            dir: self.dir,
            disk,
            c: self.c,
        }
    }
}

#[test]
fn a_record_whose_file_is_still_there_is_forgotten_and_one_whose_file_is_gone_is_kept() {
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f, 3);
        // Segment 1 is evicted for good. Segments 2 and 3 are killed between
        // the record and the unlink (prepared, never committed).
        r.b.tier.evict_segment(segs[0]).expect("evict");
        let tickets = segs[1..]
            .iter()
            .map(|s| r.b.tier.proven_ticket(*s))
            .collect();
        let batch = r.b.tier.evict_prepare(tickets).expect("prepare");
        assert_eq!(batch.ready(), segs[1..]);
        drop(batch);
        let r = r.restart(&f);
        let inv = r.b.tier.inventory().expect("inventory");
        for s in &segs {
            assert_eq!(inv.get(*s).map(|e| e.state), Some(State::Evicted), "{f:?}");
        }
        let done = restart::reconcile(&r.b.tier).expect("reconcile");
        assert_eq!(done.forgotten, segs[1..], "{f:?}");
        assert!(
            inv.get(segs[1]).is_none() && inv.get(segs[2]).is_none(),
            "{f:?}"
        );
        assert_eq!(
            inv.get(segs[0]).map(|e| e.state),
            Some(State::Evicted),
            "{f:?}: a record with no file is never touched"
        );
        // Idempotent.
        assert!(restart::reconcile(&r.b.tier)
            .expect("again")
            .forgotten
            .is_empty());
        assert_evict_invariant(&r.b, &segs);
    }
}

#[test]
fn opening_the_pass_reconciles_before_it_builds_the_policy() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 2);
    let tickets = segs.iter().map(|s| r.b.tier.proven_ticket(*s)).collect();
    drop(r.b.tier.evict_prepare(tickets).expect("prepare"));
    let r = r.restart(f);
    let ev = r.c.evictor(&r.b, pass_cfg());
    let inv = r.b.tier.inventory().expect("inventory");
    assert!(inv.get(segs[0]).is_none() && inv.get(segs[1]).is_none());
    assert_eq!(ev.tracked(), 2);
    // And the door goes on from there.
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert!(!r.b.is_local(segs[0]) && !r.b.is_local(segs[1]));
    assert_evict_invariant(&r.b, &segs);
}

#[test]
fn the_segment_policy_is_every_local_segment_oldest_first_in_main() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 4);
    let p = restart::segment_policy(&r.b.tier).expect("policy");
    assert_eq!(p.len(), 4);
    for s in &segs {
        assert!(p.in_main(s) && !p.in_small(s), "{s}");
        assert_eq!(p.frequency(s), Some(0));
    }
    // A restarted cache evicts oldest first: with a want of one byte and one
    // victim per batch, the oldest segment goes.
    let r = r.restart(f);
    let ev = r.c.evictor(&r.b, pass_cfg());
    ev.evict(1, &|| true).expect("pass");
    assert!(!r.b.is_local(segs[0]), "the oldest id goes first");
    for s in &segs[1..] {
        assert!(r.b.is_local(*s));
    }
}

#[test]
fn the_slab_policy_is_every_indexed_entry_oldest_first() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f, 2);
    let hints: Vec<_> = segs
        .iter()
        .flat_map(|s| (0..2).map(|i| r.b.hint(*s, i)).collect::<Vec<_>>())
        .collect();
    for s in &segs {
        r.b.tier.evict_segment(*s).expect("evict");
    }
    // Reads of evicted segments fill the slab.
    for h in &hints {
        let mut out = Vec::new();
        r.b.tier.demand().read_extent(h, &mut out).expect("read");
    }
    // The slab insert is done by a worker: wait for it to settle.
    let slab = r.b.tier.slab().expect("slab");
    let want = hints.len();
    let mut policy = S3Fifo::new();
    for _ in 0..200 {
        policy = restart::slab_policy(&r.b.tier);
        if policy.len() >= want {
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(policy.len(), want, "every entry the slab indexes");
    assert_eq!(policy.len(), slab.entries_by_age().len());
    for (k, bytes) in slab.entries_by_age() {
        assert!(policy.in_main(&k) && policy.frequency(&k) == Some(0));
        assert!(bytes > 0);
    }
    // The order of eviction is the order of insertion.
    let order: Vec<_> = slab.entries_by_age().into_iter().map(|(k, _)| k).collect();
    let mut p = restart::slab_policy(&r.b.tier);
    let mut got = Vec::new();
    while let Some(v) = p.evict() {
        got.push(v.key());
    }
    assert_eq!(got, order);
}

#[test]
fn insert_main_puts_a_key_in_main_with_no_heat_and_keeps_a_tracked_one() {
    let mut p: S3Fifo<u64> = S3Fifo::new();
    p.insert_main(1, 10);
    p.insert_main(2, 10);
    assert!(p.in_main(&1) && p.in_main(&2) && !p.in_small(&1));
    assert_eq!(p.frequency(&1), Some(0));
    assert!(p.touch(&1));
    p.insert_main(1, 10);
    assert_eq!(
        p.frequency(&1),
        Some(1),
        "a tracked key is left where it is"
    );
    // Oldest first.
    let v = p.evict().expect("a victim");
    assert_eq!(v.key(), 2, "1 was touched and gets a second chance");
    assert_eq!(p.len(), 1);
}

#[test]
fn a_restart_keeps_the_evicted_segments_readable_and_the_invariant() {
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f, 3);
        let hint = r.b.hint(segs[1], 0);
        let ev = r.c.evictor(&r.b, pass_cfg());
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert_eq!(assert_evict_invariant(&r.b, &segs), 3, "{f:?}");
        drop(ev);
        let r = r.restart(&f);
        let _ev = r.c.evictor(&r.b, pass_cfg());
        assert_eq!(assert_evict_invariant(&r.b, &segs), 3, "{f:?}");
        let mut out = Vec::new();
        r.b.tier
            .demand()
            .read_extent(&hint, &mut out)
            .expect("a read after the restart is served from the bucket");
        assert!(!out.is_empty());
        assert!(r.b.tier.list_local().expect("local").is_empty(), "{f:?}");
    }
}

#[test]
fn open_builds_the_policy_and_the_tracked_set_from_one_listing() {
    // Fable C-N1: a segment sealed after open's listing is in neither set, so
    // the first pass's diff inserts it. With two listings it would be tracked
    // and absent from the policy, and never evicted until a restart.
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let first = b.seal(f, 1, 2);
    b.upload(first);
    let late = std::sync::Arc::new(std::sync::Mutex::new(None));
    {
        let (vol, late) = (b.vol.clone(), late.clone());
        let f2 = f.clone();
        // The reconcile lists first, open's own listing is the second.
        fb.store.after_nth_list(2, move || {
            let s = seal_segment(&vol, &f2, 2, 2);
            *late.lock().expect("late") = Some(s);
        });
    }
    let c = Commits::new();
    let ev = c.evictor(b, pass_cfg());
    let late = late.lock().expect("late").expect("the hook ran");
    b.charge_segment(late);
    b.upload(late);
    assert_eq!(ev.tracked(), 1, "the late segment is not in the policy yet");
    ev.evict(u64::MAX, &|| true).expect("pass");
    assert!(!b.is_local(first));
    assert!(!b.is_local(late), "the diff picked the late segment up");
}
