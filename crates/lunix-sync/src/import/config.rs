//! The newest CONFIG at or below the tip (§3 step 3.1, G13, Fable S8).
//!
//! The window is looked at first. When it holds none, the CONFIG may lie
//! below `chain_floor` (GC keeps the newest one, FZ7, and holes below the
//! floor are legal): the whole of `commits/` is listed once and the listed
//! keys below the floor are read highest first until the first CONFIG.
//!
//! What is read below the floor is **opened, not linked**: it is authentic,
//! but nothing ties it to the window. A bucket writer can remove the newest
//! CONFIG and leave an older authentic one (a CONFIG rollback); phase 2 has
//! one backend, so the cost is a stale `detached` or URL check, and the
//! attach driver repeats the authority check after its refresh.
//!
//! A key that is listed and then answers 404 (a live owner's GC between the
//! LIST and the GET) restarts the search from the LIST, at most
//! [`MAX_ROUNDS`] times; it is never skipped. A key that does not open is
//! [`ChainError::Unauthenticated`].

use lunix_format::commit::{Commit, ConfigCommit};
use lunix_format::CommitSeq;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::ErrorKind;

use super::error::ImportError;
use crate::chain::{ChainError, RemoteCommitStore, Verified};

/// LIST rounds the search for a CONFIG below the floor may spend. The bound
/// is the design's (§3 step 3.1), not a tuning knob.
pub(crate) const MAX_ROUNDS: u32 = 3;

/// The newest CONFIG at or below the tip.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct FoundConfig {
    /// Its slot.
    pub(crate) seq: CommitSeq,
    /// The stored bytes, as read (the build copies them verbatim).
    pub(crate) bytes: Vec<u8>,
    /// The decoded body.
    pub(crate) config: ConfigCommit,
    /// It lies below `chain_floor`: authentic but not linked to the window.
    pub(crate) below_floor: bool,
}

enum Scan {
    Found(FoundConfig),
    None,
    /// A listed key answered 404: search again from the LIST.
    Vanished,
}

/// Finds the newest CONFIG at or below the tip; `None` when the chain has
/// none (the caller refuses it as `NoConfig`).
///
/// # Errors
/// [`ImportError::ConfigUnstable`] after [`MAX_ROUNDS`] restarts;
/// [`ImportError::Chain`] for a commit that does not open or a failed read.
pub(crate) fn newest_config(
    store: &RemoteCommitStore,
    codec: &dyn CommitCodec,
    verified: &Verified,
) -> Result<Option<FoundConfig>, ImportError> {
    for (seq, bytes) in verified.window.iter().rev() {
        let commit = codec
            .open_commit(*seq, bytes)
            .map_err(|e| ChainError::from_open("open a window commit", *seq, e))?;
        if let Commit::Config(config) = commit {
            return Ok(Some(FoundConfig {
                seq: *seq,
                bytes: bytes.clone(),
                config,
                below_floor: false,
            }));
        }
    }
    // Nothing lies below a floor of 0, so there is nothing to list.
    if verified.chain_floor == CommitSeq(0) {
        return Ok(None);
    }
    for _ in 0..MAX_ROUNDS {
        match scan_below(store, codec, verified.chain_floor)? {
            Scan::Found(f) => return Ok(Some(f)),
            Scan::None => return Ok(None),
            Scan::Vanished => {
                tracing::warn!("a listed commit below the floor vanished; listing again");
            }
        }
    }
    Err(ImportError::ConfigUnstable { rounds: MAX_ROUNDS })
}

fn scan_below(
    store: &RemoteCommitStore,
    codec: &dyn CommitCodec,
    chain_floor: CommitSeq,
) -> Result<Scan, ImportError> {
    let listing = store
        .list_after(None)
        .map_err(|e| ImportError::from(ChainError::store("list commits for the CONFIG", e)))?;
    for info in listing.commits.iter().rev().filter(|c| c.seq < chain_floor) {
        let bytes = match store.get(info.seq) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Scan::Vanished),
            Err(e) => return Err(ChainError::from_get("read a commit below the floor", e).into()),
        };
        let commit = codec
            .open_commit(info.seq, &bytes)
            .map_err(|e| ChainError::from_open("open a commit below the floor", info.seq, e))?;
        if let Commit::Config(config) = commit {
            return Ok(Scan::Found(FoundConfig {
                seq: info.seq,
                bytes,
                config,
                below_floor: true,
            }));
        }
    }
    Ok(Scan::None)
}
