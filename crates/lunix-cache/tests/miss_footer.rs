//! Footers over the bucket as their consumers use them: the sidecar that a
//! fetched, authenticated footer leaves, the index-run check of the GC and the
//! indexer, and the real `lunix-gc` mark over evicted segments.

#[path = "miss_common/engine.rs"]
mod bench;
mod miss_common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bench::*;
use lunix_format::segment::ContainerKind;
use lunix_iface::gc::{
    Collector, GcBudget, GcControl, GcParams, GcPassSummary, GcProgress, GcState, GcStats, GcView,
};
use lunix_iface::store::SegmentStore;
use lunix_iface::{ErrorKind, Result};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use miss_common::real::{build, cells, obj, Fixture};
use miss_common::tier::{Bed, Opts};

fn cs(f: &Fixture) -> usize {
    usize::try_from(f.chunk_size).expect("chunk size")
}

/// A footer that is not in a sidecar is fetched (trailer, envelope), opened
/// with the volume's `MetaCodec` under the object's name, and only then
/// written down; the next call asks nobody; with the sidecar gone it is
/// fetched again.
#[test]
fn missing_sidecar_fetched_authenticated_persisted() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        bed.put_sync(&b);
        let side = bed.tier.sidecars().expect("sidecars");
        assert_eq!(side.stats().files, 0, "{f:?}");
        let got = bed.tier.footer(b.id).expect("fetched");
        assert_eq!(
            bed.count(OpKind::GetRange),
            2,
            "{f:?}: trailer and envelope"
        );
        assert_eq!(side.stats().files, 1, "{f:?}: persisted after it opened");
        let n = bed.reads().len();
        assert_eq!(bed.tier.footer(b.id).expect("sidecar"), got);
        assert_eq!(bed.reads().len(), n, "{f:?}: the second call asked nobody");
        // The sidecar is gone (a deleted cache/): fetched and persisted again.
        assert!(side.remove(b.id).expect("remove"));
        assert_eq!(side.stats().files, 0);
        assert_eq!(bed.tier.footer(b.id).expect("refetched"), got);
        assert_eq!(bed.count(OpKind::GetRange), 4, "{f:?}: fetched again");
        assert_eq!(side.stats().files, 1, "{f:?}");
        // A footer that does not open is never persisted.
        let other = build(&f, ContainerKind::Segment, obj(2), 2, 4);
        let mut bad = other.clone();
        let at = bad.region_len + 3;
        bad.object[at] ^= 1;
        bed.put_sync(&bad);
        assert!(bed.tier.footer(other.id).is_err(), "{f:?}");
        assert_eq!(side.stats().files, 1, "{f:?}: nothing new was written");
    }
}

/// An index run names which segment holds a chunk id; runs are only
/// checksummed. `footer_shows` answers `true` only from a footer that opened,
/// `false` for an id that footer does not carry, and an error whenever the
/// footer cannot be had or does not open: never `false` for those.
#[test]
fn index_run_hit_needs_authenticated_footer() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let good = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        let other = build(&f, ContainerKind::Segment, obj(2), 2, 4);
        bed.put_sync(&good);
        assert!(bed
            .tier
            .footer_shows(good.id, &good.extents[1].id)
            .expect("in"));
        assert!(
            !bed.tier
                .footer_shows(good.id, &other.extents[1].id)
                .expect("a forged run id"),
            "{f:?}: an id the footer does not carry"
        );
        // A footer that does not open: the id it names is not believed.
        let mut forged = build(&f, ContainerKind::Segment, obj(3), 3, 4);
        let at = forged.region_len + 5;
        forged.object[at] ^= 1;
        bed.put_sync(&forged);
        let e = bed
            .tier
            .footer_shows(forged.id, &forged.extents[0].id)
            .expect_err("an unauthenticated footer");
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        // Another segment's authentic footer served under this name.
        let swap = build(&f, ContainerKind::Segment, obj(4), 4, 4);
        let named = build(&f, ContainerKind::Segment, obj(5), 5, 4);
        let mut moved = swap.clone();
        moved.id = named.id;
        bed.put_sync(&moved);
        let e = bed
            .tier
            .footer_shows(named.id, &swap.extents[0].id)
            .expect_err("a footer of another segment");
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        // No footer at all, and an unreachable bucket: errors, never `false`.
        bed.fault
            .script(Select::Any, "", Calls::Every, Fault::Status(403));
        let e = bed
            .tier
            .footer_shows(obj(9), &good.extents[0].id)
            .expect_err("unobtainable");
        assert_ne!(e.kind(), ErrorKind::NotFound, "{f:?}: {e}");
    }
}

