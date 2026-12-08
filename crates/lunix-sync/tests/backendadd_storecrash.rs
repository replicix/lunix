//! M9 C14: the kill matrix at the store. The process dies at the Nth PUT of the
//! add, after the PUT has landed and before the caller learned (the fault
//! store's `PutAfterApply`): every later call of the handle fails and the bucket
//! keeps what landed. The cells are every ordinal of the PUTs of an undisturbed
//! add (volume, keyring, lease, objects, the window, the EPOCH, the CONFIG, in
//! each crypto mode), counted from a baseline run, never listed by hand. The
//! restart is another process on a fresh handle with the same `lease-own`: the
//! plan the intent and the chain give decides how it opens, and the add runs to
//! its end. A cell whose crash did not fire fails the test.
//!
//! The crash points of the add itself (`backendadd_resume.rs`) kill between its
//! steps; these kill inside a PUT, where the outcome is ambiguous: the PUT
//! landed and its caller never learned (`PutAfterApply`, every mode) or it never
//! landed (`PutBeforeApply`, one mode).

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::Arc;

use backendadd_common::*;
use flip::*;
use lease_common::Host;
use lunix_format::{paths, CommitSeq, CryptoMode};
use lunix_iface::store::CommitStore;
use lunix_s3fault::{CrashPoint, OpKind};
use lunix_sync::backendadd::{
    BackendAdd, Finished, IntentStore, MemIntentStore, OpenPlan, Progress,
};
use lunix_sync::chain::discover_and_verify;
use lunix_sync::lease::Authority;

/// PUTs that landed from `name`'s handle, up to and including the CONFIG's
/// (`config_slot`): the add's own chain. What the publisher puts after it
/// (the head) runs on a thread of its own and may or may not have landed when
/// the add returns, so it is no ordinal a cell can rely on.
fn landed_puts(l: &Local, name: &str, config_slot: u64) -> u64 {
    let config = paths::commit(CommitSeq(config_slot));
    let puts: Vec<_> = l
        .rig
        .env
        .bucket
        .ops()
        .into_iter()
        .filter(|o| &*o.handle == name && o.kind == OpKind::Put && o.applied)
        .collect();
    let at = puts
        .iter()
        .position(|o| o.key.ends_with(&config))
        .expect("the CONFIG's PUT landed");
    u64::try_from(at + 1).expect("small")
}

/// Ends what a cell started, on virtual time, also when an assertion fails.
struct Ending<'a> {
    l: &'a Local,
    f: Option<Finished>,
    lease: Option<Authority>,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        if let Some(Finished {
            authority,
            publisher,
            ..
        }) = self.f.take()
        {
            stack::with_clock_kick(&self.l.rig.clock, || publisher.shutdown());
            self.l.pumped(|| authority.stop_renewer());
        }
        if let Some(a) = self.lease.take() {
            self.l.pumped(|| a.stop_renewer());
        }
    }
}

/// Cells whose add died, and cells whose kill fell on another thread's PUT
/// (the lease's renewer, the publisher): the add then ends, and what it left
/// is checked through a fresh handle (the killed one fails every call).
static DIED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SURVIVED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Another process's handle on the same bucket: the same lease-own, a handle of
/// its own that the crash did not kill.
fn fresh_host(l: &Local, host: &Host, name: &str) -> Host {
    let (handle, backend) = l.rig.env.other_backend(name);
    Host {
        name: host.name.clone(),
        backend,
        handle,
        own: host.own.clone(),
        audit: Default::default(),
    }
}

enum Run1 {
    Done(u64),
    /// The handle died under the add: an error, or a stop the death caused.
    Died(String),
}

/// Steps to the end; whatever the dead store makes of a step (an error or a
/// typed stop) is the process dying.
fn to_done(add: &mut BackendAdd, l: &Local, r: &common::Running, host: &Host) -> Run1 {
    for _ in 0..256 {
        match add.step_with(&l.eng(&r.engine)) {
            Ok(Progress::Done { config_slot }) => return Run1::Done(config_slot),
            Ok(Progress::Stuck { reason }) => {
                assert!(host.handle.is_dead(), "stuck on a live store: {reason:?}");
                return Run1::Died(format!("{reason:?}"));
            }
            Ok(_) => {}
            Err(e) => {
                assert!(host.handle.is_dead(), "{e} on a live store");
                return Run1::Died(e.to_string());
            }
        }
    }
    panic!("the add did not end in 256 steps");
}

