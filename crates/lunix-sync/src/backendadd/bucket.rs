//! Steps 1 and 2: the `volume` object, the family keyring, and the rule that
//! decides what the bucket prefix may hold.
//!
//! # The prefix rule (M-4a)
//!
//! A **fresh start** (no intent, or the intent `Begun`: nothing has been
//! copied) requires the volume prefix to hold nothing but `volume` and
//! `lease`, and the keyring (which lives under the family, outside the volume
//! prefix) to be absent or byte-equal to the local one. An object that is
//! there is refused as `BucketNotEmpty`, **even if its size equals a local
//! object's**: ids of the copy carry epoch 0, a clone or a restored snapshot
//! of the volume has the same uuid, `volume` bytes and id counter, so a
//! same-size object proves nothing. An abort that wants its uploads reused
//! leaves an `Aborted` intent instead.
//!
//! A **resume** (the intent is past `Begun`) may find data objects, which are
//! returned for the copy to prove by content (`prove_existing`, a later
//! commit); commits are accepted at or below the local tip (they are compared
//! by bytes when the barrier puts them) and refused above it. `gc/` and `head`
//! are refused in both: nothing of this operation writes them before the
//! CONFIG.
//!
//! The LIST works per directory because a listing of the whole volume prefix
//! is not a call the client accepts; a key at the volume root that is none of
//! the names above is invisible to it (the bucket's own `lease`-like objects of
//! other tools are, by design, not this operation's business).

use bytes::Bytes;
use lunix_format::{paths, CommitSeq, CryptoMode};
use lunix_s3::{Backend, Created, Lane, ListEntry, ObjectKey};

use super::config::Ports;
use super::error::AddError;
use super::intent::{Intent, Phase};
use super::local;
use super::preflight::Preflight;
use crate::chain::remote::parse_commit_key;

/// The directories a volume prefix has, besides `volume`, `lease` and `head`.
const DIRS: [&str; 5] = ["commits", "segments", "map", "index", "gc"];

/// How strict the prefix rule is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PrefixMode {
    /// Nothing but `volume` and `lease`.
    Fresh,
    /// Data objects (to prove) and commits up to `tip`.
    Resume { tip: CommitSeq },
}

impl PrefixMode {
    /// `Fresh` for a start and for `Begun`, else a resume.
    pub(crate) fn of(intent: &Intent, tip: CommitSeq) -> Self {
        match intent.phase() {
            Phase::Begun => Self::Fresh,
            Phase::Copying { .. }
            | Phase::Barrier(_)
            | Phase::EpochPut { .. }
            | Phase::ConfigPut { .. }
            | Phase::Finishing { .. }
            | Phase::Aborted => Self::Resume { tip },
        }
    }
}

/// What a resume found in the prefix.
#[derive(Debug, Default)]
pub struct Found {
    /// `segments/`, `map/` and `index/` objects, to prove by content.
    pub data: Vec<ListEntry>,
    /// Commit slots in the bucket (all at or below the local tip).
    pub commits: Vec<CommitSeq>,
}

fn store(e: lunix_iface::Error) -> AddError {
    AddError::Store(e)
}

fn not_empty(what: &str) -> AddError {
    AddError::BucketNotEmpty {
        what: what.to_owned(),
    }
}

fn list_all(backend: &Backend, dir: &str) -> Result<Vec<ListEntry>, AddError> {
    let limit = backend.asynch().config().list_max;
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = backend.list(dir, after.as_deref(), limit).map_err(store)?;
        out.extend(page.entries);
        match page.next {
            Some(n) => after = Some(n),
            None => return Ok(out),
        }
    }
}

/// Applies the prefix rule to the volume prefix of `backend`.
pub(crate) fn check_prefix(backend: &Backend, mode: PrefixMode) -> Result<Found, AddError> {
    let head = backend.volume_key(&paths::head()).map_err(store)?;
    match backend.head(&head) {
        Ok(_) => return Err(not_empty("head")),
        Err(lunix_iface::Error::NotFound { .. }) => {}
        Err(e) => return Err(store(e)),
    }
    let mut found = Found::default();
    for dir in DIRS {
        for entry in list_all(backend, dir)? {
            match (mode, dir) {
                (PrefixMode::Fresh, _) | (_, "gc") => return Err(not_empty(&entry.key)),
                (PrefixMode::Resume { tip }, "commits") => match parse_commit_key(&entry.key) {
                    Some(seq) if seq <= tip => found.commits.push(seq),
                    Some(_) | None => return Err(not_empty(&entry.key)),
                },
                (PrefixMode::Resume { .. }, _) => found.data.push(entry),
            }
        }
    }
    Ok(found)
}

/// How an object that `put_create` may have found compares.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Landed {
    /// Created by this call, or by an earlier attempt of it that landed.
    Created,
    /// Already there, byte-equal.
    Equal,
    /// Already there, different.
    Differs,
}

/// `put_create` of `body`, with the compare the client leaves to the caller:
/// `Exists` is read back (size first) and compared by bytes. Used for the
/// objects that are always compared by content: `volume`, keyrings, commits.
pub(crate) fn put_create_equal(
    backend: &Backend,
    key: &ObjectKey,
    body: &[u8],
    lane: Lane,
) -> Result<Landed, AddError> {
    match backend
        .put_create(key, Bytes::copy_from_slice(body), lane)
        .map_err(store)?
    {
        Created::Created => Ok(Landed::Created),
        Created::Exists { size } => {
            if u64::try_from(body.len()).ok() != Some(size) {
                return Ok(Landed::Differs);
            }
            let got = backend.get(key, size).map_err(store)?;
            Ok(if got.body.as_ref() == body {
                Landed::Equal
            } else {
                Landed::Differs
            })
        }
    }
}

/// Steps 1 and 2 for the operation `pf` began (or resumed): the prefix rule,
/// `volume`, `backendadd.after_volume`, the family keyring (none for a `plain`
/// volume), `backendadd.after_keyring`. Idempotent: objects that are there and
/// byte-equal are a resume, anything else refuses. `backend` is scoped to the
/// volume. Returns what a resume found in the prefix.
///
/// # Errors
/// `BucketNotEmpty` for a prefix the rule refuses or a different `volume`,
/// `KeyringConflict`, `Store`, `Local`, `Point`.
pub(crate) fn run_steps_1_2(
    backend: &Backend,
    ports: &Ports,
    pf: &Preflight,
) -> Result<Found, AddError> {
    let tip = ports
        .commits
        .tip()
        .map_err(AddError::Local)?
        .ok_or(AddError::EmptyLocalChain)?;
    let mode = PrefixMode::of(&pf.intent, tip);
    let found = check_prefix(backend, mode)?;
    let key = backend.volume_key(&paths::volume()).map_err(store)?;
    match put_create_equal(backend, &key, pf.volume_bytes(), Lane::Flush)? {
        Landed::Created | Landed::Equal => {}
        Landed::Differs => return Err(not_empty("volume")),
    }
    point!(ports.points, "backendadd.after_volume")?;

    let family = pf.family();
    if pf.crypto_mode() != CryptoMode::Plain {
        let bytes = local::keyring_bytes(&*ports.dir, &family)?;
        let key = backend.keyring_key(&family).map_err(store)?;
        match put_create_equal(backend, &key, &bytes, Lane::Flush)? {
            Landed::Created | Landed::Equal => {}
            Landed::Differs => return Err(AddError::KeyringConflict),
        }
    }
    point!(ports.points, "backendadd.after_keyring")?;
    Ok(found)
}
