//! Tip discovery (DESIGN 8.4 step 2): the `head` object is an advisory hint,
//! LIST is a starting point, and the forward HEAD probe finds the true tip.
//!
//! 1. Read `head`; an absent or unparsable body is no hint, an unreadable one
//!    (after the client's retries) is [`ChainError::Store`].
//! 2. With a hint `h`, LIST `commits/` after `commit(h - 1)` (so slot `h` is
//!    included). If the listing does not return slot `h`, HEAD `commit(h)`:
//!    found, the hint is good and the listing is stale or short; 404, the hint
//!    is above the real tip and the whole prefix is listed instead (it holds
//!    only the retained window, small). A lagging LIST that returns nothing
//!    never discards a hint whose slot exists.
//! 3. Without a usable hint, LIST the whole prefix. An empty listing proves
//!    nothing (a stale store): slot 0 is probed, and only its 404 means
//!    [`ChainError::NoCommits`].
//! 4. Probe forward with HEAD `commit(tip + 1)` until 404. At most
//!    [`PROBE_MAX`] consecutive HEADs answer "found".
//!
//! Contiguity is not decided here: the keys below the window may have holes
//! and a listing is never evidence that a commit is missing. The caller
//! authenticates the result ([`crate::chain::verify`]).

use lunix_format::CommitSeq;

use super::head::read_head;
use super::remote::RemoteCommitStore;
use super::{ChainError, PROBE_MAX};

/// What discovery did with the hint (for tests and the report).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HintUse {
    /// No `head`, or it did not parse.
    None,
    /// The hint's slot exists and the discovery started from it.
    Used,
    /// The hint's slot is 404: above the real tip, the full LIST was used.
    Above,
}

/// The tip discovery found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TipFound {
    /// The highest existing commit found. Not authenticated.
    pub seq: CommitSeq,
    /// What happened to the hint.
    pub hint: HintUse,
    /// HEAD requests of the forward probe (the last one is the 404).
    pub probes: u32,
}

fn io(e: lunix_iface::Error) -> ChainError {
    ChainError::store("tip discovery", e)
}

/// Finds the tip of the bucket's chain.
///
/// # Errors
/// [`ChainError::NoCommits`], [`ChainError::TipProbeExceeded`], and
/// [`ChainError::Store`] for any failed request (the client has already
/// retried what it retries).
pub fn find_tip(store: &RemoteCommitStore) -> Result<TipFound, ChainError> {
    let hint = read_head(store.backend()).map_err(io)?;
    let mut hint_use = HintUse::None;
    let mut cand: Option<CommitSeq> = None;

    if let Some(h) = hint {
        let after = h.0.checked_sub(1).map(CommitSeq);
        let listed = store.list_after(after).map_err(io)?;
        let listed_max = listed.commits.last().map(|c| c.seq);
        let has_slot = listed.commits.iter().any(|c| c.seq == h);
        if has_slot || store.exists(h).map_err(io)? {
            hint_use = HintUse::Used;
            cand = Some(listed_max.map_or(h, |m| m.max(h)));
        } else {
            hint_use = HintUse::Above;
        }
    }
    if cand.is_none() {
        let listed = store.list_after(None).map_err(io)?;
        cand = listed.commits.last().map(|c| c.seq);
    }

    let start = match cand {
        Some(c) => c,
        None => {
            // An empty listing is not proof of an empty prefix.
            if !store.exists(CommitSeq(0)).map_err(io)? {
                return Err(ChainError::NoCommits);
            }
            CommitSeq(0)
        }
    };
    let (tip, probes) = probe_forward(store, start)?;
    Ok(TipFound {
        seq: tip,
        hint: hint_use,
        probes,
    })
}

/// Probes `commits/<n+1>` with HEAD from `from` (which exists) until a 404 and
/// returns the highest slot found and the number of HEADs sent.
///
/// # Errors
/// [`ChainError::TipProbeExceeded`] after [`PROBE_MAX`] consecutive finds;
/// [`ChainError::Store`] for any other failure.
pub(crate) fn probe_forward(
    store: &RemoteCommitStore,
    from: CommitSeq,
) -> Result<(CommitSeq, u32), ChainError> {
    let mut tip = from;
    let mut probes = 0u32;
    let mut found = 0u32;
    while let Some(n) = tip.0.checked_add(1) {
        probes = probes.saturating_add(1);
        if !store.exists(CommitSeq(n)).map_err(io)? {
            break;
        }
        found = found.saturating_add(1);
        if found > PROBE_MAX {
            return Err(ChainError::TipProbeExceeded { from });
        }
        tip = CommitSeq(n);
    }
    Ok((tip, probes))
}
