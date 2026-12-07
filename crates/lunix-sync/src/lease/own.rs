//! `state/lease-own`: the local proof that a lease body was written by this
//! host's own attach (FZ4, G6b), a record of `{epoch, digest of the sealed
//! lease bytes}` entries. It is written durably **before every lease CAS**
//! (acquire, steal, reclaim and renewals), so that whatever lands in the bucket
//! from this node has an entry here.
//!
//! * **Reclaim** (`attach --reclaim`, the same host taking back its own
//!   unexpired lease at once) is allowed only when the digest of the lease body
//!   *read* is in the record. An epoch alone is not identity: a same-named pod
//!   on another node can hold the same epoch (an attempt of ours that never
//!   applied, or a race both of us stored for), and `owner.host` alone is not
//!   identity either (StatefulSet pods move).
//! * **Minting** takes the highest epoch in the record, so a crashed tenure
//!   that uploaded objects under epoch `e` never sees `e` again, even if the
//!   lease object was deleted and `pins.max_epoch` is not yet raised. The
//!   record never enters the freshness floor of `open_lease_fresh`.
//!
//! The record keeps the newest [`MAX_ENTRIES`] entries (the last confirmed one
//! and the attempts since). A deleted or damaged file means no proof: the
//! restart waits for the deadline. It is local-only and may be deleted.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lunix_iface::{Error, Result};

/// Entries kept; older ones fall off (a lost proof costs a wait, never safety).
pub const MAX_ENTRIES: usize = 16;

const VERSION: u8 = 1;
const ENTRY_LEN: usize = 8 + 32;

/// One lease body this node sealed and is about to send.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OwnEntry {
    /// The lease epoch in the body.
    pub epoch: u64,
    /// BLAKE3 of the sealed bytes.
    pub digest: [u8; 32],
}

impl OwnEntry {
    /// The entry of `sealed` lease bytes at `epoch`.
    pub fn of(epoch: u64, sealed: &[u8]) -> Self {
        Self {
            epoch,
            digest: *blake3::hash(sealed).as_bytes(),
        }
    }
}

/// The record, oldest entry first.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct OwnRecord {
    entries: Vec<OwnEntry>,
}

impl OwnRecord {
    /// An empty record (no proof, no epoch).
    pub fn new() -> Self {
        Self::default()
    }

    /// The highest epoch ever recorded; 0 when empty.
    pub fn max_epoch(&self) -> u64 {
        self.entries.iter().map(|e| e.epoch).max().unwrap_or(0)
    }

    /// True when `sealed` is a lease body this node recorded before sending.
    pub fn holds(&self, sealed: &[u8]) -> bool {
        let digest = blake3::hash(sealed);
        self.entries.iter().any(|e| e.digest == *digest.as_bytes())
    }

    /// The entries, oldest first.
    pub fn entries(&self) -> &[OwnEntry] {
        &self.entries
    }

