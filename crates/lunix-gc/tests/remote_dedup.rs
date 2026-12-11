//! The cross-epoch dedup gate (M14 run E1, FZ9, FZ-R1, review 40 M2 and S3):
//! both shipped indexes answer `get_for_dedup` as the pure reference
//! predicate `vouch::dedup_gate` says, for the set `Vouched::from_tip` makes.

use std::sync::Arc;

use lunix_format::{ChunkId, Epoch, Hint, IdLen, ObjId, SegId};
use lunix_gc::remote::vouch::{dedup_gate, Dedup, FooterCheck, MarkStart, TipHint, Vouched};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::IdAllocator;
use lunix_index::LsmIndex;
use lunix_testkit::{MemIds, MemIndex};
use tempfile::TempDir;

fn seg(epoch: u64, counter: u64) -> SegId {
    ObjId::new(epoch, counter).expect("test id in range")
}

fn cid(n: u8) -> ChunkId {
    let mut b = [0u8; 32];
    b[0] = n;
    b[1] = n.wrapping_mul(7);
    b[31] = n;
    ChunkId(b)
}

fn hint(seg: SegId) -> Hint {
    Hint {
        seg,
        off: 0,
        clen: 500,
    }
}

fn confirmed(seg: SegId) -> TipHint {
    TipHint {
        seg,
        footer: FooterCheck::Confirmed,
    }
}

/// One index of each kind.
enum Kind {
    Mem(MemIndex),
    Lsm(LsmIndex),
}

/// An index, reopenable with the scope the open is given.
struct Rig {
    name: &'static str,
    dir: TempDir,
    ids: Arc<dyn IdAllocator>,
    kind: Option<Kind>,
}

impl Rig {
    fn new(mem: bool, scope: u64) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let ids: Arc<dyn IdAllocator> = Arc::new(MemIds::new());
        let kind = if mem {
            Kind::Mem(MemIndex::new_scoped(ids.clone(), scope))
        } else {
            Kind::Lsm(
                LsmIndex::open_scoped(dir.path(), ids.clone(), IdLen::Sixteen, scope)
                    .expect("open"),
            )
        };
        Self {
            name: if mem { "MemIndex" } else { "LsmIndex" },
            dir,
            ids,
            kind: Some(kind),
        }
    }

    /// Both implementations, opened with `scope`.
    fn both(scope: u64) -> [Self; 2] {
        [Self::new(true, scope), Self::new(false, scope)]
    }

    fn ix(&self) -> &dyn ChunkIndex {
        match self.kind.as_ref().expect("open") {
            Kind::Mem(m) => m,
            Kind::Lsm(l) => l,
        }
    }

    fn put(&self, n: u8, seg: SegId) {
        self.ix().insert(cid(n), hint(seg)).expect("insert");
    }

    /// Persists the entries up to `upto`, then restarts the process: the
    /// index is reopened with the scope the open is given, as a volume with a
    /// backend does.
    fn restart(&mut self, upto: SegId, scope: u64) {
        self.ix().persist(upto).expect("persist");
        let old = self.kind.take().expect("open");
        self.kind = Some(match old {
            Kind::Mem(m) => {
                let image = m.image();
                drop(m);
                let reopened = MemIndex::from_image(self.ids.clone(), &image);
                reopened.set_dedup_scope(scope);
                Kind::Mem(reopened)
            }
            Kind::Lsm(l) => {
                // The directory lock goes with the handle.
                drop(l);
                Kind::Lsm(
                    LsmIndex::open_scoped(self.dir.path(), self.ids.clone(), IdLen::Sixteen, scope)
                        .expect("reopen"),
                )
            }
        });
    }

    fn hit(&self, n: u8) -> bool {
        self.ix().get_for_dedup(&cid(n)).expect("dedup").is_some()
    }
}

/// The index answers exactly what the reference predicate says for the copy
/// it holds.
fn assert_matches_gate(r: &Rig, scope: u64, copies: &[(u8, SegId)], v: &Vouched) {
    for (n, s) in copies {
        let want = match dedup_gate(Epoch(scope), *s, v) {
            Dedup::HitCurrent | Dedup::HitVouched => true,
            Dedup::Miss => false,
        };
        assert_eq!(r.hit(*n), want, "{} scope {scope} copy {s:?}", r.name);
    }
}

#[test]
fn no_dedup_on_earlier_epoch_before_first_mark() {
    for r in Rig::both(3) {
        assert_eq!(r.ix().dedup_scope(), 3, "{}", r.name);
        let copies = [
            (1, seg(0, 4)),
            (2, seg(1, 4)),
            (3, seg(2, 4)),
            (4, seg(3, 4)),
            (5, seg(4, 1)),
        ];
        for (n, s) in &copies {
            r.put(*n, *s);
        }
        // The entries exist for reads; only dedup is gated.
        for (n, _) in &copies {
            assert!(r.ix().get(&cid(*n)).expect("get").is_some(), "{}", r.name);
        }
        let none = Vouched::default();
        assert_matches_gate(&r, 3, &copies, &none);
        // Existence of both answers: earlier epochs miss, the tenure's and
        // later ones hit.
        assert!(!r.hit(1) && !r.hit(2) && !r.hit(3), "{}", r.name);
        assert!(r.hit(4) && r.hit(5), "{}", r.name);
    }
}

