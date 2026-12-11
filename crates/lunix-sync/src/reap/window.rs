//! [`PublishRoots`]: the one pin source the wiring gives GC (R17, B3).
//!
//! A remote delete may remove only what no commit the **bucket** still keeps
//! can name. Those commits are the local retained set, the commits not yet
//! published (`Unpublished` pins) and the **authority window**: the FULLs at or
//! below the confirmed authority tip down to the floor GC's own `keep_floor`
//! would keep over them (two levels, G30 and S1 of review 40). Items two and
//! three come from one object so that one read cannot see them at different
//! moments.
//!
//! # R17: pins first, then the tip, then the window
//!
//! The publisher raises the authority tip before it drops a pin (P5,
//! `publish/account.rs`). So a pin that is already gone implies that a tip read
//! **afterwards** covers its commit. Reading the tip first would let a commit
//! published between the two reads fall in neither set. [`PublishRoots::read`]
//! is the only place the three are read and it reads them in that order; the
//! order does not rely on the order of a `Vec` in `PinUnion`.
//!
//! # The window
//!
//! With tip `T`: `F` is the newest FULL at or below `T` and `c1` is its
//! `chain_floor`. The FULLs from `c1` to `T` are read; the floor is the least
//! `chain_floor` any of them records (and `c1`), exactly `mark::keep_floor`
//! applied to that range. Every FULL from the floor to `T` is a root. The
//! commits are read from the local store first and from the bucket if absent,
//! always through the commit codec (commits are authenticated; a commit that
//! does not read or open fails the call and gives no floor: B3). Commits are
//! immutable, so a good read is memoized by seq for the tenure; an error is
//! never memoized.
//!
//! No confirmed authority tip means no window, and no window means no roots:
//! [`PinSource::roots`] answers `Err` (review 45 M1). The tip is set only by the
//! publisher, so before it began (or when `begin` failed) the bucket's FULLs
//! between the two-level floor and the local retained set would not be roots
//! and what only they name could be condemned and deleted. [`PublishRoots::read`]
//! still returns the pins with `window: None` for a caller that wants to see
//! why.
//!
//! A DELTA at or below the tip fails the window with `Unsupported` (S4): GC's
//! `root_set` refuses a pin on a commit that is not a FULL, and a published
//! DELTA names objects that no root would cover once its pin is gone. No DELTA
//! is written today.
//!
//! The local store is read first. That is right only because the attach
//! reconcile sets aside every local commit that differs from the bucket's at or
//! below the adopted tip (N7); `kinds.rs` does not rely on it and reads the
//! bucket.
//!
//! Commits are read below `c1` only down to the floor, and a missing commit in
//! `[floor, T]` is an error here (stricter than GC's local walk, which stops at
//! a hole): the bucket keeps every commit at or above the floor (R9), so a hole
//! means something is wrong and the window must not shrink silently.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use lunix_format::commit::Commit;
use lunix_format::CommitSeq;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, PinKind, PinRoot, PinSource};
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, ErrorKind, Result};

/// What the window needs to know of one commit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Entry {
    /// A FULL and its `chain_floor`.
    Full { chain_floor: CommitSeq },
    /// Any other kind: no root, no floor.
    Other,
}

/// The authority window of one read.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Window {
    /// The authority tip the window was read for.
    pub tip: CommitSeq,
    /// The newest FULL at or below the tip.
    pub newest_full: CommitSeq,
    /// `keep_floor` over the commits `[chain_floor of newest_full, tip]`: the
    /// bucket keeps every commit at or above it.
    pub floor: CommitSeq,
    /// Every FULL from `floor` to `tip`, ascending: the window's roots.
    pub fulls: Vec<CommitSeq>,
}

/// What one [`PublishRoots::read`] saw, in the order it saw it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RootsRead {
    /// The `Unpublished` pins, read first.
    pub pins: Vec<PinRoot>,
    /// The authority tip, read second; `None` before the publisher began.
    pub authority_tip: Option<CommitSeq>,
    /// The window of that tip; `None` without a tip (C6: no window floor).
    pub window: Option<Window>,
}

impl RootsRead {
    /// The roots GC takes: the pins, then one `AuthorityWindow` pin per window
    /// FULL. A FULL both pinned and in the window appears twice; GC treats a
    /// repeated root as one.
    ///
    /// Fails closed: without a window (no authority tip) this is empty, never
    /// the pins alone. A mark takes its roots from `PublishRoots` as a
    /// `PinSource`, not from here (review 46 N10); the pins of a read without a
    /// window are in [`RootsRead::pins`] for diagnosis.
    pub fn roots(&self) -> Vec<PinRoot> {
        let Some(w) = &self.window else {
            return Vec::new();
        };
        let mut out = self.pins.clone();
        out.extend(w.fulls.iter().map(|&seq| PinRoot {
            kind: PinKind::AuthorityWindow,
            name: seq.to_string(),
            commit_seq: seq,
            deadline: None,
        }));
        out
    }
}

#[derive(Default)]
struct Inner {
    /// Good reads only, by seq.
    memo: BTreeMap<u64, Entry>,
    last: Option<RootsRead>,
}

