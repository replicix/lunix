//! M13 run E: attach reconcile on a real publisher and lease. E2 is the online
//! path ((a), (b), (c)); the offline steps and the attach driver add their
//! tests in the same file.
//!
//! The local chain of these worlds is `FakeEngine`'s (M7 fixtures): the engine
//! of the real stack implements the same `ControlCommits`, which is all the
//! online path calls. Tests that need a volume directory on disk use the
//! import fixtures instead.

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::CommitKind;
use lunix_format::CommitSeq;
use lunix_iface::sync::{
    AuthorityState, ControlCommits, ControlHold, ControlKind, FenceState, SealedControl,
};
use lunix_iface::{Error, Result};
use lunix_sync::chain::{discover_and_verify, Verified};
use lunix_sync::lease::Waker;
use lunix_sync::publish::{Drained, PublishState};
use lunix_sync::reconcile::{
    apply_online, decide, Case, Online, ReconcileEngine, ReconcileError, ReconcilePoints,
};

use chain_common::{Builder, FakeEngine, Item, VOLUME_HASH};
use publish_common::*;

/// The fake engine as the online path sees an engine: its control calls and
/// a record of the commits it was asked to adopt.
struct Eng {
    inner: Arc<FakeEngine<'static>>,
    adopted: std::sync::Mutex<Vec<u64>>,
}

impl Eng {
    fn new(inner: Arc<FakeEngine<'static>>) -> Self {
        Self {
            inner,
            adopted: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn adopted(&self) -> Vec<u64> {
        self.adopted.lock().expect("lock").clone()
    }
}

impl ControlCommits for Eng {
    fn hold(&self) -> Result<ControlHold> {
        self.inner.hold()
    }
    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> Result<SealedControl> {
        self.inner.seal(hold, kind)
    }
    fn install(&self, hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq> {
        self.inner.install(hold, sealed)
    }
    fn adopt(&self, hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        let out = self.inner.adopt(hold, seq, bytes)?;
        self.adopted.lock().expect("lock").push(seq.0);
        Ok(out)
    }
}

impl ReconcileEngine for Eng {
    fn admitted_bytes(&self) -> u64 {
        0
    }
    fn journal_charged(&self) -> u64 {
        0
    }
    fn waker(&self) -> Waker {
        Arc::new(|| {})
    }
}

/// A hook that ends the run at the `n`th hit of `name`, and counts every hit.
struct KillAt {
    name: &'static str,
    nth: u64,
    hits: AtomicU64,
}

impl KillAt {
    fn new(name: &'static str, nth: u64) -> Self {
        Self {
            name,
            nth,
            hits: AtomicU64::new(0),
        }
    }
}

impl ReconcilePoints for KillAt {
    fn hit(&self, name: &'static str) -> Result<()> {
        if name == self.name && self.hits.fetch_add(1, Ordering::SeqCst) + 1 == self.nth {
            return Err(Error::Refused { why: "killed" });
        }
        Ok(())
    }
}

/// A lease whose fence is whatever the test says.
struct Fence(FenceState);

impl AuthorityState for Fence {
    fn epoch(&self) -> lunix_format::Epoch {
        lunix_format::Epoch(2)
    }
    fn fence(&self) -> FenceState {
        self.0
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }
    fn published_cut_seq(&self) -> Option<lunix_format::WriteSeq> {
        None
    }
}

fn verified(w: &World) -> Verified {
    discover_and_verify(&w.rig.env.fresh_store(), w.codec(), &VOLUME_HASH)
        .map(|(_, v)| v)
        .expect("the bucket chain verifies")
}

/// The bucket's chain as a builder, to continue it.
fn bucket_chain(w: &World) -> Builder<'static> {
    let codec = w.codec();
    let mut b = Builder {
        codec,
        items: Vec::new(),
    };
    for s in 0..=w.bucket_tip() {
        let bytes = w.rig.env.stored(s).expect("a bucket commit");
        let commit = codec
            .open_commit(CommitSeq(s), &bytes)
            .expect("the commit opens");
        let hash = codec.object_hash(&bytes);
        b.items.push(Item {
            commit,
            bytes,
            hash,
        });
    }
    b
}

fn local(w: &World) -> FeedCommits {
    FeedCommits(w.eng.clone())
}

fn online<'a>(w: &'a World, eng: &'a Eng, hold: &'a ControlHold, pts: &'a dyn ReconcilePoints, local: &'a FeedCommits) -> Online<'a> {
    Online {
        engine: eng,
        hold,
        publisher: w.publisher(),
        local,
        codec: w.codec(),
        auth: w.auth(),
        points: pts,
        drain_bound: Duration::from_secs(3600),
    }
}

