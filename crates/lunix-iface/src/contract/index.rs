//! Index contract tests. See the [`ChunkIndex`] docs.

use lunix_format::{ChunkId, Hint, IdLen, IdPrefix, ObjId, RunId, SegId};

use crate::index::{ChunkIndex, Confirm, IndexMode, RunSource};
use crate::store::SegmentFooters;

/// An index under test, with a footer source for `catch_up` and `rebuild`.
pub trait IndexFixture {
    /// The index.
    fn index(&self) -> &dyn ChunkIndex;

    /// The footers the index may read.
    fn footers(&self) -> &dyn SegmentFooters;

    /// Registers sealed segment `seg` holding these extents, so that its
    /// footer exists. Does not touch the index.
    fn add_segment(&mut self, seg: SegId, entries: &[(ChunkId, Hint)]);

    /// Simulates a crash and restart: everything not persisted is lost, the
    /// persisted runs and manifest are reopened, footers stay.
    fn reopen(&mut self);
}

fn seg(n: u64) -> SegId {
    ObjId::new(0, n).expect("id")
}

fn id(n: u8) -> ChunkId {
    let mut b = [0u8; 32];
    b[0] = n;
    b[1] = n.wrapping_mul(7);
    b[31] = n;
    ChunkId(b)
}

fn hint(s: u64, off: u32) -> Hint {
    Hint {
        seg: seg(s),
        off,
        clen: 500,
    }
}

/// An inserted chunk is found for dedup, marked verified.
pub fn insert_then_dedup_hit_is_verified<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    assert_eq!(ix.get_for_dedup(&id(1)).expect("dedup"), None);
    ix.insert(id(1), hint(1, 0)).expect("insert");
    let hit = ix.get_for_dedup(&id(1)).expect("dedup").expect("hit");
    assert_eq!(hit.hint, hint(1, 0));
    assert_eq!(hit.confirm, Confirm::Verified);
    let got = ix.get(&id(1)).expect("get").expect("entry");
    assert_eq!(
        (got.id, got.hint, got.condemned),
        (id(1), hint(1, 0), false)
    );
}

/// A prefix lookup returns candidates with their full ids.
pub fn prefix_lookup_returns_full_ids<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    ix.insert(id(1), hint(1, 0)).expect("insert");
    ix.insert(id(2), hint(1, 600)).expect("insert");
    let p = IdPrefix::of(&id(1), IdLen::Sixteen);
    let found = ix.get_by_prefix(&p).expect("prefix");
    assert!(found.iter().any(|c| c.id == id(1) && c.hint == hint(1, 0)));
    assert!(found.iter().all(|c| p.matches(&c.id)));
}

/// A condemned segment's entries are never returned for dedup, also after a
/// reopen, but stay readable through `get`.
pub fn condemned_entries_never_dedup<F: IndexFixture>(f: &mut F) {
    f.index().insert(id(1), hint(1, 0)).expect("insert");
    f.index().persist(seg(1)).expect("persist");
    f.index().mark_condemned(seg(1)).expect("condemn");
    assert_eq!(f.index().get_for_dedup(&id(1)).expect("dedup"), None);
    let got = f.index().get(&id(1)).expect("get").expect("entry");
    assert!(got.condemned);
    assert_eq!(f.index().condemned().expect("list"), vec![seg(1)]);
    f.reopen();
    assert_eq!(f.index().get_for_dedup(&id(1)).expect("dedup"), None);
    f.index().unmark_condemned(seg(1)).expect("unmark");
    assert!(f.index().get_for_dedup(&id(1)).expect("dedup").is_some());
}

/// Relocation applies when `old` is current and reports false when it is not.
pub fn relocate_follows_newest_wins<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    ix.insert(id(1), hint(1, 0)).expect("insert");
    assert!(ix
        .relocate(&id(1), &hint(1, 0), &hint(5, 64))
        .expect("relocate"));
    assert_eq!(ix.get(&id(1)).expect("get").expect("e").hint, hint(5, 64));
    assert!(!ix
        .relocate(&id(1), &hint(1, 0), &hint(6, 0))
        .expect("relocate"));
    assert_eq!(ix.get(&id(1)).expect("get").expect("e").hint, hint(5, 64));
}

/// After persist and a restart, a hit comes from a run and is `Hinted`.
pub fn persisted_hits_are_hinted<F: IndexFixture>(f: &mut F) {
    f.index().insert(id(1), hint(1, 0)).expect("insert");
    let runs = f.index().persist(seg(1)).expect("persist");
    assert!(!runs.is_empty());
    assert_eq!(f.index().runs().expect("runs").len(), runs.len());
    f.reopen();
    let hit = f
        .index()
        .get_for_dedup(&id(1))
        .expect("dedup")
        .expect("hit");
    assert_eq!(hit.confirm, Confirm::Hinted);
    assert_eq!(hit.hint, hint(1, 0));
}

