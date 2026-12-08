//! Plan 02 M8 item 9 (`Engine::detach_async`) with the stage 2 ruling S-2:
//! a detach under a hold or while `Claiming` never answers `Released`.
//!
//! The link is a test double that records what the engine asked of it and what
//! the local store held at that moment. Publication against the fault store is
//! the stack tests' (M16); here the engine's decisions are the subject.

mod async_common;
#[path = "../../lunix-sync/tests/chain_common.rs"]
mod chain_common;
mod common;
#[path = "../../lunix-sync/tests/lease_common/mod.rs"]
mod lease_common;
#[path = "async_common/stack.rs"]
mod stack;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use lunix_engine::{DetachLink, DetachOptions, DetachOutcome, Drained, EngineConfig, ExpireReason};
use lunix_format::commit::Commit;
use lunix_format::CommitSeq;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::space::SpacePressure;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::FenceState;
use lunix_iface::{Error, Result};
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, PlainCodec};
use stack::{BucketLog, PubLink, Stack, MODES};

const CS: u32 = 16 << 10;
const BOUND: Duration = Duration::from_secs(2);

/// The unsynced figure a stalled or partitioned publisher would report.
struct Unsynced(AtomicU64);

impl SpacePressure for Unsynced {
    fn unsynced_bytes(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn unsynced_max(&self) -> u64 {
        1 << 30
    }
    fn drain_rate(&self) -> Option<u64> {
        None
    }
}

/// What the link was asked, in order, and what the store held at each call.
#[derive(Default)]
struct Calls {
    log: Vec<String>,
    /// The kind and `cut_seq` of the commit `drain` was asked for, read from
    /// the local store at the time of the call.
    drained_commit: Option<(CommitSeq, u64)>,
    bounds: Vec<Duration>,
}

struct Link {
    store: MemStore,
    calls: Mutex<Calls>,
    drain: Mutex<std::result::Result<Drained, &'static str>>,
    release_fails: bool,
}

impl Link {
    fn new(
        store: &MemStore,
        drain: std::result::Result<Drained, &'static str>,
        release_fails: bool,
    ) -> Self {
        Self {
            store: store.clone(),
            calls: Mutex::default(),
            drain: Mutex::new(drain),
            release_fails,
        }
    }

    fn log(&self) -> Vec<String> {
        lock(&self.calls).log.clone()
    }
}

impl DetachLink for Link {
    fn drain(&self, target: CommitSeq, bound: Duration) -> Result<Drained> {
        let mut c = lock(&self.calls);
        c.log.push(format!("drain {}", target.0));
        c.bounds.push(bound);
        let bytes = CommitStore::get(&self.store, target).expect("the final FULL is durable");
        if let Commit::Full(f) = PlainCodec::new()
            .open_commit(target, &bytes)
            .expect("opens")
        {
            c.drained_commit = Some((target, f.cut_seq.0));
        }
        match *lock(&self.drain) {
            Ok(d) => Ok(d),
            Err(why) => Err(Error::Refused { why }),
        }
    }

    fn release(&self) -> Result<()> {
        lock(&self.calls).log.push("release".into());
        if self.release_fails {
            return Err(Error::Refused { why: "release" });
        }
        Ok(())
    }
}

fn with_hold(c: &mut EngineConfig) {
    c.start_held = true;
}

/// A volume with a backend (epoch 1) and one acknowledged write in the
/// journal, not yet cut.
fn rig() -> (Vol, Arc<FakeAuthority>, Arc<Unsynced>) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let a = Arc::new(FakeAuthority::new(1));
    v.authority = a.clone();
    let u = Arc::new(Unsynced(AtomicU64::new(0)));
    v.pressure = Some(u.clone());
    (v, a, u)
}

fn write_one(r: &mut Running, n: u64) -> Vec<u8> {
    let d = pattern(n, CS as usize);
    assert!(r.write(0, (n % 8) * u64::from(CS), &d, true).is_ok());
    d
}

fn store_tip(store: &MemStore) -> CommitSeq {
    CommitStore::tip(store).expect("tip").expect("a commit")
}

fn opts(bound: Option<Duration>) -> DetachOptions {
    DetachOptions {
        publish_bound: bound,
    }
}

