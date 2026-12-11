//! M14 run G: the figures of the report (design 16), measured on the rig and
//! printed as `FIG` lines for run R (`cargo test -p lunix-gc --test
//! remote_figures -- --nocapture`). Each test also asserts that the state it
//! measured exists, so a figure is never the ratio of two zeros. The rig has a
//! manual clock and in-memory ports: **times are rig (virtual) time**, counts
//! are exact for the scripted history; no price and no wall time is claimed.

mod remote_common;

use std::time::Duration;

use lunix_format::CryptoMode;
use lunix_iface::clock::Clock as _;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::SegmentStore;
use remote_common::common::{Shape, CHUNK};
use remote_common::compact::{pass_over, step_over, Evicting};
use remote_common::gate::Rng;
use remote_common::oracle;
use remote_common::world::World;
use remote_common::{
    config_with_rate, expedite, pass_with, remote_vol, remote_vol_sized, urgent, Policy, Vol,
};

const GIB: f64 = (1u64 << 30) as f64;
const SHAPE: Shape = Shape {
    chunk: CHUNK,
    mode: CryptoMode::Integrity,
};

/// A volume of `chunks` chunks filled and cut in batches of 256 writes.
fn fill_world(chunks: u64) -> World {
    let mut w = World::with_chunks(64, chunks, SHAPE);
    for ci in 0..chunks {
        w.write(ci, 10_000 + ci);
        if ci % 256 == 255 {
            w.commit().expect("fill");
        }
    }
    w.commit().expect("fill");
    w.publish();
    w
}

/// Remote requests per GiB reclaimed, over ten rounds of overwrite churn at a
/// fixed live size (three quarters of the chunks overwritten per round).
/// DELETE, HEAD, LIST and GET are separate. GETs here are the commit-kind
/// probes of the reaper's thread; the ranged GETs of compaction are in
/// `bytes_get_per_byte_reclaimed_by_compaction`.
#[test]
fn requests_per_gib_reclaimed() {
    let chunks = 1024;
    let mut w = fill_world(chunks);
    let mut rng = Rng::new(0x16);
    let mut seed = 50_000u64;
    let (mut gets, mut passes) = (0u64, 0u64);
    for _ in 0..10 {
        for ci in 0..chunks {
            if rng.chance(3, 4) {
                seed += 1;
                w.write(ci, seed);
            }
            if ci % 256 == 255 {
                w.commit().expect("cut");
            }
        }
        w.commit().expect("cut");
        w.publish();
        w.pass();
        passes += 1;
        gets += u64::try_from(w.fake.take_kind_requests().len()).expect("count");
    }
    let reclaimed = w.bucket.put_bytes() - w.bucket.bytes();
    let deletes = u64::try_from(w.bucket.deletes().len()).expect("count");
    let heads = u64::try_from(w.fake.head_requests().len()).expect("count");
    let lists = w.bucket.lists();
    assert!(reclaimed > (8 << 20), "state exists: reclaimed {reclaimed}");
    assert!(deletes > 0, "state exists: deletes");
    let per_gib = |n: u64| n as f64 * GIB / reclaimed as f64;
    println!(
        "FIG requests_per_gib_reclaimed reclaimed_bytes={reclaimed} passes={passes} \
         delete={deletes} ({:.0}/GiB) head={heads} ({:.0}/GiB) list={lists} ({:.0}/GiB) \
         get={gets} ({:.0}/GiB)",
        per_gib(deletes),
        per_gib(heads),
        per_gib(lists),
        per_gib(gets),
    );
}

/// Bytes GET per byte reclaimed by compaction, and footer reads per pass, with
/// every segment evicted (the sources are only in the bucket): ten rounds of
/// churn, a pass per round. The reclaim of a source is its whole size less
/// the bytes of the outputs it fed. The fetched bytes are the ranged GETs the compactor
/// asked for, a counter of the rig's port: a real tier fetches at least what
/// it is asked, so the ratio is a **lower** bound on the real GET bytes per
/// byte reclaimed. `footer_reads_per_pass` is a **worst case**: every segment
/// is evicted before every pass, so every footer is read from the bucket.
#[test]
fn bytes_get_per_byte_reclaimed_by_compaction() {
    // 1 MiB and 4 MiB segments: the merge slack of a group is 1 MiB, so the
    // small segment is fetched whole and the ratio approaches its bound.
    compaction_gets(64, 1024);
    compaction_gets(256, 4096);
}