/// A relocated entry is not written to a run until `persist` is told its new
/// segment is named by a durable commit; a crash before that keeps the old one.
pub fn relocated_entries_wait_for_their_segment<F: IndexFixture>(f: &mut F) {
    f.index().insert(id(1), hint(1, 0)).expect("insert");
    f.index().persist(seg(1)).expect("persist");
    assert!(f
        .index()
        .relocate(&id(1), &hint(1, 0), &hint(5, 64))
        .expect("relocate"));
    f.index().persist(seg(3)).expect("persist");
    f.reopen();
    assert_eq!(
        f.index().get(&id(1)).expect("get").expect("e").hint,
        hint(1, 0),
        "the old entry is still current after a crash"
    );
    assert!(f
        .index()
        .relocate(&id(1), &hint(1, 0), &hint(5, 64))
        .expect("relocate"));
    f.index().persist(seg(5)).expect("persist");
    f.reopen();
    assert_eq!(
        f.index().get(&id(1)).expect("get").expect("e").hint,
        hint(5, 64)
    );
}

/// Dropping a segment removes its entries from lookups at once.
pub fn drop_segment_removes_entries<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    ix.insert(id(1), hint(1, 0)).expect("insert");
    ix.insert(id(2), hint(2, 0)).expect("insert");
    ix.drop_segment(seg(1)).expect("drop");
    assert_eq!(ix.get(&id(1)).expect("get"), None);
    assert_eq!(ix.get_for_dedup(&id(1)).expect("dedup"), None);
    assert!(ix.get(&id(2)).expect("get").is_some());
}

/// `mark_condemned_all` and `retire_segments` do what the single calls do,
/// for any number of segments, idempotently, and the result survives a
/// reopen: a retired segment's entries are gone and its flag is cleared; a
/// flagged one stays readable and out of dedup.
pub fn batch_updates_equal_the_single_calls<F: IndexFixture>(f: &mut F) {
    for n in 1..=3u8 {
        f.index()
            .insert(id(n), hint(u64::from(n), 0))
            .expect("insert");
    }
    f.index().persist(seg(3)).expect("persist");
    f.index().mark_condemned_all(&[]).expect("empty condemn");
    f.index().retire_segments(&[]).expect("empty retire");
    f.index()
        .mark_condemned_all(&[seg(1), seg(2)])
        .expect("condemn");
    f.index()
        .mark_condemned_all(&[seg(2), seg(1)])
        .expect("condemn again");
    for reopen in [false, true] {
        if reopen {
            f.reopen();
        }
        let ix = f.index();
        assert_eq!(ix.condemned().expect("list"), vec![seg(1), seg(2)]);
        assert_eq!(ix.get_for_dedup(&id(1)).expect("dedup"), None);
        assert_eq!(ix.get_for_dedup(&id(2)).expect("dedup"), None);
        assert!(ix.get_for_dedup(&id(3)).expect("dedup").is_some());
        assert!(ix.get(&id(2)).expect("get").expect("entry").condemned);
    }
    // `unmark_condemned_all`: an empty set, an unflagged segment and a
    // duplicate are harmless; the entries stay and dedup sees them again.
    f.index().unmark_condemned_all(&[]).expect("empty unmark");
    f.index()
        .unmark_condemned_all(&[seg(1), seg(3), seg(1)])
        .expect("unmark");
    for reopen in [false, true] {
        if reopen {
            f.reopen();
        }
        let ix = f.index();
        assert_eq!(ix.condemned().expect("list"), vec![seg(2)]);
        assert!(ix.get_for_dedup(&id(1)).expect("dedup").is_some());
        assert_eq!(ix.get_for_dedup(&id(2)).expect("dedup"), None);
    }
    f.index().mark_condemned_all(&[seg(1)]).expect("flag again");
    f.index().retire_segments(&[seg(1)]).expect("retire one");
    assert_eq!(f.index().get(&id(1)).expect("get"), None);
    assert_eq!(f.index().condemned().expect("list"), vec![seg(2)]);
    assert!(f.index().get(&id(2)).expect("get").is_some());
    // An unflagged segment retires too, and retiring twice is harmless.
    f.index()
        .retire_segments(&[seg(2), seg(3), seg(1)])
        .expect("retire rest");
    for reopen in [false, true] {
        if reopen {
            f.reopen();
        }
        let ix = f.index();
        assert!(ix.condemned().expect("list").is_empty());
        for n in 1..=3u8 {
            assert_eq!(ix.get(&id(n)).expect("get"), None, "entry {n} is gone");
        }
    }
}

/// `catch_up` ingests the footers of the named segments only, and drops
/// entries whose segment is gone.
pub fn catch_up_ingests_only_named_segments<F: IndexFixture>(f: &mut F) {
    f.add_segment(seg(2), &[(id(10), hint(2, 0)), (id(11), hint(2, 600))]);
    f.add_segment(seg(3), &[(id(12), hint(3, 0))]);
    let report = f
        .index()
        .catch_up(&[seg(2)], f.footers())
        .expect("catch_up");
    assert_eq!(report.inserted, 2);
    assert!(f.index().get(&id(10)).expect("get").is_some());
    assert!(f.index().get(&id(11)).expect("get").is_some());
    assert_eq!(
        f.index().get(&id(12)).expect("get"),
        None,
        "unnamed segments are not ingested"
    );

    f.index().insert(id(20), hint(9, 0)).expect("insert");
    let report = f
        .index()
        .catch_up(&[seg(2), seg(9)], f.footers())
        .expect("catch_up");
    assert_eq!(
        report.dropped, 1,
        "an entry of a missing segment is dropped"
    );
    assert_eq!(f.index().get(&id(20)).expect("get"), None);
}

