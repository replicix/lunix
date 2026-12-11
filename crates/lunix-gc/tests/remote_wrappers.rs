//! The scan-aware stores of M14 (design 7, RC22, S4): `RemotePacks` and
//! `RemoteCommits` over the local stores.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use lunix_format::{CommitSeq, ObjId, PackId};
use lunix_gc::remote::commit_store::{BucketCommits, RemoteCommits, ScannedCommits};
use lunix_gc::remote::packs::{RemotePacks, ScannedPacks};
use lunix_iface::store::{CommitStore, PackRead, PackStore};
use lunix_iface::{Error, ErrorKind, Result};
use lunix_testkit::MemStore;

#[derive(Default)]
struct Scan {
    packs: Mutex<BTreeMap<PackId, u64>>,
    commits: Mutex<Option<BTreeMap<CommitSeq, u64>>>,
    bucket: Mutex<BTreeMap<u64, Vec<u8>>>,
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
    fn get(&self, seq: CommitSeq) -> Result<Vec<u8>> {
        self.bucket
            .lock()
            .expect("bucket")
            .get(&seq.0)
            .cloned()
            .ok_or(Error::NotFound { what: "commit" })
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
    assert_eq!(
        w.get(CommitSeq(3)).expect_err("absent").kind(),
        ErrorKind::NotFound
    );
}
