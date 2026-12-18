//! The scan for the newest CONFIG and its marker `state/config-scan` (M17 c):
//! a scan that proved the history CONFIG-free records where it stopped, the
//! next one reads only the commits above, and a marker nobody can vouch for
//! (wrong hash, a commit that is gone) shortens nothing.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::attach::config_scan`

use lunix_format::commit::Commit;
use lunix_format::paths::local as lpath;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_store::{LocalVolume, StoreOptions};

use super::{newest_local_config, probe_volume, scan_config, ConfigScanDamage, StackError};
use crate::testsupport::{payload, Driver, Scratch, VolumeBuilder};

const CS: u32 = 16 << 10;

/// A local volume (no CONFIG commit at all) with several FULL commits, closed.
fn volume(scratch: &Scratch) -> crate::testsupport::TestVolume {
    let tv = VolumeBuilder::new(scratch.path().join("v"))
        .mode(CryptoMode::Plain)
        .chunk_size(CS)
        .size_bytes(4 << 20)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv.open_with(|_| {}).expect("open");
    for round in 1..=3u64 {
        {
            let mut d = Driver::new(&stack).expect("driver");
            let st = d.write(0, 0, &payload(round, CS as usize), false);
            assert!(st.is_ok(), "write: {st:?}");
            let st = d.flush(0);
            assert!(st.is_ok(), "flush: {st:?}");
        }
        stack.engine.commit_now(true).expect("a FULL cut");
    }
    crate::testsupport::close(stack).expect("close");
    tv
}

fn open_store(
    tv: &crate::testsupport::TestVolume,
) -> (LocalVolume, std::sync::Arc<dyn CommitCodec>) {
    let probe = probe_volume(&tv.voldir, &tv.credential()).expect("probe");
    let meta = probe.unlocked.crypto().meta().clone();
    let store = LocalVolume::open(&tv.voldir, meta.clone(), StoreOptions::default())
        .expect("the volume opens");
    (store, meta)
}

fn seqs(store: &LocalVolume) -> Vec<CommitSeq> {
    let mut v: Vec<_> = CommitStore::list(store)
        .expect("list")
        .into_iter()
        .map(|i| i.seq)
        .collect();
    v.sort();
    v
}

fn hash_of(store: &LocalVolume, codec: &dyn CommitCodec, seq: CommitSeq) -> [u8; 32] {
    codec.object_hash(&CommitStore::get(store, seq).expect("commit"))
}

fn damage(tv: &crate::testsupport::TestVolume, seq: CommitSeq) {
    let path = tv.voldir.join(lpath::commit(seq));
    let mut b = std::fs::read(&path).expect("read the commit file");
    assert!(b.len() > 40, "state exists: a commit with a body");
    let mid = b.len() / 2;
    b[mid] ^= 0xFF;
    std::fs::write(&path, b).expect("damage it");
}

#[test]
fn a_scan_that_finds_no_config_records_the_newest_commit_and_its_hash() {
    let scratch = Scratch::new("c-scan-record");
    let tv = volume(&scratch);
    let (store, codec) = open_store(&tv);
    let all = seqs(&store);
    assert!(all.len() >= 3, "state exists: several commits {all:?}");
    // A fresh scan starts without a marker.
    std::fs::remove_file(tv.voldir.join(lpath::state_config_scan())).ok();
    assert_eq!(store.config_scan_mark().expect("read"), None);
    let scan = scan_config(&store, &*codec, ConfigScanDamage::Refuse).expect("scan");
    assert!(scan.config.is_none(), "a local volume has no CONFIG");
    let tip = *all.last().expect("a tip");
    let want = (tip.0, hash_of(&store, &*codec, tip));
    assert_eq!(scan.proven_none, Some(want));
    // The scan itself writes nothing: only `newest_local_config` records.
    assert_eq!(store.config_scan_mark().expect("read"), None);
    assert!(newest_local_config(&store, &*codec)
        .expect("scan")
        .is_none());
    assert_eq!(store.config_scan_mark().expect("read"), Some(want));
}