/// (b): the local chain holds three FULLs the bucket never saw. Reconcile
/// publishes them first, then the EPOCH follows (design: backlog before the
/// claim). The decision, not the test, names the base.
#[test]
fn restart_with_backlog_publishes_then_epoch() {
    for mode in MODES {
        for chunk in CHUNKS {
            let mut w = World::new(mode, chunk);
            let pre = w.bucket_keys();
            for _ in 0..3 {
                w.feed_as(1, Feed::default(), false);
            }
            w.open();
            let v = verified(&w);
            let store = local(&w);
            let d = decide(&store, &v, w.codec(), None, None).expect("decides");
            assert_eq!(d.case(), Case::Backlog, "{mode:?}/{chunk}");
            assert_eq!(d.k(), Some(CommitSeq(3)));
            assert_eq!(
                d.local_above(),
                [CommitSeq(4), CommitSeq(5), CommitSeq(6)],
                "the backlog"
            );
            let eng = Eng::new(w.eng.clone());
            let hold = eng.hold().expect("hold");
            let tip = apply_online(&d, &v, &online(&w, &eng, &hold, &NoPts, &store))
                .expect("the backlog is published");
            assert_eq!(tip.link().seq, CommitSeq(6), "the EPOCH follows the backlog");
            assert_eq!(w.publisher().state(), PublishState::Backlog);
            assert!(w.rig.env.stored(6).is_some() && w.rig.env.stored(7).is_none());
            assert!(eng.adopted().is_empty(), "nothing is adopted in (b)");
            let claimed = w.go_live();
            assert_eq!(claimed.seq(), CommitSeq(7));
            let e7 = w
                .codec()
                .open_commit(CommitSeq(7), &w.rig.env.stored(7).expect("7"))
                .expect("opens");
            assert_eq!(e7.common().kind, CommitKind::Epoch);
            w.assert_chains_equal();
            w.check_order(&pre);
        }
    }
}

struct NoPts;

impl ReconcilePoints for NoPts {
    fn hit(&self, _name: &'static str) -> Result<()> {
        Ok(())
    }
}

/// (b) with a rival at a slot of the backlog: the answer is `Raced`, which
/// the driver sends back to P3. The rival's commit is intact.
#[test]
fn reconcile_backlog_raced_is_reported_for_p3() {
    let mut w2 = World::new(lunix_format::CryptoMode::Integrity, 16_384);
    w2.feed_as(1, Feed::default(), false);
    w2.open();
    let v2 = verified(&w2);
    let store2 = local(&w2);
    let d2 = decide(&store2, &v2, w2.codec(), None, None).expect("decides");
    assert_eq!(d2.case(), Case::Backlog);
    let rival2 = w2.stage_foreign_full(3, 1);
    w2.plant(4, &rival2);
    let eng = Eng::new(w2.eng.clone());
    let hold = eng.hold().expect("hold");
    let err = apply_online(&d2, &v2, &online(&w2, &eng, &hold, &NoPts, &store2))
        .expect_err("the backlog meets the occupant");
    assert!(
        matches!(err, ReconcileError::Raced { slot: 4, epoch: 1 }),
        "{err}"
    );
    assert_eq!(
        w2.rig.env.stored(4).as_deref(),
        Some(rival2.as_slice()),
        "the rival's commit is intact"
    );
}

