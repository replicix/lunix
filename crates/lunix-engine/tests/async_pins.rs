//! Plan 02 M8 item 10 (G5, G22, FZ10): the `Unpublished` roots of the real
//! publisher reach the real collector. While the bucket is partitioned the
//! local FULLs above the authority tip are pinned: what they name stays,
//! though the tip and the retained window have moved on; once published the
//! pins fall and the collector reclaims what no root names. Real publisher
//! and lease on the fault store, real collector, three crypto modes.

mod async_common;
#[path = "../../lunix-sync/tests/chain_common.rs"]
mod chain_common;
mod common;
#[path = "../../lunix-sync/tests/lease_common/mod.rs"]
mod lease_common;
#[path = "async_common/stack.rs"]
mod stack;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_common::*;
use common::*;
use lunix_engine::CondemnOnCut;
use lunix_format::commit::Commit;
use lunix_format::paths;
use lunix_format::{CommitSeq, ObjId};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{CommitStore, SegmentStore};
use lunix_testkit::JournalMode;
use stack::*;

const CHUNKS: u64 = 16;

fn stack(mode: lunix_format::CryptoMode, pinned: bool) -> Stack {
    let mut st = Stack::new(mode, CS, CHUNKS, 2, JournalMode::Mixed(5));
    st.tweak = Some(Arc::new(|c| gc_cfg(c, CondemnOnCut::Off)));
    *lock(&st.v.collector) = Some(Box::new(collector()));
    if !pinned {
        st.drop_unpublished_pins = true;
    }
    st
}

/// One FULL with the same four chunks rewritten, a grace later, one collector
/// step: the older segments die.
fn churn(live: &mut Live, clock: &lunix_iface::clock::ManualClock, n: u64) -> CommitSeq {
    for c in 0..4u64 {
        let d = pattern(1_000 * n + c, CS as usize);
        assert!(live
            .r
            .write((c % 2) as usize, c * u64::from(CS), &d, false)
            .is_ok());
    }
    clock.advance(Duration::from_secs(11));
    let seq = live.cut();
    live.r.engine.tick().expect("tick");
    seq
}

/// The segments the FULLs `above..=tip` of the local store name, with the FULL.
fn named_by(live: &Live, codec: &dyn CommitCodec, above: u64) -> Vec<(CommitSeq, ObjId)> {
    let mut out = Vec::new();
    for info in CommitStore::list(&live.r.store).expect("list") {
        if info.seq.0 <= above {
            continue;
        }
        let bytes = CommitStore::get(&live.r.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            out.extend(f.new_segments.iter().map(|s| (info.seq, *s)));
        }
    }
    out
}

fn segments(live: &Live) -> BTreeSet<ObjId> {
    SegmentStore::list(&live.r.store)
        .expect("list")
        .iter()
        .map(|s| s.seg)
        .collect()
}

/// G5: 12 local FULLs during a partition, retain_last 2, a collector step after
/// each: every segment an unpublished FULL names is still there (the pins), the
/// commit files too. After the heal and the publication the pins are gone and
/// the collector reclaims the segments that no root names any more.
#[test]
fn unpublished_pin_with_real_gc() {
    for mode in MODES {
        let mut st = stack(mode, true);
        let codec = st.codec();
        let mut live = st.attach();
        let clock = st.v.clock.clone();
        live.wait_published(&clock, live.claimed_epoch);
        let published = live.published().expect("published").0;
        live.partition();
        let mut last = CommitSeq(0);
        for n in 0..12 {
            last = churn(&mut live, &clock, n);
        }
        assert_eq!(
            live.published().expect("tip").0,
            published,
            "{mode:?}: nothing published"
        );
        let named = named_by(&live, codec.as_ref(), published);
        assert!(
            named.len() >= 12,
            "{mode:?}: the FULLs name segments: {named:?}"
        );
        let pins = live.unpublished_pins();
        assert_eq!(pins.len(), 12, "{mode:?}: one pin per unpublished FULL");
        let here = segments(&live);
        for (full, seg) in &named {
            assert!(
                here.contains(seg),
                "{mode:?}: segment {seg} of the unpublished FULL {full:?} was collected"
            );
        }
        for s in published + 1..=last.0 {
            assert!(
                CommitStore::get(&live.r.store, CommitSeq(s)).is_ok(),
                "{mode:?}: commit {s} is gone"
            );
        }
        // The heal: published, the pins fall, the collector reclaims.
        live.heal();
        live.wait_published(&clock, last);
        let start = std::time::Instant::now();
        let mut n = 100;
        loop {
            n += 1;
            churn(&mut live, &clock, n);
            let here = segments(&live);
            if named.iter().any(|(_, s)| !here.contains(s)) && live.unpublished_pins().len() <= 2 {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60) && n < 160,
                "{mode:?}: the collector never reclaimed after the publication"
            );
        }
        st.crash(live, 1);
    }
}

/// D3 and G22: the index runs the unpublished FULLs name are intact until the
/// publisher has uploaded them (it treats a missing local object as fatal), and
/// every run a published FULL names is on the bucket.
#[test]
fn index_run_of_unpublished_full_survives() {
    let mut st = stack(lunix_format::CryptoMode::Integrity, true);
    let codec = st.codec();
    let mut live = st.attach();
    let clock = st.v.clock.clone();
    live.wait_published(&clock, live.claimed_epoch);
    let published = live.published().expect("published").0;
    live.partition();
    let mut last = CommitSeq(0);
    for n in 0..8 {
        last = churn(&mut live, &clock, n);
    }
    // The later FULLs name the runs the earlier cuts persisted.
    let mut runs: BTreeSet<ObjId> = BTreeSet::new();
    for s in published + 1..=last.0 {
        let bytes = CommitStore::get(&live.r.store, CommitSeq(s)).expect("commit");
        if let Commit::Full(f) = codec.open_commit(CommitSeq(s), &bytes).expect("opens") {
            runs.extend(f.index_packs.iter().copied());
        }
    }
    assert!(!runs.is_empty(), "the unpublished FULLs name index runs");
    let files: BTreeSet<ObjId> = live
        .r
        .index
        .all_runs()
        .expect("runs")
        .iter()
        .map(|r| ObjId::from_raw(r.id.raw()).expect("id"))
        .collect();
    for r in &runs {
        assert!(files.contains(r), "run {r} of an unpublished FULL is gone");
    }
    live.heal();
    live.wait_published(&clock, last);
    for r in &runs {
        let key = st
            .rig
            .env
            .backend
            .volume_key(&paths::index_run(*r))
            .expect("key");
        assert!(
            st.rig.env.backend.head(&key).is_ok(),
            "run {r} was never uploaded: the local file went before the publication"
        );
    }
    st.crash(live, 1);
}