/// A rebuild from footers equals what incremental inserts produced.
pub fn rebuild_equals_incremental<F: IndexFixture>(f: &mut F) {
    let entries = [
        (id(1), hint(1, 0)),
        (id(2), hint(1, 600)),
        (id(3), hint(2, 0)),
    ];
    f.add_segment(seg(1), &entries[..2]);
    f.add_segment(seg(2), &entries[2..]);
    for (i, h) in &entries {
        f.index().insert(*i, *h).expect("insert");
    }
    let mut before = Vec::new();
    f.index()
        .iter_entries(&mut |e| before.push((e.id, e.hint)))
        .expect("iter");
    f.index()
        .rebuild(&[seg(1), seg(2)], f.footers())
        .expect("rebuild");
    let mut after = Vec::new();
    f.index()
        .iter_entries(&mut |e| after.push((e.id, e.hint)))
        .expect("iter");
    before.sort_by_key(|e| e.0);
    after.sort_by_key(|e| e.0);
    assert_eq!(before, after);
    assert_eq!(after.len(), 3);
}

/// `all_runs` lists every run file, a superset of the manifest's `runs()`, and a
/// deleted run disappears from both.
pub fn all_runs_lists_every_run_file<F: IndexFixture>(f: &mut F) {
    f.index().insert(id(1), hint(1, 0)).expect("insert");
    let made = f.index().persist(seg(1)).expect("persist");
    assert!(!made.is_empty());
    let all = f.index().all_runs().expect("all_runs");
    for r in f.index().runs().expect("runs") {
        assert!(
            all.iter().any(|a| a.id == r.id),
            "named run {:?} is listed",
            r.id
        );
    }
    f.index().delete_run(made[0]).expect("delete");
    assert!(!f
        .index()
        .all_runs()
        .expect("all_runs")
        .iter()
        .any(|a| a.id == made[0].id));
    assert!(!f
        .index()
        .runs()
        .expect("runs")
        .iter()
        .any(|a| a.id == made[0].id));
}

/// Deleting a run file never fails a lookup that is running at the time: a
/// reader sees the run's entries or the index without it, never an error and
/// never an entry it should not have. (The collector deletes runs no manifest
/// names while helper threads look chunks up.) A run that no manifest names is
/// deleted when there is one; otherwise a named one is, and then its entries
/// may disappear for lookups that start after the manifest changed.
pub fn delete_run_never_fails_a_lookup_in_flight<F: IndexFixture>(f: &mut F) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const ROUNDS: u8 = 6;
    const PER_ROUND: u8 = 12;
    let ix = f.index();
    let mut expect: Vec<(ChunkId, Hint)> = Vec::new();
    for round in 0..ROUNDS {
        let s = u64::from(round) + 1;
        for k in 0..PER_ROUND {
            let n = round * PER_ROUND + k + 1;
            let h = hint(s, u32::from(k) * 600);
            ix.insert(id(n), h).expect("insert");
            expect.push((id(n), h));
        }
        ix.persist(seg(s)).expect("persist");
    }
    let named: Vec<_> = ix.runs().expect("runs");
    let all = ix.all_runs().expect("all_runs");
    let dead = all
        .iter()
        .find(|r| !named.iter().any(|n| n.id == r.id))
        .copied();
    let victim = dead.or_else(|| named.first().copied()).expect("a run");
    let must_stay = dead.is_some();

    let stop = AtomicBool::new(false);
    let warm = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|t| {
                let (expect, stop, warm) = (&expect, &stop, &warm);
                scope.spawn(move || {
                    let mut looked = 0u64;
                    let mut counted = false;
                    while !stop.load(Ordering::Acquire) {
                        // Point lookups.
                        for (cid, h) in expect {
                            match ix.get(cid).expect("a lookup never fails") {
                                Some(c) => assert_eq!(c.hint, *h, "the right entry"),
                                None => assert!(!must_stay, "an entry of a live run vanished"),
                            }
                            looked += 1;
                        }
                        // A scan holds the runs it cloned for its whole walk.
                        if t == 0 {
                            let mut seen = 0usize;
                            ix.iter_entries(&mut |c| {
                                seen += 1;
                                assert!(
                                    expect.iter().any(|(i, h)| *i == c.id && *h == c.hint),
                                    "an entry nobody inserted"
                                );
                            })
                            .expect("a scan never fails");
                            assert!(!must_stay || seen == expect.len(), "{seen} entries");
                        }
                        if !counted {
                            counted = true;
                            warm.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    looked
                })
            })
            .collect();
        // Delete while every reader is mid-loop.
        while warm.load(Ordering::Acquire) < 3 {
            std::thread::yield_now();
        }
        let freed = ix.delete_run(victim).expect("delete the run");
        assert!(freed > 0 || dead.is_none());
        // Let the readers run through the moment after the unlink as well.
        for _ in 0..50 {
            std::thread::yield_now();
        }
        stop.store(true, Ordering::Release);
        for r in readers {
            assert!(r.join().expect("a reader panicked") > 0);
        }
    });
    assert!(!ix
        .all_runs()
        .expect("all_runs")
        .iter()
        .any(|r| r.id == victim.id));
}

