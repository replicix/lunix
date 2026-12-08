//! Reads of the local volume that more than one step needs.

use lunix_format::paths::local_keyring_path;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::FamilyId;
use lunix_iface::store::VolumeDir;
use lunix_iface::Error;

use super::error::AddError;

/// The descriptor bytes, their BLAKE3 and the decoded descriptor.
#[derive(Clone, Debug)]
pub(crate) struct Descriptor {
    pub(crate) bytes: Vec<u8>,
    pub(crate) hash: [u8; 32],
    pub(crate) decoded: VolumeDescriptor,
}

pub(crate) fn descriptor(dir: &dyn VolumeDir) -> Result<Descriptor, AddError> {
    let bytes = dir.volume_bytes().map_err(AddError::Local)?;
    let decoded = VolumeDescriptor::decode(&bytes).map_err(|e| AddError::Local(e.into()))?;
    let hash = *blake3::hash(&bytes).as_bytes();
    Ok(Descriptor {
        bytes,
        hash,
        decoded,
    })
}

/// The local keyring of `family`: `<data dir>/families/<family>/keyring`, where
/// the data dir is the parent of the volume directory (the keyring belongs to
/// the family, not to one volume).
pub(crate) fn keyring_bytes(dir: &dyn VolumeDir, family: &FamilyId) -> Result<Vec<u8>, AddError> {
    let data_dir = dir.dir().parent().ok_or(AddError::Local(Error::Invalid {
        why: "the volume directory has no parent",
    }))?;
    let data_dir = data_dir.to_str().ok_or(AddError::Local(Error::Invalid {
        why: "the data directory is not UTF-8",
    }))?;
    let path = local_keyring_path(data_dir, family);
    std::fs::read(&path).map_err(|e| AddError::Local(e.into()))
}
