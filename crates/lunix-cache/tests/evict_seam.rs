//! The evict door of the tier (M12, B4b): the durable order, the persist rule
//! (token and reset generation), the lease checks, the sidecar comparison,
//! the batch, and a reader that is open during the unlink.

mod evict_common;
mod miss_common;

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use evict_common::*;
use lunix_cache::inventory::State;
use lunix_cache::slab::io::{OpenMode, SlabFile, SlabIo};
use lunix_cache::tier::evict::{EvictOutcome, Skip};
use lunix_cache::tier::footer::parse_trailer;
use lunix_format::segment::ContainerKind;
use lunix_format::SegId;
use lunix_iface::store::SegmentStore;
use lunix_iface::sync::FenceState;
use lunix_s3fault::{Calls, Fault, OpKind};
use miss_common::real::{build, cells, Fixture};
use miss_common::MemDisk;

/// A cache disk that tells what is local at each rename, so the order of the
/// durable steps can be read off.
struct Trace {
    disk: MemDisk,
    log: Arc<Mutex<Vec<String>>>,
    probe: Mutex<Option<Box<dyn Fn() -> bool + Send>>>,
}

impl std::fmt::Debug for Trace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Trace")
    }
}

impl SlabIo for Trace {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        self.disk.create_dir_all(dir)
    }
    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        self.disk.list(dir)
    }
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Arc<dyn SlabFile>> {
        self.disk.open(path, mode)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.disk.rename(from, to)?;
        let name = to.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let kind = if name == "inventory" {
            "inventory"
        } else if name.len() == 16 {
            "sidecar"
        } else {
            return Ok(());
        };
        let local = self
            .probe
            .lock()
            .expect("probe")
            .as_ref()
            .is_some_and(|p| p());
        self.log
            .lock()
            .expect("log")
            .push(format!("{kind}:{}", if local { "local" } else { "gone" }));
        Ok(())
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        self.disk.remove(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.disk.sync_dir(dir)
    }
}

fn bed(f: &Fixture) -> (EvictBed, tempfile::TempDir, MemDisk) {
    let dir = scratch();
    let disk = MemDisk::new();
    let root = dir.path().join("vol");
    let b = EvictBed::new(f, &root, Arc::new(disk.clone()));
    (b, dir, disk)
}

fn evicted(o: EvictOutcome) -> (u64, u64) {
    match o {
        EvictOutcome::Evicted { freed, sidecar } => (freed, sidecar),
        other => panic!("not evicted: {other:?}"),
    }
}

#[test]
fn an_evicted_segment_is_read_from_its_sidecar_and_the_bucket() {
    for f in cells() {
        let (b, _dir, _disk) = bed(&f);
        let seg = b.seal(&f, 1, 3);
        let size = b.upload(seg);
        let charged = b.segments_charged();
        let footer = b.vol.footer(seg).expect("footer");
        assert!(b.is_local(seg));

        let (freed, sidecar) = evicted(b.tier.evict_segment(seg).expect("evict"));
        assert_eq!(freed, size, "{f:?}: the unlink freed the file");
        assert!(sidecar > 0, "{f:?}: a sidecar was written");
        assert!(!b.is_local(seg), "{f:?}: the file is gone");
        assert_eq!(b.segments_charged(), charged - freed, "{f:?}: released");

        // The record, the sidecar and the answers of the tier.
        let inv = b.tier.inventory().expect("inventory");
        let rec = inv.get(seg).expect("the record");
        assert_eq!((rec.state, rec.size), (State::Evicted, size), "{f:?}");
        assert_eq!(b.tier.size(seg).expect("size"), None, "{f:?}");
        assert_eq!(b.tier.remote_size(seg), Some(size), "{f:?}");
        let gets = b.count(OpKind::Get) + b.count(OpKind::GetRange);
        assert_eq!(b.tier.footer(seg).expect("footer"), footer, "{f:?}");
        assert_eq!(
            b.count(OpKind::Get) + b.count(OpKind::GetRange),
            gets,
            "{f:?}: the footer came from the sidecar"
        );

        // A read opened after the unlink is served from the bucket, in the
        // views of a guest and of GC.
        for view in [b.tier.demand(), b.tier.gc()] {
            let mut out = Vec::new();
            view.read_extent(&b.hint_from(&footer, seg, 1), &mut out)
                .expect("read after the eviction");
            assert!(!out.is_empty());
        }
        assert!(
            b.count(OpKind::GetRange) > 0,
            "{f:?}: it went to the bucket"
        );
        let st = b.tier.stats();
        assert_eq!((st.evicted_segments, st.evicted_bytes), (1, size), "{f:?}");
    }
}