/// A collector whose dry run is the real mark of `lunix-gc` over the engine's
/// own view (the tier is the view's segment store).
struct Mark {
    result: Arc<Mutex<Option<std::result::Result<usize, ErrorKind>>>>,
}

impl Collector for Mark {
    fn step(&mut self, _v: &GcView<'_>, _b: GcBudget) -> Result<GcProgress> {
        Ok(idle())
    }
    fn urgent(&mut self, _v: &GcView<'_>, _w: u64) -> Result<GcProgress> {
        Ok(idle())
    }
    fn dry_run(&mut self, v: &GcView<'_>) -> Result<GcPassSummary> {
        let r = lunix_gc::mark::liveness(v, lunix_gc::GcConfig::default());
        *self.result.lock().expect("lock") = Some(match &r {
            Ok(l) => Ok(l.live.len()),
            Err(e) => Err(e.kind()),
        });
        Ok(GcPassSummary::default())
    }
    fn stats(&self) -> GcStats {
        GcStats::default()
    }
}

fn idle() -> GcProgress {
    GcProgress {
        moved: Vec::new(),
        freed: 0,
        state: GcState::Idle,
        done: true,
        cut_wanted: false,
    }
}

/// The mark reads the authenticated footer of every segment a hint names. A
/// footer it cannot have is an error that stops the pass; a pass never takes a
/// failed read for an absent segment. A segment nobody names is `NotFound`.
#[test]
fn unobtainable_footer_stops_the_mark() {
    for f in cells() {
        let mut b = Bench::new(&f, 16, 3, Opts::default());
        let result = Arc::new(Mutex::new(None));
        *ecommon::lock(&b.vol.collector) = Some(Box::new(Mark {
            result: Arc::clone(&result),
        }));
        let chunk = f.chunk_size;
        b.vol.tweak_more = Some(Arc::new(move |c: &mut lunix_engine::EngineConfig| {
            c.read_cache_max = 0;
            c.gc_budget = Some(GcBudget {
                max_duration: Duration::from_millis(50),
                max_bytes: 1 << 20,
            });
            c.gc_params = Some(GcParams {
                retain_last: 2,
                grace: Duration::from_secs(60),
                read_timeout: Duration::from_secs(10),
                rate_bytes_per_s: 64 << 20,
                live_threshold: 0.5,
                chunk_size: chunk,
                id_len: lunix_format::IdLen::ThirtyTwo,
            });
        }));
        let mut r = b.open();
        for c in 0..8u64 {
            assert!(r
                .write(
                    0,
                    c * u64::from(f.chunk_size),
                    &pattern(100 + c, cs(&f)),
                    false
                )
                .is_ok());
        }
        r.engine.commit_now(false).expect("commit");
        let moved = b.evict(&r, Evict::Segments);
        assert!(moved.len() >= 3, "three segments ({f:?})");
        let tier = b.parts.tier();
        let side = tier.sidecars().expect("sidecars");

        // Every footer is in the bucket: the mark sees the segments.
        r.engine.run_pass(true).expect("a dry run");
        let seen = result.lock().expect("lock").take().expect("the mark ran");
        assert_eq!(seen, Ok(3), "{f:?}: three live segments");
        assert_eq!(side.stats().files, 3, "{f:?}: their footers were kept");

        // One footer cannot be had (its object is damaged, its sidecar gone):
        // the mark fails and says why.
        let (kind, victim) = moved[1];
        assert_eq!(kind, ContainerKind::Segment);
        assert!(side.remove(victim).expect("remove"));
        let object = b.object(kind, victim);
        let in_footer = object.len() - 64 - 3;
        b.tamper(kind, victim, in_footer, &[object[in_footer] ^ 0x40]);
        r.engine.run_pass(true).expect("the dry run returns");
        let seen = result.lock().expect("lock").take().expect("the mark ran");
        assert!(
            matches!(seen, Err(ErrorKind::Auth | ErrorKind::Corrupt)),
            "{f:?}: a damaged footer is an error, not an absent segment: {seen:?}"
        );

        // A segment nobody names has no footer: absent, not an error.
        let e = tier.footer(obj(900)).expect_err("unknown");
        assert_eq!(e.kind(), ErrorKind::NotFound, "{f:?}");
        b.stop(r, 1);
    }
}
