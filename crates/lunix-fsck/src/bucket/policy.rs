//! Step 1: the descriptor, the keyring and the attach check, read from the
//! bucket (the order of an import's step 1, nothing written).

use lunix_crypto::VolumeCrypto;
use lunix_format::keyring::{Keyring, MAX_LEN as KEYRING_MAX};
use lunix_format::paths;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::VolumeUuid;
use lunix_iface::crypto::CommitCodec;

use super::io::{not_found, read_failed, Reader};
use super::{BucketOptions, Out};
use crate::code;
use crate::report::Finding;
use crate::session::unlock;

/// The most bytes of a `volume` object a GET accepts (§3 step 1).
const VOLUME_GET_CAP: u64 = 1 << 20;

/// What step 1 produced.
pub(super) struct Unlocked {
    pub(super) desc: VolumeDescriptor,
    pub(super) crypto: VolumeCrypto,
    pub(super) volume_hash: [u8; 32],
}

pub(super) fn open(
    rd: &Reader<'_>,
    volume: VolumeUuid,
    opts: &BucketOptions,
    out: &mut Out,
) -> Option<Unlocked> {
    let bytes = match rd.get(&paths::volume(), VOLUME_GET_CAP) {
        Ok(b) => b,
        Err(e) if not_found(&e) => {
            out.push(Finding::new(
                code::VOLUME_PARSE,
                "volume",
                "the bucket holds no volume descriptor for this uuid",
            ));
            return None;
        }
        Err(e) => {
            out.push(read_failed("volume", "read the volume descriptor", &e));
            return None;
        }
    };
    let desc = match VolumeDescriptor::decode(&bytes) {
        Ok(d) => d,
        Err(e) => {
            out.push(Finding::new(code::VOLUME_PARSE, "volume", format!("{e}")));
            return None;
        }
    };
    if desc.volume_uuid != volume {
        out.push(Finding::new(
            code::VOLUME_PARSE,
            "volume",
            "the descriptor names another volume than the one asked for",
        ));
        return None;
    }
    let keyring = if desc.crypto_mode.is_keyed() {
        let cap = u64::try_from(KEYRING_MAX).unwrap_or(u64::MAX);
        let read = rd
            .backend()
            .keyring_key(&desc.family_id)
            .and_then(|key| rd.backend().get(&key, cap));
        match read {
            Ok(got) => {
                let b = got.body.to_vec();
                if let Err(e) = Keyring::decode(&b) {
                    out.push(Finding::new(code::KEYRING_PARSE, "keyring", format!("{e}")));
                    return None;
                }
                Some(b)
            }
            Err(e) if not_found(&e) => {
                out.push(Finding::new(
                    code::KEYRING_PARSE,
                    "keyring",
                    "the bucket holds no keyring for the volume's family",
                ));
                return None;
            }
            Err(e) => {
                out.push(read_failed("keyring", "read the family keyring", &e));
                return None;
            }
        }
    } else {
        None
    };
    let (crypto, _keyring_seq) = match unlock(
        &desc,
        keyring.as_deref(),
        &opts.credentials,
        opts.default_key.as_deref(),
        opts.pin,
        opts.max_keyring_seq,
    ) {
        Ok(u) => u,
        Err(f) => {
            out.push(f);
            return None;
        }
    };
    let volume_hash = crypto.meta().object_hash(&bytes);
    Some(Unlocked {
        desc,
        crypto,
        volume_hash,
    })
}
