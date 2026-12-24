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

#[path = "../../lunix-gc/tests/remote_common/mod.rs"]
mod remote_common;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use chain_common::{shared_rt, volume_uuid};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::footer::object_name;
use lunix_cache::tier::{TierConfig, TierDeps, TieredSegments};
use lunix_format::envelope::EnvelopeBody;
use lunix_format::segment::{
    assemble_container, decode_footer_envelope, split_container, ContainerKind, FooterBody,
};
use lunix_format::{
    CryptoMode, Epoch, Form, Hint, IdLen, ObjId, ObjectKind, PackId, SegId, TimeMs,
};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::config::RemoteGetRate;
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::half::{DedupProof, HalfParts, RemoteGc};
use lunix_gc::remote::ports::{
    Asked, Gen, HeadAnswer, Heads, LocalSide, ObjHead, RepairAnswer, RepairSink,
};
use lunix_gc::Gc;
use lunix_iface::clock::{Clock, ManualClock, SystemClock};
use lunix_iface::crypto::{ExtentCodec, MetaCodec};
use lunix_iface::gc::RemoteKey;
use lunix_iface::gc::{Collector, DeleteFence, GcBudget, RemoteDeleter, RemoteObjects};
use lunix_iface::index::ChunkIndex;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::{ExtentLocation, SegmentInfo, SegmentStore, SegmentWriter};
use lunix_s3::Lane;
use lunix_s3fault::OpKind;
use lunix_store::LocalVolume;
use lunix_sync::reap::half::{HeadWorker, RealTier, TierLocal, TierPrep, TierSeams};
use lunix_sync::reap::scan::{BucketReader, Scanner};
use lunix_sync::reap::{Prep, ReapPoints};
use lunix_testkit::{FakeAuthority, MemSpace, MemSpaceConfig, MemStore, PlainCodec};
use reap_common::*;
use remote_common::fault::FaultStore;
use remote_common::repair_scene::{flagged, listed, reference};
use remote_common::{common, oracle, volume, Fake, Policy, Vol};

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

// ------------------------------------------------------------------ M17 c15
// The collector over the real tier: a condemned, evicted segment whose cache
// records `retire_cache` has dropped is found referenced.

/// The repair floor of the scene; the rig's passes step 300 s.
const FLOOR: Duration = remote_common::REPAIR_FLOOR;

/// The publisher's repair port over the real bucket, by the rule of the
/// publisher's `repair_one`: 200 with the local size is done; an absent object
/// with no local file is lost.
struct BucketRepair {
    objs: BucketReader,
    local: MemStore,
    clock: Arc<ManualClock>,
    /// When the collector asked each HEAD.
    heads: Mutex<Vec<Duration>>,
}

impl BucketRepair {
    fn pack_len(&self, pack: PackId) -> u64 {
        lunix_iface::store::PackRead::list_packs(&self.local)
            .expect("packs")
            .iter()
            .find(|i| i.pack == pack)
            .expect("the pack is local")
            .size_bytes
    }

    /// A map pack is not under test: its bucket copy stands.
    fn head(&self, obj: ObjectRef) -> Option<u64> {
        let seg = match obj {
            ObjectRef::Segment(seg) => seg,
            ObjectRef::Pack(p) => return Some(self.pack_len(p)),
            ObjectRef::Run(_) | ObjectRef::Commit(_) => panic!("not repaired"),
        };
        self.objs.head(&rk(&Bed::key(seg))).expect("head")
    }
}

impl RepairSink for BucketRepair {
    fn repair(&self, obj: ObjectRef, _gen: Gen, not_before: Duration) -> RepairAnswer {
        if self.clock.monotonic() < not_before {
            return RepairAnswer::Pending;
        }
        let ObjectRef::Segment(seg) = obj else {
            return RepairAnswer::Done;
        };
        let local = SegmentStore::size(&self.local, seg).expect("size");
        match (self.head(obj), local) {
            (Some(_), _) => RepairAnswer::Done,
            (None, None) => RepairAnswer::Lost,
            (None, Some(_)) => panic!("the scene never repairs from a local file"),
        }
    }

    fn head_object(&self, obj: ObjectRef, not_before: Duration) -> ObjHead {
        // Recorded before the publisher's own gate, so that an early ask of
        // the collector shows.
        let now = self.clock.monotonic();
        self.heads.lock().expect("heads").push(now);
        if now < not_before {
            return ObjHead::Pending;
        }
        self.head(obj).map_or(ObjHead::Absent, ObjHead::Present)
    }