// ---- the dedup scope (M14): run the suite with `contract_index_dedup_suite!`

/// The scope starts at 0 and only rises: a lower or equal value changes
/// nothing, and a reopen starts again (memory only).
pub fn dedup_scope_starts_at_zero_and_only_rises<F: IndexFixture>(f: &mut F) {
    assert_eq!(f.index().dedup_scope(), 0);
    f.index().set_dedup_scope(5);
    assert_eq!(f.index().dedup_scope(), 5);
    f.index().set_dedup_scope(3);
    assert_eq!(f.index().dedup_scope(), 5, "a lower scope was taken");
    f.index().set_dedup_scope(5);
    assert_eq!(f.index().dedup_scope(), 5);
    f.index().set_dedup_scope(9);
    assert_eq!(f.index().dedup_scope(), 9);
    f.reopen();
    assert_eq!(f.index().dedup_scope(), 0, "the scope is memory only");
}

/// The scope and the vouch list gate dedup alone: lookups for reads and GC
/// still return the entry, and vouching does not move the scope.
pub fn dedup_scope_does_not_touch_reads<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    ix.insert(id(1), hint(1, 0)).expect("insert");
    ix.insert(id(2), hint(2, 0)).expect("insert");
    ix.set_dedup_scope(5);
    ix.vouch_for_dedup(ix.dedup_scope(), &[]);
    ix.vouch_for_dedup(ix.dedup_scope(), &[seg(2), seg(2)]);
    assert_eq!(ix.dedup_scope(), 5, "vouching moved the scope");
    for n in [1, 2] {
        let got = ix.get(&id(n)).expect("get").expect("entry");
        assert_eq!(got.hint, hint(u64::from(n), 0));
    }
    let many = ix.get_many(&[id(1), id(2)]).expect("get_many");
    assert!(many.iter().all(Option::is_some), "get_many is not gated");
    let p = IdPrefix::of(&id(1), IdLen::Sixteen);
    assert_eq!(ix.get_by_prefix(&p).expect("prefix").len(), 1);
    // A segment of the scope's epoch or later is never behind the gate.
    let late = ObjId::new(5, 1).expect("id");
    ix.insert(
        id(3),
        Hint {
            seg: late,
            off: 0,
            clen: 500,
        },
    )
    .expect("insert");
    assert!(ix.get_for_dedup(&id(3)).expect("dedup").is_some());
}

/// An id of epoch `e`, counter `n`.
fn seg_in(e: u64, n: u64) -> SegId {
    ObjId::new(e, n).expect("id")
}

/// The reference predicate of the gate, as `lunix_gc::remote::vouch::dedup_gate`
/// states it (that crate sits above this one; its tests run both indexes
/// against the original, which pins this copy).
fn gate_allows(scope: u64, copy: SegId, vouched: &[SegId]) -> bool {
    copy.epoch() >= scope || vouched.contains(&copy)
}

/// Dedup answers what the gate says for the copy the index holds: a copy of
/// the scope's epoch or later hits; an earlier-epoch copy hits only when
/// vouched. Checked over every scope, copy epoch and vouch set of a small
/// grid, with the scope rising as it may.
pub fn dedup_follows_the_gate<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    // One chunk per (epoch, counter) copy: epochs 0..=3, two segments each.
    let copies: Vec<(ChunkId, SegId)> = (0..4u64)
        .flat_map(|e| (1..=2u64).map(move |n| (e, n)))
        .enumerate()
        .map(|(i, (e, n))| (id(u8::try_from(i).expect("small") + 1), seg_in(e, n)))
        .collect();
    for (c, s) in &copies {
        ix.insert(
            *c,
            Hint {
                seg: *s,
                off: 0,
                clen: 500,
            },
        )
        .expect("insert");
    }
    let vouch_sets: [Vec<SegId>; 4] = [
        vec![],
        vec![seg_in(0, 1)],
        vec![seg_in(1, 2), seg_in(2, 1)],
        copies.iter().map(|(_, s)| *s).collect(),
    ];
    let mut checked_hit = false;
    let mut checked_miss = false;
    for scope in 0..=4u64 {
        ix.set_dedup_scope(scope);
        assert_eq!(ix.dedup_scope(), scope);
        for vouched in &vouch_sets {
            ix.vouch_for_dedup(scope, vouched);
            for (c, s) in &copies {
                let allowed = gate_allows(scope, *s, vouched);
                let got = ix.get_for_dedup(c).expect("dedup");
                assert_eq!(
                    got.is_some(),
                    allowed,
                    "scope {scope} copy {s:?} vouched {vouched:?}"
                );
                checked_hit |= allowed;
                checked_miss |= !allowed;
                // Reads are never gated.
                assert!(ix.get(c).expect("get").is_some());
            }
        }
    }
    assert!(checked_hit && checked_miss, "the grid reached both answers");
}

