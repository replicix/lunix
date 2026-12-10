//! Step 1 of an import: the volume descriptor, the family keyring and the
//! attach check of §8.4 step 1 (ADR-11 F7, `docs/reference/attach-matrix.md`).
//!
//! Nothing is trusted before `check_attach` has run: the descriptor is
//! authenticated by its MAC (a plain one only by its checksum, which catches
//! corruption, not a bucket writer), the keyring by its slot AEAD and MAC. The
//! local family keyring, when one exists, is never "absent" if it does not
//! decode, and a keyring of the same sequence as the bucket's must be the same
//! bytes (Fable S7).
//!
//! No key material is written anywhere by this module (D10).

use std::io::Read;
use std::path::Path;

use lunix_crypto::keyring::Unlock;
use lunix_crypto::{check_attach, AttachRequest, Credential, VolumeCrypto};
use lunix_format::keyring::{Keyring, MAX_LEN as KEYRING_MAX};
use lunix_format::local::Pin;
use lunix_format::paths;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::{CryptoMode, IdLen};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ErrorKind;
use lunix_s3::Backend;

use super::error::{ImportError, LocalKeyringFault};
use super::request::{ImportCredential, ImportRequest};

/// The most bytes of a `volume` object a GET accepts (§3 step 1).
const VOLUME_GET_CAP: u64 = 1 << 20;

/// What the attach policy produced.
pub(crate) struct Policy {
    /// The decoded descriptor, authenticated.
    pub(crate) desc: VolumeDescriptor,
    /// The `volume` object, exactly as the bucket holds it.
    pub(crate) volume_bytes: Vec<u8>,
    /// What a genesis commit's `parent_hash` equals.
    pub(crate) volume_hash: [u8; 32],
    /// The bucket's family keyring (keyed modes).
    pub(crate) keyring: Option<Vec<u8>>,
    /// The sequence of the local family keyring, when one exists. It is equal
    /// to the bucket's only when the bytes are equal; the build writes the
    /// bucket's when this is below it or the file is absent.
    pub(crate) local_keyring_seq: Option<u64>,
    /// The unlocked codecs.
    pub(crate) crypto: VolumeCrypto,
    /// `Some` when no pin existed (the matrix's `Ok+pin`).
    pub(crate) record_pin: Option<Pin>,
    /// The authenticated `keyring_seq` of the bucket's keyring.
    pub(crate) keyring_seq: Option<u64>,
}

impl std::fmt::Debug for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The unlocked keys are never printed.
        f.debug_struct("Policy")
            .field("desc", &self.desc)
            .field("local_keyring_seq", &self.local_keyring_seq)
            .field("record_pin", &self.record_pin)
            .field("keyring_seq", &self.keyring_seq)
            .finish_non_exhaustive()
    }
}

impl Policy {
    /// The commit codec of the volume.
    pub(crate) fn codec(&self) -> &dyn CommitCodec {
        self.crypto.meta().as_ref()
    }
}

fn reborrow<'b>(u: &'b Unlock<'_>) -> Unlock<'b> {
    match u {
        Unlock::Passphrase(p) => Unlock::Passphrase(p),
        Unlock::KeyFile(k) => Unlock::KeyFile(k),
        Unlock::KeyFilePath(p) => Unlock::KeyFilePath(p),
        Unlock::Kms(r) => Unlock::Kms(r),
    }
}

fn credential<'b>(c: &'b ImportCredential<'_>) -> Credential<'b> {
    match c {
        ImportCredential::Key(u) => Credential::Key(reborrow(u)),
        ImportCredential::Integrity(u) => Credential::Integrity(reborrow(u)),
    }
}

fn mode_name(mode: CryptoMode) -> &'static str {
    match mode {
        CryptoMode::Plain => "plain",
        CryptoMode::Integrity => "integrity",
        CryptoMode::Encrypted => "encrypted",
    }
}