/// The final FULL is cut, durable and covers the acknowledged write before
/// the link is asked to publish it, and the lease is released only after the
/// drain: the engine's half of `detach_release_published_then_released` (below,
/// on the fault store).
#[test]
fn detach_asks_the_link_in_order() {
    let (mut v, a, _u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let data = write_one(&mut r, 3);
    let before = store_tip(&r.store);
    let link = Link::new(&r.store, Ok(Drained::Done), false);
    let out = r
        .engine
        .detach_async(&link, opts(Some(BOUND)))
        .expect("detach");
    let tip = store_tip(&r.store);
    assert!(tip > before, "a final FULL was cut");
    assert_eq!(out, DetachOutcome::Released { final_seq: tip });
    assert_eq!(
        link.log(),
        vec![format!("drain {}", tip.0), "release".to_string()],
        "the drain of the final commit comes first, then the release"
    );
    let c = lock(&link.calls);
    assert_eq!(c.bounds, vec![BOUND]);
    let (seq, cut) = c.drained_commit.expect("the drained commit is a FULL");
    assert_eq!(seq, tip);
    assert!(cut > 0, "the FULL covers the journal");
    drop(c);
    // The data the FULL covers is the data written, from the store alone.
    v.absorb(r.stop(), 1);
    a.set_epoch(2);
    let mut r2 = v.open().map_err(|e| e.0).expect("reopen");
    assert_eq!(&r2.read(0, 3 * u64::from(CS), CS).1[..], &data[..]);
}

/// S-2: a live hold means no final FULL, nothing sent, and an outcome that is
/// not `Released` (it used to read "nothing to cut").
#[test]
fn detach_under_a_hold_is_held_and_sends_nothing() {
    let (mut v, _a, _u) = rig();
    v.tweak = with_hold;
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let _hold = r.engine.take_initial_hold().expect("hold");
    write_one(&mut r, 1);
    let tip = store_tip(&r.store);
    let link = Link::new(&r.store, Ok(Drained::Done), false);
    let out = r
        .engine
        .detach_async(&link, opts(Some(BOUND)))
        .expect("detach");
    assert_eq!(out, DetachOutcome::Held);
    assert!(link.log().is_empty(), "nothing was published or released");
    assert_eq!(store_tip(&r.store), tip, "no final FULL");
}

/// S-2 (M-3): `Claiming` cuts nothing, so there is no final FULL to publish
/// and no lease to release yet.
#[test]
fn detach_while_claiming_sends_nothing() {
    let (v, a, _u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_one(&mut r, 1);
    // Writes park in `Claiming`: the lease falls back to it after the write.
    a.set_fence(FenceState::Claiming);
    let tip = store_tip(&r.store);
    let link = Link::new(&r.store, Ok(Drained::Done), false);
    let out = r
        .engine
        .detach_async(&link, opts(Some(BOUND)))
        .expect("detach");
    assert_eq!(out, DetachOutcome::Claiming);
    assert!(link.log().is_empty());
    assert_eq!(store_tip(&r.store), tip);
}

#[test]
fn detach_fenced_is_local() {
    let (v, a, _u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_one(&mut r, 1);
    a.set_fence(FenceState::Fenced);
    let tip = store_tip(&r.store);
    let link = Link::new(&r.store, Ok(Drained::Done), false);
    let out = r
        .engine
        .detach_async(&link, opts(Some(BOUND)))
        .expect("detach");
    assert_eq!(out, DetachOutcome::Fenced);
    assert!(link.log().is_empty(), "a fenced host sends nothing");
    assert_eq!(store_tip(&r.store), tip);
}

/// A bound that passes leaves the lease alone and says how much the bucket
/// is missing; the data stays local.
#[test]
fn detach_timeout_leaves_lease() {
    let (v, _a, u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let data = write_one(&mut r, 2);
    u.0.store(777, Ordering::SeqCst);
    let link = Link::new(&r.store, Ok(Drained::TimedOut), false);
    let out = r
        .engine
        .detach_async(&link, opts(Some(BOUND)))
        .expect("detach");
    let tip = store_tip(&r.store);
    assert_eq!(
        out,
        DetachOutcome::LeftToExpire {
            final_seq: tip,
            unpublished_bytes: 777,
            why: ExpireReason::TimedOut
        }
    );
    assert_eq!(link.log(), vec![format!("drain {}", tip.0)], "no release");
    assert_eq!(&r.read(0, 2 * u64::from(CS), CS).1[..], &data[..]);
}

#[test]
fn detach_no_wait() {
    let (v, _a, _u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_one(&mut r, 2);
    let link = Link::new(&r.store, Ok(Drained::Done), false);
    let out = r.engine.detach_async(&link, opts(None)).expect("detach");
    let tip = store_tip(&r.store);
    assert!(
        matches!(out, DetachOutcome::LeftToExpire { final_seq, why: ExpireReason::NoWait, .. } if final_seq == tip),
        "{out:?}"
    );
    assert!(link.log().is_empty(), "--no-wait asks the link for nothing");
}

#[test]
fn detach_publication_failure_leaves_lease() {
    let (v, _a, _u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_one(&mut r, 2);
    let link = Link::new(&r.store, Err("stopped"), false);
    let out = r
        .engine
        .detach_async(&link, opts(Some(BOUND)))
        .expect("detach");
    assert!(
        matches!(
            out,
            DetachOutcome::LeftToExpire {
                why: ExpireReason::DrainFailed,
                ..
            }
        ),
        "{out:?}"
    );
    assert!(!link.log().contains(&"release".to_string()));
}

/// A fence that arrives while the final commit is being published: another
/// epoch owns the lease, so there is nothing of ours to release.
#[test]
fn detach_fenced_during_the_drain_is_fenced() {
    struct FenceThenFail<'a>(&'a Link, &'a FakeAuthority);
    impl DetachLink for FenceThenFail<'_> {
        fn drain(&self, t: CommitSeq, b: Duration) -> Result<Drained> {
            self.1.set_fence(FenceState::Fenced);
            self.0.drain(t, b)
        }
        fn release(&self) -> Result<()> {
            self.0.release()
        }
    }
    let (v, a, _u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_one(&mut r, 3);
    let link = Link::new(&r.store, Err("fenced"), false);
    let out = r
        .engine
        .detach_async(&FenceThenFail(&link, &a), opts(Some(BOUND)))
        .expect("detach");
    assert_eq!(out, DetachOutcome::Fenced);
    assert!(!link.log().contains(&"release".to_string()));
}

#[test]
fn detach_release_failure_leaves_lease() {
    let (v, _a, _u) = rig();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_one(&mut r, 2);
    let link = Link::new(&r.store, Ok(Drained::Done), true);
    let out = r
        .engine
        .detach_async(&link, opts(Some(BOUND)))
        .expect("detach");
    assert!(
        matches!(
            out,
            DetachOutcome::LeftToExpire {
                why: ExpireReason::ReleaseFailed,
                ..
            }
        ),
        "{out:?}"
    );
    assert_eq!(link.log().len(), 2, "drained, then tried to release");
}

/// Plan 02 M8 item 9, order asserted from the bucket's op log: the final
/// FULL's PUT is applied before the lease is released, and the lease object
/// says `released` afterwards. Real publisher and lease on the fault store, in
/// every crypto mode. A write acknowledged just before the detach is in the
/// final FULL: the bucket chain alone holds it.
#[test]
fn detach_release_published_then_released() {
    for mode in MODES {
        let mut st = Stack::new(mode, CS, 16, 2, JournalMode::Mixed(7));
        let mut live = st.attach();
        let clock = st.v.clock.clone();
        // One published cut, then a write that only the final FULL covers.
        write_one(&mut live.r, 1);
        let first = live.cut();
        live.wait_published(&clock, first);
        let data = write_one(&mut live.r, 2);
        let lease_writes_before = BucketLog(&st.rig.env.bucket).applied("lease").len();
        let out = live
            .r
            .engine
            .detach_async(
                &PubLink {
                    publisher: &live.publisher,
                    auth: &live.auth,
                },
                opts(Some(Duration::from_secs(600))),
            )
            .expect("detach");
        let DetachOutcome::Released { final_seq } = out else {
            panic!("{mode:?}: not released: {out:?}");
        };
        assert!(final_seq > first, "{mode:?}: a final FULL was cut");
        let log = BucketLog(&st.rig.env.bucket);
        let put = log
            .commit_put(final_seq)
            .unwrap_or_else(|| panic!("{mode:?}: the final FULL was never PUT"));
        let released = log.lease_writes_after(put);
        assert_eq!(
            released.len(),
            1,
            "{mode:?}: exactly one lease write after the final FULL's PUT: the release"
        );
        assert!(
            released[0] > put && log.applied("lease").len() > lease_writes_before,
            "{mode:?}: the release is applied after the final FULL"
        );
        assert!(st.rig.read_lease().expect("lease").0.released, "{mode:?}");
        // The bucket chain alone has the write.
        st.crash(live, 5);
        let imp = st.import();
        assert_eq!(imp.verified.tip.seq, final_seq, "{mode:?}");
        let mut r = imp.v.open().map_err(|e| e.0).expect("open the import");
        assert_eq!(
            &r.read(0, 2 * u64::from(CS), CS).1[..],
            &data[..],
            "{mode:?}"
        );
    }
}