/// A vouch is the set of one mark: the next call replaces it, so a segment
/// the later tip no longer hints into stops being vouched.
pub fn vouch_replaces_the_previous_mark<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    let (x, y) = (seg_in(1, 1), seg_in(1, 2));
    for (n, s) in [(1u8, x), (2, y)] {
        ix.insert(
            id(n),
            Hint {
                seg: s,
                off: 0,
                clen: 500,
            },
        )
        .expect("insert");
    }
    ix.set_dedup_scope(3);
    ix.vouch_for_dedup(ix.dedup_scope(), &[x]);
    assert!(ix.get_for_dedup(&id(1)).expect("dedup").is_some());
    assert!(ix.get_for_dedup(&id(2)).expect("dedup").is_none());
    ix.vouch_for_dedup(ix.dedup_scope(), &[y]);
    assert!(
        ix.get_for_dedup(&id(1)).expect("dedup").is_none(),
        "the earlier mark's vouch outlived the mark"
    );
    assert!(ix.get_for_dedup(&id(2)).expect("dedup").is_some());
    ix.vouch_for_dedup(ix.dedup_scope(), &[]);
    assert!(ix.get_for_dedup(&id(2)).expect("dedup").is_none());
}

/// A real raise of the scope starts a new tenure: the vouch of the earlier
/// scope proves nothing and is dropped. An equal or lower call keeps it.
pub fn raising_the_scope_drops_the_vouch<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    let x = seg_in(1, 1);
    ix.insert(
        id(1),
        Hint {
            seg: x,
            off: 0,
            clen: 500,
        },
    )
    .expect("insert");
    ix.set_dedup_scope(3);
    ix.vouch_for_dedup(ix.dedup_scope(), &[x]);
    assert!(ix.get_for_dedup(&id(1)).expect("dedup").is_some());
    ix.set_dedup_scope(3);
    ix.set_dedup_scope(2);
    assert!(
        ix.get_for_dedup(&id(1)).expect("dedup").is_some(),
        "an equal or lower call dropped the vouch"
    );
    ix.set_dedup_scope(4);
    assert!(
        ix.get_for_dedup(&id(1)).expect("dedup").is_none(),
        "the vouch survived a raise"
    );
}

/// A vouch computed under another scope than the one in force is dropped:
/// one delivered after a raise (an earlier tenure's mark) or one claiming a
/// scope the index has not reached. The current scope's vouch installs.
pub fn stale_scope_vouch_is_dropped<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    let x = seg_in(1, 1);
    ix.insert(
        id(1),
        Hint {
            seg: x,
            off: 0,
            clen: 500,
        },
    )
    .expect("insert");
    ix.set_dedup_scope(3);
    ix.vouch_for_dedup(3, &[x]);
    assert!(ix.get_for_dedup(&id(1)).expect("dedup").is_some());
    ix.set_dedup_scope(5);
    // The mark of scope 3 arrives late, after the raise.
    ix.vouch_for_dedup(3, &[x]);
    assert!(
        ix.get_for_dedup(&id(1)).expect("dedup").is_none(),
        "a vouch of an earlier scope was installed after a raise"
    );
    ix.vouch_for_dedup(4, &[x]);
    ix.vouch_for_dedup(9, &[x]);
    assert!(
        ix.get_for_dedup(&id(1)).expect("dedup").is_none(),
        "a vouch of a scope other than the one in force was installed"
    );
    // The state exists: the scope in force installs.
    ix.vouch_for_dedup(5, &[x]);
    assert!(ix.get_for_dedup(&id(1)).expect("dedup").is_some());
    // A stale call does not wipe the installed set either.
    ix.vouch_for_dedup(3, &[]);
    assert!(
        ix.get_for_dedup(&id(1)).expect("dedup").is_some(),
        "a dropped call changed the set"
    );
}

/// The vouch is by the segment of the copy the index answers, not by the
/// chunk id: one id inserted into X then Y answers Y (the newest copy), and
/// vouching X, which holds the same id, does not let the hit through.
pub fn vouch_is_by_the_answered_copy<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    let (x, y) = (seg_in(1, 1), seg_in(2, 1));
    for s in [x, y] {
        ix.insert(
            id(1),
            Hint {
                seg: s,
                off: 0,
                clen: 500,
            },
        )
        .expect("insert");
    }
    ix.set_dedup_scope(3);
    let answered = ix.get(&id(1)).expect("get").expect("entry").hint.seg;
    assert_eq!(answered, y, "the newest insert answers");
    ix.vouch_for_dedup(ix.dedup_scope(), &[x]);
    assert!(
        ix.get_for_dedup(&id(1)).expect("dedup").is_none(),
        "the vouch of another copy of the id let the hit through"
    );
    ix.vouch_for_dedup(ix.dedup_scope(), &[y]);
    assert_eq!(
        ix.get_for_dedup(&id(1)).expect("dedup").map(|h| h.hint.seg),
        Some(y)
    );
}

