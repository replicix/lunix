//! Plan 02 M8 item 2 (D4, M-4): the engine tells the `CommitObserver` of every
//! durable FULL after C6 and before C7, and derives the admitted journal bytes
//! from what it holds and what the cuts released.

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use lunix_engine::CommitOutcome;
use lunix_engine::RollbackFloorStore;
use lunix_format::commit::Commit;
use lunix_format::journal::RecordKind;
use lunix_iface::block::IoOp;
use lunix_iface::clock::Clock;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::journal::record_bytes;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::{CheckpointStore, CommitStore};
use lunix_iface::sync::{CommitObserver, CommitPublished};
use lunix_testkit::{FakeAuthority, JournalMode, MemJournalConfig, PlainCodec};

const CS: u32 = 16 << 10;

/// Records every call and judges the engine's state at call time.
struct Recorder {
    checks: Arc<Checks>,
    floor: Arc<MemFloor>,
    seen: Mutex<Vec<CommitPublished>>,
    problems: Mutex<Vec<String>>,
}

impl Recorder {
    fn new(v: &Vol) -> Arc<Self> {
        Arc::new(Self {
            checks: Arc::clone(&v.checks),
            floor: Arc::clone(&v.floor),
            seen: Mutex::new(Vec::new()),
            problems: Mutex::new(Vec::new()),
        })
    }

    fn problem(&self, s: String) {
        lock(&self.problems).push(s);
    }
}

impl CommitObserver for Recorder {
    fn committed(&self, info: &CommitPublished) {
        let Some(store) = lock(&self.checks.store).clone() else {
            return self.problem("no store".into());
        };
        // The commit file exists and is the size the call says.
        match CommitStore::get(&store, info.commit_seq) {
            Ok(bytes) => {
                if bytes.len() as u64 != info.commit_bytes {
                    self.problem(format!(
                        "commit_bytes {} != {}",
                        info.commit_bytes,
                        bytes.len()
                    ));
                }
                match PlainCodec::new().open_commit(info.commit_seq, &bytes) {
                    Ok(Commit::Full(f)) => {
                        if f.cut_seq != info.cut_seq
                            || f.common.epoch != info.epoch
                            || f.common.created_at != info.created_at
                            || f.new_segments != info.new_segments
                            || f.map_packs != info.map_packs
                            || f.index_packs != info.index_runs
                        {
                            self.problem(format!("fields differ from the FULL: {info:?}"));
                        }
                    }
                    other => self.problem(format!("not a FULL: {other:?}")),
                }
            }
            Err(e) => self.problem(format!("commit {} not durable: {e}", info.commit_seq)),
        }
        // C7 has not run: the checkpoint hint and the floor are the previous cut's.
        match CheckpointStore::load(&store) {
            Ok(Some(c)) if c.last_commit_seq >= info.commit_seq.0 => {
                self.problem("the checkpoint already names this commit".into());
            }
            Ok(_) => {}
            Err(e) => self.problem(format!("checkpoint: {e}")),
        }
        if let Ok(Some(f)) = self.floor.load() {
            if f.max_commit_seq >= info.commit_seq {
                self.problem("the floor already names this commit".into());
            }
        }
        lock(&self.seen).push(info.clone());
    }
}

fn setup(epoch: u64) -> (Vol, Arc<Recorder>) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    v.authority = Arc::new(FakeAuthority::new(epoch));
    let rec = Recorder::new(&v);
    v.observer = rec.clone();
    (v, rec)
}

fn write_chunks(r: &mut Running, n: u64, seed: u64) {
    for c in 0..n {
        assert!(r
            .write(
                (c % 2) as usize,
                c * u64::from(CS),
                &pattern(seed + c, CS as usize),
                false
            )
            .is_ok());
    }
}

#[test]
fn observer_runs_after_c6_before_c7() {
    let (v, rec) = setup(3);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for round in 0..3u64 {
        write_chunks(&mut r, 4, 10 * round);
        let out = r.engine.commit_now(true).expect("cut");
        assert!(matches!(out, CommitOutcome::Committed { .. }), "{out:?}");
    }
    let seen = lock(&rec.seen).clone();
    assert_eq!(seen.len(), 3, "one call per cut");
    assert!(lock(&rec.problems).is_empty(), "{:?}", lock(&rec.problems));
    assert!(
        seen.windows(2).all(|w| w[0].commit_seq < w[1].commit_seq),
        "commit order"
    );
    assert!(
        seen.iter()
            .all(|i| i.epoch.0 == 3 && !i.new_segments.is_empty()),
        "{seen:?}"
    );
    let (tip, cut) = r.engine.tip();
    assert_eq!(seen[2].commit_seq, tip);
    assert_eq!(seen[2].cut_seq, cut);
}

