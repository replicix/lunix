//! Pins (`snapshots/`, `readers/`, `holds/`) and GC state (`state/gc/`,
//! `gc/<pass>`).

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;

use lunix_format::gcfile::{Condemned, GcPassBody};
use lunix_format::paths::{self, local as lpath};
use lunix_format::pins::{HoldPin, ReaderPin, SnapshotPin};
use lunix_format::{ObjectKind, VolumeUuid};
use lunix_iface::store::{CondemnedState, GcStateStore, PinKind, PinRoot, PinSource};
use lunix_iface::{Error, Result};

use crate::fsops::{
    io_err, io_or_missing, list_hex_ids, publish, read_capped, read_dir_names, Publish,
    EVIDENCE_POINTS, STATE_POINTS,
};
use crate::volume::LocalVolume;

/// Pin objects are at most 4 KiB of body; the file is that plus the envelope.
const MAX_PIN_FILE: u64 = 4096 + 128;

/// `state/config-scan`: a `commit_seq` (8 bytes) and an object hash (32).
const CONFIG_SCAN_LEN: usize = 8 + 32;

/// The marker's body, `None` for any other length.
fn decode_config_scan(b: &[u8]) -> Option<(u64, [u8; 32])> {
    let (seq, hash) = b.split_first_chunk::<8>()?;
    Some((u64::from_be_bytes(*seq), <[u8; 32]>::try_from(hash).ok()?))
}

impl LocalVolume {
    /// The one rule for "the record of an earlier DELETE may be gone", shared
    /// by the writer that sets the marker (`store_condemned`), the engine
    /// open and `fsck --bucket --local-dir`. It lives in
    /// [`CondemnedState::list_lost`] (the engine has no store dependency);
    /// this is the same rule for callers that hold a `LocalVolume`.
    #[must_use]
    pub fn condemned_list_lost(marker: bool, tenure: bool, list: &CondemnedState) -> bool {
        list.list_lost(marker, tenure)
    }