/// A condemned segment stays out of dedup however it is vouched.
pub fn condemned_beats_the_vouch<F: IndexFixture>(f: &mut F) {
    let ix = f.index();
    let x = seg_in(1, 1);
    ix.insert(
        id(1),
        Hint {
            seg: x,
            off: 0,
            clen: 500,
        },
    )
    .expect("insert");
    ix.set_dedup_scope(3);
    ix.vouch_for_dedup(ix.dedup_scope(), &[x]);
    assert!(ix.get_for_dedup(&id(1)).expect("dedup").is_some());
    ix.mark_condemned(x).expect("flag");
    assert!(ix.get_for_dedup(&id(1)).expect("dedup").is_none());
}

/// Runs the dedup-scope suite:
/// `contract_index_dedup_suite!(module_name, || fixture)`.
#[macro_export]
#[doc(hidden)]
macro_rules! contract_index_dedup_suite {
    ($m:ident, $make:expr) => {
        mod $m {
            use super::*;
            $crate::__contract_index_lazy_tests!(
                $make,
                [
                    dedup_scope_starts_at_zero_and_only_rises,
                    dedup_scope_does_not_touch_reads,
                    dedup_follows_the_gate,
                    vouch_replaces_the_previous_mark,
                    raising_the_scope_drops_the_vouch,
                    vouch_is_by_the_answered_copy,
                    condemned_beats_the_vouch,
                    stale_scope_vouch_is_dropped,
                ]
            );
        }
    };
}

// ---- the lazy index (M13): run the suite with `contract_index_lazy_suite!`

/// An index fixture that can also say what a run of the bucket looks like for
/// the implementation under test (the formats differ: the real index checks
/// every block and a hash, the in-memory one its own framing).
pub trait LazyIndexFixture: IndexFixture {
    /// The bytes of run `id` holding `entries` and covering `covered`.
    fn run_bytes(&self, id: RunId, entries: &[(ChunkId, Hint)], covered: &[SegId]) -> Vec<u8>;
}

/// A [`RunSource`] over bytes in memory.
struct Bytes(Vec<u8>);

impl RunSource for Bytes {
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> crate::Result<()> {
        let range = usize::try_from(offset)
            .ok()
            .zip(usize::try_from(len).ok())
            .and_then(|(o, l)| self.0.get(o..o.checked_add(l)?));
        match range {
            Some(b) => {
                out.extend_from_slice(b);
                Ok(())
            }
            None => Err(crate::Error::Corrupt {
                what: "test run source",
                detail: "range past the end",
            }),
        }
    }
}

fn run(n: u64) -> RunId {
    ObjId::new(0, n).expect("run id")
}

fn run_ids(ix: &dyn ChunkIndex) -> Vec<RunId> {
    ix.runs().expect("runs").iter().map(|r| r.id).collect()
}

/// A replaced index is lazy; adopting a pending run installs it in one step,
/// its hits are hinted, and the state survives a crash.
pub fn lazy_adopt_installs_and_clears_pending<F: LazyIndexFixture>(f: &mut F) {
    f.index()
        .replace_pending(&[run(3), run(5)], &[])
        .expect("replace");
    assert_eq!(f.index().mode(), IndexMode::Lazy);
    assert_eq!(f.index().pending_runs().expect("pending"), [run(3), run(5)]);
    assert!(
        f.index().get(&id(1)).expect("get").is_none(),
        "a miss before"
    );
    let bytes = f.run_bytes(
        run(3),
        &[(id(1), hint(9, 0)), (id(2), hint(9, 10))],
        &[seg(9)],
    );
    let len = bytes.len() as u64;
    let r = f
        .index()
        .adopt_run(run(3), len, &mut Bytes(bytes))
        .expect("adopt");
    assert_eq!((r.id, r.entries), (run(3), 2));
    assert_eq!(f.index().pending_runs().expect("pending"), [run(5)]);
    let hit = f
        .index()
        .get_for_dedup(&id(1))
        .expect("dedup")
        .expect("hit");
    assert_eq!(hit.confirm, Confirm::Hinted, "a fetched run is a hint");
    assert_eq!(hit.hint, hint(9, 0));
    assert_eq!(
        run_ids(f.index()),
        [run(3), run(5)],
        "ascending, pending listed"
    );
    f.reopen();
    assert_eq!(f.index().mode(), IndexMode::Lazy);
    assert_eq!(f.index().pending_runs().expect("pending"), [run(5)]);
    assert!(f.index().get(&id(2)).expect("get").is_some(), "durable");
}

