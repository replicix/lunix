//! What is already at the volume's name before an import writes (§5.3):
//! a scratch leftover, a registered volume, a finished unregistered import.

use std::sync::Arc;

use lunix_format::local::LocalPinsFile;
use lunix_iface::crypto::MetaCodec;
use lunix_iface::store::VolumeDir;
use lunix_iface::ErrorKind;
use lunix_store::{read_volume_file, LocalVolume};

use super::build::volume_directory;
use super::error::ImportError;
use super::request::{ImportPorts, ImportRequest};
use super::scratch::ScratchLock;
use super::Admitted;

/// What `D/<uuid>` holds.
#[derive(Debug)]
pub(crate) enum Existing {
    /// Nothing: build the volume.
    Nothing,
    /// A complete unregistered import of this very request, whose volume
    /// `LOCK` this process now holds (it proves nothing else uses the
    /// directory). Register it and be done (Q11).
    Finished(LocalVolume),
}

fn exists(why: &'static str) -> ImportError {
    ImportError::VolumeExists { why }
}

/// Looks at `D/<uuid>` under the scratch lock.
///
/// A rollback floor in `state/pins` means a volume that has been attached:
/// `VolumeExists`, nothing touched. A floor-less directory is a finished
/// import only when the descriptor bytes equal the bucket's, `volume.json` has
/// the request's name and directory, and the pins are those of this volume
/// (N3): a created volume always has a floor (genesis, §20).
///
/// # Errors
/// [`ImportError::VolumeExists`] for anything else that is there;
/// [`ImportError::Busy`] when another process holds the volume `LOCK`;
/// [`ImportError::Store`] for a pins file that is rejected (§20).
pub(crate) fn check(
    req: &ImportRequest<'_>,
    adm: &Admitted,
    ports: &ImportPorts<'_>,
    scratch: &ScratchLock,
) -> Result<Existing, ImportError> {
    let dir = scratch.final_dir();
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Existing::Nothing),
        Err(source) => {
            return Err(ImportError::Io {
                op: "look at the volume directory",
                source,
            })
        }
        Ok(m) if m.file_type().is_dir() => {}
        // A symlink or a file is never followed or replaced.
        Ok(_) => return Err(exists("the name is not a directory")),
    }
    // Not locked yet: compare the descriptor before opening anything.
    match read_volume_file(dir) {
        Ok(bytes) if bytes == adm.volume_bytes() => {}
        Ok(_) => return Err(exists("a volume with another descriptor is there")),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(exists("the directory holds no volume"))
        }
        Err(e) => return Err(ImportError::store("read the existing descriptor", e)),
    }
    // The pins are read without the volume `LOCK`: a volume that has been
    // attached (a floor) is refused untouched, and held or not is no matter.
    // A rejected file is an error, never "no floor" (§20).
    match std::fs::read(dir.join("state/pins")) {
        Ok(bytes) => {
            let file = LocalPinsFile::decode(&bytes).map_err(|e| {
                ImportError::store("read the existing pins", lunix_iface::Error::Format(e))
            })?;
            if file.floor.is_some() {
                return Err(exists("a rollback floor is recorded"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(exists("the directory has no pins"))
        }
        Err(source) => {
            return Err(ImportError::Io {
                op: "read the existing pins",
                source,
            })
        }
    }
    // A finished import has its lazy index; one restored without `index/`
    // leans on recovery alone.
    if !dir.join("index/manifest").is_file() {
        return Err(exists("the directory has no index manifest"));
    }
    let meta: Arc<dyn MetaCodec> = adm.crypto().meta().clone();
    let vol = match LocalVolume::open(dir, meta, ports.store.clone()) {
        Ok(v) => v,
        Err(e) if e.kind() == ErrorKind::Busy => {
            return Err(ImportError::Busy {
                what: "volume lock",
            })
        }
        Err(e) => return Err(ImportError::store("open the existing volume", e)),
    };
    // Again under the lock: the proof that nothing else uses the directory.
    let floor = vol
        .rollback_floor()
        .map_err(|e| ImportError::store("read the existing rollback floor", e))?;
    if floor.is_some() {
        return Err(exists("a rollback floor is recorded"));
    }
    let pins = vol
        .local_pins()
        .map_err(|e| ImportError::store("read the existing pins", e))?;
    let uuid = adm.descriptor().volume_uuid;
    if pins.is_none_or(|p| p.volume_uuid != uuid) {
        return Err(exists("the directory has no pins of this volume"));
    }
    let json = vol
        .volume_json()
        .map_err(|e| ImportError::store("read the existing volume.json", e))?;
    if json.name != req.name || json.directory != volume_directory(dir)? {
        return Err(exists("the name or directory differs from the request"));
    }
    Ok(Existing::Finished(vol))
}
