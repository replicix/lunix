//! Slab-entry eviction (M12 run D1): accounting by file, the forced step and
//! its trigger, the sidecar reclaim, and no eviction while the bucket is not
//! trusted.

mod evict_common;
mod miss_common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use evict_common::*;
use lunix_cache::evict::{CacheConfig, CacheEvictor};
use lunix_cache::inventory::State;
use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::slab::{InsertOutcome, Origin};
use lunix_format::{CommitSeq, SegId};
use lunix_iface::space::{Freed, SpaceKind};
use lunix_iface::sync::FenceState;
use miss_common::real::{cells, Fixture};
use miss_common::tier::Opts;
use miss_common::{MemDisk, EH, FH};

const CLEN: u32 = 100;
const PER_FILE: u64 = 6;

struct Rig {
    b: EvictBed,
    _dir: tempfile::TempDir,
    /// Bytes of one slab entry (header included).
    e: u64,
    ovh: u32,
}

fn rig(f: &Fixture) -> Rig {
    let ovh = f.mode.extent_ovh();
    let e = EH + u64::from(ovh) + u64::from(CLEN);
    let dir = scratch();
    let opts = Opts {
        slab_file_len: PER_FILE * e + FH,
        ..Opts::default()
    };
    let b = EvictBed::with(
        f,
        &dir.path().join("vol"),
        Arc::new(MemDisk::new()),
        opts,
        None,
    );
    Rig {
        b,
        _dir: dir,
        e,
        ovh,
    }
}

fn key(i: u32) -> Key {
    Key {
        kind: Kind::Data,
        seg: u64::from(1 + i / 6),
        off: (i % 6) * 4096,
        clen: CLEN,
    }
}

impl Rig {
    fn slab(&self) -> &lunix_cache::slab::Slab {
        self.b.tier.slab().expect("slab")
    }

    /// Inserts entries `0..n` straight into the slab (no event reaches a
    /// policy).
    fn fill(&self, n: u32) {
        for i in 0..n {
            let k = key(i);
            let len = usize::try_from(k.payload_len(self.ovh).expect("len")).expect("len");
            assert_eq!(
                self.slab().insert_as(k, &vec![7u8; len], Origin::Demand),
                InsertOutcome::Stored
            );
        }
    }

    fn cache_used(&self) -> u64 {
        self.b.space.snapshot().by_kind[SpaceKind::Cache.index()]
    }

    fn evictor(&self, batch_bytes: u64) -> CacheEvictor {
        CacheEvictor::new(self.b.tier.clone(), CacheConfig { batch_bytes }).expect("evictor")
    }
}

fn no_sidecars() -> lunix_iface::Result<BTreeSet<SegId>> {
    Ok(BTreeSet::new())
}

#[test]
fn evict_cache_accounts_by_file() {
    for f in cells() {
        let r = rig(&f);
        r.fill(18);
        let ce = r.evictor(2 * r.e);
        assert_eq!(ce.tracked(), 18, "{f:?}: the policy came from the slab");
        let used = r.cache_used();
        assert_eq!(used, r.slab().stats().file_bytes, "{f:?}: charged by file");
        // Removing entries releases nothing until a file is empty: asking for
        // one file's worth frees exactly the first file.
        let need = PER_FILE * r.e + FH;
        let Freed(got) = ce.evict(need, &no_sidecars, &|| true).expect("pass");
        assert!(got >= need, "{f:?}: {got} < {need}");
        assert_eq!(r.cache_used(), used - got, "{f:?}: the ledger gave it back");
        // The six entries of the oldest file are 6E, short of the file with
        // its header: the seventh victim is what reaches `need`.
        assert_eq!(ce.stats().evicted, PER_FILE + 1, "{f:?}");
        assert!(!r.slab().contains(&key(0)));
        assert!(!r.slab().contains(&key(6)));
        assert!(r.slab().contains(&key(7)));
        assert_eq!(ce.tracked(), 11, "{f:?}");
    }
}

