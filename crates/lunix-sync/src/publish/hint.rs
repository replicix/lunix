//! `state/sync`: the publication hint (FZ4: a local-only file, rebuildable).
//!
//! It is never the source of the pin set and never trusted: the bucket's
//! tip (`find_tip`) is the truth. An unreadable, damaged or foreign-epoch
//! hint is ignored (`load` returns `Ok(None)` for damage), never an error.
//! Layout: `version u8 = 1 | epoch u64 le | tip u64 le | tip_hash 32 |
//! evidence_high u64 le | BLAKE3-256 of the preceding bytes 32`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lunix_format::{CommitSeq, Epoch};
use lunix_iface::{Error, Result};

use super::deps::SyncHint;

const VERSION: u8 = 1;
const BODY: usize = 1 + 8 + 8 + 32 + 8;

fn encode(h: &SyncHint) -> Vec<u8> {
    let mut out = Vec::with_capacity(BODY + 32);
    out.push(VERSION);
    out.extend_from_slice(&h.epoch.0.to_le_bytes());
    out.extend_from_slice(&h.tip.0.to_le_bytes());
    out.extend_from_slice(&h.tip_hash);
    out.extend_from_slice(&h.evidence_high.to_le_bytes());
    let sum = blake3::hash(&out);
    out.extend_from_slice(sum.as_bytes());
    out
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(s.try_into().ok()?))
}

fn decode(b: &[u8]) -> Option<SyncHint> {
    if b.len() != BODY + 32 || b.first() != Some(&VERSION) {
        return None;
    }
    let (body, sum) = b.split_at(BODY);
    if blake3::hash(body).as_bytes() != sum {
        return None;
    }
    let mut tip_hash = [0u8; 32];
    tip_hash.copy_from_slice(b.get(17..49)?);
    Some(SyncHint {
        epoch: Epoch(u64_at(b, 1)?),
        tip: CommitSeq(u64_at(b, 9)?),
        tip_hash,
        evidence_high: u64_at(b, 49)?,
    })
}

/// Where the hint lives.
pub trait SyncHintStore: Send + Sync {
    /// The hint; `None` when absent or damaged (a hint is never an error).
    ///
    /// # Errors
    /// `Io` for a read that failed for another reason than absence.
    fn load(&self) -> Result<Option<SyncHint>>;

    /// Replaces the hint durably.
    ///
    /// # Errors
    /// `Io`.
    fn store(&self, hint: &SyncHint) -> Result<()>;
}

/// The hint in memory (tests).
#[derive(Debug, Default)]
pub struct MemSyncHint(Mutex<Option<SyncHint>>);

impl MemSyncHint {
    /// No hint.
    pub fn new() -> Self {
        Self::default()
    }
}

impl SyncHintStore for MemSyncHint {
    fn load(&self) -> Result<Option<SyncHint>> {
        Ok(*self.0.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn store(&self, hint: &SyncHint) -> Result<()> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(*hint);
        Ok(())
    }
}

/// `<volume dir>/state/sync` (temp file, `fdatasync`, rename, directory
/// `fsync`).
#[derive(Debug)]
pub struct FsSyncHint {
    path: PathBuf,
}

impl FsSyncHint {
    /// The hint of the volume whose directory is `volume_dir`.
    pub fn new(volume_dir: &Path) -> Self {
        Self {
            path: volume_dir.join("state").join("sync"),
        }
    }
}

impl SyncHintStore for FsSyncHint {
    fn load(&self) -> Result<Option<SyncHint>> {
        match std::fs::read(&self.path) {
            Ok(b) => Ok(decode(&b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn store(&self, hint: &SyncHint) -> Result<()> {
        let dir = self.path.parent().ok_or(Error::Invalid {
            why: "state/sync has no parent",
        })?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("sync.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&encode(hint))?;
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint() -> SyncHint {
        SyncHint {
            epoch: Epoch(3),
            tip: CommitSeq(41),
            tip_hash: [7; 32],
            evidence_high: 9,
        }
    }

    #[test]
    fn the_file_round_trips_and_damage_is_no_hint() {
        let dir = tempfile::tempdir().expect("dir");
        let s = FsSyncHint::new(dir.path());
        assert_eq!(s.load().expect("absent"), None);
        s.store(&hint()).expect("store creates state/");
        assert_eq!(s.load().expect("load"), Some(hint()));
        let path = dir.path().join("state").join("sync");
        let mut bytes = std::fs::read(&path).expect("read");
        bytes[10] ^= 1;
        std::fs::write(&path, &bytes).expect("write");
        assert_eq!(s.load().expect("damaged is not an error"), None);
        std::fs::write(&path, b"x").expect("write");
        assert_eq!(s.load().expect("short is not an error"), None);
    }
}
