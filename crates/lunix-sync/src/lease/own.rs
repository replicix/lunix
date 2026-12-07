//! `state/lease-own`: the local proof that a lease at epoch `e` was written by
//! this host's own attach (FZ4, G6b). Written durably **before** each
//! epoch-changing lease CAS, so a restart that finds the lease at `e` and the
//! record at `e` may take it back at once (`attach --reclaim`). `owner.host`
//! alone is not identity: pods move between nodes.
//!
//! The record also raises the epoch a later acquire mints (a crashed tenure
//! that uploaded objects under epoch `e` must never see `e` again, even when
//! the lease object was deleted and `pins.max_epoch` is not yet raised). It
//! never enters the freshness floor of `open_lease_fresh`: an attempt whose
//! CAS did not apply must not turn the lease still in the bucket into a
//! false `LeaseStale`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lunix_iface::{Error, Result};

/// Where the record lives.
pub trait LeaseOwn: Send + Sync {
    /// The recorded epoch; `None` when the file is absent.
    ///
    /// # Errors
    /// `Io`, or `Corrupt` for a file that is not a record (fail closed).
    fn load(&self) -> Result<Option<u64>>;

    /// Records `epoch` durably.
    ///
    /// # Errors
    /// `Io`.
    fn store(&self, epoch: u64) -> Result<()>;
}

/// The record in memory (tests).
#[derive(Debug, Default)]
pub struct MemLeaseOwn(Mutex<Option<u64>>);

impl MemLeaseOwn {
    /// An empty record.
    pub fn new() -> Self {
        Self::default()
    }
}

impl LeaseOwn for MemLeaseOwn {
    fn load(&self) -> Result<Option<u64>> {
        Ok(*self.0.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn store(&self, epoch: u64) -> Result<()> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(epoch);
        Ok(())
    }
}

/// The record in `<volume dir>/state/lease-own`: 8 bytes, the epoch, little endian
/// (a local-only file that may be deleted: the cost is a wait for the deadline).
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
    fn load(&self) -> Result<Option<u64>> {
        match std::fs::read(&self.path) {
            Ok(b) => {
                let a: [u8; 8] = b.as_slice().try_into().map_err(|_| Error::Corrupt {
                    what: "state/lease-own",
                    detail: "not 8 bytes",
                })?;
                Ok(Some(u64::from_le_bytes(a)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn store(&self, epoch: u64) -> Result<()> {
        let dir = self.path.parent().ok_or(Error::Invalid {
            why: "state/lease-own has no parent",
        })?;
        let tmp = dir.join("lease-own.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&epoch.to_le_bytes())?;
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }
}
