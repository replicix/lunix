//! The evictor's guard is asked again immediately before every unlink (Fable
//! runF S7). The step asks it once at its start; the bucket proofs of a batch
//! come after that, so a fence or a lease that turns bad in between must stop
//! the unlinks. The guards here read the bucket's HEAD count: they are fine
//! at the step's start and refuse once the batch's HEADs have been answered.

mod evict_common;
mod miss_common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use evict_common::*;
use lunix_cache::evict::{
    CacheConfig, CacheEvictor, EvictConfig, EvictGuard, EvictSyncedStep, Evictor, Role,
    SegmentConfig,
};
use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::slab::{InsertOutcome, Origin};
use lunix_format::SegId;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::space::{Freed, LadderStep, Urgency};
use lunix_s3fault::OpKind;
use miss_common::real::{cells, Fixture};
use miss_common::tier::Opts;
use miss_common::MemDisk;

const SEGS: u64 = 3;
const SLEEPY: Duration = Duration::from_secs(3600);

/// Fence guard: Live until the bucket has answered `after` HEADs.
struct FenceGuard {
    bed: Arc<lunix_s3fault::Bucket>,
    after: u64,
}

impl EvictGuard for FenceGuard {
    fn check(&self) -> lunix_iface::Result<()> {
        if self.bed.counters().count(OpKind::Head) >= self.after {
            Err(lunix_iface::Error::Refused { why: "fenced" })
        } else {
            Ok(())
        }
    }
}

/// Lease guard: the lease ends at `deadline` on a manual clock that moves one
/// second for every HEAD the bucket answered. Time left must stay above zero.
struct LeaseGuard {
    bucket: Arc<lunix_s3fault::Bucket>,
    clock: ManualClock,
    heads_seen: AtomicU64,
    deadline: Duration,
}

impl EvictGuard for LeaseGuard {
    fn check(&self) -> lunix_iface::Result<()> {
        let heads = self.bucket.counters().count(OpKind::Head);
        let seen = self.heads_seen.swap(heads, Ordering::SeqCst);
        self.clock
            .advance(Duration::from_secs(heads.saturating_sub(seen)));
        if self.clock.monotonic() < self.deadline {
            Ok(())
        } else {
            Err(lunix_iface::Error::Refused { why: "lease over" })
        }
    }
}

struct Never;

impl EvictGuard for Never {
    fn check(&self) -> lunix_iface::Result<()> {
        Err(lunix_iface::Error::Refused { why: "never" })
    }
}

struct Rig {
    b: EvictBed,
    c: Commits,
    _dir: tempfile::TempDir,
}

fn rig(f: &Fixture) -> Rig {
    let dir = scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    Rig {
        b,
        c: Commits::new(),
        _dir: dir,
    }
}

impl Rig {
    fn published(&self, f: &Fixture) -> Vec<SegId> {
        (1..=SEGS)
            .map(|i| {
                let s = self.b.seal(f, i, 2);
                self.b.upload(s);
                s
            })
            .collect()
    }

    fn local(&self, segs: &[SegId]) -> usize {
        segs.iter().filter(|s| self.b.is_local(**s)).count()
    }

    /// One batch holds every segment: all HEADs come before any unlink.
    fn evictor(&self, guard: Arc<dyn EvictGuard>) -> Arc<Evictor> {
        Evictor::open(
            self.b.tier.clone(),
            self.b.space.clone(),
            guard,
            self.c.evidence(&self.b),
            self.b.auth.clone(),
            self.b.clock.clone(),
            EvictConfig {
                role: Role::Cache,
                trickle_interval: SLEEPY,
                cache: CacheConfig {
                    batch_bytes: 1 << 20,
                },
                segments: SegmentConfig {
                    batch: 8,
                    ..pass_cfg()
                },
            },
        )
        .expect("open the evictor")
    }
}

