//! M14 run B2: `PublishRoots`, the one pin source of a volume with a backend
//! (R17, B3 of review 41, P2 items 2 and 3 of the design, S1 and G30 of
//! review 40). The commits are real, sealed in each crypto mode, and the
//! bucket side is the fault store.

mod chain_common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chain_common::{Builder, Env, Vol, MODES};
use lunix_format::{CommitSeq, CryptoMode, Epoch, WriteSeq};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitInfo, CommitStore, PinKind, PinRoot, PinSource};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::reap::window::{PublishRoots, Window};

/// A local commit store that counts its reads.
#[derive(Default)]
struct MapCommits {
    map: Mutex<BTreeMap<u64, Vec<u8>>>,
    gets: AtomicUsize,
}

impl CommitStore for MapCommits {
    fn put(&self, seq: CommitSeq, object: &[u8]) -> Result<()> {
        self.map.lock().expect("map").insert(seq.0, object.to_vec());
        Ok(())
    }

    fn get(&self, seq: CommitSeq) -> Result<Vec<u8>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.map
            .lock()
            .expect("map")
            .get(&seq.0)
            .cloned()
            .ok_or(Error::NotFound { what: "commit" })
    }

    fn list(&self) -> Result<Vec<CommitInfo>> {
        Ok(self
            .map
            .lock()
            .expect("map")
            .iter()
            .map(|(&s, b)| CommitInfo {
                seq: CommitSeq(s),
                size_bytes: u64::try_from(b.len()).expect("small"),
            })
            .collect())
    }

    fn tip(&self) -> Result<Option<CommitSeq>> {
        Ok(self
            .map
            .lock()
            .expect("map")
            .keys()
            .next_back()
            .map(|&s| CommitSeq(s)))
    }

    fn delete(&self, _seq: CommitSeq, _chain_floor: CommitSeq) -> Result<u64> {
        Err(Error::Refused { why: "test store" })
    }

    fn set_aside(&self, _seq: CommitSeq) -> Result<()> {
        Err(Error::Refused { why: "test store" })
    }
}

type Hook = Box<dyn Fn(&Sim, usize) + Send + Sync>;

/// The publisher and the authority in one object, with the order of reads
/// recorded and a hook after every read: the hook is where a publication
/// completes between the two reads.
#[derive(Default)]
struct Sim {
    pins: Mutex<BTreeSet<u64>>,
    tip: Mutex<Option<u64>>,
    order: Mutex<Vec<&'static str>>,
    hook: Mutex<Option<Hook>>,
    fail_pins: Mutex<bool>,
}

impl Sim {
    fn new(tip: Option<u64>, pins: &[u64]) -> Arc<Self> {
        let s = Self::default();
        *s.tip.lock().expect("tip") = tip;
        s.pins.lock().expect("pins").extend(pins.iter().copied());
        Arc::new(s)
    }

    /// P5 of the publisher: the tip rises first, then the pin is dropped.
    fn publish(&self, seq: u64) {
        *self.tip.lock().expect("tip") = Some(seq);
        self.pins.lock().expect("pins").remove(&seq);
    }

    fn after_read(&self) {
        let n = self.order.lock().expect("order").len();
        if let Some(hook) = self.hook.lock().expect("hook").as_ref() {
            hook(self, n);
        }
    }

    fn order(&self) -> Vec<&'static str> {
        self.order.lock().expect("order").clone()
    }
}

impl PinSource for Sim {
    fn roots(&self) -> Result<Vec<PinRoot>> {
        self.order.lock().expect("order").push("pins");
        if *self.fail_pins.lock().expect("fail") {
            return Err(Error::Corrupt {
                what: "pins",
                detail: "unreadable",
            });
        }
        let out = self
            .pins
            .lock()
            .expect("pins")
            .iter()
            .map(|&s| PinRoot {
                kind: PinKind::Unpublished,
                name: CommitSeq(s).to_string(),
                commit_seq: CommitSeq(s),
                deadline: None,
            })
            .collect();
        self.after_read();
        Ok(out)
    }
}

impl AuthorityState for Sim {
    fn epoch(&self) -> Epoch {
        Epoch(1)
    }

    fn fence(&self) -> FenceState {
        FenceState::Live
    }