/// A damaged run and a run nobody named are refused and change nothing.
pub fn lazy_adopt_refuses_damaged_and_unnamed<F: LazyIndexFixture>(f: &mut F) {
    f.index().replace_pending(&[run(3)], &[]).expect("replace");
    let junk = vec![0xa5u8; 300];
    let e = f
        .index()
        .adopt_run(run(3), 300, &mut Bytes(junk))
        .expect_err("junk is refused");
    assert_eq!(e.kind(), crate::ErrorKind::Corrupt, "{e}");
    let good = f.run_bytes(run(4), &[(id(1), hint(9, 0))], &[seg(9)]);
    let len = good.len() as u64;
    let e = f
        .index()
        .adopt_run(run(4), len, &mut Bytes(good))
        .expect_err("not pending");
    assert_eq!(e.kind(), crate::ErrorKind::Refused, "{e}");
    assert_eq!(f.index().pending_runs().expect("pending"), [run(3)]);
    assert_eq!(f.index().mode(), IndexMode::Lazy);
    assert!(f.index().get(&id(1)).expect("get").is_none());
}

/// An absorbed entry is a hint, written as a run: it is not a memtable hit,
/// the newest segment of a batch wins, and an id that already resolves to the
/// same or a newer segment is skipped.
pub fn lazy_absorb_writes_hinted_entries_newest_wins<F: LazyIndexFixture>(f: &mut F) {
    f.index()
        .replace_pending(&[], &[seg(5), seg(8)])
        .expect("replace");
    f.add_segment(seg(8), &[(id(1), hint(8, 80))]);
    f.add_segment(seg(5), &[(id(1), hint(5, 50)), (id(2), hint(5, 51))]);
    let fb8 = f.footers().segment_footer(seg(8)).expect("footer 8");
    let fb5 = f.footers().segment_footer(seg(5)).expect("footer 5");
    let n = f
        .index()
        .absorb(&[(seg(8), fb8), (seg(5), fb5)])
        .expect("absorb");
    assert_eq!(n, 2, "chunk 1 once (the newest segment), chunk 2");
    let hit = f
        .index()
        .get_for_dedup(&id(1))
        .expect("dedup")
        .expect("hit");
    assert_eq!(hit.confirm, Confirm::Hinted, "never Verified");
    assert_eq!(hit.hint, hint(8, 80));
    assert_eq!(
        f.index().runs().expect("runs").len(),
        1,
        "one run, not one per footer"
    );
    // Resolved to a newer segment already: skipped, nothing to write.
    f.add_segment(seg(3), &[(id(1), hint(3, 30))]);
    let fb3 = f.footers().segment_footer(seg(3)).expect("footer 3");
    assert_eq!(f.index().absorb(&[(seg(3), fb3)]).expect("absorb"), 0);
    assert_eq!(f.index().runs().expect("runs").len(), 1);
    assert_eq!(
        f.index().get(&id(1)).expect("get").expect("hit").hint,
        hint(8, 80)
    );
    f.reopen();
    let hit = f
        .index()
        .get_for_dedup(&id(2))
        .expect("dedup")
        .expect("durable");
    assert_eq!(hit.confirm, Confirm::Hinted);
}

/// More than 32 footers, one segment twice, a footer that is not its
/// segment's: refused.
pub fn lazy_absorb_refuses_what_it_must<F: LazyIndexFixture>(f: &mut F) {
    f.index().replace_pending(&[], &[]).expect("replace");
    let mut many = Vec::new();
    for n in 1..=33u64 {
        f.add_segment(seg(n), &[(id(u8::try_from(n).expect("small")), hint(n, 0))]);
        many.push((seg(n), f.footers().segment_footer(seg(n)).expect("footer")));
    }
    let e = f.index().absorb(&many).expect_err("33 footers");
    assert_eq!(e.kind(), crate::ErrorKind::Invalid, "{e}");
    let twice = vec![many[0].clone(), many[0].clone()];
    assert!(f.index().absorb(&twice).is_err());
    let wrong = vec![(seg(40), many[0].1.clone())];
    let e = f.index().absorb(&wrong).expect_err("not its segment's");
    assert_eq!(e.kind(), crate::ErrorKind::Corrupt, "{e}");
    assert!(
        f.index().get(&id(1)).expect("get").is_none(),
        "nothing written"
    );
}