impl EvictBed {
    fn hint_from(
        &self,
        footer: &lunix_format::segment::FooterBody,
        seg: SegId,
        i: usize,
    ) -> lunix_format::Hint {
        let mut e = footer.entries.clone();
        e.sort_by_key(|x| x.off);
        lunix_format::Hint {
            seg,
            off: e[i].off,
            clen: e[i].clen,
        }
    }
}

#[test]
fn the_sidecar_and_the_record_are_durable_before_the_unlink() {
    let f = &cells()[0];
    let dir = scratch();
    let root = dir.path().join("vol");
    let vol = create_volume(&root, f);
    let seg = seal_segment(&vol, f, 1, 3);
    let log = Arc::new(Mutex::new(Vec::new()));
    let trace = Arc::new(Trace {
        disk: MemDisk::new(),
        log: log.clone(),
        probe: Mutex::new(None),
    });
    let probe_vol = vol.clone();
    *trace.probe.lock().expect("probe") = Some(Box::new(move || {
        probe_vol.size(seg).expect("size").is_some()
    }));
    let b = EvictBed::over(f, vol, &root, lunix_s3fault::Bucket::new(), trace);
    b.upload(seg);
    b.charge_segment(seg);
    evicted(b.tier.evict_segment(seg).expect("evict"));
    let log = log.lock().expect("log").clone();
    assert_eq!(
        log,
        ["sidecar:local", "inventory:local"],
        "both are renamed while the file is still there"
    );
    assert!(!b.is_local(seg));
}

#[test]
fn a_batch_is_one_inventory_rewrite_and_all_is_durable_before_any_unlink() {
    let f = &cells()[0];
    let (b, _dir, disk) = bed(f);
    let segs: Vec<SegId> = (1..=3).map(|i| b.seal(f, i, 2)).collect();
    for s in &segs {
        b.upload(*s);
    }
    let writes = b.tier.inventory().expect("inventory").stats().writes;
    let tickets: Vec<_> = segs.iter().map(|s| b.tier.proven_ticket(*s)).collect();
    let batch = b.tier.evict_prepare(tickets).expect("prepare");
    assert_eq!(batch.ready(), segs);
    assert_eq!(
        b.tier.inventory().expect("inventory").stats().writes,
        writes + 1,
        "one rewrite for the batch"
    );
    // Nothing is unlinked yet, and everything is on the (power-loss) disk.
    for s in &segs {
        assert!(b.is_local(*s));
    }
    disk.crash();
    let inv = lunix_cache::inventory::Inventory::open(Arc::new(disk.clone()), &b.root)
        .expect("reopen the inventory");
    for s in &segs {
        assert_eq!(inv.get(*s).map(|e| e.state), Some(State::Evicted));
    }
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(results.len(), 3);
    for (_, r) in results {
        evicted(r.expect("commit"));
    }
    for s in &segs {
        assert!(!b.is_local(*s));
    }
}

// ---- the persist rule -----------------------------------------------------

#[test]
fn evict_vs_delete_race() {
    let f = &cells()[0];

    // A delete after the ticket and before the sidecar: the first check stops
    // it and nothing is written.
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    b.tier.delete(seg).expect("GC deletes it");
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    assert_eq!(batch.skipped(), [(seg, Skip::NotLocal)], "the file is gone");

    // A delete after the ticket: its bump makes the token stale (whether or
    // not its later steps ran).
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    let sidecars = b.tier.sidecars().expect("sidecars");
    let _ = b.tier.delete(seg);
    assert!(b.tier.is_condemned(seg));
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    assert!(sidecars.ids().is_empty(), "no sidecar for a condemned one");
    assert!(
        matches!(batch.skipped(), [(_, Skip::NotLocal | Skip::Condemned)]),
        "{:?}",
        batch.skipped()
    );

    // A delete between the durable steps and the unlink: the unlink is
    // stopped, and no `Evicted` record remains for the deleted segment.
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    assert_eq!(batch.ready(), [seg]);
    let inv = b.tier.inventory().expect("inventory");
    assert_eq!(inv.get(seg).map(|e| e.state), Some(State::Evicted));
    b.tier.delete(seg).expect("GC deletes it");
    let r = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(r.len(), 1);
    assert_eq!(
        *r[0].1.as_ref().expect("commit"),
        EvictOutcome::Skipped(Skip::Condemned)
    );
    assert_eq!(inv.get(seg), None, "no record for a deleted segment");
    assert_eq!(b.tier.stats().evicted_segments, 0);
}