    fn valid_until(&self) -> Option<Duration> {
        None
    }

    fn authority_tip(&self) -> Option<CommitSeq> {
        self.order.lock().expect("order").push("tip");
        let tip = self.tip.lock().expect("tip").map(CommitSeq);
        self.after_read();
        tip
    }

    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}

struct World {
    vol: Vol,
    env: Env,
    local: Arc<MapCommits>,
    sim: Arc<Sim>,
}

impl World {
    fn new(mode: CryptoMode, sim: Arc<Sim>) -> Self {
        Self {
            vol: Vol::new(mode, 23),
            env: Env::new(),
            local: Arc::new(MapCommits::default()),
            sim,
        }
    }

    /// Writes `b`'s commits `from..=to` to the bucket, and to the local store
    /// when `local` holds the seq.
    fn seed(&self, b: &Builder<'_>, from: u64, to: u64, local: &[u64]) {
        self.env.seed(b, from, to);
        for &s in local {
            self.local.put(CommitSeq(s), &b.get(s).bytes).expect("put");
        }
    }

    fn roots(&self) -> PublishRoots {
        let codec: Arc<dyn CommitCodec> = self.vol.crypto.meta().clone();
        PublishRoots::new(
            self.sim.clone(),
            self.sim.clone(),
            self.local.clone(),
            Arc::new(self.env.fresh_store()),
            codec,
        )
    }

    fn bucket_gets(&self) -> usize {
        self.env.handle.calls(OpKind::Get, "commits/")
    }
}

/// seq 0 genesis (floor 0); 1 FULL (0); 2 FULL (1); 3 FULL (1); 4 EPOCH;
/// 5 FULL (3); 6 DELTA. Tip 6: the newest FULL is 5 with `chain_floor` 3, and
/// the FULLs from 3 to 6 record floors 1 and 3, so `keep_floor` is 1.
fn two_level_chain(codec: &dyn CommitCodec) -> Builder<'_> {
    let mut b = Builder::new(codec);
    b.full(1, 0);
    b.full(1, 1);
    b.full(1, 1);
    b.epoch(1);
    b.full(1, 3);
    b.config(1);
    b
}

fn seqs(roots: &[PinRoot], kind: PinKind) -> Vec<u64> {
    roots
        .iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.commit_seq.0)
        .collect()
}

/// P2 item 3, S1 and G30: the window is two levels (the newest FULL's
/// `chain_floor`, then the lowest floor of the FULLs from there), and only
/// FULLs are roots.
#[test]
fn window_is_two_levels_and_only_fulls_are_roots() {
    for mode in MODES {
        let w = World::new(mode, Sim::new(Some(6), &[]));
        let b = two_level_chain(w.vol.codec());
        w.seed(&b, 0, 6, &[]);
        let pr = w.roots();
        let read = pr.read().expect("window");
        assert_eq!(
            read.window,
            Some(Window {
                tip: CommitSeq(6),
                newest_full: CommitSeq(5),
                floor: CommitSeq(1),
                fulls: vec![CommitSeq(1), CommitSeq(2), CommitSeq(3), CommitSeq(5)],
            }),
            "{mode:?}"
        );
        let roots = pr.roots().expect("roots");
        assert_eq!(
            seqs(&roots, PinKind::AuthorityWindow),
            vec![1, 2, 3, 5],
            "{mode:?}: EPOCH 4 and DELTA 6 name nothing"
        );
        assert!(
            roots
                .iter()
                .filter(|r| r.kind == PinKind::AuthorityWindow)
                .all(|r| r.name == r.commit_seq.to_string() && r.deadline.is_none()),
            "{mode:?}"
        );
        // Genesis is below the floor: not a root, not read by the window.
        assert!(!seqs(&roots, PinKind::AuthorityWindow).contains(&0));
    }
}