#[test]
fn a_kill_at_the_observer_point_leaves_the_commit_durable() {
    let (mut v, rec) = setup(2);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_chunks(&mut r, 4, 1);
    v.hooks.arm("engine.c6.after_observe", 1);
    assert!(r.engine.commit_now(true).is_err(), "stopped at the point");
    assert_eq!(v.hooks.crashed(), Some("engine.c6.after_observe"));
    v.hooks.disarm();
    let seen = lock(&rec.seen).clone();
    assert_eq!(seen.len(), 1, "the observer ran before the kill");
    v.absorb(r.stop(), 5);
    // The restart is at a higher epoch and finds the FULL the observer named.
    v.authority = Arc::new(FakeAuthority::new(3));
    let r = v.open().map_err(|e| e.0).expect("reopen");
    let rep = r.engine.recovery_report();
    assert_eq!(rep.tip, seen[0].commit_seq, "the FULL is the tip");
    assert_eq!(r.engine.tip().1, seen[0].cut_seq);
    drop(r.stop());
}

/// `bytes_admitted` is the sum of the record charges up to the cut (an
/// off-by-one at a cut boundary is the one way this goes wrong silently), and
/// `admitted_bytes` is the sum of every charge so far, never less.
#[test]
fn covered_bytes_equal_the_charges_up_to_each_cut() {
    for seed in 0..6u64 {
        let (v, rec) = setup(1);
        let mut r = v.open().map_err(|e| e.0).expect("open");
        let mut total = 0u64;
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut at_cut = Vec::new();
        for round in 0..4u64 {
            for i in 0..5u64 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let blocks = 1 + x % 3;
                let off = ((round * 5 + i) % 12) * u64::from(CS);
                let data = pattern(x, usize::try_from(blocks * 4096).expect("small"));
                let q = usize::try_from(i % 2).expect("lane");
                assert!(r.write(q, off, &data, false).is_ok());
                total += record_bytes(RecordKind::Write, u32::try_from(blocks).expect("small"));
                assert_eq!(r.engine.admitted_bytes(), total, "seed {seed}");
            }
            r.engine.commit_now(true).expect("cut");
            at_cut.push(total);
            assert_eq!(r.engine.admitted_bytes(), total, "a cut moves, never loses");
            assert_eq!(r.engine.journal_charged(), 0, "everything is covered");
        }
        let seen = lock(&rec.seen).clone();
        assert_eq!(seen.len(), at_cut.len());
        for (info, want) in seen.iter().zip(&at_cut) {
            assert_eq!(info.bytes_admitted, *want, "seed {seed}");
        }
        drop(r.stop());
    }
}

/// The admitted figure of a restart starts at the replayed tail (S-9), and
/// the ledger agrees with the engine's own charge at rest.
#[test]
fn admitted_starts_at_the_replayed_tail() {
    let (mut v, rec) = setup(1);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_chunks(&mut r, 3, 1);
    r.engine.commit_now(true).expect("cut");
    write_chunks(&mut r, 2, 50);
    let tail = r.engine.admitted_bytes() - lock(&rec.seen)[0].bytes_admitted;
    assert!(tail > 0);
    v.absorb(r.stop(), 3);
    v.authority = Arc::new(FakeAuthority::new(2));
    let r = v.open().map_err(|e| e.0).expect("reopen");
    assert_eq!(r.engine.admitted_bytes(), tail, "B0 is the replayed tail");
    assert_eq!(
        r.space.snapshot().by_kind[SpaceKind::JournalReserved.index()],
        r.engine.journal_charged()
    );
    drop(r.stop());
}