#[test]
fn forced_reclaim_gets_bytes_from_files_that_stay_above_a_quarter() {
    let f = &cells()[0];
    let r = rig(f);
    r.fill(18);
    let ce = r.evictor(2 * r.e);
    // Heat the first three entries of every file: the cold half is evicted
    // and every file keeps half its entries, far above the 25 % line.
    for i in 0..18 {
        if i % 6 < 3 {
            ce.slab_hit(&key(i));
        }
    }
    let need = 4 * r.e;
    let used = r.cache_used();
    let Freed(got) = ce.evict(need, &no_sidecars, &|| true).expect("pass");
    let st = ce.stats();
    assert!(got >= need, "released {got}, wanted {need}");
    assert_eq!(r.cache_used(), used - got);
    assert!(
        st.forced_steps >= 1,
        "the plain step cannot reclaim: {st:?}"
    );
    assert_eq!(st.plain_steps, 0, "{st:?}");
    for i in 0..18 {
        assert_eq!(
            r.slab().contains(&key(i)),
            ![3, 4, 5, 9, 10].contains(&i),
            "entry {i}: only the first five cold ones go"
        );
    }
}

#[test]
fn forced_reclaim_waits_for_the_removed_bytes_to_reach_need() {
    // Fable S6: the policy knows none of these entries, so nothing is
    // removed. Dead space sits in the files (removed behind the pass's back),
    // but copying live entries for it is not this pass's business.
    let f = &cells()[0];
    let r = rig(f);
    let ce = r.evictor(2 * r.e);
    r.fill(18);
    for i in 0..3 {
        assert!(r.slab().remove(&key(i)));
    }
    assert_eq!(ce.tracked(), 0);
    let rewrites = r.slab().stats().rewrites;
    let used = r.cache_used();
    assert_eq!(
        ce.evict(10 * r.e, &no_sidecars, &|| true).expect("pass"),
        Freed(0)
    );
    assert_eq!(ce.stats().forced_steps, 0);
    assert_eq!(r.slab().stats().rewrites, rewrites, "nothing was copied");
    assert_eq!(r.cache_used(), used);
}

#[test]
fn evict_cache_frees_nothing_while_the_bucket_is_untrusted() {
    // Q12: past the fence grace a slab entry may be the only copy.
    let f = &cells()[0];
    let r = rig(f);
    r.fill(18);
    let ce = r.evictor(2 * r.e);
    r.b.auth.set_fence(FenceState::Fenced);
    r.b.clock.advance(LEASE + Duration::from_secs(241));
    assert!(
        !r.b.tier.status().remote_trusted,
        "the fixture is distrusted"
    );
    let used = r.cache_used();
    assert_eq!(
        ce.evict(u64::MAX, &no_sidecars, &|| true).expect("pass"),
        Freed(0)
    );
    assert_eq!(ce.stats().refused_untrusted, 1);
    assert_eq!(ce.stats().evicted, 0);
    assert_eq!(r.slab().stats().entries, 18);
    assert_eq!(r.cache_used(), used);
}