    /// True when the empty marker file `rel` exists. Any entry of that name
    /// counts (a marker is its existence); a read error is an error, never
    /// "absent".
    fn marker_stands(&self, rel: &str) -> Result<bool> {
        match fs::symlink_metadata(self.inner.path(rel)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_err(e)),
        }
    }

    /// Creates the empty marker file `rel` durably (temp file, `fdatasync`,
    /// rename, directory `fsync`). One that stands is synced again: an earlier
    /// call may have stopped between the rename and the directory sync.
    fn write_marker(&self, rel: &str) -> Result<()> {
        let dir = self.inner.path("state/gc");
        if self.marker_stands(rel)? {
            return self.inner.fs.fsync_dir(&dir).map_err(io_err);
        }
        let name = rel.strip_prefix("state/gc/").unwrap_or(rel);
        publish(
            &self.inner,
            &dir,
            name,
            &[],
            Publish::Replace,
            &STATE_POINTS,
        )
    }

    /// The CONFIG-scan marker (`state/config-scan`): the newest `commit_seq`
    /// the attach's scan proved free of a CONFIG commit and the object hash of
    /// that commit. `None` for an absent file **and** for one that is not
    /// exactly 40 bytes: the marker only ever shortens a scan, so anything
    /// unreadable means "scan everything" (a read error that is not
    /// missing-or-damaged is an error).
    ///
    /// # Errors
    /// The file cannot be read.
    pub fn config_scan_mark(&self) -> Result<Option<(u64, [u8; 32])>> {
        let path = self.inner.path(&lpath::state_config_scan());
        match read_capped(&path, CONFIG_SCAN_LEN as u64, "config scan marker") {
            Ok(b) => {
                let mark = decode_config_scan(&b);
                if mark.is_none() {
                    self.inner.warn(
                        "state/config-scan has the wrong length; the next scan reads every commit",
                    );
                }
                Ok(mark)
            }
            Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => Ok(None),
            Err(e) if e.kind() == lunix_iface::ErrorKind::Corrupt => {
                self.inner
                    .warn("state/config-scan is damaged; the next scan reads every commit");
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Removes the CONFIG-scan marker durably (unlink, then directory
    /// `fsync`, also when it was already absent: an earlier call may have
    /// stopped between the two). Called **before** every commit-store change
    /// that is not an append above the newest commit (a delete, a set-aside,
    /// a put at or below the marker, a volume created over a leftover
    /// `state/`): the marker vouches for one commit only, so it must not
    /// outlive a change to the commits below it (on-disk-formats §20.2).
    ///
    /// # Errors
    /// The unlink or the sync failed; the caller must not go on to change
    /// the commit store.
    pub(crate) fn invalidate_config_scan(&self) -> Result<()> {
        let path = self.inner.path(&lpath::state_config_scan());
        match self.inner.fs.unlink(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(e)),
        }
        self.inner
            .fs
            .fsync_dir(&self.inner.path("state"))
            .map_err(io_err)
    }

    /// Replaces the CONFIG-scan marker durably (temp file, `fdatasync`,
    /// rename, directory `fsync`). Called only by a scan that read every
    /// commit up to `seq` and found no CONFIG.
    ///
    /// # Errors
    /// The write failed; the old marker (or none) stands.
    pub fn store_config_scan_mark(&self, seq: u64, hash: [u8; 32]) -> Result<()> {
        let mut bytes = Vec::with_capacity(CONFIG_SCAN_LEN);
        bytes.extend_from_slice(&seq.to_be_bytes());
        bytes.extend_from_slice(&hash);
        publish(
            &self.inner,
            &self.inner.path("state"),
            "config-scan",
            &bytes,
            Publish::Replace,
            &STATE_POINTS,
        )
    }

    /// Reads one pin object, authenticates it as `kind` under its
    /// bucket-relative `name`, and returns the body.
    fn open_pin(&self, dir: &Path, file: &str, kind: ObjectKind, name: &str) -> Result<Vec<u8>> {
        let path = dir.join(file);
        let size = fs::metadata(&path)
            .map_err(|e| io_or_missing(e, "pin"))?
            .len();
        if size > MAX_PIN_FILE {
            return Err(Error::Corrupt {
                what: "pin",
                detail: "longer than any pin object",
            });
        }
        let bytes = fs::read(&path).map_err(|e| io_or_missing(e, "pin"))?;
        self.inner.meta.open(kind, name, &bytes)
    }

    fn pin_files(&self, sub: &str) -> Result<Vec<String>> {
        Ok(read_dir_names(&self.inner.path(sub))
            .map_err(io_err)?
            .into_iter()
            .map(|(n, _)| n)
            // A crashed writer's temp file is not a pin.
            .filter(|n| !n.ends_with(".tmp"))
            .collect())
    }
}

fn bad_pin(detail: &'static str) -> Error {
    Error::Corrupt {
        what: "pin",
        detail,
    }
}

impl PinSource for LocalVolume {
    fn roots(&self) -> Result<Vec<PinRoot>> {
        let mut roots = Vec::new();

        let dir = self.inner.path("snapshots");
        for file in self.pin_files("snapshots")? {
            let name = paths::snapshot(&file).map_err(|_| bad_pin("snapshot name"))?;
            let body = self.open_pin(&dir, &file, ObjectKind::Snapshots, &name)?;
            let pin = SnapshotPin::decode(&body)?;
            roots.push(PinRoot {
                kind: PinKind::Snapshot,
                name: file,
                commit_seq: pin.commit_seq,
                deadline: None,
            });
        }

        let dir = self.inner.path("readers");
        for file in self.pin_files("readers")? {
            let (host, id) = file
                .rsplit_once('-')
                .ok_or_else(|| bad_pin("reader name"))?;
            let id = crate::fsops::parse_hex16(id).ok_or_else(|| bad_pin("reader name"))?;
            let name = paths::reader(host, id).map_err(|_| bad_pin("reader name"))?;
            let body = self.open_pin(&dir, &file, ObjectKind::Readers, &name)?;
            let pin = ReaderPin::decode(&body)?;
            roots.push(PinRoot {
                kind: PinKind::Reader,
                name: file,
                commit_seq: pin.commit_seq,
                deadline: Some(pin.deadline),
            });
        }

        let dir = self.inner.path("holds");
        for file in self.pin_files("holds")? {
            let child: VolumeUuid = file.parse().map_err(|_| bad_pin("hold name"))?;
            let name = paths::hold(&child);
            let body = self.open_pin(&dir, &file, ObjectKind::Holds, &name)?;
            let pin = HoldPin::decode(&body)?;
            roots.push(PinRoot {
                kind: PinKind::Hold,
                name: file,
                commit_seq: pin.base_seq,
                deadline: None,
            });
        }
        Ok(roots)
    }
}

impl GcStateStore for LocalVolume {
    fn seed_pass_floor(&self, high: u64) {
        self.inner
            .pass_floor
            .fetch_max(high, std::sync::atomic::Ordering::SeqCst);
    }

    fn next_pass(&self) -> Result<u64> {
        let local = self.evidence_passes()?.last().copied().unwrap_or(0);
        let floor = self
            .inner
            .pass_floor
            .load(std::sync::atomic::Ordering::SeqCst);
        Ok(local.max(floor).saturating_add(1))
    }

    fn load_condemned(&self) -> Result<Option<Condemned>> {
        // It is a hint: absent, oversized or undecodable all mean "re-mark".
        Ok(match self.condemned_state()? {
            CondemnedState::Absent | CondemnedState::Invalid => None,
            CondemnedState::List(list) => Some(list),
        })
    }

    fn condemned_state(&self) -> Result<CondemnedState> {
        let path = self.inner.path(&lpath::state_gc_condemned());
        match read_capped(
            &path,
            u64::from(lunix_format::gcfile::CONDEMNED_MAX_BODY) + 64,
            "condemned list",
        ) {
            Ok(bytes) => Ok(match Condemned::decode(&bytes) {
                Ok(list) => CondemnedState::List(list),
                Err(_) => CondemnedState::Invalid,
            }),
            Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => Ok(CondemnedState::Absent),
            Err(e) if e.kind() == lunix_iface::ErrorKind::Corrupt => Ok(CondemnedState::Invalid),
            Err(e) => Err(e),
        }
    }

    fn store_condemned(&self, list: &Condemned) -> Result<()> {
        // The knowledge that the file being replaced was unusable (or absent
        // after a backend tenure) must outlive the replacement, whoever the
        // caller is (engine open, a pass, offline gc, a repair): the marker
        // is written first. The file is read once per instance; after that
        // it is one this instance wrote.
        if !self.inner.list_checked.load(Ordering::SeqCst) {
            let state = self.condemned_state()?;
            // The tenure is read only for an absent file: it is the only
            // state the answer depends on it for.
            let tenure = matches!(state, CondemnedState::Absent) && self.backend_tenure()?;
            if Self::condemned_list_lost(false, tenure, &state) {
                self.mark_list_lost()?;
            }
        }
        let mut bytes = Vec::new();
        list.encode(&mut bytes)?;
        publish(
            &self.inner,
            &self.inner.path("state/gc"),
            "condemned",
            &bytes,
            Publish::Replace,
            &STATE_POINTS,
        )?;
        self.inner.list_checked.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn list_lost(&self) -> Result<bool> {
        self.marker_stands(&lpath::state_gc_lost())
    }

    fn mark_list_lost(&self) -> Result<()> {
        self.write_marker(&lpath::state_gc_lost())?;
        // The marker is durable; whatever the caller does next may be cut
        // short, and the next open finds it standing.
        lunix_iface::crashpoint!("gc.lost.after_marker");
        Ok(())
    }

    fn clear_list_lost(&self) -> Result<()> {
        crate::fsops::unlink_durable(&self.inner, &self.inner.path(&lpath::state_gc_lost()))
            .map(|_| ())
    }

    fn backend_tenure(&self) -> Result<bool> {
        self.marker_stands(&lpath::state_gc_tenure())
    }

    fn mark_backend_tenure(&self) -> Result<()> {
        self.write_marker(&lpath::state_gc_tenure())
    }

    fn put_evidence(&self, pass: u64, lines: &[u8]) -> Result<()> {
        let name =
            paths::gc_pass(pass).map_err(|_| Error::invalid("gc pass must be at least 1"))?;
        let mut body = Vec::new();
        GcPassBody {
            bytes: lines.to_vec(),
        }
        .encode(&mut body)?;
        let sealed = self.inner.meta.seal(ObjectKind::Gc, &name, &body)?;
        publish(
            &self.inner,
            &self.inner.path("gc"),
            name.strip_prefix("gc/").unwrap_or(&name),
            &sealed,
            Publish::CreateOnly("gc evidence"),
            &EVIDENCE_POINTS,
        )
    }

    fn evidence_passes(&self) -> Result<Vec<u64>> {
        Ok(list_hex_ids(&self.inner.path("gc"), "")
            .map_err(io_err)?
            .into_iter()
            .map(|(pass, _)| pass)
            .filter(|p| *p != 0)
            .collect())
    }

    fn delete_evidence(&self, pass: u64) -> Result<bool> {
        let name =
            paths::gc_pass(pass).map_err(|_| Error::invalid("gc pass must be at least 1"))?;
        crate::fsops::unlink_durable(&self.inner, &self.inner.path(&name))
    }
}

#[cfg(test)]
mod tests {
    use lunix_format::gcfile::Condemned;
    use lunix_format::CryptoMode;
    use lunix_iface::store::{CondemnedState, GcStateStore};

    use crate::tests::{create, tempdir, test_opts};

    /// Final review S2: an absent file, a corrupt one and a list are three
    /// answers; `load_condemned` keeps its `None` for the first two.
    #[test]
    fn condemned_state_tells_a_corrupt_file_from_an_absent_one() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        assert_eq!(
            vol.condemned_state().expect("absent"),
            CondemnedState::Absent
        );

        let list = Condemned {
            body_ver: 1,
            body: b"x".to_vec(),
        };
        vol.store_condemned(&list).expect("store");
        assert_eq!(
            vol.condemned_state().expect("list"),
            CondemnedState::List(list.clone())
        );

        let p = dir.path().join("state/gc/condemned");
        let mut b = std::fs::read(&p).expect("read");
        b[20] ^= 1;
        std::fs::write(&p, b).expect("write");
        assert_eq!(
            vol.condemned_state().expect("corrupt"),
            CondemnedState::Invalid
        );
        assert_eq!(vol.load_condemned().expect("load"), None);

        // Over the cap: the read itself refuses it.
        let cap = usize::try_from(lunix_format::gcfile::CONDEMNED_MAX_BODY).expect("fits") + 65;
        std::fs::write(&p, vec![0u8; cap]).expect("write");
        assert_eq!(
            vol.condemned_state().expect("oversized"),
            CondemnedState::Invalid
        );
        assert_eq!(vol.load_condemned().expect("load"), None);
    }

    fn list() -> Condemned {
        Condemned {
            body_ver: 1,
            body: b"x".to_vec(),
        }
    }

    fn marker(dir: &std::path::Path) -> std::path::PathBuf {
        dir.join("state/gc/lost")
    }

    /// The marker is an empty file: created whole, idempotent, removed whole;
    /// a torn temp file of a crashed writer is no marker.
    #[test]
    fn the_lost_marker_is_an_empty_file_created_and_cleared_atomically() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        assert!(!vol.list_lost().expect("read"), "a fresh volume has none");
        // A temp file a crashed writer left is not the marker.
        std::fs::write(dir.path().join("state/gc/lost.tmp"), b"torn").expect("tmp");
        assert!(!vol.list_lost().expect("read"), "a torn temp is ignored");
        vol.mark_list_lost().expect("mark");
        assert!(vol.list_lost().expect("read"));
        assert_eq!(
            std::fs::metadata(marker(dir.path())).expect("stat").len(),
            0,
            "the marker is empty: its existence is the state"
        );
        assert!(
            !dir.path().join("state/gc/lost.tmp").exists(),
            "the write replaced the stale temp"
        );
        vol.mark_list_lost().expect("marking twice is fine");
        vol.clear_list_lost().expect("clear");
        assert!(!vol.list_lost().expect("read"));
        vol.clear_list_lost().expect("clearing twice is fine");
        assert!(!marker(dir.path()).exists());
    }

    /// S7: a caller that replaces an unusable list leaves the marker behind,
    /// written before the replacement.
    #[test]
    fn store_condemned_over_invalid_writes_the_marker_first() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        std::fs::write(dir.path().join("state/gc/condemned"), b"not a list").expect("damage");
        assert_eq!(
            vol.condemned_state().expect("state"),
            CondemnedState::Invalid
        );
        // A replacement that cannot complete (its temp name is a directory):
        // the marker is already there.
        std::fs::create_dir(dir.path().join("state/gc/condemned.tmp")).expect("blocker");
        vol.store_condemned(&list())
            .expect_err("the write is blocked");
        assert!(
            vol.list_lost().expect("read"),
            "the marker stands before the replacement is written"
        );
        std::fs::remove_dir(dir.path().join("state/gc/condemned.tmp")).expect("unblock");
        vol.store_condemned(&list()).expect("store");
        assert_eq!(
            vol.condemned_state().expect("state"),
            CondemnedState::List(list()),
            "the list is replaced"
        );
        assert!(vol.list_lost().expect("read"), "and the marker stays");
    }

    /// A good list, replaced over and over, never brings the marker in, and a
    /// replacement never takes one away.
    #[test]
    fn store_condemned_writes_no_marker_over_a_good_list_and_never_clears_one() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        vol.store_condemned(&list()).expect("first");
        vol.store_condemned(&list()).expect("second");
        assert!(!vol.list_lost().expect("read"));
        vol.mark_list_lost().expect("mark");
        vol.store_condemned(&list()).expect("third");
        assert!(
            vol.list_lost().expect("read"),
            "only the clearing pass clears"
        );
    }

    /// M3: an absent list is lost after a backend tenure and nothing before.
    #[test]
    fn an_absent_list_after_a_tenure_marks_on_replacement_and_a_fresh_one_does_not() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        assert!(!vol.backend_tenure().expect("read"));
        vol.store_condemned(&list())
            .expect("a fresh volume's first list");
        assert!(!vol.list_lost().expect("read"), "no tenure, no marker");

        // A volume whose tenure is recorded and whose list is gone.
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        vol.mark_backend_tenure().expect("tenure");
        assert!(vol.backend_tenure().expect("read"));
        assert_eq!(
            vol.condemned_state().expect("state"),
            CondemnedState::Absent
        );
        vol.store_condemned(&list()).expect("store");
        assert!(
            vol.list_lost().expect("read"),
            "the list was gone after a tenure: lost"
        );
    }

    /// M1: the shared rule, case by case. A drained list is a file (empty,
    /// decodable), never an absent one, so it is not lost after a tenure.
    #[test]
    fn the_shared_lost_rule_is_a_truth_table() {
        let lost = crate::LocalVolume::condemned_list_lost;
        let empty = CondemnedState::List(list());
        for tenure in [false, true] {
            assert!(!lost(false, tenure, &empty), "a usable list is not lost");
            assert!(lost(true, tenure, &empty), "the marker decides alone");
            assert!(lost(false, tenure, &CondemnedState::Invalid));
            assert!(lost(true, tenure, &CondemnedState::Absent));
        }
        assert!(!lost(false, false, &CondemnedState::Absent), "fresh volume");
        assert!(lost(false, true, &CondemnedState::Absent), "after a tenure");
    }

    /// The tenure record is explicit: nothing but `mark_backend_tenure`
    /// writes it, and it is an empty file like the marker.
    #[test]
    fn the_tenure_record_is_explicit_and_empty() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        vol.store_condemned(&list()).expect("store");
        vol.mark_list_lost().expect("mark");
        vol.put_evidence(1, b"{}\n").expect("evidence");
        assert!(
            !vol.backend_tenure().expect("read"),
            "a list, a marker and a pass do not say there was a tenure"
        );
        vol.mark_backend_tenure().expect("tenure");
        assert_eq!(
            std::fs::metadata(dir.path().join("state/gc/tenure"))
                .expect("stat")
                .len(),
            0
        );
        vol.mark_backend_tenure().expect("twice is fine");
        assert!(vol.backend_tenure().expect("read"));
    }

    /// M17 c: the CONFIG-scan marker is 40 bytes, replaced whole, and anything
    /// that is not exactly that reads as "no marker" (scan everything).
    #[test]
    fn the_config_scan_marker_roundtrips_and_a_bad_length_reads_as_none() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        assert_eq!(
            vol.config_scan_mark().expect("read"),
            None,
            "a fresh volume"
        );
        let hash = [0xA5u8; 32];
        vol.store_config_scan_mark(7, hash).expect("store");
        assert_eq!(vol.config_scan_mark().expect("read"), Some((7, hash)));
        let file = dir.path().join("state/config-scan");
        assert_eq!(std::fs::metadata(&file).expect("stat").len(), 40);
        vol.store_config_scan_mark(9, [1u8; 32]).expect("replace");
        assert_eq!(vol.config_scan_mark().expect("read"), Some((9, [1u8; 32])));
        for bad in [&[0u8; 39][..], &[0u8; 41][..], &[][..]] {
            std::fs::write(&file, bad).expect("damage");
            assert_eq!(
                vol.config_scan_mark().expect("read"),
                None,
                "{} bytes",
                bad.len()
            );
        }
        // A torn temp file of a crashed writer is no marker.
        std::fs::remove_file(&file).expect("remove");
        std::fs::write(dir.path().join("state/config-scan.tmp"), [0u8; 40]).expect("tmp");
        assert_eq!(vol.config_scan_mark().expect("read"), None);
    }

    /// M17 c3 M1: a damaged marker is visible (a warning), not silent.
    #[test]
    fn a_damaged_marker_is_reported_in_the_warnings() {
        let dir = tempdir();
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        vol.take_warnings();
        assert_eq!(vol.config_scan_mark().expect("read"), None, "absent");
        assert!(vol.take_warnings().is_empty(), "an absent marker is normal");
        // Too short, and too long (which the capped read calls corrupt).
        for len in [39usize, 41] {
            std::fs::write(dir.path().join("state/config-scan"), vec![0u8; len]).expect("damage");
            assert_eq!(vol.config_scan_mark().expect("read"), None, "{len} bytes");
            let w = vol.take_warnings();
            assert_eq!(w.len(), 1, "{len} bytes: one warning: {w:?}");
            assert!(w[0].contains("config-scan"), "{w:?}");
        }
    }

    /// M17 c3 M1: every commit-store change that is not an append above the
    /// marker removes the marker first.
    #[test]
    fn a_commit_change_at_or_below_the_marker_removes_the_marker() {
        use lunix_format::CommitSeq;
        use lunix_iface::store::CommitStore;
        let marker = |dir: &std::path::Path| dir.join("state/config-scan");
        let fresh = |dir: &std::path::Path| {
            let vol = create(dir, CryptoMode::Plain, 16 * 1024, test_opts());
            for n in 0..4u64 {
                vol.put(CommitSeq(n), &[u8::try_from(n).expect("small") + 1; 8])
                    .expect("put");
            }
            vol.store_config_scan_mark(3, [7u8; 32]).expect("mark");
            assert!(marker(dir).exists(), "state exists: the marker");
            vol
        };
        // An append above the marker leaves it.
        let dir = tempdir();
        let vol = fresh(dir.path());
        vol.put(CommitSeq(4), &[9u8; 8]).expect("append");
        assert!(marker(dir.path()).exists(), "an append keeps the marker");
        // A delete below the floor.
        let dir = tempdir();
        let vol = fresh(dir.path());
        vol.delete(CommitSeq(0), CommitSeq(2)).expect("delete");
        assert!(!marker(dir.path()).exists(), "delete");
        // A refused delete changes nothing, so the marker stays.
        let dir = tempdir();
        let vol = fresh(dir.path());
        vol.delete(CommitSeq(2), CommitSeq(2)).expect_err("refused");
        assert!(marker(dir.path()).exists(), "a refused delete");
        // The tip set aside.
        let dir = tempdir();
        let vol = fresh(dir.path());
        vol.set_aside(CommitSeq(3)).expect("set aside");
        assert!(!marker(dir.path()).exists(), "set_aside");
        // A put into a gap below the marker (a commit file lost, then refilled
        // with another one).
        let dir = tempdir();
        let vol = fresh(dir.path());
        std::fs::remove_file(
            dir.path()
                .join(lunix_format::paths::local::commit(CommitSeq(1))),
        )
        .expect("lose a commit file");
        vol.put(CommitSeq(1), &[0x55u8; 8]).expect("refill");
        assert!(!marker(dir.path()).exists(), "a put below the marker");
    }

    /// M17 c3 M1: a volume created over a leftover `state/` does not inherit
    /// its marker.
    #[test]
    fn create_drops_a_marker_left_in_the_directory() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.path().join("state")).expect("state");
        std::fs::write(dir.path().join("state/config-scan"), [1u8; 40]).expect("leftover");
        let vol = create(dir.path(), CryptoMode::Plain, 16 * 1024, test_opts());
        assert_eq!(vol.config_scan_mark().expect("read"), None);
        assert!(!dir.path().join("state/config-scan").exists());
    }
}
