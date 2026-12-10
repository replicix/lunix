//! Step 6 of an import: the local half, built in `D/<uuid>.importing/` and
//! renamed into place (§5.1).
//!
//! The durable order, each step durable before the next:
//!
//! | step | what | durable how | crash point after |
//! |---|---|---|---|
//! | 0 | keyed only: the family flock on `D/families/<fid>/` | `flock`; new directory levels fsynced in their parents | none |
//! | 1 | `LocalVolume::create`: layout, `volume.json`, `volume` last | tmp, fdatasync, rename, directory fsync | `import.after_volume` |
//! | 2 | keyed: the family keyring (absent: write; lower: replace; equal: bytes must match) | tmp, fdatasync, rename, directory fsync | `import.after_keyring` |
//! | 3 | the commits ascending: the CONFIG below the floor if any, then the window | create-only, rename, directory fsync | `import.after_commits` |
//! | 4 | `state/pins`: pin and `max_keyring_seq`, no floor | tmp, fdatasync, rename, directory fsync | `import.after_pins` |
//! | 5 | the lazy index manifest, no older generation | tmp, fdatasync, rename, directory fsync | `import.after_index` |
//! | 6 | drop the volume (its `LOCK` goes), fsync the scratch directory, rename it to `D/<uuid>` (no replace), fsync `D/` | rename | `import.after_rename` |
//!
//! The rename is the commit point: before it nothing is a volume (the registry
//! scan parses only a bare uuid), after it `D/<uuid>` is whole. The scratch
//! lock is held across all of it, so no removal of `.importing` can overlap the
//! rename (S6). Nothing here cleans up after an error: whatever a crash would
//! leave is what a failure leaves, and the next run removes it.
//!
//! No key material is written (D10): the keyring file is the bucket's bytes,
//! which are sealed under the slots' wrapping keys; the unlocked keys never
//! leave [`VolumeCrypto`](lunix_crypto::VolumeCrypto).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lunix_crypto::AttachError;
use lunix_format::local::{LocalPins, Tier, VolumeJson};
use lunix_format::paths;
use lunix_iface::crypto::MetaCodec;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_index::LsmIndex;
use lunix_store::{FsOps, LocalVolume};

use super::error::ImportError;
use super::policy::local_keyring;
use super::request::{ImportPorts, ImportRequest};
use super::scratch::{utf8, FamilyLock, ScratchLock};
use super::Admitted;

fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> ImportError {
    move |source| ImportError::Io { op, source }
}

fn local(op: &'static str) -> impl FnOnce(lunix_iface::Error) -> ImportError {
    move |source| ImportError::store(op, source)
}

/// The directory as `volume.json` writes it.
pub(crate) fn volume_directory(dir: &Path) -> Result<&str, ImportError> {
    utf8(dir, "locate the volume directory")
}

/// The `volume.json` of the new volume: the defaults, the request's settings,
/// then the three fields an imported volume does not choose: the local store
/// is a cache of the bucket (`tier`, L2), and the name and directory are what
/// a rerun after the rename compares (N3).
///
/// # Errors
/// [`ImportError::Store`] when the settings fail the ranges of `volume.json`
/// (a bad name, a zero `commit.unsynced_max`, Q8).
pub(crate) fn settings(req: &ImportRequest<'_>, dir: &Path) -> Result<VolumeJson, ImportError> {
    let directory = volume_directory(dir)?;
    let mut json = VolumeJson::new(req.name, directory);
    if let Some(apply) = req.json {
        apply(&mut json);
    }
    json.tier = Tier::Cache;
    json.name = req.name.to_owned();
    json.directory = directory.to_owned();
    json.validate()
        .map_err(|e| ImportError::store("the volume settings", e.into()))?;
    Ok(json)
}

/// Writes `bytes` to `path` as a whole file or not at all: a temporary
/// sibling `<name>.tmp.<pid>` (the name `lunix key` sweeps), `fdatasync`,
/// rename over, then the directory.
///
/// The temporary file is created exclusively, so a symlink left at its name is
/// never followed (a stale one is removed first, as a link, not through it),
/// and with the mode of the file it replaces or 0600: the keyring holds the
/// wrapped slots and must not become readable by a umask.
fn replace_file(fs: &dyn FsOps, path: &Path, bytes: &[u8]) -> Result<(), ImportError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let parent = path.parent().ok_or_else(|| ImportError::Io {
        op: "locate the directory of a file",
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent"),
    })?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| ImportError::Io {
            op: "locate the name of a file",
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "no file name"),
        })?;
    let tmp = parent.join(format!("{name}.tmp.{}", std::process::id()));
    let mode = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m.permissions().mode() & 0o777,
        Ok(_) => 0o600,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0o600,
        Err(source) => {
            return Err(ImportError::Io {
                op: "look at the file to replace",
                source,
            })
        }
    };
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ImportError::Io {
                op: "remove a stale temporary file",
                source,
            })
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .map_err(io("create a temporary file"))?;
    // The umask may have taken bits off the mode of the file replaced.
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(io("set the mode of a temporary file"))?;
    file.write_all(bytes)
        .map_err(io("write a temporary file"))?;
    fs.fdatasync(&file).map_err(io("sync a temporary file"))?;
    drop(file);
    fs.rename(&tmp, path, false)
        .map_err(io("rename a file into place"))?;
    fs.fsync_dir(parent).map_err(io("sync a directory"))
}