/// A reservation handed back because the ring is full is not admitted: the
/// figure does not move however often the write is retried.
#[test]
fn a_reservation_given_back_is_not_admitted() {
    let (mut v, _rec) = setup(1);
    v.set_journal(MemJournalConfig {
        lanes: 2,
        file_bytes: lunix_testkit::journal::MIN_FILE_BYTES,
        max_files: 64,
        pool_depth: 64,
        mode: JournalMode::Immediate,
    });
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_chunks(&mut r, 2, 1);
    let before = r.engine.admitted_bytes();
    assert!(before > 0);
    r.journal.set_nospace(true);
    let data = pattern(7, 4096);
    let t = r.submit(0, IoOp::Write, false, 8 * 4096, 4096, &data);
    for i in 0..2000 {
        r.pump();
        r.engine.ring_timer_tick();
        assert_eq!(r.engine.admitted_bytes(), before, "retry {i}");
    }
    assert!(!r.is_done(t), "the write waits for the ring");
    assert_eq!(r.engine.cut_stats().ring_waiters, 1);
    assert_eq!(
        r.space.snapshot().by_kind[SpaceKind::JournalReserved.index()],
        r.engine.journal_charged(),
        "the ledger holds nothing for the refused record"
    );
    r.journal.set_nospace(false);
    r.engine.commit_now(false).expect("cut");
    for _ in 0..50 {
        r.pump();
        if r.is_done(t) {
            break;
        }
    }
    assert!(r.is_done(t));
    assert_eq!(
        r.engine.admitted_bytes(),
        before + record_bytes(RecordKind::Write, 1),
        "admitted once, when the record went in"
    );
    drop(r.stop());
}

/// The `created_at` map that `rpo_age_ms` reads grows with the commits told to
/// the observer and is cut back to the newest commit at or below the
/// authority tip when the tip moves: it is bounded by the unpublished
/// commits, not by the life of the volume.
#[test]
fn the_created_at_map_is_pruned_to_the_unpublished_commits() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let auth = Arc::new(FakeAuthority::new(3));
    v.authority = auth.clone();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let mut seqs = Vec::new();
    let cut = |r: &mut Running, n: u64| {
        write_chunks(r, 2, 100 * n);
        v.clock.advance(std::time::Duration::from_secs(10));
        match r.engine.commit_now(true).expect("cut") {
            CommitOutcome::Committed { commit_seq, .. } => commit_seq,
            other => panic!("not committed: {other:?}"),
        }
    };
    for n in 0..6 {
        seqs.push(cut(&mut r, n));
    }
    assert_eq!(
        r.engine.created_at_len(),
        7,
        "nothing is published yet: the six cuts and the genesis the open seeded"
    );
    assert_eq!(r.engine.async_status().rpo_age_ms, 0, "no authority tip");
    // The authority holds the third commit.
    let published = seqs[2];
    auth.set_published(Some(published), None);
    seqs.push(cut(&mut r, 6));
    assert_eq!(
        r.engine.created_at_len(),
        5,
        "the third commit (the published age) and everything above it"
    );
    let age = r.engine.async_status().rpo_age_ms;
    assert_eq!(
        age, 40_000,
        "the age of the third commit: four cuts of 10 s"
    );
    // Everything published: only the newest commit stays.
    auth.set_published(seqs.last().copied(), None);
    seqs.push(cut(&mut r, 7));
    assert_eq!(r.engine.created_at_len(), 2);
}

/// Review M1: a local volume (epoch 0) keeps no `created_at` map at all: it has
/// no authority tip to prune against and no published age, so the map used to
/// grow by one entry per cut for the life of the process.
#[test]
fn a_local_volume_keeps_no_created_at_map() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    v.authority = Arc::new(FakeAuthority::new(0));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for n in 0..40 {
        write_chunks(&mut r, 2, 100 * n);
        match r.engine.commit_now(true).expect("cut") {
            CommitOutcome::Committed { .. } => {}
            other => panic!("not committed: {other:?}"),
        }
    }
    assert_eq!(r.engine.created_at_len(), 0);
    assert_eq!(r.engine.async_status().rpo_age_ms, 0);
}

/// Review S4: a host that restarts into a partition reports an age. The
/// authority's tip is the previous tenure's last published commit, which the
/// open seeds from the retained commits; without the seed the age read 0
/// until a commit of this tenure was published.
#[test]
fn rpo_age_survives_a_restart_into_a_partition() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let auth = Arc::new(FakeAuthority::new(3));
    v.authority = auth.clone();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    write_chunks(&mut r, 2, 7);
    let last = match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { commit_seq, .. } => commit_seq,
        other => panic!("not committed: {other:?}"),
    };
    let made = r.engine.tip_created_at();
    v.absorb(r.stop(), 1);
    auth.set_epoch(4);
    let r = v.open().map_err(|e| e.0).expect("restart");
    auth.set_published(Some(last), None);
    v.clock.advance(std::time::Duration::from_secs(30));
    let age = r.engine.async_status().rpo_age_ms;
    assert_eq!(age, v.clock.now().0 - made.0);
    assert!(age >= 30_000, "{age}");
}