    fn withdraw(&self, _obj: ObjectRef, _gen: Gen) {}
}

/// The real `HeadWorker`, answered within the call that asks.
struct SyncHeads {
    worker: HeadWorker,
}

impl Heads for SyncHeads {
    fn request(&self, seg: SegId) -> Asked {
        self.worker.request(seg)
    }

    fn take(&self, seg: SegId) -> Option<HeadAnswer> {
        if self.worker.request(seg) != Asked::Taken {
            return None;
        }
        let started = std::time::Instant::now();
        loop {
            if let Some(a) = self.worker.take(seg) {
                return Some(a);
            }
            assert!(started.elapsed() < WAIT, "the HEAD never answered");
            std::thread::yield_now();
        }
    }
}

/// The tier's segment store, counting the listings (a mark's listing is one).
struct Watched {
    tier: Arc<TieredSegments>,
    lists: AtomicU64,
}

impl SegmentStore for Watched {
    fn read_extent_cached(&self, h: &Hint, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        self.tier.read_extent_cached(h, out)
    }
    fn reject_extent(&self, h: &Hint) {
        self.tier.reject_extent(h);
    }
    fn list_local(&self) -> lunix_iface::Result<Vec<SegmentInfo>> {
        self.tier.list_local()
    }
    fn has_remote_tier(&self) -> bool {
        self.tier.has_remote_tier()
    }
    fn open_segment(&self) -> lunix_iface::Result<Box<dyn SegmentWriter>> {
        self.tier.open_segment()
    }
    fn read_extent(&self, h: &Hint, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        self.tier.read_extent(h, out)
    }
    fn locate(&self, h: &Hint) -> lunix_iface::Result<ExtentLocation> {
        self.tier.locate(h)
    }
    fn footer(&self, seg: SegId) -> lunix_iface::Result<FooterBody> {
        SegmentStore::footer(&*self.tier, seg)
    }
    fn list(&self) -> lunix_iface::Result<Vec<SegmentInfo>> {
        let out = SegmentStore::list(&*self.tier);
        self.lists.fetch_add(1, Ordering::Relaxed);
        out
    }
    fn size(&self, seg: SegId) -> lunix_iface::Result<Option<u64>> {
        SegmentStore::size(&*self.tier, seg)
    }
    fn delete(&self, seg: SegId) -> lunix_iface::Result<u64> {
        SegmentStore::delete(&*self.tier, seg)
    }
}

/// A collector's volume (`Vol`) whose segments are read through the real tier
/// over the real bucket. The reaper is the fake: the test decides when a
/// DELETE is sent, lands and settles, and runs the real `TierPrep` for it.
struct Scene {
    v: Vol,
    fake: Arc<Fake>,
    rig: ReapRig,
    cache: tempfile::TempDir,
    auth: Arc<FakeAuthority>,
    segs: Arc<Watched>,
    repair: Arc<BucketRepair>,
    /// The dead segment, and what a reader of chunk 0 at the first commit got.
    dead: SegId,
    hint: Hint,
    bytes: Vec<u8>,
}