/// Step 2: the family keyring, under the family lock. Never lowered: a local
/// keyring above the bucket's is a rollback, and one of the same sequence
/// must be the same bytes (S7).
fn install_keyring(
    req: &ImportRequest<'_>,
    adm: &Admitted,
    fs: &dyn FsOps,
) -> Result<(), ImportError> {
    let desc = adm.descriptor();
    let (Some(bucket), Some(bucket_seq)) = (adm.keyring_bytes(), adm.keyring_seq()) else {
        return Err(ImportError::store(
            "the family keyring",
            lunix_iface::Error::Refused {
                why: "a keyed volume was admitted without its keyring",
            },
        ));
    };
    // Read again under the lock: the admission read it before the lock.
    let present = local_keyring(req.dir, desc)?;
    let write = match present {
        None => true,
        Some((bytes, seq)) => match seq.cmp(&bucket_seq) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Equal if bytes.as_slice() == bucket => false,
            std::cmp::Ordering::Equal => return Err(ImportError::KeyringFork),
            std::cmp::Ordering::Greater => {
                return Err(ImportError::Attach(AttachError::KeyringRollback))
            }
        },
    };
    if write {
        let text = utf8(req.dir, "locate the data directory")?;
        let path = PathBuf::from(paths::local_keyring_path(text, &desc.family_id));
        replace_file(fs, &path, bucket)?;
    }
    Ok(())
}

/// Builds `D/<uuid>.importing` and renames it to `D/<uuid>`, under `scratch`.
///
/// # Errors
/// [`ImportError`]; [`ImportError::Point`] when a test hook ended the import.
pub(crate) fn build(
    req: &ImportRequest<'_>,
    adm: &Admitted,
    ports: &ImportPorts<'_>,
    scratch: &ScratchLock,
    json: &VolumeJson,
) -> Result<(), ImportError> {
    let desc = adm.descriptor();
    let fs = ports.store.fs.as_ref();
    let keyed = desc.crypto_mode.is_keyed();

    // Step 0: a plain volume has no keyring, so no family lock and no
    // `families/` entry (N6).
    let _family = if keyed {
        Some(FamilyLock::take(scratch, &desc.family_id, fs)?)
    } else {
        None
    };

    // Step 1.
    let meta: Arc<dyn MetaCodec> = adm.crypto().meta().clone();
    let vol = LocalVolume::create(
        scratch.importing(),
        adm.volume_bytes(),
        json,
        meta,
        ports.store.clone(),
    )
    .map_err(local("create the volume directory"))?;
    point!(ports.points, "import.after_volume")?;

    // Step 2.
    if keyed {
        install_keyring(req, adm, fs)?;
    }
    point!(ports.points, "import.after_keyring")?;

    // Step 3: ascending, so a crash leaves a prefix of the chain, never a hole.
    let (config_seq, below_floor) = adm.config_seq();
    if below_floor {
        vol.put(config_seq, adm.config_bytes())
            .map_err(local("store the CONFIG below the floor"))?;
    }
    for (seq, bytes) in &adm.verified().window {
        vol.put(*seq, bytes)
            .map_err(local("store a window commit"))?;
    }
    point!(ports.points, "import.after_commits")?;

    // Step 4: the pin and the keyring sequence; no floor, the first attach
    // records it after it verifies the chain (ADR-31).
    let max_keyring_seq = if keyed {
        adm.keyring_seq().ok_or_else(|| {
            ImportError::store(
                "the keyring sequence",
                lunix_iface::Error::Refused {
                    why: "a keyed volume was admitted without a keyring sequence",
                },
            )
        })?
    } else {
        0
    };
    vol.store_local_pins(&LocalPins {
        volume_uuid: desc.volume_uuid,
        family_id: desc.family_id,
        max_keyring_seq,
        max_epoch: 0,
        pin: adm.record_pin(),
    })
    .map_err(local("record the pins"))?;
    point!(ports.points, "import.after_pins")?;

    // Step 5.
    LsmIndex::seed_pending(
        scratch.importing(),
        adm.pending_runs(),
        adm.absorb_segments(),
    )
    .map_err(local("seed the lazy index"))?;
    point!(ports.points, "import.after_index")?;

    // Step 6: the volume `LOCK` goes with the last clone; the scratch lock
    // stays held through the rename.
    drop(vol);
    fs.fsync_dir(scratch.importing())
        .map_err(io("sync the scratch directory"))?;
    fs.rename(scratch.importing(), scratch.final_dir(), true)
        .map_err(io("rename the scratch directory into place"))?;
    fs.fsync_dir(scratch.root())
        .map_err(io("sync the data directory"))?;
    point!(ports.points, "import.after_rename")?;
    Ok(())
}