#[test]
fn evict_vs_reset_race() {
    let f = &cells()[0];

    // A reset between the ticket (before the HEAD) and the first write: the
    // generation is stale, nothing is written, the file stays.
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    b.tier.reset().expect("reset");
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    assert_eq!(batch.skipped(), [(seg, Skip::Reset)]);
    assert!(b.tier.sidecars().expect("sidecars").ids().is_empty());
    assert!(b.tier.inventory().expect("inventory").entries().is_empty());
    assert!(b.is_local(seg));

    // A reset between the durable steps and the unlink: nothing is unlinked.
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    b.tier.reset().expect("reset");
    let r = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(
        *r[0].1.as_ref().expect("commit"),
        EvictOutcome::Skipped(Skip::Reset)
    );
    assert!(b.is_local(seg), "the file stays after a reset");
    assert_eq!(b.tier.stats().evicted_segments, 0);
}

#[test]
fn evict_vs_read_race() {
    for f in cells() {
        let (b, _d, _disk) = bed(&f);
        let seg = b.seal(&f, 1, 3);
        b.upload(seg);
        // A reader that opened the file before the unlink keeps its bytes.
        let hint = b.hint(seg, 1);
        let loc = b.vol.locate(&hint).expect("locate");
        evicted(b.tier.evict_segment(seg).expect("evict"));
        let mut got = vec![0u8; usize::try_from(loc.len).expect("len")];
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::from(loc.fd.try_clone().expect("dup"));
        file.read_exact_at(&mut got, loc.offset).expect("pread");
        // Another reader after the unlink gets the same bytes from the bucket.
        let mut after = Vec::new();
        b.tier
            .demand()
            .read_extent(&hint, &mut after)
            .expect("read from the bucket");
        assert_eq!(got, after, "{f:?}");
    }
}

// ---- the lease ------------------------------------------------------------

#[test]
fn the_unlink_needs_a_live_lease_with_time_left() {
    let f = &cells()[0];

    // Not Live: Fencing, Claiming.
    for state in [
        FenceState::Fencing {
            since: Duration::ZERO,
        },
        FenceState::Claiming,
    ] {
        let (b, _d, _disk) = bed(f);
        let seg = b.seal(f, 1, 2);
        b.upload(seg);
        let ticket = b.tier.proven_ticket(seg);
        let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
        b.auth.set_fence(state);
        let r = b.tier.evict_commit_permitted(batch, &|| true);
        assert_eq!(
            *r[0].1.as_ref().expect("commit"),
            EvictOutcome::Skipped(Skip::Lease),
            "{state:?}"
        );
        assert!(b.is_local(seg));
    }

    // Live, but the clock is past valid_until and the state has not caught up.
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    b.clock.advance(LEASE + Duration::from_secs(1));
    let r = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(
        *r[0].1.as_ref().expect("commit"),
        EvictOutcome::Skipped(Skip::Lease)
    );
    assert!(b.is_local(seg));
    assert_eq!(b.tier.stats().evict_skipped_lease, 1);

    // No lease end at all: fail closed.
    let (b, _d, _disk) = bed(f);
    b.auth.set_valid_until(None);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    assert_eq!(
        b.tier.evict_segment(seg).expect("evict"),
        EvictOutcome::Skipped(Skip::Lease)
    );
}

