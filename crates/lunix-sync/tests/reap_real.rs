//! M14 run F2: the reaper's wiring over the **real tier** with a bucket
//! (RC19, O11, O13, O15). A real volume directory (built without a lingering
//! lock), a `TieredSegments` over it and over the fault bucket, the real
//! reaper with `TierPrep`, stage C through `TierLocal`, `RealTier::read_source`
//! and the real evictor. Nothing of the tier is a fake; the bucket is the
//! fault store of the owner's rig.
//!
//! The oracle is the rig's (`remote_common/oracle.rs` of `lunix-gc`, included
//! by path): the named objects must exist on at least one side, and the tier
//! invariant of M12 holds with condemned ids exempt and nothing else.

mod chain_common;
mod lease_common;
mod reap_common;

#[path = "../../lunix-gc/tests/common/mod.rs"]
mod common;
#[path = "../../lunix-gc/tests/remote_common/fault.rs"]
mod fault;
#[path = "../../lunix-gc/tests/remote_common/oracle.rs"]
mod oracle;
#[path = "../../lunix-gc/tests/remote_common/volume.rs"]
mod volume;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chain_common::{shared_rt, volume_uuid};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::footer::object_name;
use lunix_cache::tier::{TierConfig, TierDeps, TieredSegments};
use lunix_format::segment::ContainerKind;
use lunix_format::{CryptoMode, Hint, IdLen, SegId, TimeMs};
use lunix_gc::remote::ports::{Asked, HeadAnswer, Heads, LocalSide};
use lunix_iface::clock::{ManualClock, SystemClock};
use lunix_iface::crypto::{ExtentCodec, MetaCodec};
use lunix_iface::gc::{DeleteFence, RemoteDeleter};
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::SegmentStore;
use lunix_s3::Lane;
use lunix_s3fault::OpKind;
use lunix_store::LocalVolume;
use lunix_sync::reap::half::{HeadWorker, RealTier, TierLocal, TierPrep, TierSeams};
use lunix_sync::reap::scan::{BucketReader, Scanner};
use lunix_sync::reap::{Prep, ReapPoints};
use lunix_testkit::{FakeAuthority, MemSpace, MemSpaceConfig, PlainCodec};
use reap_common::*;

const WAIT: Duration = Duration::from_secs(20);
const LEASE: Duration = Duration::from_secs(1000);

/// The owner's rig, a real volume directory and a tier over both.
struct Bed {
    rig: ReapRig,
    _tmp: tempfile::TempDir,
    vol_dir: PathBuf,
    cache_dir: PathBuf,
    tier: Arc<TieredSegments>,
    auth: Arc<FakeAuthority>,
    space: Arc<MemSpace>,
    segs: Vec<SegId>,
}

fn tier_over(
    rig: &ReapRig,
    vol: &LocalVolume,
    cache_dir: &std::path::Path,
    auth: &Arc<FakeAuthority>,
    space: &Arc<MemSpace>,
) -> Arc<TieredSegments> {
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    let codec = PlainCodec::unkeyed();
    Arc::new(
        TieredSegments::new(
            TierDeps {
                local: Arc::new(vol.clone()),
                local_packs: Arc::new(vol.clone()),
                backend: Some(rig.backend.asynch().clone()),
                volume: volume_uuid(),
                runtime: shared_rt().handle().clone(),
                codec: Arc::new(codec) as Arc<dyn ExtentCodec>,
                meta: Arc::new(codec) as Arc<dyn MetaCodec>,
                space: space.clone(),
                authority: auth.clone(),
                clock,
                io: Arc::new(OsIo),
                dir: cache_dir.to_path_buf(),
            },
            TierConfig {
                chunk_size: common::CHUNK,
                id_len: IdLen::Sixteen,
                read_timeout: Duration::from_secs(10),
                remote_grace: Duration::from_secs(240),
                pending_max: 64,
                slab_file_len: 8 << 20,
            },
        )
        .expect("a tier with a bucket"),
    )
}

