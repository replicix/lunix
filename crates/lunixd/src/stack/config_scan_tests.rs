//! The scan for the newest CONFIG and its marker `state/config-scan` (M17 c):
//! a scan that proved the history CONFIG-free records where it stopped, the
//! next one reads only the commits above, and a marker nobody can vouch for
//! (wrong hash, a commit that is gone) shortens nothing.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::attach::config_scan`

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
    // The probe above recorded it already; a fresh scan starts without one.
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
