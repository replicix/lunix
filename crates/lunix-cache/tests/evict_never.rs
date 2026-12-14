//! What eviction must never do (M12 run C4): drop the only copy of a segment
//! whose commit is not published, one that a cut or a pin holds, one of a
//! volume with no backend; and what must stay true for readers.

mod evict_common;
mod miss_common;

use std::sync::Arc;

use evict_common::*;
use lunix_cache::evict::{Evidence, SegmentEvictor};
use lunix_format::{CommitSeq, SegId};
use lunix_iface::space::Freed;
use lunix_iface::store::SegmentStore;
use lunix_s3fault::OpKind;
use miss_common::real::{cells, Fixture};
use miss_common::MemDisk;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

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

/// One step of the three-state model: segment `i` is sealed (state 1), then
/// its commit exists above the tip and the publisher uploads it (state 2),
/// then the tip passes its commit (state 3, published).
#[derive(Clone, Copy, Debug)]
enum Op {
    /// Seal segment `i`.
    Seal(usize),
    /// Write the commit that names segment `i`, then upload it (the real
    /// publisher's order).
    Upload(usize),
    /// Move the tip to commit `n`.
    Tip(u64),
    /// An eviction pass for everything.
    Pass,
}

const N: usize = 4;

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..N).prop_map(Op::Seal),
        (0..N).prop_map(Op::Upload),
        (0..=u64::try_from(N).expect("small")).prop_map(Op::Tip),
        Just(Op::Pass),
    ]
}

#[test]
fn never_evicts_unpublished() {
    let f = &cells()[0];
    let mut runner = TestRunner::deterministic();
    let strategy = proptest::collection::vec(op(), 4..14);
    runner
        .run(&strategy, |ops| {
            let r = rig(f);
            let ev = r.c.evictor(&r.b, pass_cfg());
            let mut segs: Vec<Option<SegId>> = vec![None; N];
            let mut uploaded = [false; N];
            let mut tip = 0u64;
            let mut passes_with_work = 0;
            for o in ops {
                match o {
                    Op::Seal(i) => {
                        if segs[i].is_none() {
                            segs[i] = Some(r.b.seal(f, u64::try_from(i).expect("small") + 1, 2));
                        }
                    }
                    Op::Upload(i) => {
                        if let (Some(s), false) = (segs[i], uploaded[i]) {
                            // The commit that names it is stored before the
                            // object is sent.
                            r.c.put_full(u64::try_from(i).expect("small") + 1, &[s]);
                            r.b.upload(s);
                            uploaded[i] = true;
                        }
                    }
                    Op::Tip(t) => {
                        tip = tip.max(t);
                        r.b.auth.set_published(Some(CommitSeq(tip)), None);
                    }
                    Op::Pass => {
                        ev.evict(u64::MAX, &|| true).expect("pass");
                        passes_with_work += 1;
                    }
                }
                // After every step: a segment that is not local is published
                // (uploaded, and its commit at or below the tip), and the
                // evict invariant holds.
                let created: Vec<SegId> = segs.iter().flatten().copied().collect();
                for (i, s) in segs.iter().enumerate() {
                    let Some(s) = s else { continue };
                    if !r.b.is_local(*s) {
                        let seq = u64::try_from(i).expect("small") + 1;
                        prop_assert!(uploaded[i], "evicted {i} that was never uploaded");
                        prop_assert!(seq <= tip, "evicted {i} above the tip {tip}");
                    }
                }
                assert_evict_invariant(&r.b, &created);
            }
            // A final pass after publishing everything evicts exactly what
            // was uploaded: the model is not vacuous.
            r.b.auth
                .set_published(Some(CommitSeq(u64::try_from(N).expect("small"))), None);
            // (Past the unproven memo of the earlier passes.)
            r.b.clock.advance(std::time::Duration::from_secs(11));
            ev.evict(u64::MAX, &|| true).expect("pass");
            for (i, s) in segs.iter().enumerate() {
                if let Some(s) = s {
                    prop_assert_eq!(r.b.is_local(*s), !uploaded[i], "segment {}", i);
                }
            }
            let _ = passes_with_work;
            Ok(())
        })
        .expect("the model holds");
}

