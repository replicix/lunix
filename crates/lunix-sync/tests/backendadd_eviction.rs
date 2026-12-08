//! M9 C13, step 6: the eviction seam. After the CONFIG is local and
//! `backendadd.after_mode` returned, before the intent is cleared, the add
//! calls `EvictionSwitch::enable` once with the role the request names (a
//! cache, or a store for `--keep-store`). The role lives only in the intent
//! until M12 (no tier key). A seam that fails leaves the intent, and the
//! retry calls it again. A class C restart calls it from the intent.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use backendadd_common::*;
use flip::*;
use lunix_format::CryptoMode;
use lunix_sync::backendadd::{
    AddError, BackendAdd, Finished, IntentStore, MemIntentStore, Phase, Progress, StoreRole,
};

fn end(l: &Local, f: Finished) {
    let Finished {
        authority,
        publisher,
        ..
    } = f;
    stack::with_clock_kick(&l.rig.clock, || publisher.shutdown());
    l.pumped(|| authority.stop_renewer());
}

fn run(l: &Local, r: &common::Running, add: &mut BackendAdd) -> Result<Progress, AddError> {
    for _ in 0..256 {
        match add.step_with(&l.eng(&r.engine))? {
            p @ Progress::Done { .. } => return Ok(p),
            Progress::Stuck { reason } => panic!("stuck: {reason:?}"),
            _ => {}
        }
    }
    panic!("the add did not end");
}

fn drive_with(keep_store: bool) -> Vec<EvictionCall> {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut cfg = l.add_config();
    cfg.keep_store = keep_store;
    let mut add = open_run(&l, cfg, deps);
    run(&l, &r, &mut add).expect("the add");
    let f = add.finish().expect("done");
    assert!(intents.load().expect("load").is_none());
    end(&l, f);
    l.eviction.calls()
}

/// Called once, after CONFIG, after `after_mode`, before the intent is
/// cleared, as a cache.
#[test]
fn add_step6_seam() {
    let calls = drive_with(false);
    assert_eq!(
        calls,
        vec![EvictionCall {
            role: StoreRole::Cache,
            after_mode_hits: 1,
            intent_present: true,
            config_is_tip: true,
        }]
    );
}

/// `--keep-store` names the store role; the request alone decides it.
#[test]
fn add_keep_store_role() {
    let calls = drive_with(true);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].role, StoreRole::Store);
    assert!(calls[0].intent_present && calls[0].config_is_tip);
}

/// A seam that fails: the add stops with a typed error, the intent stays at
/// `Finishing`, the hold is already free (cuts resume), and the retry calls
/// the seam again and ends.
#[test]
fn a_failing_seam_keeps_the_intent_and_the_retry_runs_it_again() {
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut add = open_run(&l, l.add_config(), deps);
    l.eviction.fail.store(true, Ordering::SeqCst);
    let err = run(&l, &r, &mut add).expect_err("the seam is down");
    assert!(matches!(err, AddError::Eviction(_)), "{err:?}");
    assert!(matches!(
        intents.load().expect("load").map(|i| i.phase()),
        Some(Phase::Finishing { .. })
    ));
    assert!(l.eviction.calls().is_empty());
    assert_eq!(l.eviction.failed.load(Ordering::SeqCst), 1);
    assert_eq!(l.points.count("backendadd.after_mode"), 1);
    l.eviction.fail.store(false, Ordering::SeqCst);
    run(&l, &r, &mut add).expect("the retry");
    // `after_mode` is not hit again: the seam alone is retried.
    assert_eq!(l.points.count("backendadd.after_mode"), 1);
    assert_eq!(l.eviction.calls().len(), 1);
    assert!(intents.load().expect("load").is_none());
    let f = add.finish().expect("done");
    end(&l, f);
}