#[test]
fn a_bucket_past_the_fence_grace_is_not_evicted_against() {
    let f = &cells()[0];
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    b.auth.set_fence(FenceState::Fenced);
    // The grace is `valid_until` the tier last saw (1000 s) plus 240 s.
    b.clock.advance(LEASE + Duration::from_secs(241));
    assert_eq!(
        b.tier.evict_segment(seg).expect("evict"),
        EvictOutcome::Skipped(Skip::Untrusted)
    );
    assert!(b.is_local(seg));
}

// ---- the sidecar ----------------------------------------------------------

#[test]
fn a_sidecar_of_other_bytes_keeps_the_segment() {
    for f in cells() {
        let (b, _d, _disk) = bed(&f);
        let seg = b.seal(&f, 1, 3);
        b.upload(seg);
        // A footer that opens as this segment's but is another file's: what a
        // fetch of a different bucket object would have left.
        let other = build(&f, ContainerKind::Segment, seg, 99, 3);
        let size = u64::try_from(other.object.len()).expect("len");
        let t = parse_trailer(other.trailer_bytes(), Some(size), other.kind, seg).expect("trailer");
        let sc = b.tier.sidecars().expect("sidecars");
        sc.put(seg, &t, other.envelope()).expect("put");
        assert!(sc
            .open_footer(&*f.meta, f.ovh, ContainerKind::Segment, seg)
            .is_some());

        assert_eq!(
            b.tier.evict_segment(seg).expect("evict"),
            EvictOutcome::Skipped(Skip::FooterMismatch),
            "{f:?}"
        );
        assert!(b.is_local(seg), "{f:?}");
        assert_eq!(
            b.tier.inventory().expect("inventory").get(seg),
            None,
            "{f:?}: no record for a refused segment"
        );
        assert_eq!(b.tier.stats().evict_refused_footer_mismatch, 1);
    }
}

#[test]
fn an_equal_sidecar_is_kept_and_not_written_again() {
    for f in cells() {
        let (b, _d, _disk) = bed(&f);
        let seg = b.seal(&f, 1, 3);
        b.upload(seg);
        let (raw, env) = b.vol.segment_tail(seg).expect("tail");
        let size = b.vol.size(seg).expect("size").expect("local");
        let t = parse_trailer(&raw, Some(size), ContainerKind::Segment, seg).expect("trailer");
        let sc = b.tier.sidecars().expect("sidecars");
        sc.put(seg, &t, &env).expect("put");
        let puts = sc.stats().puts;
        let (_, sidecar) = evicted(b.tier.evict_segment(seg).expect("evict"));
        assert_eq!(sidecar, 0, "{f:?}: nothing new written");
        assert_eq!(sc.stats().puts, puts, "{f:?}");
    }
}

#[test]
fn a_torn_sidecar_is_replaced() {
    let f = &cells()[0];
    let (b, _d, disk) = bed(f);
    let seg = b.seal(f, 1, 3);
    b.upload(seg);
    // A sidecar file that does not open.
    let name = seg.to_string();
    let junk = b.tier.sidecars().expect("sidecars");
    let (raw, env) = b.vol.segment_tail(seg).expect("tail");
    let size = b.vol.size(seg).expect("size").expect("local");
    let t = parse_trailer(&raw, Some(size), ContainerKind::Segment, seg).expect("trailer");
    junk.put(seg, &t, &env).expect("put");
    disk.damage(&name, |bytes| {
        let n = bytes.len() / 2;
        bytes.truncate(n);
    });
    let (_, sidecar) = evicted(b.tier.evict_segment(seg).expect("evict"));
    assert!(sidecar > 0, "the bad sidecar was written again");
    assert!(b
        .tier
        .sidecars()
        .expect("sidecars")
        .open_footer(&*f.meta, f.ovh, ContainerKind::Segment, seg)
        .is_some());
}

// ---- what is not evicted and the HEAD ----------------------------------------

#[test]
fn a_segment_with_no_local_file_is_skipped() {
    let f = &cells()[0];
    let (b, _d, _disk) = bed(f);
    assert_eq!(
        b.tier.evict_segment(unknown_id()).expect("evict"),
        EvictOutcome::Skipped(Skip::NotLocal)
    );
    assert_eq!(b.tier.stats().evict_skipped_not_local, 1);
    assert!(b.tier.inventory().expect("inventory").entries().is_empty());
}