/// R17 and M1: the pins are read before the tip, from one object, and a commit
/// that is published between the two reads is covered by the window or by the
/// pins. The hook completes the publication of 7 (tip first, then the pin, as
/// P5 does) right after whichever read comes first.
#[test]
fn window_and_unpublished_cover_a_commit_published_between_reads() {
    for mode in MODES {
        let sim = Sim::new(Some(6), &[7]);
        *sim.hook.lock().expect("hook") = Some(Box::new(|sim, n| {
            if n == 1 {
                sim.publish(7);
            }
        }));
        let w = World::new(mode, sim.clone());
        let mut b = Builder::new(w.vol.codec());
        b.fulls(7, 1);
        w.seed(&b, 0, 7, &[]);
        let pr = w.roots();
        let roots = pr.roots().expect("roots");
        assert_eq!(
            sim.order(),
            vec!["pins", "tip"],
            "{mode:?}: the order is the rule"
        );
        assert!(
            sim.tip.lock().expect("tip").is_some_and(|t| t == 7)
                && sim.pins.lock().expect("pins").is_empty(),
            "{mode:?}: existence: the publication completed between the reads"
        );
        let covered: BTreeSet<u64> = roots.iter().map(|r| r.commit_seq.0).collect();
        assert!(
            covered.contains(&7),
            "{mode:?}: commit 7 is in neither set: {roots:?}"
        );
    }
}

/// B3: a commit of the window that does not read fails the call and gives no
/// window. Nothing is memoized of the failure: when the store heals the next
/// read succeeds from the bucket, and the failed one left no `latest()`.
#[test]
fn window_pin_unreadable_commit_fails_the_mark() {
    for mode in MODES {
        let w = World::new(mode, Sim::new(Some(6), &[]));
        let b = two_level_chain(w.vol.codec());
        w.seed(&b, 0, 6, &[]);
        let faults = [
            Fault::Status(500),
            Fault::Timeout,
            Fault::Corrupt {
                offset: 20,
                mask: 0x40,
            },
            Fault::Truncated(10),
        ];
        for fault in faults {
            let pr = w.roots();
            // Commit 3 is in the window (and below the newest FULL).
            w.env
                .handle
                .script(OpKind::Get, "commits/0000000000000003", Calls::Every, fault);
            let err = pr.roots().expect_err("an unreadable window commit");
            assert!(
                !matches!(err.kind(), ErrorKind::NotFound),
                "{mode:?} {fault:?}: {err}"
            );
            assert!(pr.latest().is_none(), "{mode:?} {fault:?}: no window");
            w.env.handle.clear();
            let ok = pr.read().expect("the store healed");
            assert!(
                ok.window.is_some(),
                "{mode:?} {fault:?}: failure not memoized"
            );
            assert!(pr.latest().is_some());
        }
    }
}