fn compaction_gets(eps: u64, chunks: u64) {
    let (mut v, fake) = remote_vol_sized(eps, chunks, config_with_rate(Default::default()));
    let ev = Evicting::new(v.store.clone());
    ev.watch(&fake);
    let evict_all = |v: &Vol| {
        for s in v.segments() {
            ev.evict(s);
        }
    };
    for ci in 0..chunks {
        v.write(ci, 10_000 + ci);
        if ci % 256 == 255 {
            v.commit().expect("fill");
        }
    }
    v.commit().expect("fill");
    evict_all(&v);
    let mut rng = Rng::new(0x17);
    let mut seed = 50_000u64;
    let mut sources: Vec<(u64, u64)> = Vec::new();
    let (mut passes, mut seen) = (0u64, 0usize);
    for _ in 0..10 {
        for ci in 0..chunks {
            if rng.chance(3, 4) {
                seed += 1;
                v.write(ci, seed);
            }
            if ci % 256 == 255 {
                v.commit().expect("cut");
            }
        }
        v.commit().expect("cut");
        evict_all(&v);
        v.clock.advance(Duration::from_secs(300));
        pass_over(&mut v, &ev, Duration::from_millis(100)).expect("a pass");
        passes += 1;
        for (seg, _) in fake.source_requests().iter().skip(seen) {
            let id = lunix_format::ObjId::from_raw(*seg).expect("id");
            // The size is read before the source is deleted; an unknown one
            // would understate the deleted bytes, so it fails the figure.
            let size = SegmentStore::size(&v.store, id)
                .expect("size")
                .unwrap_or_else(|| panic!("source {seg} has no size after its pass"));
            sources.push((*seg, size));
        }
        seen = fake.source_requests().len();
        fake.pump(Policy::Deleted);
        step_over(&mut v, &ev).expect("stage C");
    }
    // One request per source: a second request would count a source twice.
    let distinct: std::collections::BTreeSet<u64> = sources.iter().map(|s| s.0).collect();
    assert_eq!(
        (sources.len(), fake.source_requests().len()),
        (distinct.len(), distinct.len()),
        "a source was requested more than once"
    );
    let ovh = u64::from(CryptoMode::Integrity.extent_ovh());
    let out_bytes: u64 = v.moved.iter().map(|m| ovh + u64::from(m.new.clen)).sum();
    let gone: u64 = sources
        .iter()
        .filter(|(seg, _)| {
            let id = lunix_format::ObjId::from_raw(*seg).expect("id");
            SegmentStore::size(&v.store, id).expect("size").is_none()
        })
        .map(|(_, size)| *size)
        .sum();
    let fetched = v.gc.remote_stats().expect("stats").source_bytes_fetched;
    assert!(!sources.is_empty(), "state exists: sources were compacted");
    assert!(gone > out_bytes, "state exists: compaction reclaimed bytes");
    let reclaimed = gone - out_bytes;
    println!(
        "FIG bytes_get_per_byte_reclaimed_by_compaction segment_mib={} fetched={fetched} \
         sources={} source_bytes_deleted={gone} output_bytes={out_bytes} \
         reclaimed={reclaimed} ratio_lower_bound={:.3} footer_reads_total={} \
         footer_reads_per_pass_worst_case={:.1} passes={passes}",
        (eps * u64::from(CHUNK)) >> 20,
        sources.len(),
        fetched as f64 / reclaimed as f64,
        ev.footer_reads_all(),
        ev.footer_reads_all() as f64 / passes as f64,
    );
}