#[test]
fn unpublished_upload_then_restart_keeps_the_file() {
    for f in cells() {
        let r = rig(&f);
        // The publisher's order: the commit above the tip, then the upload.
        let seg = r.b.seal(&f, 1, 2);
        r.c.put_full(1, &[seg]);
        r.b.upload(seg);
        let ev = r.c.evictor(&r.b, pass_cfg());
        assert_eq!(
            ev.evict(u64::MAX, &|| true).expect("pass"),
            Freed(0),
            "{f:?}"
        );
        assert!(r.b.is_local(seg), "{f:?}: pinned by its unpublished commit");
        assert_eq!(ev.evidence().stats().pinned_above_tip, 1, "{f:?}");
        drop(ev);
        // The restart empties every memory-only set the publisher has
        // (`present`): its `dispatch` stats the local file of the segment.
        // That stat is what we check (the publisher itself is another
        // crate): the file is there, with its size, and a pass after the
        // restart still keeps it.
        let r = r.restart(&f);
        let ev = r.c.evictor(&r.b, pass_cfg());
        assert_eq!(
            ev.evict(u64::MAX, &|| true).expect("pass"),
            Freed(0),
            "{f:?}"
        );
        let size = u64::try_from(r.b.object_of(seg).len()).expect("len");
        assert_eq!(r.b.vol.size(seg).expect("stat"), Some(size), "{f:?}");
        assert!(r.b.tier.inventory().expect("inventory").get(seg).is_none());
        // Once the commit is published it goes.
        r.b.auth.set_published(Some(CommitSeq(1)), None);
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert!(!r.b.is_local(seg), "{f:?}");
    }
}

#[test]
fn never_evicts_cut_pinned() {
    for f in cells() {
        let r = rig(&f);
        // A cut's output: sealed, its commit not written, not in the bucket.
        let cut_out = r.b.seal(&f, 1, 2);
        // A segment a pending FULL names (a cut or compaction output whose
        // commit waits above the tip), already uploaded.
        let pending = r.b.seal(&f, 2, 2);
        r.b.upload(pending);
        r.c.put_full(1, &[pending]);
        // A published segment, for contrast.
        let done = r.b.seal(&f, 3, 2);
        r.b.upload(done);
        r.c.put_full(2, &[done]);
        r.b.auth.set_published(Some(CommitSeq(0)), None);
        r.c.put_full(0, &[]);
        let ev = r.c.evictor(&r.b, pass_cfg());
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert!(r.b.is_local(cut_out), "{f:?}: not in the bucket");
        assert!(r.b.is_local(pending), "{f:?}: its commit is above the tip");
        // `done` is named by commit 2, above the tip 0: pinned too.
        assert!(r.b.is_local(done), "{f:?}");
        r.b.auth.set_published(Some(CommitSeq(2)), None);
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert!(r.b.is_local(cut_out), "{f:?}: still not in the bucket");
        assert!(!r.b.is_local(pending), "{f:?}: published now");
        assert!(!r.b.is_local(done), "{f:?}");
        assert_evict_invariant(&r.b, &[cut_out, pending, done]);
    }
}