impl Bed {
    /// `n` sealed segments, uploaded and recorded as in the bucket.
    fn new(n: u64) -> Self {
        let rig = ReapRig::new(CryptoMode::Plain);
        let tmp = tempfile::tempdir().expect("tempdir");
        let vol_dir = tmp.path().join("vol");
        let cache_dir = tmp.path().join("cache");
        std::fs::create_dir_all(&cache_dir).expect("cache dir");
        let built = volume::build(&vol_dir, n);
        let auth = Arc::new(FakeAuthority::new(1));
        auth.set_valid_until(Some(LEASE));
        let vol = volume::open(&vol_dir);
        let space = MemSpace::new(
            MemSpaceConfig::new(1 << 40),
            Arc::new(ManualClock::new(TimeMs(0))),
        );
        let tier = tier_over(&rig, &vol, &cache_dir, &auth, &space);
        drop(vol);
        let bed = Self {
            rig,
            _tmp: tmp,
            vol_dir,
            cache_dir,
            tier,
            auth,
            space,
            segs: built.segs,
        };
        for s in &bed.segs {
            let size = bed.upload(*s);
            bed.tier
                .inventory()
                .expect("an inventory")
                .mark_remote(*s, size)
                .expect("record");
            bed.space
                .charge(SpaceKind::Segments, size)
                .expect("the ledger holds the segment");
        }
        bed
    }

    fn key(seg: SegId) -> String {
        object_name(ContainerKind::Segment, seg)
    }

    fn file_of(&self, seg: SegId) -> PathBuf {
        self.vol_dir
            .join(lunix_format::paths::local::segment_sealed(seg))
    }

    /// Puts the local sealed file of `seg` in the bucket; its size.
    fn upload(&self, seg: SegId) -> u64 {
        let bytes = std::fs::read(self.file_of(seg)).expect("the sealed file");
        let size = u64::try_from(bytes.len()).expect("len");
        let key = self.rig.backend.volume_key(&Self::key(seg)).expect("key");
        self.rig
            .backend
            .put_plain(&key, Bytes::from(bytes), Lane::Bulk)
            .expect("seed the bucket");
        size
    }

    fn in_bucket(&self, seg: SegId) -> bool {
        self.rig.exists(&Self::key(seg))
    }

    fn is_local(&self, seg: SegId) -> bool {
        self.file_of(seg).exists()
    }

    fn recorded(&self, seg: SegId) -> bool {
        self.tier
            .inventory()
            .expect("an inventory")
            .get(seg)
            .is_some()
    }

    fn seams(&self) -> Arc<RealTier> {
        Arc::new(RealTier {
            segs: self.tier.clone(),
            packs: Arc::new(self.tier.packs()),
        })
    }

    /// A reaper whose prep is the real `TierPrep` over this tier.
    fn reaper(&self, points: Arc<dyn ReapPoints>) -> lunix_sync::reap::Reaper {
        let prep: Arc<dyn Prep> = Arc::new(TierPrep::new(self.seams(), points.clone()));
        self.rig
            .builder()
            .prep(prep)
            .points(points)
            .build()
            .expect("reaper")
    }

    fn fence(&self) -> DeleteFence {
        self.rig
            .auth
            .delete_fence(self.rig.claimed.token())
            .expect("a live owner has a fence")
    }

    /// The segment is evicted: its record says so and its file is gone, as
    /// the evict door leaves it.
    fn evict(&self, seg: SegId) {
        let size = std::fs::metadata(self.file_of(seg)).expect("file").len();
        self.tier
            .inventory()
            .expect("an inventory")
            .mark_evicted(seg, size)
            .expect("evicted");
        assert!(self.tier.unlink_local(seg).expect("unlink") > 0);
        assert!(!self.is_local(seg));
    }