/// The delay of local deletes caused by the remote grace (R13) and the
/// stale-hint wait (R8): the same churn history on a phase 1 volume and on a
/// volume with the half, and for every segment the oracle calls dead (no
/// retained FULL names it) the rounds until its local file is gone. The dead
/// set is taken right after the cut and **before** the round's pass, so a
/// segment that dies and goes in the same round counts (delay 0). A round
/// is 100 s of rig time; the local grace is 60 s and the remote grace 240 s.
#[test]
fn delay_of_local_deletes_by_r8_and_r13() {
    use std::collections::BTreeMap;
    const ROUND: Duration = Duration::from_secs(100);
    const ROUNDS: u64 = 40;
    fn history(v: &mut Vol, round: u64, rng: &mut Rng) {
        for _ in 0..12 {
            let ci = rng.below(64);
            v.write(ci, 1_000 * round + ci + 1);
        }
        v.commit().expect("cut");
    }
    fn named_now(v: &Vol) -> std::collections::BTreeSet<String> {
        let mut named = std::collections::BTreeSet::new();
        for c in &v.retained {
            if let lunix_format::commit::Commit::Full(f) = c {
                let n = oracle::named_by(v, f);
                // A broken walk yields partial keys and would count named
                // segments dead.
                assert!(n.broken.is_empty(), "map walk broken: {:?}", n.broken);
                named.extend(n.keys);
            }
        }
        named
    }
    let run = |remote: bool| -> (Vec<u64>, u64, u64) {
        let (mut v, fake) = if remote {
            let (v, f) = remote_vol(4);
            (v, Some(f))
        } else {
            (Vol::new(4), None)
        };
        let mut rng = Rng::new(0x18);
        let mut dead_since: BTreeMap<u64, u64> = BTreeMap::new();
        // Segments some retained FULL has named: a segment dies only after.
        let mut named_once: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        let mut delays = Vec::new();
        for round in 1..=ROUNDS {
            history(&mut v, round, &mut rng);
            v.clock.advance(ROUND);
            // What died with this cut, before the pass can delete it. A segment
            // is dead only after a retained FULL named it: a compaction output
            // of the last pass is unnamed until this cut, and counting it from
            // its birth (as a snapshot after the pass does) inflates the delay.
            let named = named_now(&v);
            for s in v.segments() {
                if named.contains(&oracle::segment_key(s)) {
                    named_once.insert(s.raw());
                } else {
                    assert!(
                        named_once.contains(&s.raw()),
                        "round {round}: segment {s:?} is counted dead and was never named"
                    );
                    dead_since.entry(s.raw()).or_insert(round);
                }
            }
            if let Some(f) = &fake {
                pass_with(&mut v, ROUND);
                f.pump(Policy::Deleted);
                v.step().expect("stage C");
            } else {
                v.pass().expect("phase 1 pass");
            }
            let live: Vec<u64> = v.segments().iter().map(|s| s.raw()).collect();
            let gone: Vec<u64> = dead_since
                .keys()
                .copied()
                .filter(|k| !live.contains(k))
                .collect();
            for k in gone {
                if let Some(since) = dead_since.remove(&k) {
                    delays.push(round - since);
                }
            }
        }
        let (stale, cuts) = fake
            .as_ref()
            .and_then(|_| v.gc.remote_stats())
            .map_or((0, 0), |s| (s.deferred_stale_hint, s.r8_cuts));
        (delays, stale, cuts)
    };
    let (p, _, _) = run(false);
    let (r, stale, cuts) = run(true);
    assert!(
        p.len() > 5 && r.len() > 5,
        "state exists: segments died ({} and {})",
        p.len(),
        r.len()
    );
    let mean = |d: &[u64]| d.iter().sum::<u64>() as f64 / d.len() as f64;
    let same_round = |d: &[u64]| d.iter().filter(|&&n| n == 0).count();
    println!(
        "FIG local_delete_delay round_s=100 local_grace_s=60 remote_grace_s=240 \
         phase1_deleted={} phase1_mean_rounds={:.2} phase1_max={} \
         remote_deleted={} remote_mean_rounds={:.2} remote_max={} \
         phase1_same_round={} remote_same_round={} \
         r8_deferrals={stale} r8_cuts_asked={cuts}",
        p.len(),
        mean(&p),
        p.iter().max().unwrap_or(&0),
        r.len(),
        mean(&r),
        r.iter().max().unwrap_or(&0),
        same_round(&p),
        same_round(&r),
    );
}