#[test]
fn remote_has_is_one_head_with_the_local_size() {
    let f = &cells()[0];
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    let size = b.upload(seg);
    let is_head = |b: &EvictBed| b.count(OpKind::Head);
    let before = is_head(&b);
    assert!(b.tier.remote_has(seg, size).expect("200"));
    assert_eq!(is_head(&b), before + 1, "one HEAD");
    assert!(!b.tier.remote_has(seg, size + 1).expect("other size"));
    assert!(!b.tier.remote_has(unknown_id(), size).expect("404"));
    // Not 404 and not 200: an error, never "absent".
    b.fault
        .script(OpKind::Head, "", Calls::Every, Fault::Status(503));
    b.tier
        .remote_has(seg, size)
        .expect_err("a failing bucket is an error");
    assert_eq!(b.count(OpKind::Get) + b.count(OpKind::GetRange), 0);
    assert_eq!(
        b.count(OpKind::Delete) + b.count(OpKind::Put),
        1,
        "only the seeding PUT"
    );
}

#[test]
fn the_door_makes_no_bucket_request() {
    let f = &cells()[0];
    let (b, _d, _disk) = bed(f);
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    let before = b.bucket.ops().len();
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    let out = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].1, Ok(EvictOutcome::Evicted { .. })));
    assert_eq!(b.bucket.ops().len(), before, "steps 1 to 9 asked nothing");
}

/// A store that forwards to a real volume but cannot resolve an extent to a
/// file: the door must take the tail from `segment_tail`, not from `locate`.
struct NoLocate(lunix_store::LocalVolume);

impl SegmentStore for NoLocate {
    fn open_segment(&self) -> lunix_iface::Result<Box<dyn lunix_iface::store::SegmentWriter>> {
        self.0.open_segment()
    }
    fn read_extent(&self, h: &lunix_format::Hint, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        self.0.read_extent(h, out)
    }
    fn read_extent_cached(
        &self,
        h: &lunix_format::Hint,
        out: &mut Vec<u8>,
    ) -> lunix_iface::Result<()> {
        self.0.read_extent_cached(h, out)
    }
    fn reject_extent(&self, h: &lunix_format::Hint) {
        self.0.reject_extent(h);
    }
    fn locate(
        &self,
        _: &lunix_format::Hint,
    ) -> lunix_iface::Result<lunix_iface::store::ExtentLocation> {
        Err(lunix_iface::Error::Unsupported { what: "locate" })
    }
    fn footer(&self, seg: SegId) -> lunix_iface::Result<lunix_format::segment::FooterBody> {
        self.0.footer(seg)
    }
    fn list(&self) -> lunix_iface::Result<Vec<lunix_iface::store::SegmentInfo>> {
        self.0.list()
    }
    fn list_local(&self) -> lunix_iface::Result<Vec<lunix_iface::store::SegmentInfo>> {
        self.0.list_local()
    }
    fn size(&self, seg: SegId) -> lunix_iface::Result<Option<u64>> {
        self.0.size(seg)
    }
    fn delete(&self, seg: SegId) -> lunix_iface::Result<u64> {
        self.0.delete(seg)
    }
    fn segment_tail(
        &self,
        seg: SegId,
    ) -> lunix_iface::Result<([u8; lunix_format::segment::TRAILER_LEN], Vec<u8>)> {
        self.0.segment_tail(seg)
    }
}

#[test]
fn the_door_takes_the_tail_from_segment_tail_not_from_an_extent() {
    for f in cells() {
        let dir = scratch();
        let root = dir.path().join("vol");
        let vol = create_volume(&root, &f);
        let local: Arc<dyn SegmentStore> = Arc::new(NoLocate(vol.clone()));
        let b = EvictBed::over_store(
            &f,
            vol,
            local,
            &root,
            lunix_s3fault::Bucket::new(),
            Arc::new(MemDisk::new()),
        );
        let seg = b.seal(&f, 1, 2);
        let size = b.upload(seg);
        let (freed, sidecar) = evicted(b.tier.evict_segment(seg).expect("evict"));
        assert_eq!(freed, size, "{f:?}");
        assert!(sidecar > 0, "{f:?}");
        assert!(!b.is_local(seg), "{f:?}");
    }
}