#[test]
fn open_read_survives_eviction() {
    use std::os::unix::fs::FileExt;
    for f in cells() {
        let r = rig(&f);
        let seg = r.b.seal(&f, 1, 3);
        r.b.upload(seg);
        let object = r.b.object_of(seg);
        let hint = r.b.hint(seg, 1);
        let (off, len) = (
            usize::try_from(hint.off).expect("off"),
            usize::try_from(hint.clen).expect("len"),
        );
        // A reader that opened the file before the unlink keeps its bytes.
        let loc = r.b.vol.locate(&hint).expect("locate");
        let ev = r.c.evictor(&r.b, pass_cfg());
        ev.evict(u64::MAX, &|| true).expect("pass");
        assert!(!r.b.is_local(seg), "{f:?}");
        let mut held = vec![0u8; usize::try_from(loc.len).expect("len")];
        std::fs::File::from(loc.fd.try_clone().expect("dup"))
            .read_exact_at(&mut held, loc.offset)
            .expect("pread on the open fd");
        assert_eq!(
            held[..],
            object[off..off + held.len()],
            "{f:?}: the open fd"
        );

        // A read that opens after the unlink: both views are served from the
        // bucket, with the object's bytes.
        let gets = r.b.count(OpKind::Get) + r.b.count(OpKind::GetRange);
        for (name, view) in [("demand", r.b.tier.demand()), ("gc", r.b.tier.gc())] {
            let mut out = Vec::new();
            view.read_extent(&hint, &mut out)
                .unwrap_or_else(|e| panic!("{f:?} {name}: {e}"));
            assert_eq!(
                out[..len.min(out.len())],
                object[off..off + len.min(out.len())],
                "{f:?} {name}"
            );
            assert!(!out.is_empty());
        }
        assert!(
            r.b.count(OpKind::Get) + r.b.count(OpKind::GetRange) > gets,
            "{f:?}"
        );

        // The reopen case: a new process, a read that opens after the unlink.
        drop(ev);
        drop(loc);
        let r = r.restart(&f);
        let _ev = r.c.evictor(&r.b, pass_cfg());
        for (name, view) in [("demand", r.b.tier.demand()), ("gc", r.b.tier.gc())] {
            let mut out = Vec::new();
            view.read_extent(&hint, &mut out)
                .unwrap_or_else(|e| panic!("{f:?} reopen {name}: {e}"));
            assert_eq!(
                out[..len.min(out.len())],
                object[off..off + len.min(out.len())],
                "{f:?} reopen {name}"
            );
        }
        // The raw local store has no such segment any more: that is why every
        // reader must go through the tier (the arming precondition of M16).
        let mut raw = Vec::new();
        let e = r.b.vol.read_extent(&hint, &mut raw).expect_err("raw store");
        assert_eq!(e.kind(), lunix_iface::ErrorKind::NotFound, "{f:?}");
    }
}

#[test]
fn local_only_never_evicts() {
    for f in cells() {
        let dir = scratch();
        let root = dir.path().join("vol");
        let b = LocalOnlyBed::new(&f, &root, Arc::new(MemDisk::new()));
        let segs: Vec<SegId> = (1..=3).map(|i| b.seal(&f, i, 2)).collect();
        // The authority says everything is published, and a commit store with
        // no commits: nothing pins anything.
        b.auth.set_published(Some(CommitSeq(100)), None);
        let c = Commits::new();
        let ev = Evidence::new(
            b.tier.clone(),
            b.auth.clone(),
            Arc::new(c.store.clone()),
            Arc::new(c.store.clone()),
            Arc::new(c.codec),
        );
        let pass = SegmentEvictor::open(
            b.tier.clone(),
            ev,
            b.auth.clone(),
            b.clock.clone(),
            pass_cfg(),
            lunix_cache::evict::Role::Cache,
        )
        .expect("open");
        assert_eq!(pass.tracked(), 3, "{f:?}: the policy is full of segments");
        assert_eq!(
            pass.evict(u64::MAX, &|| true).expect("pass"),
            Freed(0),
            "{f:?}"
        );
        for s in &segs {
            assert!(b.vol.size(*s).expect("stat").is_some(), "{f:?}: unlinked");
        }
        assert_eq!(pass.stats().refused_no_backend, 1, "{f:?}");
        assert_eq!(pass.evidence().stats().heads, 0, "{f:?}");
        assert!(b.tier.inventory().is_none() && b.tier.sidecars().is_none());
        // The door refuses too.
        b.tier
            .evict_ticket(segs[0])
            .expect_err("no backend, no ticket");
        // Eviction was the only thing that could make a segment absent.
        assert_eq!(b.tier.stats().evicted_segments, 0, "{f:?}");
        drop(b.rt);
    }
}
