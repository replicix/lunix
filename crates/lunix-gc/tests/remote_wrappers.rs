//! The scan-aware stores of M14 (design 7, RC22, S4): `RemotePacks` and
//! `RemoteCommits` over the local stores.

mod remote_common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use lunix_format::{CommitSeq, ObjId, PackId};
use lunix_gc::remote::commit_store::{BucketCommits, BucketRead, RemoteCommits, ScannedCommits};
use lunix_gc::remote::packs::{RemotePacks, ScannedPacks};
use lunix_iface::store::{CommitStore, PackRead, PackStore};
use lunix_iface::ErrorKind;
use lunix_testkit::MemStore;

#[derive(Default)]
struct Scan {
    packs: Mutex<BTreeMap<PackId, u64>>,
    commits: Mutex<Option<BTreeMap<CommitSeq, u64>>>,
    bucket: Mutex<BTreeMap<u64, Vec<u8>>>,
    /// Commits the bucket answered 404 for.
    absent: Mutex<BTreeSet<u64>>,
    /// Every lookup, in order: the reads the memo was asked for.
    asked: Mutex<Vec<u64>>,
}

impl ScannedPacks for Scan {
    fn packs(&self) -> BTreeMap<PackId, u64> {
        self.packs.lock().expect("packs").clone()
    }
}

impl ScannedCommits for Scan {
    fn commits(&self) -> Option<BTreeMap<CommitSeq, u64>> {
        self.commits.lock().expect("commits").clone()
    }
}

impl BucketCommits for Scan {
    fn lookup(&self, seq: CommitSeq) -> BucketRead {
        self.asked.lock().expect("asked").push(seq.0);
        if let Some(b) = self.bucket.lock().expect("bucket").get(&seq.0) {
            return BucketRead::Read(b.clone());
        }
        if self.absent.lock().expect("absent").contains(&seq.0) {
            return BucketRead::Absent;
        }
        BucketRead::NotRead
    }
}

fn pid(n: u64) -> PackId {
    ObjId::new(1, n).expect("id")
}

#[test]
fn packs_are_local_plus_scanned_and_a_forgotten_one_is_not_listed_again() {
    let store = MemStore::new();
    let scan = Arc::new(Scan::default());
    let w = RemotePacks::new(Arc::new(store.clone()), scan.clone());
    assert!(w.list_packs().expect("list").is_empty());
    scan.packs
        .lock()
        .expect("packs")
        .extend([(pid(5), 50), (pid(6), 60)]);
    let got: Vec<(PackId, u64)> = w
        .list_packs()
        .expect("list")
        .into_iter()
        .map(|p| (p.pack, p.size_bytes))
        .collect();
    assert_eq!(
        got,
        vec![(pid(5), 50), (pid(6), 60)],
        "scanned ids are listed"
    );
    // A pack the bucket holds has no local file: its delete frees 0.
    assert_eq!(w.delete_pack(pid(5)).expect("delete"), 0);
    // Stage C removes the id from the scan set: not listed again.
    scan.packs.lock().expect("packs").remove(&pid(5));
    let got: Vec<PackId> = w
        .list_packs()
        .expect("list")
        .into_iter()
        .map(|p| p.pack)
        .collect();
    assert_eq!(got, vec![pid(6)]);
}

#[test]
fn commits_list_local_plus_scanned_and_read_through_to_the_bucket() {
    let store = MemStore::new();
    store.put(CommitSeq(1), b"local-one").expect("put");
    let scan = Arc::new(Scan::default());
    scan.bucket
        .lock()
        .expect("bucket")
        .insert(2, b"bucket-two".to_vec());
    let w = RemoteCommits::new(Arc::new(store.clone()), scan.clone(), scan.clone());
    // An unfinished scan lists the local commits only.
    let seqs = |w: &RemoteCommits| -> Vec<u64> {
        w.list()
            .expect("list")
            .into_iter()
            .map(|c| c.seq.0)
            .collect()
    };
    assert_eq!(seqs(&w), vec![1]);
    *scan.commits.lock().expect("commits") =
        Some(BTreeMap::from([(CommitSeq(1), 9), (CommitSeq(2), 10)]));
    assert_eq!(seqs(&w), vec![1, 2], "the scanned id joins the local one");
    // Local bytes win; the bucket serves what the local store lacks (RC22).
    assert_eq!(w.get(CommitSeq(1)).expect("get"), b"local-one");
    assert_eq!(w.get(CommitSeq(2)).expect("get"), b"bucket-two");
    // A 404 is `NotFound`; a commit nobody read is not (S12).
    scan.absent.lock().expect("absent").insert(3);
    assert_eq!(
        w.get(CommitSeq(3)).expect_err("absent").kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        w.get(CommitSeq(4)).expect_err("not read").kind(),
        ErrorKind::Busy
    );
}

