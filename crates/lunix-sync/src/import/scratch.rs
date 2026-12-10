//! The two process locks an import takes before it writes (§10): the scratch
//! lock `D/<uuid>.importing.lock` (S6) and, for a keyed volume, the family
//! flock on `D/families/<fid>/`.
//!
//! Order: scratch, then family, then the volume `LOCK` the local store takes.
//! Both are `flock`s on a file description, so they conflict between two
//! imports of one process as they do between processes, and the kernel frees
//! them when the holder dies: a crashed import leaves its lock file behind and
//! no lock.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use lunix_format::{paths, FamilyId, VolumeUuid};
use lunix_store::FsOps;

use super::error::ImportError;

fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> ImportError {
    move |source| ImportError::Io { op, source }
}

pub(crate) fn utf8<'p>(dir: &'p Path, op: &'static str) -> Result<&'p str, ImportError> {
    dir.to_str().ok_or_else(|| ImportError::Io {
        op,
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the data directory is not UTF-8",
        ),
    })
}

/// `flock` without waiting: `Busy` when another holder has it.
fn lock_exclusive(file: &File, what: &'static str, op: &'static str) -> Result<(), ImportError> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(ImportError::Busy { what }),
        Err(TryLockError::Error(source)) => Err(ImportError::Io { op, source }),
    }
}

/// The scratch lock of one volume uuid, held for the whole import: only under
/// it is `D/<uuid>.importing` created, removed or renamed (S6), so a removal
/// can never overlap a rename.
#[derive(Debug)]
pub(crate) struct ScratchLock {
    _file: File,
    root: PathBuf,
    importing: PathBuf,
    final_dir: PathBuf,
}

impl ScratchLock {
    /// Takes the lock for `uuid` under the data directory `dir`.
    ///
    /// # Errors
    /// [`ImportError::Busy`] when another import of this uuid holds it;
    /// [`ImportError::Io`].
    pub(crate) fn take(dir: &Path, uuid: &VolumeUuid) -> Result<Self, ImportError> {
        let text = utf8(dir, "locate the data directory")?;
        // A mistyped data directory is not made by a refused import.
        if !std::fs::metadata(dir)
            .map_err(io("look at the data directory"))?
            .is_dir()
        {
            return Err(ImportError::Io {
                op: "look at the data directory",
                source: std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "the data directory is not a directory",
                ),
            });
        }
        let final_dir = PathBuf::from(paths::local_volume_dir(text, uuid));
        let mut importing = final_dir.clone().into_os_string();
        importing.push(".importing");
        let importing = PathBuf::from(importing);
        let mut lock_path = importing.clone().into_os_string();
        lock_path.push(".lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(PathBuf::from(lock_path))
            .map_err(io("open the scratch lock"))?;
        lock_exclusive(&file, "scratch lock", "take the scratch lock")?;
        Ok(Self {
            _file: file,
            root: dir.to_path_buf(),
            importing,
            final_dir,
        })
    }

    /// The data directory `D`.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// `D/<uuid>.importing`.
    pub(crate) fn importing(&self) -> &Path {
        &self.importing
    }

    /// `D/<uuid>`.
    pub(crate) fn final_dir(&self) -> &Path {
        &self.final_dir
    }
}

impl ScratchLock {
    /// Removes a leftover `D/<uuid>.importing` of an earlier run and makes the
    /// removal durable. Only this exact name; a symlink or a file there is
    /// refused, never followed or deleted. Returns whether one was removed.
    ///
    /// # Errors
    /// [`ImportError::ScratchNotDirectory`], [`ImportError::Io`].
    pub(crate) fn remove_leftover(&self, fs: &dyn FsOps) -> Result<bool, ImportError> {
        match std::fs::symlink_metadata(&self.importing) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(ImportError::Io {
                op: "look at the scratch directory",
                source,
            }),
            Ok(m) if m.file_type().is_dir() => {
                std::fs::remove_dir_all(&self.importing)
                    .map_err(io("remove the scratch directory"))?;
                fs.fsync_dir(&self.root)
                    .map_err(io("sync the data directory"))?;
                Ok(true)
            }
            Ok(_) => Err(ImportError::ScratchNotDirectory),
        }
    }
}

/// The family flock of a keyed import, held until the import ends.
#[derive(Debug)]
pub(crate) struct FamilyLock {
    _dir: File,
}

impl FamilyLock {
    /// Creates `D/families/<fid>/` (each new level made durable in its parent)
    /// and takes the flock on it. Needs the scratch lock as proof of order.
    ///
    /// # Errors
    /// [`ImportError::Busy`] when a key change or another import of the family
    /// holds it; [`ImportError::Io`].
    pub(crate) fn take(
        scratch: &ScratchLock,
        family: &FamilyId,
        fs: &dyn FsOps,
    ) -> Result<Self, ImportError> {
        let text = utf8(scratch.root(), "locate the data directory")?;
        let keyring = PathBuf::from(paths::local_keyring_path(text, family));
        let fam_dir = keyring
            .parent()
            .ok_or_else(|| ImportError::Io {
                op: "locate the family directory",
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent"),
            })?
            .to_path_buf();
        let families = fam_dir
            .parent()
            .ok_or_else(|| ImportError::Io {
                op: "locate the families directory",
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent"),
            })?
            .to_path_buf();
        for (made, parent) in [(&families, scratch.root()), (&fam_dir, families.as_path())] {
            std::fs::create_dir_all(made).map_err(io("create the family directory"))?;
            fs.fsync_dir(parent)
                .map_err(io("make the family directory durable"))?;
        }
        let file = File::open(&fam_dir).map_err(io("open the family directory"))?;
        lock_exclusive(&file, "family lock", "take the family lock")?;
        Ok(Self { _dir: file })
    }
}
