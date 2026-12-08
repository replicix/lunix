//! Plan 02 M8 item 12 (Fable S-5, G13, FZ7):
//!
//! * the newest CONFIG commit survives the collector below `chain_floor`, and
//!   a restart finds the backend it names
//!   (`local_config_survives_churn_then_restart_finds_backend`);
//! * the collector is the only non-test caller of `CommitStore::delete` and
//!   of `ChunkIndex::delete_run` (the guard of FZ7 and the pin rule of G22
//!   hold at one place each; D2, D3).

mod async_common;
mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_common::*;
use common::*;
use lunix_engine::{CondemnOnCut, EngineConfig};
use lunix_format::commit::Commit;
use lunix_format::CommitSeq;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_testkit::{FakeAuthority, JournalMode, PlainCodec};

fn gc_off(c: &mut EngineConfig) {
    gc_cfg(c, CondemnOnCut::Off);
}

/// One more FULL with a write in it, a grace later, and a collector step.
fn churn(v: &Vol, r: &mut Running, n: u64) {
    let d = pattern(n, CS as usize);
    assert!(r.write(0, (n % 8) * u64::from(CS), &d, false).is_ok());
    v.clock.advance(Duration::from_secs(11));
    r.engine.commit_now(false).expect("cut");
    r.engine.tick().expect("tick");
}

fn commit_seqs(store: &lunix_testkit::MemStore) -> Vec<u64> {
    CommitStore::list(store)
        .expect("list")
        .iter()
        .map(|c| c.seq.0)
        .collect()
}

/// The restart's reader: the newest CONFIG commit of the local store, found by
/// walking it newest first, and the backend it names (`volume.json` never
/// holds the backend set, so a restarting daemon learns it from here).
fn local_backend(store: &lunix_testkit::MemStore) -> Option<(CommitSeq, String)> {
    let codec = PlainCodec::new();
    for info in CommitStore::list(store).expect("list").iter().rev() {
        let bytes = CommitStore::get(store, info.seq).expect("commit");
        if let Commit::Config(c) = codec.open_commit(info.seq, &bytes).expect("opens") {
            return c
                .backends
                .first()
                .map(|b| (info.seq, b.id.clone()))
                .filter(|_| !c.detached);
        }
    }
    None
}

/// S-5 end to end with the real collector: a CONFIG naming a backend, then 40
/// FULLs with `retain_last = 2` and a collector step after each. The window
/// moves far above the CONFIG and the commits around it are deleted; the
/// CONFIG file stays, and after a crash the engine opens at the next tenure
/// and the restart's reader still finds the backend. The control run, with an
/// EPOCH where the CONFIG was, finds none (the same assertion fails).
#[test]
fn local_config_survives_churn_then_restart_finds_backend() {
    const CONFIG_SLOT: u64 = 1;
    let run = |with_config: bool| {
        let mut v = Vol::create(CS, 16, 1, JournalMode::Immediate);
        let slot = if with_config {
            v.put_control_with(true, P, true)
        } else {
            v.put_control(false, P)
        };
        assert_eq!(slot.0, CONFIG_SLOT);
        let lease = Arc::new(FakeAuthority::new(L));
        v.authority = lease.clone();
        v.tweak = gc_off;
        *lock(&v.collector) = Some(Box::new(collector()));
        let mut r = v.open().map_err(|e| e.0).expect("open");
        for n in 0..40 {
            churn(&v, &mut r, n);
        }
        let seqs = commit_seqs(&r.store);
        let tip = *seqs.last().expect("a tip");
        assert!(tip >= 41, "the chain grew: {seqs:?}");
        assert!(
            !seqs.contains(&0) && !seqs.contains(&2),
            "the collector deleted below the window (else the guard is not exercised): {seqs:?}"
        );
        assert_eq!(
            seqs.contains(&CONFIG_SLOT),
            with_config,
            "the CONFIG outlives the churn, the EPOCH of the control run does not: {seqs:?}"
        );
        // Crash, restart at the next tenure.
        v.absorb(r.stop(), 3);
        lease.set_epoch(L + 1);
        v.tweak = default_tweak;
        let r2 = v.open().map_err(|e| e.0).expect("the restart opens");
        let found = local_backend(&r2.store);
        drop(r2);
        found
    };
    assert_eq!(
        run(true),
        Some((CommitSeq(CONFIG_SLOT), "b1".to_string())),
        "the restart finds the backend in the CONFIG below the window"
    );
    assert_eq!(run(false), None, "the control run has no CONFIG to find");
}

// ------------------------------------------------- sole callers (D2, D3)

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read_dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The non-test sources of the workspace that call `needle`, as paths
/// relative to `crates/`; the definitions (the traits, the stores, the fakes)
/// are not callers.
fn callers(needle: &str) -> Vec<String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for c in std::fs::read_dir(&crates).expect("crates dir") {
        let src = c.expect("entry").path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    let skip = [
        "lunix-iface/",
        "lunix-store/",
        "lunix-testkit/",
        "lunix-index/",
    ];
    let mut out: Vec<String> = files
        .iter()
        .filter_map(|f| {
            let rel = f.strip_prefix(&crates).ok()?.to_string_lossy().into_owned();
            if skip.iter().any(|s| rel.starts_with(s)) || rel.contains("/tests/") {
                return None;
            }
            let text = std::fs::read_to_string(f).ok()?;
            text.lines()
                .any(|l| l.contains(needle) && !l.trim_start().starts_with("//"))
                .then_some(rel)
        })
        .collect();
    out.sort();
    out
}

/// D2 and S-5: `CommitStore::delete` cannot see a commit's kind, so the
/// newest-CONFIG rule is the collector's. Only two places call it: the
/// collector (guarded) and `fsck --repair --truncate-tip`, which removes the
/// tip itself.
#[test]
fn the_collector_and_the_tip_repair_are_the_only_commit_deleters() {
    let mut all = callers("commits.delete(");
    all.extend(callers("CommitStore::delete("));
    all.sort();
    assert_eq!(
        all,
        vec![
            "lunix-fsck/src/repair.rs".to_string(),
            "lunix-gc/src/collector.rs".to_string()
        ],
        "a new caller of CommitStore::delete must keep the newest CONFIG (FZ7)"
    );
}

/// D3 and G22: an index run file is deleted only by the collector, which reads
/// `index_packs[]` of every root (the unpublished FULLs among them).
#[test]
fn the_collector_is_the_only_index_run_deleter() {
    assert_eq!(
        callers(".delete_run("),
        vec!["lunix-gc/src/collector.rs".to_string()],
        "a new caller of delete_run must consult the pin source (G22)"
    );
}