/// The dedup ratio of a volume that changes owner every eight rounds, with
/// the cross-epoch gate on (a new host's index is at the new scope: an
/// earlier-epoch copy is a hit only when the tip hints it) and with it off (a
/// phase 1 index at scope 0, which hits any copy).
#[test]
fn dedup_ratio_change_from_the_epoch_gate() {
    let ratio = |gate: bool| -> (u64, u64) {
        let mut w = World::new(4);
        w.set_dedup_gate(gate);
        let mut rng = Rng::new(0x19);
        for round in 1..=96u64 {
            for _ in 0..6 {
                w.write(rng.below(64), 1 + rng.below(48));
            }
            w.commit().expect("cut");
            w.publish();
            w.pass();
            if round % 8 == 0 {
                w.publish();
                w.takeover();
                w.pass();
            }
        }
        (w.dedup_hits, w.dedup_misses)
    };
    let (on_h, on_m) = ratio(true);
    let (off_h, off_m) = ratio(false);
    assert!(on_h + on_m > 100 && off_h + off_m > 100, "state exists");
    let r = |h: u64, m: u64| h as f64 / (h + m) as f64;
    println!(
        "FIG dedup_ratio gate_on_hits={on_h} gate_on_misses={on_m} ratio_on={:.3} \
         gate_off_hits={off_h} gate_off_misses={off_m} ratio_off={:.3} change={:+.3}",
        r(on_h, on_m),
        r(off_h, off_m),
        r(on_h, on_m) - r(off_h, off_m),
    );
}

/// Q1: the time from "short" (an urgent request for space on a volume full of
/// garbage) to the first freed local byte, in rig time, with the half (remote
/// grace, remote DELETE first) and without it. The publisher is caught up.
#[test]
fn time_from_short_to_the_first_freed_byte() {
    use lunix_gc::remote::ports::WindowFacts;
    const STEP: Duration = Duration::from_secs(10);
    let measure = |remote: bool| -> (u64, u64) {
        let (mut v, fake) = if remote {
            let (v, f) = remote_vol(4);
            (v, Some(f))
        } else {
            (Vol::new(4), None)
        };
        for seed in 1..=12 {
            v.write(0, seed);
            v.write(1, 100 + seed);
            v.commit().expect("cut");
        }
        let tip = v.tip.common.commit_seq;
        if let Some(f) = &fake {
            f.set_window(Some(WindowFacts {
                authority_tip: tip,
                floor: tip,
            }));
        }
        let held = |v: &Vol| v.space.snapshot().by_kind[SpaceKind::Segments.index()];
        let before = held(&v);
        assert!(before > 0, "state exists: segments are held");
        let t0 = v.clock.now();
        urgent(&mut v, u64::MAX / 2).expect("the urgent request");
        let mut steps = 0u64;
        while held(&v) >= before {
            assert!(steps < 100_000, "nothing was freed");
            v.clock.advance(STEP);
            expedite(&mut v, u64::MAX / 2).expect("an expedited step");
            if let Some(f) = &fake {
                f.pump(Policy::Deleted);
                v.step().expect("stage C");
            }
            steps += 1;
        }
        ((v.clock.now().0 - t0.0) / 1000, steps)
    };
    let (p_s, p_steps) = measure(false);
    let (r_s, r_steps) = measure(true);
    println!(
        "FIG time_short_to_first_freed_byte rig_time phase1_s={p_s} (steps {p_steps}) \
         remote_s={r_s} (steps {r_steps}) remote_grace_s=240 local_grace_s=60 step_s=10"
    );
    assert!(
        r_s >= p_s,
        "the remote grace cannot be faster than the local"
    );
}