    /// A restart: nothing in memory (marks, queue) but the directories and
    /// the bucket. The volume is reopened, so a lingering lock would refuse.
    fn restart(self) -> Self {
        let Self {
            rig,
            _tmp,
            vol_dir,
            cache_dir,
            tier,
            auth,
            space,
            segs,
        } = self;
        drop(tier);
        // The tier's own tasks on the runtime let go of the volume a moment
        // after the last handle is dropped: wait for the lock, bounded.
        let started = std::time::Instant::now();
        let vol = loop {
            match LocalVolume::open(
                &vol_dir,
                Arc::new(PlainCodec::unkeyed()),
                lunix_store::StoreOptions {
                    allow_tmpfs: true,
                    ..lunix_store::StoreOptions::default()
                },
            ) {
                Ok(v) => break v,
                Err(e) => {
                    assert!(started.elapsed() < WAIT, "the volume lock stays held: {e}");
                    std::thread::yield_now();
                }
            }
        };
        let tier = tier_over(&rig, &vol, &cache_dir, &auth, &space);
        Self {
            rig,
            _tmp,
            vol_dir,
            cache_dir,
            tier,
            auth,
            space,
            segs,
        }
    }

    /// The M12 invariant over `all` (the volume's segments), `condemned`
    /// exempt: the segments of the bucket that are neither local nor
    /// recorded.
    fn invariant(&self, condemned: &[SegId]) -> Vec<lunix_format::ObjId> {
        let bucket: BTreeSet<SegId> = self
            .segs
            .iter()
            .copied()
            .filter(|s| self.in_bucket(*s))
            .collect();
        let local = self
            .segs
            .iter()
            .copied()
            .filter(|s| self.is_local(*s))
            .collect();
        let recorded = self
            .segs
            .iter()
            .copied()
            .filter(|s| self.recorded(*s))
            .collect();
        oracle::tier_invariant(
            &bucket,
            &local,
            &recorded,
            &condemned.iter().copied().collect(),
        )
    }
}

/// RC19 and O5 to O7 over the real tier: a segment goes through the prep, the
/// DELETE and stage C, once with a local file and once evicted.
#[test]
fn tier_prep_and_stage_c_over_a_real_tier_with_a_bucket() {
    let bed = Bed::new(3);
    let (local, evicted, kept) = (bed.segs[0], bed.segs[1], bed.segs[2]);
    bed.evict(evicted);
    let scanner = Arc::new(Scanner::new(
        Arc::new(BucketReader::new(bed.rig.backend.clone())),
        Arc::new(SystemClock),
    ));
    let stage_c = TierLocal::new(bed.seams(), scanner);
    let reaper = bed.reaper(Arc::new(lunix_sync::reap::NoPoints));
    for seg in [local, evicted] {
        assert!(
            bed.in_bucket(seg) && bed.recorded(seg),
            "state exists: {seg:?}"
        );
        let key = rk(&Bed::key(seg));
        let report = reaper
            .delete_batch(&bed.fence(), std::slice::from_ref(&key))
            .expect("report");
        assert_eq!(report.deleted, vec![key], "{seg:?}");
        // Remote first: the object is gone, the local file is not (yet).
        assert!(!bed.in_bucket(seg), "{seg:?}: the DELETE landed");
        assert_eq!(
            bed.is_local(seg),
            seg == local,
            "{seg:?}: the file waits for stage C"
        );
        // The prep forgot the record and the mark stands until stage C.
        assert!(!bed.recorded(seg), "{seg:?}: the record was forgotten");
        assert!(bed.tier.is_condemned(seg), "{seg:?}: the mark stands");
        // Stage C: unlink (0 bytes for an evicted segment), then the clear.
        let freed = stage_c.unlink_segment(seg).expect("unlink");
        assert_eq!(freed > 0, seg == local, "{seg:?}: bytes freed");
        assert!(!bed.is_local(seg));
        assert!(stage_c.clear_segment_mark(seg), "{seg:?}");
        assert!(!bed.tier.is_condemned(seg), "{seg:?}: the mark is cleared");
    }
    // The untouched segment is where it was.
    assert!(bed.in_bucket(kept) && bed.is_local(kept) && bed.recorded(kept));
    assert!(bed.invariant(&[]).is_empty());
}