#[test]
fn dedup_into_vouched_tip_live_segment_allowed() {
    for r in Rig::both(3) {
        let hinted = seg(1, 7);
        let other = seg(2, 9);
        r.put(1, hinted);
        r.put(2, other);
        assert!(!r.hit(1) && !r.hit(2), "{}: gated before the mark", r.name);
        // A mark that began after the own EPOCH: the tip hints into `hinted`
        // with the footer confirming the id.
        let v = Vouched::from_tip(
            Epoch(3),
            MarkStart::AfterEpochConfirmed,
            [confirmed(hinted)],
        );
        assert_eq!(v.len(), 1);
        let segs: Vec<SegId> = v.iter().collect();
        r.ix().vouch_for_dedup(&segs);
        assert_eq!(dedup_gate(Epoch(3), hinted, &v), Dedup::HitVouched);
        assert!(r.hit(1), "{}: a vouched segment must dedup", r.name);
        assert!(!r.hit(2), "{}: an unvouched segment stays a miss", r.name);
        assert_matches_gate(&r, 3, &[(1, hinted), (2, other)], &v);
    }
}

#[test]
fn dedup_into_segment_live_only_in_old_full_is_miss() {
    // The returning-host case: the segment is live in an older retained FULL
    // (or in the index), but the tip root does not hint into it.
    for r in Rig::both(3) {
        let old_only = seg(1, 3);
        let unconfirmed = seg(1, 4);
        let hinted = seg(2, 5);
        for (n, s) in [(1, old_only), (2, unconfirmed), (3, hinted)] {
            r.put(n, s);
        }
        let tip = [
            confirmed(hinted),
            TipHint {
                seg: unconfirmed,
                footer: FooterCheck::NotConfirmed,
            },
        ];
        // A mark that began before the own EPOCH vouches nothing at all.
        let early = Vouched::from_tip(Epoch(3), MarkStart::Before, tip);
        assert!(early.is_empty());
        r.ix().vouch_for_dedup(&early.iter().collect::<Vec<_>>());
        assert!(!r.hit(3), "{}: a mark before the EPOCH vouched", r.name);
        // The mark after it vouches the confirmed hint target only.
        let v = Vouched::from_tip(Epoch(3), MarkStart::AfterEpochConfirmed, tip);
        assert_eq!(v.len(), 1);
        r.ix().vouch_for_dedup(&v.iter().collect::<Vec<_>>());
        assert!(r.hit(3), "{}", r.name);
        assert!(!r.hit(1), "{}: live only in an old FULL", r.name);
        assert!(!r.hit(2), "{}: footer not confirmed", r.name);
        assert_matches_gate(&r, 3, &[(1, old_only), (2, unconfirmed), (3, hinted)], &v);
    }
}

#[test]
fn vouch_is_by_tip_hint_not_by_index_copy() {
    // One chunk id with two copies: X (older) and Y. The tip hints into Y.
    // The index answers the copy it prefers; the gate tests that copy.
    for r in Rig::both(3) {
        let x = seg(1, 10);
        let y = seg(2, 4);
        let v = Vouched::from_tip(Epoch(3), MarkStart::AfterEpochConfirmed, [confirmed(y)]);
        assert_eq!(v.len(), 1);
        let segs: Vec<SegId> = v.iter().collect();

        // The index prefers Y (the newest insert): allowed.
        r.put(1, x);
        r.put(1, y);
        r.ix().vouch_for_dedup(&segs);
        let got = r.ix().get_for_dedup(&cid(1)).expect("dedup");
        assert_eq!(got.map(|h| h.hint.seg), Some(y), "{}", r.name);

        // Another host's index prefers the unhinted copy X: a miss, although
        // Y, vouched, holds the same id.
        r.put(1, x);
        assert_eq!(
            r.ix().get(&cid(1)).expect("get").map(|c| c.hint.seg),
            Some(x),
            "{}: the index answers the unhinted copy",
            r.name
        );
        assert_eq!(dedup_gate(Epoch(3), x, &v), Dedup::Miss);
        assert!(
            !r.hit(1),
            "{}: dedup followed the id, not the copy it answered",
            r.name
        );
    }
}

#[test]
fn restart_resets_the_scope() {
    for mem in [true, false] {
        let mut r = Rig::new(mem, 3);
        let x = seg(1, 2);
        r.put(1, x);
        let v = Vouched::from_tip(Epoch(3), MarkStart::AfterEpochConfirmed, [confirmed(x)]);
        r.ix().vouch_for_dedup(&v.iter().collect::<Vec<_>>());
        assert!(r.hit(1), "{}: vouched before the restart", r.name);
        r.restart(x, 3);
        // The restarted open is scoped again, and the vouch of the earlier
        // process is gone: no dedup until the first mark of the new tenure.
        assert_eq!(r.ix().dedup_scope(), 3, "{}", r.name);
        assert!(
            r.ix().get(&cid(1)).expect("get").is_some(),
            "{}: the entry survived the restart",
            r.name
        );
        assert!(!r.hit(1), "{}: the vouch survived a restart", r.name);
    }
}

#[test]
fn index_open_with_backend_is_gated_before_any_call() {
    for mem in [true, false] {
        let mut r = Rig::new(mem, 5);
        let old = seg(2, 3);
        r.put(1, old);
        r.restart(old, 5);
        // No set_dedup_scope, no vouch: the open alone gates.
        assert_eq!(r.ix().dedup_scope(), 5, "{}", r.name);
        assert!(
            r.ix().get(&cid(1)).expect("get").is_some(),
            "{}: the entry exists",
            r.name
        );
        assert!(!r.hit(1), "{}: ungated before the first call", r.name);
        // A later call can only raise it.
        r.ix().set_dedup_scope(2);
        assert_eq!(r.ix().dedup_scope(), 5, "{}", r.name);
        assert!(!r.hit(1), "{}", r.name);
        // A plain open is scope 0 and gates nothing: only for NoAuthority.
        if !mem {
            let plain = LsmIndex::open(r.dir.path(), r.ids.clone(), IdLen::Sixteen).expect("open");
            assert_eq!(plain.dedup_scope(), 0);
        }
    }
}