/// The pin source of a volume with a backend (R17).
pub struct PublishRoots {
    pins: Arc<dyn PinSource>,
    auth: Arc<dyn AuthorityState>,
    local: Arc<dyn CommitStore>,
    remote: Arc<dyn CommitStore>,
    codec: Arc<dyn CommitCodec>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for PublishRoots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishRoots").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl PublishRoots {
    /// `pins` is the publisher's handle (its `Unpublished` roots), `auth` the
    /// authority (its tip), `local` the local commit store, `remote` the
    /// bucket's commit store (`RemoteCommitStore`) and `codec` the volume's
    /// commit codec.
    pub fn new(
        pins: Arc<dyn PinSource>,
        auth: Arc<dyn AuthorityState>,
        local: Arc<dyn CommitStore>,
        remote: Arc<dyn CommitStore>,
        codec: Arc<dyn CommitCodec>,
    ) -> Self {
        Self {
            pins,
            auth,
            local,
            remote,
            codec,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Reads the pins, then the authority tip, then the window (R17).
    ///
    /// # Errors
    /// The pin source's error; `NotFound` for a commit of the window that
    /// neither store holds; the codec's error for a commit that does not
    /// authenticate; `Corrupt` when the window has no FULL. Nothing is
    /// remembered of a failed read.
    pub fn read(&self) -> Result<RootsRead> {
        // A failed read leaves no floor behind (S5): `latest()` is the last
        // read that succeeded **after** this point, never an older one.
        lock(&self.inner).last = None;
        // 1. The pins. Their order against the next line is the rule.
        let pins = self.pins.roots()?;
        // 2. The tip, after the pins: a pin that is gone means this covers it.
        let authority_tip = self.auth.authority_tip();
        // 3. The window of that tip.
        let window = match authority_tip {
            Some(tip) => Some(self.window_at(tip)?),
            None => None,
        };
        let read = RootsRead {
            pins,
            authority_tip,
            window,
        };
        lock(&self.inner).last = Some(read.clone());
        Ok(read)
    }

    /// The last [`read`](Self::read) if it succeeded, `None` after one that
    /// failed (each read clears it first). The half takes the commit floor from
    /// the [`RootsRead`] of its own mark's call; this is a convenience, never
    /// an older read's floor.
    pub fn latest(&self) -> Option<RootsRead> {
        lock(&self.inner).last.clone()
    }

    fn window_at(&self, tip: CommitSeq) -> Result<Window> {
        // The newest FULL at or below the tip.
        let mut seq = tip;
        let (newest_full, c1) = loop {
            match self.entry(seq)? {
                Entry::Full { chain_floor } => break (seq, chain_floor),
                Entry::Other => {
                    seq = CommitSeq(seq.0.checked_sub(1).ok_or(Error::Corrupt {
                        what: "authority window",
                        detail: "no FULL commit at or below the authority tip",
                    })?);
                }
            }
        };
        // The level of `keep_floor`: every FULL from c1 to the tip.
        let mut floor = c1;
        let mut fulls = Vec::new();
        for n in c1.0..=tip.0 {
            if let Entry::Full { chain_floor } = self.entry(CommitSeq(n))? {
                fulls.push(CommitSeq(n));
                floor = floor.min(chain_floor);
            }
        }
        // Below c1, down to the floor.
        for n in floor.0..c1.0 {
            if let Entry::Full { .. } = self.entry(CommitSeq(n))? {
                fulls.push(CommitSeq(n));
            }
        }
        fulls.sort();
        fulls.dedup();
        // Nothing below the floor is read again until the floor moves down.
        lock(&self.inner).memo.retain(|&k, _| k >= floor.0);
        Ok(Window {
            tip,
            newest_full,
            floor,
            fulls,
        })
    }

    /// One commit, local first and the bucket if absent; memoized when good.
    fn entry(&self, seq: CommitSeq) -> Result<Entry> {
        if let Some(e) = lock(&self.inner).memo.get(&seq.0) {
            return Ok(*e);
        }
        let bytes = match self.local.get(seq) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => self.remote.get(seq)?,
            Err(e) => return Err(e),
        };
        let entry = match self.codec.open_commit(seq, &bytes)? {
            Commit::Full(f) => Entry::Full {
                chain_floor: f.chain_floor,
            },
            Commit::Delta(_) => {
                return Err(Error::Unsupported {
                    what: "a DELTA commit in the authority window",
                })
            }
            Commit::Epoch(_) | Commit::Config(_) | Commit::Transfer(_) => Entry::Other,
        };
        lock(&self.inner).memo.insert(seq.0, entry);
        Ok(entry)
    }
}

impl PinSource for PublishRoots {
    /// The `Unpublished` pins first, then the window's FULLs. One failing part
    /// fails the call: GC must not run past a root it cannot read. No
    /// confirmed authority tip is a failure too: without a window the mark
    /// would run on the local retained set alone (M1).
    fn roots(&self) -> Result<Vec<PinRoot>> {
        let read = self.read()?;
        if read.window.is_none() {
            lock(&self.inner).last = None;
            return Err(Error::Refused {
                why: "no confirmed authority tip: no window",
            });
        }
        Ok(read.roots())
    }
}