/// (c): the bucket holds control commits this host lacks. They are adopted in
/// order, nothing else is touched, and the EPOCH follows the bucket's tip.
/// A crash after any adopt leaves a shorter `S` and the same case.
#[test]
fn reconcile_adopt_control_only_keeps_journal() {
    for mode in MODES {
        for chunk in CHUNKS {
            // How many adopts there are: one clean run counts the hits.
            for nth in 0..=3u64 {
                let mut w = World::new(mode, chunk);
                let mut b = bucket_chain(&w);
                for _ in 0..2 {
                    b.epoch(1);
                    let at = b.items.len() as u64 - 1;
                    w.rig.env.put(at, &b.get(at).bytes);
                }
                b.config(1);
                let at = b.items.len() as u64 - 1;
                w.rig.env.put(at, &b.get(at).bytes);
                w.open();
                let v = verified(&w);
                let store = local(&w);
                let d = decide(&store, &v, w.codec(), None, None).expect("decides");
                assert_eq!(d.case(), Case::Adopt, "{mode:?}/{chunk}");
                assert_eq!(d.k(), Some(CommitSeq(3)));
                assert_eq!(d.bucket_above(), [CommitSeq(4), CommitSeq(5), CommitSeq(6)]);
                assert!(!d.is_offline(), "the journal is kept: nothing offline");
                let eng = Eng::new(w.eng.clone());
                let hold = eng.hold().expect("hold");
                let pts = KillAt::new("reconcile.after_adopt", nth);
                let first = apply_online(&d, &v, &online(&w, &eng, &hold, &pts, &store));
                if nth == 0 {
                    // No kill: the run ends with every commit adopted.
                    let tip = first.expect("adopts");
                    assert_eq!(pts.hits.load(Ordering::SeqCst), 3, "one point per adopt");
                    assert_eq!(eng.adopted(), [4, 5, 6]);
                    assert_eq!(tip.link().seq, CommitSeq(6));
                    assert_eq!(
                        w.eng.local_get(6).as_deref(),
                        w.rig.env.stored(6).as_deref(),
                        "the local chain is the bucket's"
                    );
                    w.publisher().begin(&tip, 0).expect("begin at the tip");
                    assert_eq!(w.drain(6).expect("drain"), Drained::Done);
                    let claimed = w.go_live();
                    assert_eq!(claimed.seq(), CommitSeq(7));
                    w.assert_chains_equal();
                    continue;
                }
                let err = first.expect_err(&format!("kill {nth}, hits {}", pts.hits.load(Ordering::SeqCst)));
                assert!(matches!(err, ReconcileError::Point(_)), "{err}");
                // The next attach decides again from the commit stores.
                let adopted = eng.adopted().len();
                assert_eq!(adopted as u64, nth, "{mode:?}/{chunk}: a prefix");
                let v = verified(&w);
                let d = decide(&store, &v, w.codec(), None, None).expect("decides");
                // A kill after the last adopt leaves nothing to adopt: (a).
                let want = if nth == 3 { Case::Same } else { Case::Adopt };
                assert_eq!(d.case(), want, "kill {nth}");
                assert_eq!(d.bucket_above().len() as u64, 3 - nth);
                let hold2 = eng.hold().expect("hold");
                let tip = apply_online(&d, &v, &online(&w, &eng, &hold2, &NoPts, &store))
                    .expect("converges");
                assert_eq!(tip.link().seq, CommitSeq(6));
                assert_eq!(
                    w.eng.local_get(6).as_deref(),
                    w.rig.env.stored(6).as_deref()
                );
            }
        }
    }
}

/// (a): nothing to do; the reconciled tip is the common tip.
#[test]
fn reconcile_same_chain_is_the_common_tip() {
    let mut w = World::new(lunix_format::CryptoMode::Plain, 16_384);
    w.open();
    let v = verified(&w);
    let store = local(&w);
    let d = decide(&store, &v, w.codec(), None, None).expect("decides");
    assert_eq!(d.case(), Case::Same);
    let eng = Eng::new(w.eng.clone());
    let hold = eng.hold().expect("hold");
    let tip = apply_online(&d, &v, &online(&w, &eng, &hold, &NoPts, &store)).expect("online");
    assert_eq!(tip.link().seq, CommitSeq(3));
    assert_eq!(tip.link().hash, v.tip.hash);
    assert!(eng.adopted().is_empty());
}

/// No step of the online path runs when the lease is not held, and an
/// offline decision never reaches it.
#[test]
fn reconcile_online_refuses_a_fenced_lease_and_an_offline_decision() {
    let mut w = World::new(lunix_format::CryptoMode::Plain, 16_384);
    let mut b = bucket_chain(&w);
    b.epoch(1);
    w.rig.env.put(4, &b.get(4).bytes);
    w.open();
    let v = verified(&w);
    let store = local(&w);
    let d = decide(&store, &v, w.codec(), None, None).expect("decides");
    assert_eq!(d.case(), Case::Adopt);
    let eng = Eng::new(w.eng.clone());
    let hold = eng.hold().expect("hold");
    for state in [
        FenceState::Fenced,
        FenceState::Fencing {
            since: Duration::from_secs(1),
        },
    ] {
        let fence = Fence(state);
        let mut on = online(&w, &eng, &hold, &NoPts, &store);
        on.auth = &fence;
        let err = apply_online(&d, &v, &on).expect_err("not held");
        assert!(matches!(err, ReconcileError::Fenced(s) if s == state), "{err}");
        assert!(eng.adopted().is_empty(), "nothing was adopted");
    }
    // Claiming is the state of a reconcile in progress: allowed.
    let fence = Fence(FenceState::Claiming);
    let mut on = online(&w, &eng, &hold, &NoPts, &store);
    on.auth = &fence;
    apply_online(&d, &v, &on).expect("claiming may adopt");

    // An offline decision (a FULL above the common commit) is refused.
    let mut b = bucket_chain(&w);
    b.full(1, 0);
    let at = b.items.len() as u64 - 1;
    w.rig.env.put(at, &b.get(at).bytes);
    let v = verified(&w);
    let d = decide(&store, &v, w.codec(), None, None).expect("decides");
    assert!(d.is_offline());
    let err = apply_online(&d, &v, &online(&w, &eng, &hold, &NoPts, &store)).expect_err("offline");
    assert!(matches!(err, ReconcileError::Precondition { .. }), "{err}");
}