impl Scene {
    /// `dead` condemned, flagged, listed, uploaded and evicted.
    fn new() -> Self {
        let mut v = Vol::new(4);
        v.index.set_dedup_scope(1);
        v.write(0, 1);
        v.commit().expect("commit");
        let hint = v.hint(0);
        let dead = hint.seg;
        let mut bytes = Vec::new();
        SegmentStore::read_extent(&v.store, &hint, &mut bytes).expect("the extent");
        for seed in 2..8 {
            v.write(0, seed);
            v.commit().expect("commit");
        }
        let rig = ReapRig::new(CryptoMode::Integrity);
        let object = sealed(&v.store, dead);
        let size = u64::try_from(object.len()).expect("len");
        let key = rig.backend.volume_key(&Bed::key(dead)).expect("key");
        rig.backend
            .put_plain(&key, Bytes::from(object), Lane::Bulk)
            .expect("seed the bucket");
        let fake = Fake::with_bucket(v.store.clone(), FaultStore::new(), 1);
        fake.set_clock(v.clock.clone());
        let cache = tempfile::tempdir().expect("tempdir");
        let auth = Arc::new(FakeAuthority::new(1));
        auth.set_valid_until(Some(LEASE));
        let segs = Arc::new(Watched {
            tier: tier_of_vol(&v, &rig, cache.path(), &auth),
            lists: AtomicU64::new(0),
        });
        let repair = Arc::new(BucketRepair {
            objs: BucketReader::new(rig.backend.clone()),
            local: v.store.clone(),
            clock: v.clock.clone(),
            heads: Mutex::new(Vec::new()),
        });
        let mut s = Self {
            v,
            fake,
            rig,
            cache,
            auth,
            segs,
            repair,
            dead,
            hint,
            bytes,
        };
        s.wire();
        s.inventory()
            .mark_remote(dead, size)
            .expect("the upload is recorded");
        assert!(s.until(8, |s| listed(&s.v, s.dead)), "condemned and listed");
        assert!(flagged(&s.v, dead), "and flagged");
        s.inventory().mark_evicted(dead, size).expect("evicted");
        assert!(s.segs.tier.unlink_local(dead).expect("unlink") > 0);
        assert!(SegmentStore::size(&s.v.store, dead)
            .expect("size")
            .is_none());
        s.assert_no_dedup();
        s
    }

    /// A collector with a half over the tier as it is now.
    fn wire(&mut self) {
        let tier = self.seams();
        let objs: Arc<dyn RemoteObjects> = Arc::new(BucketReader::new(self.rig.backend.clone()));
        let heads = Arc::new(SyncHeads {
            worker: HeadWorker::start(objs, tier.clone()).expect("heads"),
        });
        let scanner = Arc::new(Scanner::new(
            Arc::new(BucketReader::new(self.rig.backend.clone())),
            Arc::new(SystemClock),
        ));
        let proof = lunix_testkit::MemIndex::new(self.v.store.mem_ids());
        proof.set_dedup_scope(1);
        let half = RemoteGc::new(HalfParts {
            scope: DedupProof::check(&proof, Epoch(1)).expect("scope"),
            config: remote_common::config_with_rate(RemoteGetRate::SameAsGc),
            auth: self.fake.clone(),
            open_floor: OpenFloor::new(ObjId::new(1, 1).expect("id")),
            confirmed_at: self.v.clock.monotonic(),
            sender: self.fake.clone(),
            local: Arc::new(TierLocal::new(tier, scanner)),
            heads,
            kinds: self.fake.clone(),
            source: self.fake.clone(),
            repair: Some(self.repair.clone()),
            repair_floor: FLOOR,
            upload_floor: Arc::new(|_| Duration::ZERO),
        });
        self.v.gc = Gc::new(Arc::new(self.v.store.clone()), self.v.cfg).with_remote(Arc::new(half));
    }

    /// A new process: the queue, the tier's memory and the collector are gone.
    fn restart(&mut self) {
        self.fake.forget_inflight();
        self.segs = Arc::new(Watched {
            tier: tier_of_vol(&self.v, &self.rig, self.cache.path(), &self.auth),
            lists: AtomicU64::new(0),
        });
        self.wire();
    }

    fn seams(&self) -> Arc<RealTier> {
        Arc::new(RealTier {
            segs: self.segs.tier.clone(),
            packs: Arc::new(self.segs.tier.packs()),
        })
    }

    fn inventory(&self) -> &lunix_cache::inventory::Inventory {
        self.segs.tier.inventory().expect("an inventory")
    }

    fn prep(&self) -> TierPrep {
        TierPrep::new(self.seams(), Arc::new(lunix_sync::reap::NoPoints))
    }

    fn key(&self) -> RemoteKey {
        rk(&Bed::key(self.dead))
    }

    /// The reaper's prep (`retire_cache`): no sidecar and no record are left.
    fn retire(&self) {
        self.prep().prepare(&self.key()).expect("prepare");
        assert!(
            self.inventory().get(self.dead).is_none(),
            "record forgotten"
        );
        assert!(!self.inventory().needs_rebuild(), "no LIST brings it back");
    }

    /// The DELETE reaches the bucket.
    fn land(&self) {
        let key = self
            .rig
            .backend
            .volume_key(&Bed::key(self.dead))
            .expect("key");
        let fence = self
            .rig
            .auth
            .delete_fence(self.rig.claimed.token())
            .expect("fence");
        self.rig.backend.delete(&key, &fence).expect("delete");
        assert!(!self.in_bucket());
    }