/// RC1 and O2 over the real tier: a prepared key that is not sent is undone
/// (the mark goes), and a key that was sent keeps its mark.
#[test]
fn prep_cancel_undoes_an_unsent_mark_and_a_sent_mark_stays() {
    let bed = Bed::new(2);
    let prep = TierPrep::new(bed.seams(), Arc::new(lunix_sync::reap::NoPoints));
    let (a, b) = (bed.segs[0], bed.segs[1]);
    let (ka, kb) = (rk(&Bed::key(a)), rk(&Bed::key(b)));
    prep.prepare(&ka).expect("prepare");
    assert!(bed.tier.is_condemned(a) && !bed.recorded(a));
    prep.cancel(&ka);
    assert!(!bed.tier.is_condemned(a), "an unsent key is undone");
    prep.prepare(&kb).expect("prepare");
    assert!(prep.sending(&kb), "a mark stands: send");
    prep.cancel(&kb);
    assert!(bed.tier.is_condemned(b), "a sent key keeps its mark");
    assert!(!prep.sending(&rk(&Bed::key(a))), "no mark, nothing is sent");
}

/// O14 over the real tier: the extents of a segment that is only in the
/// bucket come back by ranged GETs, in order, byte for byte what the local
/// file held, with the bytes the tier fetched and the footer.
#[test]
fn real_tier_reads_a_source_only_in_the_bucket_by_ranged_gets() {
    let bed = Bed::new(1);
    let seg = bed.segs[0];
    let footer = SegmentStore::footer(&bed.tier.gc(), seg).expect("footer");
    let mut entries = footer.entries.clone();
    entries.sort_by_key(|e| e.off);
    let hints: Vec<Hint> = entries
        .iter()
        .map(|e| Hint {
            seg,
            off: e.off,
            clen: e.clen,
        })
        .collect();
    assert_eq!(hints.len(), 2, "the segment has two extents");
    let want: Vec<Vec<u8>> = hints
        .iter()
        .map(|h| {
            let mut out = Vec::new();
            SegmentStore::read_extent(&*bed.tier, h, &mut out).expect("local read");
            out
        })
        .collect();
    bed.evict(seg);
    let gets_before = bed.rig.host.handle.calls(OpKind::GetRange, "")
        + bed.rig.host.handle.calls(OpKind::Get, "");
    let real = RealTier {
        segs: bed.tier.clone(),
        packs: Arc::new(bed.tier.packs()),
    };
    let steps = std::sync::atomic::AtomicU64::new(0);
    let answer = real.read_source(seg, std::slice::from_ref(&hints), &|| {
        steps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    let got: Vec<Vec<u8>> = answer
        .results
        .into_iter()
        .map(|r| r.expect("an extent"))
        .collect();
    assert_eq!(got, want, "the bytes the local file held");
    assert!(answer.fetched > 0, "the tier fetched bytes");
    assert!(answer.footer.is_ok(), "the footer comes with the answer");
    assert!(steps.load(std::sync::atomic::Ordering::Relaxed) >= 2);
    let gets_after = bed.rig.host.handle.calls(OpKind::GetRange, "")
        + bed.rig.host.handle.calls(OpKind::Get, "");
    assert!(gets_after > gets_before, "the bytes came from the bucket");
    assert!(
        answer.fetched
            <= u64::try_from(want.iter().map(Vec::len).sum::<usize>()).expect("len") + (1 << 20),
        "at most the live bytes plus 1 MiB"
    );
}

/// RC19: the reaper is killed at each of its own points and at the tier
/// prep's `gc.remote.after_forget`, for a local segment and an evicted one.
/// After the kill the oracle sees every named object (the live segment is in
/// the bucket and on disk) and the tier invariant holds with the condemned
/// segment exempt, and only then; after a restart the HEAD of the unlisted
/// segment re-records it (K5) or confirms it gone, a second DELETE finishes,
/// and nothing is left of the segment on either side.
#[test]
fn kills_at_every_reaper_point_on_the_real_tier_converge_with_the_oracle() {
    let points = [
        "gc.remote.after_forget",
        "reap.before_send",
        "reap.after_send",
    ];
    for point in points {
        for evicted in [false, true] {
            let what = format!("{point} evicted={evicted}");
            let mut bed = Bed::new(2);
            let (victim, live) = (bed.segs[0], bed.segs[1]);
            if evicted {
                bed.evict(victim);
            }
            let key = rk(&Bed::key(victim));
            // The kill.
            let crash = CrashAt::new(point);
            let reaper = bed.reaper(crash.clone());
            let report = reaper
                .delete_batch(&bed.fence(), std::slice::from_ref(&key))
                .expect("report");
            assert!(
                crash.hit_names().contains(&point),
                "{what}: the point was reached"
            );
            let sent = point == "reap.after_send";
            assert_eq!(report.deleted.len(), 0, "{what}: no confirmed delete");
            assert_eq!(
                report.ambiguous.len(),
                usize::from(sent),
                "{what}: {report:?}"
            );
            assert_eq!(
                report.unsent.len(),
                usize::from(!sent),
                "{what}: {report:?}"
            );
            assert_eq!(
                bed.in_bucket(victim),
                !sent,
                "{what}: the DELETE landed or did not"
            );
            assert!(!bed.recorded(victim), "{what}: the prep forgot the record");
            assert_eq!(
                bed.is_local(victim),
                !evicted,
                "{what}: the file is as it was"
            );
            // The oracle: what a root names is there, the invariant holds
            // only with the condemned segment exempt.
            assert!(
                bed.in_bucket(live) && bed.is_local(live) && bed.recorded(live),
                "{what}"
            );
            if evicted && !sent {
                assert_eq!(
                    bed.invariant(&[]),
                    vec![victim],
                    "{what}: no file, no record, in the bucket: only the condemned list excuses it"
                );
            }
            assert!(bed.invariant(&[victim]).is_empty(), "{what}");
            // The restart: the reaper and the tier are gone, the volume is
            // reopened (the lock is free).
            drop(reaper);
            bed = bed.restart();
            if !sent || evicted {
                // The next pass finds the segment flagged and unlisted (or
                // listed): the HEAD says 200 and the segment is recorded; a
                // DELETE that landed on an evicted segment (S7 of review 49)
                // is a 404, and nothing is recorded.
                let objs: Arc<dyn lunix_iface::gc::RemoteObjects> =
                    Arc::new(BucketReader::new(bed.rig.backend.clone()));
                let heads = HeadWorker::start(objs, bed.seams()).expect("heads");
                assert_eq!(heads.request(victim), Asked::Taken, "{what}");
                let started = std::time::Instant::now();
                let answer = loop {
                    if let Some(a) = heads.take(victim) {
                        break a;
                    }
                    assert!(started.elapsed() < WAIT, "{what}: the HEAD never answered");
                    std::thread::yield_now();
                };
                if sent {
                    assert_eq!(answer, HeadAnswer::Absent, "{what}: the DELETE landed");
                    assert!(!bed.recorded(victim), "{what}: nothing recorded for a 404");
                } else {
                    assert_eq!(answer, HeadAnswer::Present, "{what}");
                    assert!(bed.recorded(victim), "{what}: re-recorded");
                }
                assert!(
                    bed.invariant(&[]).is_empty(),
                    "{what}: whole again, nothing exempt"
                );
            }
            // The second DELETE finishes it.
            let reaper = bed.reaper(Arc::new(lunix_sync::reap::NoPoints));
            let report = reaper
                .delete_batch(&bed.fence(), std::slice::from_ref(&key))
                .expect("report");
            // A 200 for a key that is not there is a delete (the client's
            // answer), so the second request finishes both cases.
            assert_eq!(report.deleted, vec![key.clone()], "{what}");
            let scanner = Arc::new(Scanner::new(
                Arc::new(BucketReader::new(bed.rig.backend.clone())),
                Arc::new(SystemClock),
            ));
            let stage_c = TierLocal::new(bed.seams(), scanner);
            stage_c.unlink_segment(victim).expect("unlink");
            assert!(stage_c.clear_segment_mark(victim), "{what}");
            assert!(
                !bed.in_bucket(victim) && !bed.is_local(victim),
                "{what}: gone on both sides"
            );
            assert!(
                bed.in_bucket(live) && bed.is_local(live),
                "{what}: the live one stayed"
            );
            assert!(bed.invariant(&[]).is_empty(), "{what}");
        }
    }
}

/// O13 and design row 36: a segment the tier condemned in this tenure is
/// never evicted (the mark). The mark is memory only and is gone after a
/// restart, so the daemon seeds the persisted condemned list into the new
/// tier's marks before its evictor starts (M16 run F, `seed_delete_marks`):
/// the second half of this test flips from "the evictor takes it (waste, not
/// loss)" to "the evictor still skips it".
#[test]
fn the_evictor_skips_a_condemned_segment_and_a_restart_loses_the_mark_safely() {
    use lunix_cache::evict::{Evidence, Role, SegmentConfig, SegmentEvictor};
    let mut bed = Bed::new(2);
    let (victim, other) = (bed.segs[0], bed.segs[1]);
    let commits = lunix_testkit::MemStore::new();
    let cfg = SegmentConfig {
        batch: 1,
        head_cap: 1000,
        pin_cap: 1000,
        unproven_for: Duration::from_secs(10),
    };
    let evictor = |bed: &Bed| {
        let codec = PlainCodec::new();
        SegmentEvictor::open(
            bed.tier.clone(),
            Evidence::new(
                bed.tier.clone(),
                bed.auth.clone(),
                Arc::new(commits.clone()),
                Arc::new(commits.clone()),
                Arc::new(codec),
            ),
            bed.auth.clone(),
            Arc::new(ManualClock::new(TimeMs(0))),
            cfg,
            Role::Cache,
        )
        .expect("the pass")
    };
    // In this tenure: the prep marked it; the pass takes the other one only.
    bed.tier.retire_cache(victim).expect("prep");
    assert!(bed.tier.is_condemned(victim));
    let freed = evictor(&bed).evict(u64::MAX, &|| true).expect("pass");
    assert!(freed.0 > 0, "state exists: the pass evicted something");
    assert!(bed.is_local(victim), "the condemned segment is not evicted");
    assert!(!bed.is_local(other), "the other segment was");
    // A restart: the mark is gone.
    bed = bed.restart();
    assert!(!bed.tier.is_condemned(victim), "the mark is memory only");
    // The daemon's step: the persisted condemned list is the skip set.
    assert_eq!(bed.tier.seed_delete_marks([victim]), 1);
    assert!(bed.tier.is_condemned(victim), "the seed is the mark again");
    evictor(&bed)
        .evict(u64::MAX, &|| true)
        .expect("pass after the restart");
    assert!(
        bed.is_local(victim),
        "a seeded segment is not evicted after a restart"
    );
    assert!(bed.in_bucket(victim), "and the bucket still holds it");
    assert!(
        !bed.recorded(victim),
        "nothing was recorded for a segment that stayed"
    );
    assert!(bed.invariant(&[]).is_empty(), "no exemption is needed");
}

/// M1 (STOP b), the reaper side: a segment whose mark was seeded (`Sent`) is
/// queued and its key is cancelled after the prep and before the wire. The
/// deleter refuses to send, settles `Unsent(Cancelled)` (never ambiguous, never
/// stuck), the tier's cancel refuses the `Sent` mark, so the mark stays and the
/// collector's next mark may un-condemn the entry without the evictor taking
/// the object. Nothing reaches the bucket.
#[test]
fn a_seeded_mark_cancelled_before_the_send_sends_nothing_and_the_mark_stays() {
    use lunix_gc::remote::ports::{Sender, Settle, Unsent as GcUnsent};
    use lunix_sync::reap::half::ReaperSender;
    use lunix_sync::reap::Reaper;
    use std::sync::{OnceLock, Weak};

    let bed = Bed::new(2);
    let victim = bed.segs[0];
    assert_eq!(bed.tier.seed_delete_marks([victim]), 1);
    let key = rk(&Bed::key(victim));
    // The hook runs on the worker, after the prep and before the second check:
    // the key is queued and unsettled, the cancel is the collector's.
    let slot: Arc<OnceLock<Weak<Reaper>>> = Arc::new(OnceLock::new());
    let hook_key = key.clone();
    let hook_slot = slot.clone();
    let points = CrashAt::watching(move |name| {
        if name == "gc.remote.after_forget" {
            let reaper = hook_slot
                .get()
                .and_then(Weak::upgrade)
                .expect("the reaper is set before the submit");
            assert!(reaper.cancel(&hook_key), "the key is unsettled");
        }
    });
    let reaper = Arc::new(bed.reaper(points.clone()));
    slot.set(Arc::downgrade(&reaper)).expect("set once");
    let sender = ReaperSender::new(reaper.clone());
    sender.submit(&key).expect("queued");
    assert!(reaper.wait_idle(WAIT), "the key settled");
    assert!(
        points.hit_names().contains(&"gc.remote.after_forget"),
        "state exists: the cancel ran"
    );
    let settled = sender.drain();
    assert_eq!(settled.len(), 1, "{settled:?}");
    assert_eq!(settled[0].key, key);
    assert_eq!(
        settled[0].settle,
        Settle::Unsent(GcUnsent::Cancelled),
        "the collector sees an unsent key: it may un-condemn"
    );
    let ops = &bed.rig.host.handle;
    assert_eq!(
        ops.calls(OpKind::Delete, "") + ops.calls(OpKind::DeleteBatch, ""),
        0,
        "no DELETE reached the bucket"
    );
    assert!(bed.in_bucket(victim), "the object is still there");
    assert!(
        !reaper.may_have_sent(&key),
        "the reaper did not send it, so it does not claim to have"
    );
    assert!(
        bed.tier.is_condemned(victim),
        "the seeded mark survives the refused cancel"
    );
    assert_eq!(reaper.stats().unsent_cancel, 1);
}

/// M1 scenario 2: in this tenure the tier's mark is raised to `Sent` BEFORE the
/// DELETE goes out. A DELETE parked at the bucket is on the wire: the tier's
/// cancel must already refuse (the evictor's HEAD could otherwise see a 200
/// and the DELETE land afterwards).
#[test]
fn the_mark_is_sent_before_the_delete_is_on_the_wire() {
    let bed = Bed::new(2);
    let (victim, live) = (bed.segs[0], bed.segs[1]);
    let key = rk(&Bed::key(victim));
    let reaper = bed.reaper(Arc::new(lunix_sync::reap::NoPoints));
    let handle = &bed.rig.host.handle;
    handle.hold_all(true);
    let report = std::thread::scope(|s| {
        let worker = s.spawn(|| reaper.delete_batch(&bed.fence(), std::slice::from_ref(&key)));
        let started = std::time::Instant::now();
        while !bed
            .rig
            .bucket
            .held()
            .iter()
            .any(|o| matches!(o.kind, OpKind::Delete | OpKind::DeleteBatch))
        {
            assert!(
                started.elapsed() < WAIT,
                "the DELETE never reached the bucket"
            );
            std::thread::yield_now();
        }
        let refused = !bed.tier.cancel_delete(victim);
        let marked = bed.tier.is_condemned(victim);
        handle.release_all();
        let report = worker.join().expect("the batch thread").expect("report");
        assert!(
            refused,
            "the cancel took a mark whose DELETE is on the wire"
        );
        assert!(marked, "the mark stands while the DELETE is parked");
        report
    });
    assert_eq!(
        report.deleted,
        vec![key],
        "the DELETE went out once released"
    );
    assert!(!bed.in_bucket(victim) && bed.in_bucket(live));
}

/// Review m16i S9: the same through the queued worker path (`submit`, the path
/// the collector's keys take), not only the direct batch: the mark is `Sent`
/// before the DELETE is on the wire.
#[test]
fn the_queued_worker_marks_sent_before_the_delete_is_on_the_wire() {
    let bed = Bed::new(2);
    let (victim, live) = (bed.segs[0], bed.segs[1]);
    let key = rk(&Bed::key(victim));
    let reaper = bed.reaper(Arc::new(lunix_sync::reap::NoPoints));
    let handle = &bed.rig.host.handle;
    handle.hold_all(true);
    reaper.submit(key.clone()).expect("queued");
    let started = std::time::Instant::now();
    while !bed
        .rig
        .bucket
        .held()
        .iter()
        .any(|o| matches!(o.kind, OpKind::Delete | OpKind::DeleteBatch))
    {
        assert!(
            started.elapsed() < WAIT,
            "the worker's DELETE never reached the bucket"
        );
        std::thread::yield_now();
    }
    let refused = !bed.tier.cancel_delete(victim);
    let marked = bed.tier.is_condemned(victim);
    handle.release_all();
    assert!(reaper.wait_idle(WAIT), "the key settled");
    assert!(
        refused,
        "the cancel took a mark whose DELETE is on the wire"
    );
    assert!(marked, "the mark stands while the DELETE is parked");
    assert!(!bed.in_bucket(victim) && bed.in_bucket(live));
    assert_eq!(reaper.drain().len(), 1, "one settled key");
}

/// Review m16i M1/S4: `close_queue` closes the queue without joining the
/// worker: a later `submit` and a later direct batch (the evidence prune)
/// answer `Closed`, nothing is sent, and the reaper is idle at once.
#[test]
fn a_closed_queue_refuses_a_submit_and_a_direct_batch() {
    use lunix_sync::reap::SubmitError;
    let bed = Bed::new(2);
    let victim = bed.segs[0];
    let key = rk(&Bed::key(victim));
    let reaper = bed.reaper(Arc::new(lunix_sync::reap::NoPoints));
    assert!(!reaper.is_closed(), "state exists: open before");
    reaper.close_queue();
    assert!(reaper.is_closed());
    assert_eq!(reaper.submit(key.clone()).err(), Some(SubmitError::Closed));
    let e = reaper
        .delete_batch(&bed.fence(), std::slice::from_ref(&key))
        .expect_err("a direct batch after the close");
    assert!(matches!(e, lunix_iface::Error::Closed), "{e:?}");
    assert!(reaper.wait_idle(WAIT), "idle");
    let ops = &bed.rig.host.handle;
    assert_eq!(
        ops.calls(OpKind::Delete, "") + ops.calls(OpKind::DeleteBatch, ""),
        0,
        "nothing was sent"
    );
    assert!(bed.in_bucket(victim));
}

/// Review m16ifix S6: the evidence prune's direct batch counts as unsettled
/// while its DELETE is parked at the bucket, so the stop's `wait_idle` is false
/// until the DELETE ends (the `prune_evidence` doc relies on it).
#[test]
fn wait_idle_is_false_while_a_direct_batch_is_held() {
    let bed = Bed::new(2);
    let victim = bed.segs[0];
    let key = rk(&Bed::key(victim));
    let reaper = bed.reaper(Arc::new(lunix_sync::reap::NoPoints));
    assert!(reaper.wait_idle(Duration::from_millis(50)), "idle before");
    let handle = &bed.rig.host.handle;
    handle.hold_all(true);
    std::thread::scope(|s| {
        let worker = s.spawn(|| reaper.delete_batch(&bed.fence(), std::slice::from_ref(&key)));
        let started = std::time::Instant::now();
        while !bed
            .rig
            .bucket
            .held()
            .iter()
            .any(|o| matches!(o.kind, OpKind::Delete | OpKind::DeleteBatch))
        {
            assert!(
                started.elapsed() < WAIT,
                "the DELETE never reached the bucket"
            );
            std::thread::yield_now();
        }
        let idle_while_held = reaper.wait_idle(Duration::from_millis(100));
        handle.release_all();
        worker.join().expect("the batch thread").expect("report");
        assert!(
            !idle_while_held,
            "wait_idle was true with a direct batch parked at the bucket"
        );
    });
    assert!(reaper.wait_idle(WAIT), "idle once the batch ended");
}