/// The mode ends only when nothing is pending and every segment of the absorb
/// list is covered by a run; a state re-derived with `ensure_pending` adds what
/// is missing and never shrinks.
pub fn lazy_ensure_then_finish<F: LazyIndexFixture>(f: &mut F) {
    use crate::ErrorKind;
    f.index()
        .ensure_pending(&[run(3)], &[seg(7)])
        .expect("ensure");
    assert_eq!(f.index().mode(), IndexMode::Lazy);
    f.index()
        .ensure_pending(&[run(2), run(3)], &[])
        .expect("superset");
    assert_eq!(f.index().pending_runs().expect("pending"), [run(2), run(3)]);
    f.index().ensure_pending(&[run(3)], &[]).expect("subset");
    assert_eq!(f.index().pending_runs().expect("pending"), [run(2), run(3)]);
    let refused = |f: &F, why: &str| {
        let e = f.index().finish_lazy().expect_err(why);
        assert_eq!(e.kind(), ErrorKind::Refused, "{why}: {e}");
        assert_eq!(f.index().mode(), IndexMode::Lazy, "{why}");
    };
    refused(f, "runs pending");
    for n in [2, 3] {
        let bytes = f.run_bytes(
            run(n),
            &[(id(u8::try_from(n).expect("small")), hint(9, 0))],
            &[seg(9)],
        );
        let len = bytes.len() as u64;
        f.index()
            .adopt_run(run(n), len, &mut Bytes(bytes))
            .expect("adopt");
    }
    refused(f, "segment 7 is not indexed");
    f.add_segment(seg(7), &[(id(70), hint(7, 0))]);
    let fb = f.footers().segment_footer(seg(7)).expect("footer");
    f.index().absorb(&[(seg(7), fb)]).expect("absorb");
    f.index().finish_lazy().expect("finish");
    assert_eq!(f.index().mode(), IndexMode::Complete);
    f.reopen();
    assert_eq!(f.index().mode(), IndexMode::Complete);
    assert!(f.index().pending_runs().expect("pending").is_empty());
    f.index()
        .finish_lazy()
        .expect("finishing a whole index is a no-op");
}

/// The segments still to absorb are those of the window and of the `absorb`
/// list that no run covers: covering one removes it, a segment of the window
/// that is not in the list is reported, and the answer ascends.
pub fn lazy_absorb_todo_lists_the_uncovered<F: LazyIndexFixture>(f: &mut F) {
    f.index()
        .replace_pending(&[], &[seg(5), seg(8)])
        .expect("replace");
    assert_eq!(
        f.index().absorb_todo(&[seg(9), seg(5)]).expect("todo"),
        [seg(5), seg(8), seg(9)],
        "the list and the window, once each, ascending"
    );
    f.add_segment(seg(5), &[(id(1), hint(5, 50))]);
    let fb = f.footers().segment_footer(seg(5)).expect("footer");
    f.index().absorb(&[(seg(5), fb)]).expect("absorb");
    assert_eq!(
        f.index().absorb_todo(&[seg(9), seg(5)]).expect("todo"),
        [seg(8), seg(9)],
        "segment 5 is covered by the run"
    );
    f.reopen();
    assert_eq!(
        f.index().absorb_todo(&[]).expect("todo"),
        [seg(8)],
        "and stays covered after a restart"
    );
}

/// `catch_up_local` inserts the footers of uncovered named segments and
/// nothing else: a footer that is not found is the caller's error, and no
/// entry is dropped for it.
pub fn lazy_catch_up_local_never_drops<F: LazyIndexFixture>(f: &mut F) {
    f.add_segment(seg(1), &[(id(1), hint(1, 0))]);
    f.add_segment(seg(2), &[(id(2), hint(2, 0))]);
    f.index().insert(id(1), hint(1, 0)).expect("insert");
    f.index().persist(seg(1)).expect("persist");
    let e = f
        .index()
        .catch_up_local(&[seg(1), seg(3)], f.footers())
        .expect_err("segment 3 has no footer");
    assert_eq!(e.kind(), crate::ErrorKind::NotFound, "{e}");
    assert!(
        f.index().get(&id(1)).expect("get").is_some(),
        "nothing dropped"
    );
    let r = f
        .index()
        .catch_up_local(&[seg(1), seg(2)], f.footers())
        .expect("local");
    assert_eq!(
        (r.inserted, r.dropped),
        (1, 0),
        "only the uncovered segment 2"
    );
    assert!(f.index().get(&id(2)).expect("get").is_some());
    assert!(f.index().get(&id(1)).expect("get").is_some());
}

/// Runs the lazy-index contract suite:
/// `contract_index_lazy_suite!(module_name, || fixture)`.
#[macro_export]
#[doc(hidden)]
macro_rules! contract_index_lazy_suite {
    ($m:ident, $make:expr) => {
        mod $m {
            use super::*;
            $crate::__contract_index_lazy_tests!(
                $make,
                [
                    lazy_adopt_installs_and_clears_pending,
                    lazy_adopt_refuses_damaged_and_unnamed,
                    lazy_absorb_writes_hinted_entries_newest_wins,
                    lazy_absorb_refuses_what_it_must,
                    lazy_ensure_then_finish,
                    lazy_absorb_todo_lists_the_uncovered,
                    lazy_catch_up_local_never_drops,
                ]
            );
        }
    };
}

#[macro_export]
#[doc(hidden)]
macro_rules! __contract_index_lazy_tests {
    ($make:expr, [$($t:ident),* $(,)?]) => {
        $(
            #[test]
            fn $t() {
                let mut fixture = ($make)();
                $crate::contract::index::$t(&mut fixture);
            }
        )*
    };
}