    fn in_bucket(&self) -> bool {
        self.rig.exists(&Bed::key(self.dead))
    }

    fn step(&mut self, max: Duration) -> lunix_iface::gc::GcProgress {
        let budget = GcBudget {
            max_duration: max,
            max_bytes: 4 << 20,
        };
        let placeholder = Gc::new(Arc::new(self.v.store.clone()), self.v.cfg);
        let mut gc = std::mem::replace(&mut self.v.gc, placeholder);
        let p = remote_common::with_view_over(&self.v, &*self.segs, &self.v.store, None, |view| {
            gc.step(view, budget)
        });
        self.v.gc = gc;
        self.assert_no_dedup();
        p.expect("step")
    }

    /// The rest of the pass in progress (or a whole one), `dt` between steps;
    /// `seen` looks at the scene after every step.
    fn finish_pass(&mut self, dt: Duration, seen: &mut dyn FnMut(&Self)) {
        for _ in 0..10_000 {
            let p = self.step(Duration::from_millis(50));
            seen(self);
            if p.done || p.state == lunix_iface::gc::GcState::Idle {
                return;
            }
            self.v.clock.advance(dt);
        }
        panic!("a pass did not finish");
    }

    fn pass(&mut self) {
        self.v.clock.advance(Duration::from_secs(300));
        self.finish_pass(Duration::from_secs(100), &mut |_| {});
    }

    /// A pass that takes little of the volume's time, for what happens before
    /// the repair floor.
    fn short_pass(&mut self, seen: &mut dyn FnMut(&Self)) {
        self.v.clock.advance(Duration::from_secs(5));
        self.finish_pass(Duration::from_secs(5), seen);
    }

    fn until(&mut self, max: usize, done: impl Fn(&Self) -> bool) -> bool {
        for _ in 0..max {
            if done(self) {
                return true;
            }
            self.pass();
        }
        done(self)
    }

    /// A listed segment stays flagged, and nothing of a flagged one is ever
    /// offered to dedup.
    fn assert_no_dedup(&self) {
        let flag = flagged(&self.v, self.dead);
        assert!(
            flag || !listed(&self.v, self.dead),
            "listed but not flagged"
        );
        if flag {
            assert!(
                self.v
                    .index
                    .get_for_dedup(&self.v.id_of(1))
                    .expect("lookup")
                    .is_none(),
                "dedup offered an entry of a flagged segment"
            );
        }
    }

    fn entry_points_at_dead(&self) -> bool {
        self.v
            .index
            .get(&self.v.id_of(1))
            .expect("lookup")
            .is_some_and(|c| c.hint.seg == self.dead)
    }

    /// Chunk 0 of the first commit, read with nothing of it local or cached.
    fn read_back(&self) -> lunix_iface::Result<Vec<u8>> {
        let mut out = Vec::new();
        SegmentStore::read_extent(&*self.segs.tier, &self.hint, &mut out)?;
        Ok(out)
    }

    fn gets(&self) -> u64 {
        let h = &self.rig.host.handle;
        u64::try_from(h.calls(OpKind::Get, "") + h.calls(OpKind::GetRange, "")).expect("calls")
    }
}