#[test]
fn the_marker_stops_the_scan_so_a_damaged_old_commit_is_not_read() {
    let scratch = Scratch::new("c-scan-skip");
    let tv = volume(&scratch);
    let (store, codec) = open_store(&tv);
    assert!(newest_local_config(&store, &*codec)
        .expect("scan")
        .is_none());
    let all = seqs(&store);
    let old = *all.first().expect("an old commit");
    damage(&tv, old);
    // Below the marker: never read, so the damage does not refuse the attach.
    let scan = scan_config(&store, &*codec, ConfigScanDamage::Refuse)
        .expect("the damaged commit lies below the marker");
    assert!(scan.config.is_none());
    // Without the marker the same damage is refused: it is the marker that
    // skipped the commit, not an indulgent scan.
    std::fs::remove_file(tv.voldir.join(lpath::state_config_scan())).expect("drop the marker");
    match scan_config(&store, &*codec, ConfigScanDamage::Refuse) {
        Err(StackError::LocalCommit { seq, .. }) => assert_eq!(seq, old),
        other => panic!("wanted the damaged commit refused, got {other:?}"),
    }
    // The check's rule skips it and then proves nothing.
    let skipped = scan_config(&store, &*codec, ConfigScanDamage::Skip).expect("skipping scan");
    assert!(skipped.config.is_none());
    assert_eq!(skipped.proven_none, None, "a skipped commit proves nothing");
}

#[test]
fn a_marker_with_the_wrong_hash_or_a_missing_commit_shortens_nothing() {
    let scratch = Scratch::new("c-scan-untrusted");
    let tv = volume(&scratch);
    let (store, codec) = open_store(&tv);
    let all = seqs(&store);
    let old = *all.first().expect("an old commit");
    let tip = *all.last().expect("a tip");
    damage(&tv, old);
    let refused = |what: &str| match scan_config(&store, &*codec, ConfigScanDamage::Refuse) {
        Err(StackError::LocalCommit { seq, .. }) => assert_eq!(seq, old, "{what}"),
        other => panic!("{what}: wanted the damaged commit refused, got {other:?}"),
    };
    // The right commit, another hash (the file was replaced under its number).
    store
        .store_config_scan_mark(tip.0, [0x11; 32])
        .expect("write");
    refused("a hash that does not match");
    // A commit the volume no longer has (a tip truncated away).
    store
        .store_config_scan_mark(tip.0 + 5, hash_of(&store, &*codec, tip))
        .expect("write");
    refused("a commit that is gone");
    // And the same marker with the right hash does skip it.
    store
        .store_config_scan_mark(tip.0, hash_of(&store, &*codec, tip))
        .expect("write");
    scan_config(&store, &*codec, ConfigScanDamage::Refuse).expect("a vouched marker");
}

#[test]
fn commits_above_the_marker_are_scanned_and_the_marker_moves_up() {
    let scratch = Scratch::new("c-scan-above");
    let tv = volume(&scratch);
    let (store, codec) = open_store(&tv);
    assert!(newest_local_config(&store, &*codec)
        .expect("scan")
        .is_none());
    let first = store.config_scan_mark().expect("read").expect("recorded");
    drop(store);
    // One more commit above the marker.
    let stack = tv.open_with(|_| {}).expect("open");
    {
        let mut d = Driver::new(&stack).expect("driver");
        let st = d.write(0, 0, &payload(99, CS as usize), false);
        assert!(st.is_ok(), "write: {st:?}");
    }
    stack.engine.commit_now(true).expect("another FULL cut");
    crate::testsupport::close(stack).expect("close");
    let (store, codec) = open_store(&tv);
    let tip = *seqs(&store).last().expect("a tip");
    assert!(tip.0 > first.0, "state exists: a commit above the marker");
    assert!(newest_local_config(&store, &*codec)
        .expect("scan")
        .is_none());
    assert_eq!(
        store.config_scan_mark().expect("read"),
        Some((tip.0, hash_of(&store, &*codec, tip))),
        "the marker follows the newest commit"
    );
}