fn run_step(ev: &Arc<Evictor>) -> Freed {
    EvictSyncedStep::new(ev)
        .run(u64::MAX, Urgency::Urgent)
        .expect("a refusal is not an error")
}

/// The guard turns bad after the HEADs: nothing is unlinked and the step
/// reports a refusal (`Freed(0)`, one `refused_guard`, no error).
fn refused_after_heads(f: &Fixture, mk: impl Fn(&Rig) -> Arc<dyn EvictGuard>) {
    let r = rig(f);
    let segs = r.published(f);
    let heads_before = r.b.count(OpKind::Head);
    let charged = r.b.segments_charged();
    let ev = r.evictor(mk(&r));
    assert_eq!(run_step(&ev), Freed(0), "{f:?}");
    assert_eq!(
        r.b.count(OpKind::Head) - heads_before,
        SEGS,
        "{f:?}: every victim was proven before the refusal"
    );
    assert_eq!(r.local(&segs), segs.len(), "{f:?}: no copy was unlinked");
    // The preparation's writes stay (sidecars and the inventory records: the
    // files are still local and the next pass redoes the door); the Segments
    // ledger is whole and the Cache ledger holds exactly the sidecars.
    assert_eq!(r.b.segments_charged(), charged, "{f:?}: Segments ledger");
    let sidecars = r.b.tier.sidecars().expect("sidecars").stats();
    assert_eq!(
        r.b.space.snapshot().by_kind[lunix_iface::space::SpaceKind::Cache.index()],
        sidecars.bytes,
        "{f:?}: Cache ledger is the sidecars"
    );
    assert_eq!(
        sidecars.files, SEGS,
        "{f:?}: the sidecars of the preparation remain"
    );
    let st = ev.stats();
    assert_eq!(st.refused_guard, 1, "{f:?}");
    assert_eq!(st.segments.evicted, 0, "{f:?}");
    assert_evict_invariant(&r.b, &segs);
    ev.shutdown();
}

#[test]
fn a_fence_that_turns_bad_after_the_heads_unlinks_nothing() {
    for f in cells() {
        let heads_before = |r: &Rig| r.b.count(OpKind::Head);
        refused_after_heads(&f, |r| {
            Arc::new(FenceGuard {
                bed: r.b.bucket.clone(),
                after: heads_before(r) + SEGS,
            })
        });
    }
}

#[test]
fn a_lease_that_runs_out_after_the_heads_unlinks_nothing() {
    for f in cells() {
        refused_after_heads(&f, |r| {
            // Each HEAD costs one second and the lease has 2.5 s: it is over
            // once the batch's three HEADs are answered, before any unlink.
            Arc::new(LeaseGuard {
                bucket: r.b.bucket.clone(),
                clock: ManualClock::new(lunix_format::TimeMs(0)),
                heads_seen: AtomicU64::new(r.b.count(OpKind::Head)),
                deadline: Duration::from_millis(2500),
            })
        });
    }
}

#[test]
fn a_guard_that_stays_ok_lets_the_pass_evict() {
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f);
        let ev = r.evictor(Arc::new(FenceGuard {
            bed: r.b.bucket.clone(),
            after: u64::MAX,
        }));
        let Freed(n) = run_step(&ev);
        assert!(n > 0, "{f:?}");
        assert_eq!(r.local(&segs), 0, "{f:?}: all were published and cold");
        let st = ev.stats();
        assert_eq!(st.refused_guard, 0, "{f:?}");
        assert_eq!(st.segments.evicted, SEGS, "{f:?}");
        ev.shutdown();
    }
}