/// The tier over the collector's own segment and pack store.
fn tier_of_vol(
    v: &Vol,
    rig: &ReapRig,
    cache: &std::path::Path,
    auth: &Arc<FakeAuthority>,
) -> Arc<TieredSegments> {
    let space = MemSpace::new(
        MemSpaceConfig::new(1 << 40),
        Arc::new(ManualClock::new(TimeMs(0))),
    );
    Arc::new(
        TieredSegments::new(
            TierDeps {
                local: Arc::new(v.store.clone()),
                local_packs: Arc::new(v.store.clone()),
                backend: Some(rig.backend.asynch().clone()),
                volume: volume_uuid(),
                runtime: shared_rt().handle().clone(),
                codec: v.codec.clone(),
                meta: Arc::new(PlainCodec::new()),
                space,
                authority: auth.clone(),
                clock: Arc::new(ManualClock::new(TimeMs(0))),
                io: Arc::new(OsIo),
                dir: cache.to_path_buf(),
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

/// The segment as the bucket holds it, its footer sealed as the volume seals.
fn sealed(store: &MemStore, seg: SegId) -> Vec<u8> {
    let file = store
        .container_file(ContainerKind::Segment, seg)
        .expect("the segment");
    let parts = split_container(&file).expect("container");
    let env = decode_footer_envelope(parts.footer, Form::Mac).expect("footer");
    let EnvelopeBody::Mac { body, .. } = env.body else {
        panic!("form 0");
    };
    let footer = MetaCodec::seal(
        &PlainCodec::new(),
        ObjectKind::Footer,
        &object_name(ContainerKind::Segment, seg),
        body,
    )
    .expect("seal");
    assemble_container(
        parts.extents,
        &footer,
        seg,
        ContainerKind::Segment,
        parts.trailer.extent_count,
    )
    .expect("assemble")
}

/// Case 1: the DELETE was never sent. The HEAD finds the object and records it
/// again; the entry leaves only after the repair floor.
#[test]
fn a_referenced_retired_segment_still_in_the_bucket_is_recorded_and_kept_for_the_floor() {
    let mut s = Scene::new();
    s.retire();
    s.restart();
    let started = s.v.clock.monotonic();
    reference(&s.v, true);
    let heads_before = s.rig.host.handle.calls(OpKind::Head, "");
    let (mut recorded_while_listed, mut left_at) = (false, None);
    for _ in 0..200 {
        s.short_pass(&mut |s| {
            if listed(&s.v, s.dead) {
                recorded_while_listed |= s.inventory().get(s.dead).is_some();
            } else if left_at.is_none() {
                left_at = Some(s.v.clock.monotonic());
            }
        });
        if !listed(&s.v, s.dead) {
            break;
        }
    }
    let left_at = left_at.expect("the entry leaves");
    assert!(left_at >= started + FLOOR, "dropped before the floor");
    assert!(recorded_while_listed, "recorded again while still listed");
    assert!(s.rig.host.handle.calls(OpKind::Head, "") > heads_before);
    let heads = s.repair.heads.lock().expect("heads").clone();
    assert!(
        !heads.is_empty() && heads.iter().all(|&at| at >= started + FLOOR),
        "the collector's own HEAD waits for the floor: {heads:?}"
    );
    assert!(!flagged(&s.v, s.dead), "flag cleared");
    assert!(s.inventory().get(s.dead).is_some(), "record restored");
    assert!(s.entry_points_at_dead(), "the index entry stands");
    assert!(SegmentStore::size(&s.v.store, s.dead)
        .expect("size")
        .is_none());
    let gets = s.gets();
    assert_eq!(s.read_back().expect("read"), s.bytes);
    assert!(s.gets() > gets, "read from the bucket, nothing cached");
}

/// Case 3: the DELETE is under way and lands between the HEAD 200 and the
/// repair floor. The entry and the flag stay and the loss is counted.
#[test]
fn a_delete_landing_after_the_head_200_leaves_the_entry_listed_and_counts_it_lost() {
    let mut s = Scene::new();
    s.retire();
    s.restart();
    let started = s.v.clock.monotonic();
    reference(&s.v, true);
    for _ in 0..4 {
        s.short_pass(&mut |_| {});
        if s.inventory().get(s.dead).is_some() {
            break;
        }
    }
    assert!(s.inventory().get(s.dead).is_some(), "the HEAD said 200");
    assert!(s.v.clock.monotonic() < started + FLOOR, "before the floor");
    assert!(listed(&s.v, s.dead));
    s.land();
    for _ in 0..8 {
        s.pass();
        assert!(listed(&s.v, s.dead) && flagged(&s.v, s.dead));
    }
    let stats = s.v.gc.remote_stats().expect("stats");
    assert_eq!(stats.repair_lost, 1, "{stats:?}");
    assert!(s.entry_points_at_dead(), "the index entry stands");
    assert!(s.read_back().is_err(), "the object is gone for good");
}

/// Case 4: the reaper's prep forgot the record, the send was refused, and the
/// `Unsent` result is drained between the recheck's listing and its verdict.
/// The entry leaves as a fresh one (no HEAD, no record); the segment reads back
/// from the bucket in the same tenure.
#[test]
fn an_unsent_retired_segment_leaves_the_list_unrecorded_and_still_reads() {
    let mut s = Scene::new();
    let key = s.key().as_str().to_owned();
    assert!(s.until(8, |s| s.fake.queued().contains(&key)), "admitted");
    reference(&s.v, true);
    let base = s.segs.lists.load(Ordering::Relaxed);
    s.v.clock.advance(Duration::from_secs(300));
    // One unit a step, up to the recheck mark's listing (the pass's third).
    for n in 0.. {
        if s.segs.lists.load(Ordering::Relaxed) >= base + 3 {
            break;
        }
        assert!(!s.step(Duration::ZERO).done && n < 100, "inside the pass");
        s.v.clock.advance(Duration::from_secs(100));
    }
    s.retire();
    s.prep().cancel(&s.key());
    assert_eq!(s.fake.pump_where(Policy::Unsent, |k| k == key), 1);
    assert!(listed(&s.v, s.dead), "no verdict yet");
    s.finish_pass(Duration::from_secs(100), &mut |_| {});
    assert!(!listed(&s.v, s.dead) && !flagged(&s.v, s.dead), "left");
    assert!(s.inventory().get(s.dead).is_none(), "with no record");
    assert!(s.repair.heads.lock().expect("heads").is_empty(), "no HEAD");
    let stats = s.v.gc.remote_stats().expect("stats");
    assert_eq!(
        (stats.gone_confirmed, stats.gone_rerecorded),
        (0, 0),
        "{stats:?}"
    );
    let gets = s.gets();
    assert_eq!(s.read_back().expect("read"), s.bytes);
    assert!(s.gets() > gets, "read from the bucket, nothing cached");
    for _ in 0..4 {
        s.pass();
    }
    assert!(s.entry_points_at_dead(), "the index entry stands");
    // Empty the cache again: later marks change nothing about the read.
    s.prep().prepare(&s.key()).expect("retire");
    s.prep().cancel(&s.key());
    assert_eq!(s.read_back().expect("read"), s.bytes);
}

// ------------------------------------------------------------------ M17 c17
// A segment that is gone from the bucket and still referenced is not forgotten.

impl Scene {
    /// The segment stays listed, flagged and indexed over further passes, the
    /// loss is counted once; with the reference gone it is forgotten.
    fn kept_while_referenced_then_forgotten(&mut self) {
        for _ in 0..8 {
            self.pass();
            assert!(listed(&self.v, self.dead) && flagged(&self.v, self.dead));
            assert!(self.entry_points_at_dead(), "the index entry stands");
        }
        let stats = self.v.gc.remote_stats().expect("stats");
        assert_eq!(
            (stats.repair_lost, stats.repairs_pending),
            (1, 1),
            "{stats:?}"
        );
        reference(&self.v, false);
        let dead = self.dead;
        assert!(self.until(8, |s| !listed(&s.v, dead)), "forgotten");
        assert!(!flagged(&self.v, dead), "flag cleared");
        assert!(!self.entry_points_at_dead(), "the index entry is dropped");
        let stats = self.v.gc.remote_stats().expect("stats");
        assert_eq!(
            (stats.repair_lost, stats.repairs_pending),
            (1, 0),
            "{stats:?}"
        );
    }
}

/// Case 2, restart: a referenced segment whose DELETE landed keeps its entry.
#[test]
fn a_referenced_segment_gone_from_the_bucket_keeps_its_entry() {
    let mut s = Scene::new();
    s.retire();
    s.land();
    s.restart();
    reference(&s.v, true);
    for _ in 0..2 {
        s.pass();
    }
    s.kept_while_referenced_then_forgotten();
}

/// Case 2, same tenure: the DELETE is on the wire when the mark finds the
/// segment referenced.
#[test]
fn a_sent_delete_of_a_retired_referenced_segment_keeps_its_entry() {
    let mut s = Scene::new();
    let key = s.key().as_str().to_owned();
    assert!(s.until(8, |s| s.fake.queued().contains(&key)), "admitted");
    s.retire();
    assert!(s.prep().sending(&s.key()));
    s.fake.put_on_wire();
    reference(&s.v, true);
    for _ in 0..2 {
        s.pass();
    }
    s.land();
    assert_eq!(s.fake.pump_where(Policy::Deleted, |k| k == key), 1);
    for _ in 0..2 {
        s.pass();
    }
    let stats = s.v.gc.remote_stats().expect("stats");
    assert_eq!(stats.uncondemn_after_send, 1, "{stats:?}");
    s.kept_while_referenced_then_forgotten();
}