#[test]
fn sidecars_do_not_outgrow_the_cache() {
    // Fable M2: an evicted segment leaves a forced sidecar charged to the
    // cache. With the slab empty the cache pass reclaims them, lowest id
    // first, keeps the one a retained local commit names and the inventory
    // records, and gives the ledger the bytes back.
    for f in cells() {
        let dir = scratch();
        let b = EvictBed::new(&f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
        let c = Commits::new();
        let segs: Vec<SegId> = (1..=4)
            .map(|i| {
                let s = b.seal(&f, i, 2);
                b.upload(s);
                s
            })
            .collect();
        // Commit 1 names the third segment and is published: not a pin, but
        // retained, and `catch_up` reads it at open.
        c.put_full(1, &segs[2..3]);
        b.auth.set_published(Some(CommitSeq(1)), None);
        let pass = c.evictor(&b, pass_cfg());
        pass.evict(u64::MAX, &|| true).expect("evict the segments");
        let sidecars = b.tier.sidecars().expect("sidecars");
        assert_eq!(sidecars.ids().len(), 4, "{f:?}: one forced sidecar each");
        let side_bytes = sidecars.stats().bytes;
        assert!(side_bytes > 0);
        let cache_before = b.space.snapshot().by_kind[SpaceKind::Cache.index()];
        assert!(cache_before >= side_bytes, "{f:?}: they are charged");

        let ce = CacheEvictor::new(b.tier.clone(), CacheConfig { batch_bytes: 1 }).expect("ev");
        let ev = c.evidence(&b);
        let Freed(got) = ce
            .evict(u64::MAX, &|| ev.local_commit_segments(), &|| true)
            .expect("pass");
        assert_eq!(sidecars.ids(), vec![segs[2]], "{f:?}: the named one stays");
        assert_eq!(got, side_bytes - sidecars.stats().bytes, "{f:?}");
        assert_eq!(ce.stats().sidecars_dropped, 3, "{f:?}");
        let cache_after = b.space.snapshot().by_kind[SpaceKind::Cache.index()];
        assert_eq!(cache_after, cache_before - got, "{f:?}: the ledger agrees");
        // The inventory keeps all four records (17 bytes each).
        let inv = b.tier.inventory().expect("inventory");
        for s in &segs {
            assert_eq!(inv.get(*s).map(|e| e.state), Some(State::Evicted), "{f:?}");
        }
        // A segment in the door: proven and prepared, so its file, its record
        // and its sidecar are all there, and the unlink has not happened.
        // The cache pass keeps its sidecar (Fable D-S1); once the unlink is
        // committed a second pass drops it.
        let live = b.seal(&f, 9, 2);
        b.upload(live);
        let batch = b
            .tier
            .evict_prepare(vec![b.tier.proven_ticket(live)])
            .expect("prepare");
        assert_eq!(batch.ready(), vec![live], "{f:?}: prepared");
        assert!(b.is_local(live), "{f:?}: the file is still there");
        assert_eq!(
            inv.get(live).map(|e| e.state),
            Some(State::Evicted),
            "{f:?}: the record is written"
        );
        assert!(
            sidecars.ids().contains(&live),
            "{f:?}: the sidecar is written"
        );
        let dropped = ce.stats().sidecars_dropped;
        assert_eq!(
            ce.evict(u64::MAX, &|| ev.local_commit_segments(), &|| true)
                .expect("pass"),
            Freed(0),
            "{f:?}"
        );
        assert!(
            sidecars.ids().contains(&live),
            "{f:?}: a local segment keeps its sidecar"
        );
        assert_eq!(ce.stats().sidecars_dropped, dropped, "{f:?}");
        let results = b.tier.evict_commit_permitted(batch, &|| true);
        assert!(results.iter().all(|(_, r)| r.is_ok()), "{f:?}: {results:?}");
        assert!(!b.is_local(live), "{f:?}: unlinked");
        let Freed(got) = ce
            .evict(u64::MAX, &|| ev.local_commit_segments(), &|| true)
            .expect("second pass");
        assert!(got > 0, "{f:?}: the sidecar is reclaimable now");
        assert!(!sidecars.ids().contains(&live), "{f:?}: and was dropped");
    }
}

#[test]
fn a_failing_keep_does_not_lose_the_released_bytes() {
    // Fable D-N2: the slab files were released, then the sidecar step's
    // `keep` fails. The step reports what it freed and counts the failure.
    let f = &cells()[0];
    let r = rig(f);
    r.fill(18);
    let seg = r.b.seal(f, 1, 2);
    r.b.upload(seg);
    r.b.tier
        .evict_segment(seg)
        .expect("evict a segment: a sidecar exists");
    assert!(r.b.tier.sidecars().expect("sidecars").ids().contains(&seg));
    let ce = r.evictor(2 * r.e);
    let files_before = r.slab().stats().file_bytes;
    let Freed(got) = ce
        .evict(
            u64::MAX,
            &|| Err(lunix_iface::Error::Invalid { why: "test keep" }),
            &|| true,
        )
        .expect("the bytes released are reported, not the error");
    let files_after = r.slab().stats().file_bytes;
    assert!(got > 0, "the slab released files");
    assert_eq!(got, files_before - files_after);
    assert_eq!(ce.stats().sidecar_failures, 1);
    assert!(
        r.b.tier.sidecars().expect("sidecars").ids().contains(&seg),
        "the failing keep touched no sidecar"
    );
}

#[test]
fn the_forced_copy_stays_proportional_to_the_batch_with_realistic_files() {
    // Opus S3: 64 MiB slab files and a 1 MiB batch. Taking a batch off the
    // oldest file leaves it far above 25 % live; copying "the rest of the
    // file" for each batch would write about 60 times what it frees. The
    // pass now skips a file whose live part is above two batches and takes
    // more victims until the plain 25 % rule frees one.
    const FILE: u64 = 64 << 20;
    const BATCH: u64 = 1 << 20;
    const CHUNK: u32 = 16 << 10;
    let f = &cells()[0];
    let ovh = f.mode.extent_ovh();
    let e = EH + u64::from(ovh) + u64::from(CHUNK);
    let per_file = (FILE - FH) / e;
    let dir = scratch();
    let b = EvictBed::with(
        f,
        &dir.path().join("vol"),
        Arc::new(MemDisk::new()),
        Opts {
            slab_file_len: FILE,
            ..Opts::default()
        },
        None,
    );
    let slab = b.tier.slab().expect("slab");
    for i in 0..(3 * per_file + 10) {
        let k = Key {
            kind: Kind::Data,
            seg: 1 + i / per_file,
            off: u32::try_from(i % per_file).expect("off") * 4096,
            clen: CHUNK,
        };
        let len = usize::try_from(k.payload_len(ovh).expect("len")).expect("len");
        assert_eq!(
            slab.insert_as(k, &vec![7u8; len], Origin::Demand),
            InsertOutcome::Stored
        );
    }
    assert_eq!(slab.stats().files, 4);
    let ce = CacheEvictor::new(b.tier.clone(), CacheConfig { batch_bytes: BATCH }).expect("ev");
    let before = b.space.snapshot().by_kind[SpaceKind::Cache.index()];
    let mut released = 0;
    for _ in 0..10 {
        released += ce.evict(BATCH, &no_sidecars, &|| true).expect("slice").0;
    }
    let after = b.space.snapshot().by_kind[SpaceKind::Cache.index()];
    assert_eq!(before - after, released, "the ledger agrees");
    let copied = slab.stats().rewrite_kept * e;
    assert!(released >= 10 * BATCH, "{released}");
    assert!(
        copied <= released,
        "copied {copied} bytes to free {released}: the copy is not bounded by the batch"
    );
}

#[test]
fn adopting_the_slab_keeps_what_the_events_already_announced() {
    // Opus S5: the evictor installs the tier's events first and adopts the
    // slab after, so an entry stored in between is not missed. The adoption
    // fills gaps only: a key the feed announced keeps its lane. Here key 5 is
    // announced as a prefetch (small queue, so evicted first) before the
    // adoption lists the slab; a policy rebuilt over it would put it last in
    // the main queue and evict key 0 first.
    let f = &cells()[0];
    let r = rig(f);
    r.fill(18);
    let ce = CacheEvictor::unadopted(
        r.b.tier.clone(),
        CacheConfig {
            batch_bytes: 100 * r.e,
        },
    )
    .expect("evictor");
    // Two of 18 entries in the small queue: a tenth of the bytes, so it is
    // taken from first.
    ce.inserted(key(5), r.e, Origin::Prefetch);
    ce.inserted(key(4), r.e, Origin::Prefetch);
    ce.adopt_slab();
    assert_eq!(ce.tracked(), 18, "adopted without a duplicate");
    ce.evict(r.e, &no_sidecars, &|| true).expect("pass");
    assert!(
        !r.slab().contains(&key(5)),
        "the announced prefetch went first"
    );
    assert!(r.slab().contains(&key(0)));
}

#[test]
fn the_permit_is_asked_before_every_forced_step() {
    // Fable runF S7: with a permit that allows `k` asks, the pass reclaims
    // at most `k` files (each plain or forced step is one ask) and stops at
    // the first refusal, for every `k` up to what the free pass asks.
    let f = &cells()[0];
    let run = |allow: usize| {
        let r = rig(f);
        r.fill(18);
        let ce = r.evictor(2 * r.e);
        for i in 0..18 {
            if i % 6 < 3 {
                ce.slab_hit(&key(i));
            }
        }
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let permit = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < allow;
        ce.evict(4 * r.e, &no_sidecars, &permit).expect("pass");
        let st = ce.stats();
        (
            asked.load(std::sync::atomic::Ordering::SeqCst),
            st.plain_steps + st.forced_steps,
            st.forced_steps,
        )
    };
    let (total, steps, forced) = run(usize::MAX);
    // Every plain or forced step is asked for first. The asks of the free pass
    // are pinned again (m16h S10): a forced step that does not ask lowers the
    // number (the mutant gives 7), and a pass that changes its asks changes it
    // on purpose, with the reason in the commit.
    assert!(
        forced >= 1 && steps >= 1,
        "the free pass forces: {steps} {forced}"
    );
    assert_eq!(
        total, 10,
        "asks of the free pass ({steps} steps, {forced} forced)"
    );
    for allow in 0..=total {
        let (asked, steps, _) = run(allow);
        assert!(asked <= allow + 1, "allow {allow}: asked again after a no");
        assert!(
            steps <= u64::try_from(allow).expect("small"),
            "allow {allow}: {steps} reclaim steps without a permit each"
        );
    }
}

#[test]
fn a_refusing_permit_drops_no_sidecar() {
    // Fable runF S7: the sidecar removals are ask-guarded too.
    let f = &cells()[0];
    let run = |allow: usize| {
        let dir = scratch();
        let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
        let c = Commits::new();
        for i in 1..=3 {
            let s = b.seal(f, i, 2);
            b.upload(s);
        }
        c.evictor(&b, pass_cfg())
            .evict(u64::MAX, &|| true)
            .expect("evict the segments");
        let sidecars = b.tier.sidecars().expect("sidecars");
        assert_eq!(sidecars.ids().len(), 3, "one forced sidecar each");
        let ce = CacheEvictor::new(b.tier.clone(), CacheConfig { batch_bytes: 1 }).expect("ev");
        let asked = std::sync::atomic::AtomicUsize::new(0);
        ce.evict(u64::MAX, &no_sidecars, &|| {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < allow
        })
        .expect("pass");
        (
            3 - sidecars.ids().len(),
            ce.stats().sidecars_dropped,
            asked.load(std::sync::atomic::Ordering::SeqCst),
        )
    };
    // Each sidecar removal asks once, after the asks of the slab pass (their
    // number is the pass's business: it is read off the free run).
    let (removed, dropped, total) = run(usize::MAX);
    assert_eq!((removed, dropped), (3, 3u64));
    let before_sidecars = total - 3;
    for allow in 0..=total {
        let want = allow.saturating_sub(before_sidecars);
        let (removed, dropped, _) = run(allow);
        assert_eq!(
            (removed, dropped),
            (want, u64::try_from(want).expect("small")),
            "allow {allow}: one sidecar per ask after the slab pass's {before_sidecars}"
        );
    }
}