/// The local family keyring of `desc`: `Ok(None)` only when the file does not
/// exist. A file that exists and does not decode is
/// [`ImportError::LocalKeyringRejected`], never absent (S7).
pub(crate) fn local_keyring(
    dir: &Path,
    desc: &VolumeDescriptor,
) -> Result<Option<(Vec<u8>, u64)>, ImportError> {
    let dir = dir.to_str().ok_or_else(|| ImportError::Io {
        op: "locate the local family keyring",
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the data directory is not UTF-8",
        ),
    })?;
    let path = paths::local_keyring_path(dir, &desc.family_id);
    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ImportError::Io {
                op: "open the local family keyring",
                source,
            })
        }
    };
    // One byte past the format's cap: an oversized file fails to decode.
    let limit = u64::try_from(KEYRING_MAX)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|source| ImportError::Io {
            op: "read the local family keyring",
            source,
        })?;
    let kr = Keyring::decode(&bytes)
        .map_err(|e| ImportError::LocalKeyringRejected(LocalKeyringFault::Decode(e)))?;
    if kr.family_id != desc.family_id {
        return Err(ImportError::LocalKeyringRejected(
            LocalKeyringFault::WrongFamily,
        ));
    }
    Ok(Some((bytes, kr.keyring_seq)))
}

/// Reads `volume` (and the keyring of a keyed volume) from `backend` (scoped
/// to the volume) and runs the attach check.
///
/// # Errors
/// [`ImportError`]: the matrix's results as `Attach`, `LocalKeyringRejected`,
/// `KeyringFork`, `LeanKeyed`, `WrongVolume`, and the reads' failures.
pub(crate) fn run(backend: &Backend, req: &ImportRequest<'_>) -> Result<Policy, ImportError> {
    // 1. The descriptor.
    let key = backend
        .volume_key(&paths::volume())
        .map_err(|e| ImportError::store("the volume key", e))?;
    let volume_bytes = match backend.get(&key, VOLUME_GET_CAP) {
        Ok(got) => got.body.to_vec(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(ImportError::NoVolume(req.volume)),
        Err(e) => return Err(ImportError::store("read the volume descriptor", e)),
    };
    let desc = VolumeDescriptor::decode(&volume_bytes).map_err(ImportError::Descriptor)?;
    if desc.volume_uuid != req.volume {
        return Err(ImportError::WrongVolume {
            wanted: req.volume,
            found: desc.volume_uuid,
        });
    }
    let mode = desc.crypto_mode;

    // 2. The keyring: only a keyed descriptor has one. A 404 is "no keyring"
    // to the check, which refuses a keyed volume without one.
    let keyring = if mode == CryptoMode::Plain {
        None
    } else {
        let key = backend
            .keyring_key(&desc.family_id)
            .map_err(|e| ImportError::store("the keyring key", e))?;
        let cap = u64::try_from(KEYRING_MAX).unwrap_or(u64::MAX);
        match backend.get(&key, cap) {
            Ok(got) => Some(got.body.to_vec()),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(ImportError::store("read the family keyring", e)),
        }
    };

    // 3. The local keyring counts as seen (D14). A plain volume has none.
    let local = if mode == CryptoMode::Plain {
        None
    } else {
        local_keyring(req.dir, &desc)?
    };
    let seen = req
        .keyring_seq_seen
        .max(local.as_ref().map_or(0, |(_, seq)| *seq));

    // 4. The attach check, in the matrix's order.
    let ok = check_attach(
        &desc,
        keyring.as_deref(),
        &AttachRequest {
            credential: req.credential.as_ref().map(credential),
            fingerprint: req.fingerprint,
            pin: req.pin,
            keyring_seq_seen: seen,
            unlock: Default::default(),
        },
    )?;

    // Same sequence, other bytes: two keyrings that fork (S7). A lower bucket
    // sequence was refused above as a rollback.
    if let (Some((local_bytes, local_seq)), Some(bucket_seq), Some(bucket_bytes)) =
        (local.as_ref(), ok.keyring_seq, keyring.as_deref())
    {
        if *local_seq == bucket_seq && local_bytes.as_slice() != bucket_bytes {
            return Err(ImportError::KeyringFork);
        }
    }

    // 6. A lean volume cannot use a backend in a keyed mode.
    if mode != CryptoMode::Plain && desc.id_len == IdLen::Zero {
        return Err(ImportError::LeanKeyed {
            mode: mode_name(mode),
        });
    }

    let volume_hash = ok.crypto.meta().object_hash(&volume_bytes);
    Ok(Policy {
        desc,
        volume_bytes,
        volume_hash,
        keyring,
        local_keyring_seq: local.map(|(_, seq)| seq),
        crypto: ok.crypto,
        record_pin: ok.record_pin,
        keyring_seq: ok.keyring_seq,
    })
}