#[test]
fn the_probe_writes_nothing_and_the_open_records_the_marker() {
    let scratch = Scratch::new("c-scan-probe-readonly");
    let tv = volume(&scratch);
    let marker = tv.voldir.join(lpath::state_config_scan());
    std::fs::remove_file(&marker).ok();
    probe_volume(&tv.voldir, &tv.credential()).expect("probe");
    assert!(!marker.exists(), "the probe scans read-only");
    // A volume another process holds: the probe is refused (`LOCK`) and the
    // marker the holder wrote is unchanged.
    let stack = tv.open_with(|_| {}).expect("open");
    let held = std::fs::read(&marker).expect("the open recorded the marker under LOCK");
    assert_eq!(held.len(), 40);
    match probe_volume(&tv.voldir, &tv.credential()) {
        Err(StackError::Store(e)) => assert_eq!(e.kind(), lunix_iface::ErrorKind::Busy),
        other => panic!("wanted Busy from a held volume, got {other:?}"),
    }
    assert_eq!(std::fs::read(&marker).expect("marker"), held);
    crate::testsupport::close(stack).expect("close");
}

/// M17 c3 M1, with the real mutation API: a commit below the marker is
/// deleted and refilled; the marker is gone and the scan reads the new file.
/// (The refill is another commit's bytes, which does not open at that number,
/// so the scan refuses it; a CONFIG there would be found the same way.)
#[test]
fn a_commit_replaced_below_the_marker_is_scanned() {
    let scratch = Scratch::new("c-scan-replaced");
    let tv = volume(&scratch);
    let (store, codec) = open_store(&tv);
    assert!(newest_local_config(&store, &*codec)
        .expect("scan")
        .is_none());
    assert!(store.config_scan_mark().expect("read").is_some());
    let all = seqs(&store);
    let first = *all.first().expect("an old commit");
    let tip = *all.last().expect("a tip");
    let other = CommitStore::get(&store, tip).expect("another commit's bytes");
    // Method syntax: `async_gc` greps the tree for the paths that delete commits.
    store.delete(first, tip).expect("delete below the floor");
    assert_eq!(store.config_scan_mark().expect("read"), None);
    CommitStore::put(&store, first, &other).expect("refill");
    match scan_config(&store, &*codec, ConfigScanDamage::Refuse) {
        Err(StackError::LocalCommit { seq, .. }) => assert_eq!(seq, first),
        other => panic!("wanted the replaced commit read and refused, got {other:?}"),
    }
}

/// M17 c3 S1: damage below the marker is not read by the scan, but the open
/// that follows verifies the retained chain, so the attach still refuses.
#[test]
fn damage_below_the_marker_still_fails_the_attach() {
    let scratch = Scratch::new("c-scan-attach-damage");
    let tv = volume(&scratch);
    let (store, codec) = open_store(&tv);
    assert!(newest_local_config(&store, &*codec)
        .expect("scan")
        .is_none());
    let all = seqs(&store);
    let tip = *all.last().expect("a tip");
    let tip_bytes = CommitStore::get(&store, tip).expect("tip");
    let floor = match codec.open_commit(tip, &tip_bytes).expect("open the tip") {
        Commit::Full(f) => f.chain_floor,
        other => panic!("a FULL tip, got {:?}", other.kind()),
    };
    let victim = CommitSeq(tip.0 - 1);
    assert!(
        victim >= floor,
        "state exists: a retained commit below the tip"
    );
    drop(store);
    damage(&tv, victim);
    let (store, codec) = open_store(&tv);
    scan_config(&store, &*codec, ConfigScanDamage::Refuse)
        .expect("the scan trusts the marker and reads only the tip");
    drop(store);
    assert!(
        tv.open_with(|_| {}).is_err(),
        "the open verifies the retained chain and refuses the damaged commit"
    );
}