/// What every cell must leave: the intent gone, the bucket a volume whose chain
/// verifies up to `last`, every object of the live set and the window there
/// with its size, no commit slot written twice.
fn check_end(
    l: &Local,
    r: &common::Running,
    host: &Host,
    intents: &MemIntentStore,
    last: u64,
    tag: &str,
) {
    assert!(
        intents.load().expect("load").is_none(),
        "{tag}: the intent is cleared"
    );
    let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
    assert_eq!(tip.0, last, "{tag}: the CONFIG is the local tip");
    let hash = l.codec().object_hash(&descriptor_bytes(l.mode));
    let (found, verified) = discover_and_verify(&l.rig.env.fresh_store(), &*l.codec(), &hash)
        .unwrap_or_else(|e| panic!("{tag}: the bucket does not verify: {e}"));
    assert_eq!((found.seq.0, verified.tip.seq.0), (last, last), "{tag}");
    let deps = l.add_deps(r, Arc::new(MemIntentStore::new()), host, open_space());
    let have = data_keys(&host.backend);
    let want = expected_keys(&deps);
    assert!(!want.is_empty(), "{tag}");
    for (key, size) in &want {
        assert_eq!(have.get(key), Some(size), "{tag}: {key}");
    }
    let page = host.backend.list("commits", None, 1000).expect("list");
    assert!(!page.entries.is_empty(), "{tag}");
    for e in &page.entries {
        let name = e.key.rsplit('/').next().expect("name");
        let seq = u64::from_str_radix(name, 16).expect("a commit number");
        let rel = paths::commit(CommitSeq(seq));
        assert_eq!(
            stack::BucketLog(&l.rig.env.bucket).applied(&rel).len(),
            1,
            "{tag}: slot {seq} was written more than once"
        );
        let key = host.backend.volume_key(&rel).expect("key");
        assert_eq!(
            host.backend
                .get(&key, 1 << 24)
                .expect("commit")
                .body
                .to_vec(),
            CommitStore::get(&r.store, CommitSeq(seq)).expect("local commit"),
            "{tag}: slot {seq} differs from the local chain"
        );
    }
}