/// S12: a retained FULL that only the bucket holds and nobody read yet fails
/// the walk (not `NotFound`, which would end it without that root) and asks
/// for the read; once read, the walk has the root; a 404 ends it as for a
/// commit that was never there. The mark and the pass fail closed too.
#[test]
fn a_mark_with_an_unwarmed_bucket_only_full_fails_closed() {
    use lunix_gc::mark::retained_fulls;
    use lunix_iface::gc::{Collector, GcBudget};
    let mut v = remote_common::Vol::new(4);
    for seed in 0..6 {
        v.write(0, 300 + seed);
        v.commit().expect("commit");
    }
    // The retained range reaches below the tip's chain floor: seq 4.
    let bytes = CommitStore::get(&v.store, CommitSeq(4)).expect("commit 4");
    CommitStore::delete(&v.store, CommitSeq(4), v.tip.chain_floor).expect("local delete");
    let scan = Arc::new(Scan::default());
    let rc = RemoteCommits::new(Arc::new(v.store.clone()), scan.clone(), scan.clone());
    let seqs = |fulls: &[lunix_format::commit::Full]| -> Vec<u64> {
        fulls.iter().map(|f| f.common.commit_seq.0).collect()
    };
    remote_common::with_view_over(&v, &v.store, &rc, None, |view| {
        let err = retained_fulls(view).expect_err("a commit nobody read fails the walk");
        assert_eq!(err.kind(), ErrorKind::Busy);
        assert!(
            scan.asked.lock().expect("asked").contains(&4),
            "the read was asked for"
        );
        scan.bucket.lock().expect("bucket").insert(4, bytes.clone());
        let fulls = retained_fulls(view).expect("read");
        assert!(seqs(&fulls).contains(&4), "the root is there once read");
        scan.bucket.lock().expect("bucket").clear();
        scan.absent.lock().expect("absent").insert(4);
        let fulls = retained_fulls(view).expect("a 404 ends the walk");
        assert!(!seqs(&fulls).contains(&4));
    });
    scan.absent.lock().expect("absent").clear();
    // The whole pass: an error, and nothing is condemned.
    let mut gc = std::mem::replace(
        &mut v.gc,
        lunix_gc::Gc::new(Arc::new(v.store.clone()), v.cfg),
    );
    let budget = GcBudget {
        max_duration: std::time::Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    let mut failed = None;
    for _ in 0..100 {
        match remote_common::with_view_over(&v, &v.store, &rc, None, |view| gc.step(view, budget)) {
            Ok(p) if p.done => break,
            Ok(_) => {}
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    let e = failed.expect("the pass fails while the commit is unread");
    assert_eq!(e.kind(), ErrorKind::Busy);
    assert!(gc.condemned().is_empty(), "nothing is condemned");
}

/// S15: every reader asks for every commit the memo lacks before it fails, so
/// a cold memo fills in one pass and the second pass completes (it was one
/// commit per failed pass).
#[test]
fn a_cold_memo_is_asked_for_every_listed_commit_in_one_pass() {
    use lunix_iface::gc::{Collector, GcBudget};
    let mut v = remote_common::Vol::new(4);
    for seed in 0..8 {
        v.write(0, 400 + seed);
        v.commit().expect("commit");
    }
    let tip = v.tip.common.commit_seq.0;
    let mut kept = Vec::new();
    for seq in 1..=4u64 {
        kept.push((
            seq,
            CommitStore::get(&v.store, CommitSeq(seq)).expect("bytes"),
        ));
        CommitStore::delete(&v.store, CommitSeq(seq), v.tip.chain_floor).expect("local delete");
    }
    let scan = Arc::new(Scan::default());
    *scan.commits.lock().expect("commits") = Some(
        (0..=tip)
            .map(|s| (CommitSeq(s), 100))
            .collect::<BTreeMap<_, _>>(),
    );
    let rc = RemoteCommits::new(Arc::new(v.store.clone()), scan.clone(), scan.clone());
    let budget = GcBudget {
        max_duration: std::time::Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    let mut gc = lunix_gc::Gc::new(Arc::new(v.store.clone()), v.cfg);
    let run = |gc: &mut lunix_gc::Gc| -> Result<(), lunix_iface::Error> {
        for _ in 0..200 {
            let p = remote_common::with_view_over(&v, &v.store, &rc, None, |view| {
                gc.step(view, budget)
            })?;
            if p.done {
                return Ok(());
            }
            v.clock.advance(std::time::Duration::from_secs(300));
        }
        panic!("a pass did not finish");
    };
    let e = run(&mut gc).expect_err("the memo is cold");
    assert_eq!(e.kind(), ErrorKind::Busy);
    let asked = scan.asked.lock().expect("asked").clone();
    for (seq, _) in &kept {
        assert!(
            asked.contains(seq),
            "commit {seq} was not asked for: {asked:?}"
        );
    }
    for (seq, bytes) in kept {
        scan.bucket.lock().expect("bucket").insert(seq, bytes);
    }
    run(&mut gc).expect("the second pass completes");
}
