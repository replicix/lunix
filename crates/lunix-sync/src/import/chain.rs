//! Step 2 of an import: discover the tip, verify the window, and name what
//! the index will need (§3 step 2).
//!
//! Everything read here is authenticated by `chain::discover_and_verify`
//! (HMAC or AEAD, links, epochs, genesis); `head` and LIST are hints. TRANSFER
//! and DELTA anywhere in the window are refused there.

use std::collections::BTreeSet;

use lunix_format::commit::Commit;
use lunix_format::{RunId, SegId};
use lunix_iface::crypto::CommitCodec;
use lunix_s3::Backend;

use super::error::ImportError;
use crate::chain::{discover_and_verify, ChainError, RemoteCommitStore, TipFound, Verified};

/// The verified chain of the bucket and the index work it implies.
#[derive(Debug)]
pub(crate) struct Chained {
    /// The reader over the bucket's `commits/` (its cache holds the window).
    pub(crate) store: RemoteCommitStore,
    /// What discovery found.
    pub(crate) found: TipFound,
    /// The verified window `[chain_floor .. tip]`.
    pub(crate) verified: Verified,
    /// The runs the newest FULL names, ascending: to fetch.
    pub(crate) pending: Vec<RunId>,
    /// Every segment a window FULL introduced, ascending: whose footers must
    /// be indexed unless an installed run covers them.
    pub(crate) absorb: Vec<SegId>,
}

/// Discovers and verifies the chain of the volume `backend` is scoped to.
///
/// # Errors
/// [`ImportError::Chain`] for discovery, authentication and link failures.
pub(crate) fn discover(
    backend: &Backend,
    codec: &dyn CommitCodec,
    volume_hash: &[u8; 32],
) -> Result<Chained, ImportError> {
    let store = RemoteCommitStore::new(backend.clone());
    let (found, verified) = discover_and_verify(&store, codec, volume_hash)?;
    let (pending, absorb) = index_lists(codec, &verified)?;
    Ok(Chained {
        store,
        found,
        verified,
        pending,
        absorb,
    })
}

/// The index work a verified window implies: the runs the newest FULL names
/// (to fetch), ascending, and every segment a window FULL introduced (whose
/// footers the index must absorb), ascending. Import seeds them and an offline
/// reconcile replaces the index with them.
///
/// # Errors
/// [`ChainError`] for a window commit that does not open.
pub(crate) fn index_lists(
    codec: &dyn CommitCodec,
    verified: &Verified,
) -> Result<(Vec<RunId>, Vec<SegId>), ChainError> {
    let mut pending = Vec::new();
    let mut absorb = BTreeSet::new();
    for (seq, bytes) in &verified.window {
        // The bytes opened during verification; opening them again is the
        // price of not widening `Verified`.
        let commit = codec
            .open_commit(*seq, bytes)
            .map_err(|e| ChainError::from_open("open a window commit", *seq, e))?;
        if let Commit::Full(full) = commit {
            absorb.extend(full.new_segments.iter().copied());
            if *seq == verified.newest_full {
                pending = full.index_packs.clone();
            }
        }
    }
    pending.sort_unstable();
    pending.dedup();
    Ok((pending, absorb.into_iter().collect()))
}