#[test]
fn a_guard_that_refuses_mid_batch_stops_after_the_last_allowed_unlink() {
    // The permit is asked once per unlink: the first copy goes, the guard
    // turns bad, the other two stay.
    for f in cells() {
        let r = rig(&f);
        let segs = r.published(&f);
        let ev = r.c.evictor(
            &r.b,
            SegmentConfig {
                batch: 8,
                ..pass_cfg()
            },
        );
        let asked = AtomicU64::new(0);
        let Freed(n) = ev
            .evict(u64::MAX, &|| asked.fetch_add(1, Ordering::SeqCst) < 1)
            .expect("a refusal is not an error");
        assert!(n > 0, "{f:?}: the first unlink went");
        assert_eq!(r.local(&segs), segs.len() - 1, "{f:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 2, "{f:?}: not asked again");
        assert_eq!(ev.stats().refused_guard, 1, "{f:?}");
        assert_eq!(ev.stats().evicted, 1, "{f:?}");
        assert_evict_invariant(&r.b, &segs);
        // The refused victims went back to the policy (Fable m16g S3): a
        // pass with a permit that says yes takes them, and the diff of that
        // pass has nothing to add (a victim that was lost would be tracked
        // again as a fresh demand insert and counted).
        let tracked = ev.stats().tracked;
        ev.evict(u64::MAX, &|| true).expect("the second pass");
        assert_eq!(r.local(&segs), 0, "{f:?}: the other two go");
        assert_eq!(
            ev.stats().tracked,
            tracked,
            "{f:?}: the refused victims were requeued, not re-tracked"
        );
        assert_evict_invariant(&r.b, &segs);
    }
}

#[test]
fn the_slab_pass_asks_the_permit_before_it_deletes_a_file() {
    let f = &cells()[0];
    let ovh = f.mode.extent_ovh();
    let clen = 100u32;
    let e = miss_common::EH + u64::from(ovh) + u64::from(clen);
    let per_file = 6u64;
    let dir = scratch();
    let opts = Opts {
        slab_file_len: per_file * e + miss_common::FH,
        ..Opts::default()
    };
    let b = EvictBed::with(
        f,
        &dir.path().join("vol"),
        Arc::new(MemDisk::new()),
        opts,
        None,
    );
    let slab = b.tier.slab().expect("slab");
    for i in 0..24u32 {
        let k = Key {
            kind: Kind::Data,
            seg: u64::from(1 + i / 6),
            off: (i % 6) * 4096,
            clen,
        };
        let len = usize::try_from(k.payload_len(ovh).expect("len")).expect("len");
        assert_eq!(
            slab.insert_as(k, &vec![7u8; len], Origin::Demand),
            InsertOutcome::Stored
        );
    }
    let files = slab.stats().file_bytes;
    let ce = CacheEvictor::new(
        b.tier.clone(),
        CacheConfig {
            batch_bytes: per_file * e,
        },
    )
    .expect("pass");
    let none = || Ok(std::collections::BTreeSet::new());
    let refused = AtomicBool::new(false);
    let Freed(got) = ce
        .evict(u64::MAX, &none, &|| {
            refused.store(true, Ordering::SeqCst);
            false
        })
        .expect("a refusal is not an error");
    assert!(refused.load(Ordering::SeqCst), "the permit was asked");
    assert_eq!(got, 0, "no file was deleted");
    assert_eq!(slab.stats().file_bytes, files);
    assert_eq!(
        slab.stats().entries,
        24,
        "a refused pass finds the index whole (Fable m16g S1)"
    );
    // Control: a permit that says yes releases files.
    let Freed(got) = ce.evict(u64::MAX, &none, &|| true).expect("pass");
    assert!(got > 0);
    assert!(slab.stats().file_bytes < files);
}

#[test]
fn a_guard_that_refuses_at_the_start_still_refuses_at_the_start() {
    let f = &cells()[0];
    let r = rig(f);
    let segs = r.published(f);
    let heads = r.b.count(OpKind::Head);
    let ev = r.evictor(Arc::new(Never));
    assert_eq!(run_step(&ev), Freed(0));
    assert_eq!(r.b.count(OpKind::Head), heads, "no HEAD was sent");
    assert_eq!(r.local(&segs), segs.len());
    ev.shutdown();
}