    /// Appends `entry`, dropping the oldest beyond [`MAX_ENTRIES`].
    pub fn push(&mut self, entry: OwnEntry) {
        if self.entries.last() == Some(&entry) {
            return;
        }
        self.entries.push(entry);
        let extra = self.entries.len().saturating_sub(MAX_ENTRIES);
        self.entries.drain(..extra);
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + self.entries.len() * ENTRY_LEN);
        out.push(VERSION);
        out.push(u8::try_from(self.entries.len()).unwrap_or(u8::MAX));
        for e in &self.entries {
            out.extend_from_slice(&e.epoch.to_le_bytes());
            out.extend_from_slice(&e.digest);
        }
        out
    }

    fn decode(b: &[u8]) -> Result<Self> {
        let corrupt = |detail| Error::Corrupt {
            what: "state/lease-own",
            detail,
        };
        let (&version, rest) = b.split_first().ok_or_else(|| corrupt("empty"))?;
        if version != VERSION {
            return Err(corrupt("unknown version"));
        }
        let (&count, body) = rest.split_first().ok_or_else(|| corrupt("no count"))?;
        if usize::from(count) > MAX_ENTRIES || body.len() != usize::from(count) * ENTRY_LEN {
            return Err(corrupt("length does not match the count"));
        }
        let entries = body
            .as_chunks::<ENTRY_LEN>()
            .0
            .iter()
            .map(|c| {
                let (e, d) = c.split_at(8);
                Ok(OwnEntry {
                    epoch: u64::from_le_bytes(e.try_into().map_err(|_| corrupt("epoch"))?),
                    digest: d.try_into().map_err(|_| corrupt("digest"))?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { entries })
    }
}

/// Where the record lives.
pub trait LeaseOwn: Send + Sync {
    /// The record; empty when the file is absent.
    ///
    /// # Errors
    /// `Io`, or `Corrupt` for a file that is not a record (fail closed: the
    /// operator deletes it).
    fn load(&self) -> Result<OwnRecord>;

    /// Replaces the record durably.
    ///
    /// # Errors
    /// `Io`.
    fn store(&self, record: &OwnRecord) -> Result<()>;
}

/// The record in memory (tests).
#[derive(Debug, Default)]
pub struct MemLeaseOwn(Mutex<OwnRecord>);

impl MemLeaseOwn {
    /// An empty record.
    pub fn new() -> Self {
        Self::default()
    }
}

impl LeaseOwn for MemLeaseOwn {
    fn load(&self) -> Result<OwnRecord> {
        Ok(self.0.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }

    fn store(&self, record: &OwnRecord) -> Result<()> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = record.clone();
        Ok(())
    }
}

/// The record in `<volume dir>/state/lease-own` (temp file, `fdatasync`,
/// rename, directory `fsync`).
#[derive(Debug)]
pub struct FsLeaseOwn {
    path: PathBuf,
}

impl FsLeaseOwn {
    /// The record of the volume whose directory is `volume_dir`.
    pub fn new(volume_dir: &Path) -> Self {
        Self {
            path: volume_dir.join("state").join("lease-own"),
        }
    }
}

impl LeaseOwn for FsLeaseOwn {
    fn load(&self) -> Result<OwnRecord> {
        match std::fs::read(&self.path) {
            Ok(b) => OwnRecord::decode(&b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(OwnRecord::new()),
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn store(&self, record: &OwnRecord) -> Result<()> {
        let dir = self.path.parent().ok_or(Error::Invalid {
            why: "state/lease-own has no parent",
        })?;
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            // The new directory's own entry must be durable too.
            if let Some(volume_dir) = dir.parent() {
                std::fs::File::open(volume_dir)?.sync_all()?;
            }
        }
        let tmp = dir.join("lease-own.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&record.encode())?;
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

    #[test]
    fn the_file_round_trips_and_is_replaced_whole() {
        let dir = tempfile::tempdir().expect("dir");
        let own = FsLeaseOwn::new(dir.path());
        assert_eq!(own.load().expect("absent"), OwnRecord::new());
        let mut r = OwnRecord::new();
        r.push(OwnEntry::of(3, b"body three"));
        r.push(OwnEntry::of(4, b"body four"));
        own.store(&r).expect("store creates state/");
        let back = own.load().expect("load");
        assert_eq!(back, r);
        assert_eq!(back.max_epoch(), 4);
        assert!(back.holds(b"body three") && !back.holds(b"body five"));
        let mut r2 = OwnRecord::new();
        r2.push(OwnEntry::of(9, b"nine"));
        own.store(&r2).expect("replace");
        assert_eq!(own.load().expect("load"), r2);
    }

    #[test]
    fn a_file_that_is_not_a_record_is_corrupt() {
        let dir = tempfile::tempdir().expect("dir");
        let own = FsLeaseOwn::new(dir.path());
        std::fs::create_dir_all(dir.path().join("state")).expect("state");
        let path = dir.path().join("state").join("lease-own");
        for bad in [
            &b""[..],
            &[9u8, 0][..],
            &[1u8, 1, 0, 0][..],
            &[1u8, 200][..],
        ] {
            std::fs::write(&path, bad).expect("write");
            assert!(matches!(own.load(), Err(Error::Corrupt { .. })), "{bad:?}");
        }
    }

    #[test]
    fn the_record_keeps_the_newest_entries() {
        let mut r = OwnRecord::new();
        for i in 0..40u64 {
            r.push(OwnEntry::of(i, &i.to_le_bytes()));
        }
        assert_eq!(r.entries().len(), MAX_ENTRIES);
        assert_eq!(r.max_epoch(), 39);
        assert!(!r.holds(&0u64.to_le_bytes()) && r.holds(&39u64.to_le_bytes()));
    }
}