/// The add runs undisturbed (`kill = None`), or its process dies at the
/// `n`th PUT (`kill = Some((point, n))`) and a restart finishes it. Returns the
/// PUTs and the CONFIG slot of the undisturbed add; a restarted add must end at
/// that slot or above (it adopts what the dead tenure left).
fn cell(mode: CryptoMode, kill: Option<(CrashPoint, u64)>, baseline_last: u64) -> (u64, u64) {
    let (mut l, r) = Local::with_data(mode);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    if let Some((point, n)) = kill {
        host.handle.crash_at(point, n);
    }
    let tag = match kill {
        Some((point, n)) => format!("{mode:?} {point:?}#{n}"),
        None => format!("{mode:?} undisturbed"),
    };
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut add = open_run(&l, l.add_config(), deps);
    let first = to_done(&mut add, &l, &r, &host);
    match (kill, first) {
        (None, Run1::Done(slot)) => {
            let puts = landed_puts(&l, "a", slot);
            let f = add
                .finish()
                .unwrap_or_else(|_| panic!("{tag}: not finished"));
            let end = Ending {
                l: &l,
                f: Some(f),
                lease: None,
            };
            check_end(&l, &r, &host, &intents, slot, &tag);
            drop(end);
            return (puts, slot);
        }
        (None, Run1::Died(why)) => panic!("{tag}: the undisturbed add died: {why}"),
        (Some(_), Run1::Done(slot)) => {
            // The PUT that was killed was another thread's (the lease or the
            // publisher): the add itself ended, and what it left is whole.
            // The killed handle fails every call, so the bucket is read
            // through another one.
            SURVIVED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(host.handle.is_dead(), "{tag}: the crash did not fire");
            let f = add
                .finish()
                .unwrap_or_else(|_| panic!("{tag}: not finished"));
            let end = Ending {
                l: &l,
                f: Some(f),
                lease: None,
            };
            let reader = fresh_host(&l, &host, "a-reader");
            check_end(&l, &r, &reader, &intents, slot, &tag);
            drop(end);
            return (0, slot);
        }
        (Some(_), Run1::Died(_)) => {}
    }
    assert!(host.handle.is_dead(), "{tag}: the cell did not kill");
    DIED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    drop(add);

    // Another process: a fresh handle on the same bucket, the same lease-own.
    let host2 = fresh_host(&l, &host, "a2");
    let mut re = reopen(&mut l, r, &host2, &intents);
    let l = &l;
    let last = match re.plan.clone() {
        OpenPlan::Held { .. } => {
            let mut add = resumed_session(l, &mut re, &host2, &intents);
            let slot = match to_done(&mut add, l, &re.r, &host2) {
                Run1::Done(s) => s,
                Run1::Died(why) => panic!("{tag}: the resume died: {why}"),
            };
            let f = add
                .finish()
                .unwrap_or_else(|_| panic!("{tag}: not finished"));
            let end = Ending {
                l,
                f: Some(f),
                lease: None,
            };
            check_end(l, &re.r, &host2, &intents, slot, &tag);
            drop(end);
            slot
        }
        OpenPlan::NoAdd | OpenPlan::Unheld { .. } => {
            let deps = l.add_deps(&re.r, intents.clone(), &host2, open_space());
            let mut add = open_run(l, l.add_config(), deps);
            let slot = match to_done(&mut add, l, &re.r, &host2) {
                Run1::Done(s) => s,
                Run1::Died(why) => panic!("{tag}: the restart died: {why}"),
            };
            let f = add
                .finish()
                .unwrap_or_else(|_| panic!("{tag}: not finished"));
            let end = Ending {
                l,
                f: Some(f),
                lease: None,
            };
            check_end(l, &re.r, &host2, &intents, slot, &tag);
            drop(end);
            slot
        }
        OpenPlan::Finish => {
            // The attach path (M13) is not M9's: the add only finished.
            let tip = CommitStore::tip(&re.r.store)
                .expect("tip")
                .expect("a commit");
            let end = Ending {
                l,
                f: None,
                lease: re.auth.take(),
            };
            check_end(l, &re.r, &host2, &intents, tip.0, &tag);
            drop(end);
            tip.0
        }
    };
    assert!(
        last >= baseline_last,
        "{tag}: the restarted add ended at {last}, below the undisturbed {baseline_last}"
    );
    let _ = re.r.stop();
    (0, baseline_last)
}

/// Every landed PUT of the add, in each crypto mode, killed after it landed.
#[test]
fn add_resumes_after_every_put_that_landed() {
    for mode in all_modes() {
        let (total, last) = cell(mode, None, 0);
        assert!(total >= 10, "{mode:?}: the add makes PUTs: {total}");
        for n in 1..=total {
            cell(mode, Some((CrashPoint::PutAfterApply, n)), last);
        }
    }
    let (died, survived) = (
        DIED.load(std::sync::atomic::Ordering::SeqCst),
        SURVIVED.load(std::sync::atomic::Ordering::SeqCst),
    );
    assert!(
        died > survived,
        "most cells kill the add itself: {died} against {survived}"
    );
}

/// Every PUT of the add killed **before** it lands (the request never reached
/// the bucket), in one mode: the restart finds the bucket without it and the
/// add still ends, with nothing written twice.
#[test]
fn add_resumes_after_every_put_that_was_lost() {
    let mode = CryptoMode::Integrity;
    let (total, last) = cell(mode, None, 0);
    assert!(total >= 10, "{mode:?}: the add makes PUTs: {total}");
    for n in 1..=total {
        cell(mode, Some((CrashPoint::PutBeforeApply, n)), last);
    }
}