/// B3 / fail closed: a commit that neither store holds, and a commit of
/// another seq in the slot, are errors, never a smaller window.
#[test]
fn window_hole_and_misplaced_commit_fail_closed() {
    let w = World::new(CryptoMode::Integrity, Sim::new(Some(6), &[]));
    let b = two_level_chain(w.vol.codec());
    w.seed(&b, 0, 6, &[]);
    // A hole inside the window (below the newest FULL's floor, above the
    // keep_floor): the bucket keeps every commit at or above the floor.
    let key = w
        .env
        .backend
        .volume_key(&lunix_format::paths::commit(CommitSeq(2)))
        .expect("key");
    let fence = lunix_iface::gc::DeleteFence {
        epoch: Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    w.env.backend.delete(&key, &fence).expect("delete");
    let err = w.roots().read().expect_err("a hole");
    assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
    // The slot holds another commit's bytes.
    w.env.put(2, &b.get(3).bytes);
    let err = w.roots().read().expect_err("a misplaced commit");
    assert!(
        matches!(err.kind(), ErrorKind::Corrupt | ErrorKind::Auth),
        "{err}"
    );
    // A tip nobody has.
    let w = World::new(CryptoMode::Integrity, Sim::new(Some(9), &[]));
    w.seed(&b, 0, 6, &[]);
    let err = w.roots().read().expect_err("a tip beyond the chain");
    assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
}

/// M1 (review 45): without an authority tip there is no window, and no
/// window means no roots: `roots()` is an error, no commit is read and
/// `latest()` is empty. `read()` still shows why (the pins, no window).
#[test]
fn no_authority_tip_is_an_error_not_a_pin_only_answer() {
    let w = World::new(CryptoMode::Plain, Sim::new(None, &[4, 5]));
    let pr = w.roots();
    let err = pr.roots().expect_err("no tip, no window, no roots");
    assert_eq!(err.kind(), ErrorKind::Refused, "{err}");
    assert!(pr.latest().is_none());
    assert_eq!(w.bucket_gets(), 0, "no tip, no commit is read");
    // `read` is the diagnostic form.
    let read = pr.read().expect("the pins are readable");
    assert_eq!(read.window, None);
    assert_eq!(seqs(&read.pins, PinKind::Unpublished), vec![4, 5]);
    assert!(read.roots().is_empty(), "no window, no roots (N10)");
    // With a tip the same source answers.
    let w = World::new(CryptoMode::Plain, Sim::new(Some(6), &[]));
    let b = two_level_chain(w.vol.codec());
    w.seed(&b, 0, 6, &[]);
    assert!(w.roots().roots().is_ok(), "existence: a tip gives roots");
}

/// S4: a DELTA at or below the tip fails the window: GC refuses a pin on a
/// commit that is not a FULL, and a published DELTA would name objects no root
/// covers.
#[test]
fn window_with_a_delta_fails_closed() {
    for mode in MODES {
        let w = World::new(mode, Sim::new(Some(3), &[]));
        let mut b = Builder::new(w.vol.codec());
        b.full(1, 0);
        b.delta(1);
        b.full(1, 0);
        w.seed(&b, 0, 3, &[]);
        // Tip 3 is a FULL with chain_floor 0: the DELTA at 2 is in the range.
        let err = w.roots().read().expect_err("a DELTA in the window");
        assert_eq!(err.kind(), ErrorKind::Unsupported, "{mode:?}: {err}");
        // A DELTA above the newest FULL, at the tip.
        let w = World::new(mode, Sim::new(Some(2), &[]));
        let mut b = Builder::new(w.vol.codec());
        b.full(1, 0);
        b.delta(1);
        w.seed(&b, 0, 2, &[]);
        let err = w.roots().read().expect_err("a DELTA at the tip");
        assert_eq!(err.kind(), ErrorKind::Unsupported, "{mode:?}: {err}");
    }
}

/// S5: a failed read leaves no floor behind: `latest()` never answers with an
/// older read.
#[test]
fn latest_does_not_outlive_a_failed_read() {
    let sim = Sim::new(Some(6), &[]);
    let w = World::new(CryptoMode::Plain, sim.clone());
    let b = two_level_chain(w.vol.codec());
    w.seed(&b, 0, 6, &[]);
    let pr = w.roots();
    pr.read().expect("a good read");
    assert!(pr.latest().is_some(), "existence: the good read is kept");
    *sim.fail_pins.lock().expect("fail") = true;
    assert!(pr.read().is_err());
    assert!(pr.latest().is_none(), "the older floor is gone");
}

/// A pin source that fails fails the call, before the tip is looked at.
#[test]
fn unreadable_pins_fail_the_call() {
    let sim = Sim::new(Some(6), &[]);
    *sim.fail_pins.lock().expect("fail") = true;
    let w = World::new(CryptoMode::Plain, sim.clone());
    let err = w.roots().read().expect_err("pins");
    assert_eq!(err.kind(), ErrorKind::Corrupt);
    assert_eq!(
        sim.order(),
        vec!["pins"],
        "the tip is not read after a failed pin read"
    );
}

/// N4: local commits are read first, the bucket only for what is absent, and a
/// good read is memoized for the tenure.
#[test]
fn commits_are_read_local_first_and_memoized() {
    let w = World::new(CryptoMode::Encrypted, Sim::new(Some(6), &[]));
    let b = two_level_chain(w.vol.codec());
    // The window reads 1..=6. Local holds 3..=6, the bucket holds all.
    w.seed(&b, 0, 6, &[3, 4, 5, 6]);
    let pr = w.roots();
    pr.read().expect("first read");
    assert_eq!(
        w.bucket_gets(),
        2,
        "commits 1 and 2 only come from the bucket"
    );
    let local_reads = w.local.gets.load(Ordering::SeqCst);
    assert!(local_reads > 0, "existence: the local store was asked");
    pr.read().expect("second read");
    assert_eq!(w.bucket_gets(), 2, "memoized: no new bucket read");
    assert_eq!(
        w.local.gets.load(Ordering::SeqCst),
        local_reads,
        "memoized: no new local read"
    );
}
