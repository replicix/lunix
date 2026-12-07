//! The state of the model: the bucket, the owners and the ghost variables the
//! invariants need.
//!
//! Every type is `Copy` and small: the checker clones a state per transition
//! and hashes it per state. Arrays are sized by the maxima below; a
//! [`Params`](crate::Params) value picks the bounds of one run. Indices are
//! `u8` and are widened with `usize::from` at the one place they index an
//! array; every index is below its array's maximum by construction of the
//! action enumeration, so the indexing cannot panic in a checked run.

/// Most owners any configuration uses.
pub const MAXO: usize = 3;
/// Most commit slots any configuration uses (at most 8: `cdel` is a `u8`).
pub const MAXS: usize = 6;

/// A commit's kind. CONFIG is folded into EPOCH: both are control commits
/// that `adopt` takes from the bucket and that carry no object names.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Kind {
    /// A FULL cut: names the whole live set (the map is abstracted as a set).
    Full,
    /// An EPOCH commit: the first commit of a tenure.
    Epoch,
}

/// A commit, bucket side or local. Two commits at one slot are the same
/// commit exactly when they are equal (a tenure never seals a slot twice).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Commit {
    /// FULL or EPOCH.
    pub kind: Kind,
    /// The lease epoch the commit was sealed with (at least 1).
    pub epoch: u8,
    /// The owner that sealed it.
    pub owner: u8,
    /// Object ids the commit names (bit `id`); empty for EPOCH.
    pub names: u16,
    /// The write-sequence cut: one above the newest FULL below it.
    pub cut: u8,
}

/// The lease object, with the ETag counter that models `If-Match`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Lease {
    /// Its epoch.
    pub epoch: u8,
    /// Its owner.
    pub owner: u8,
    /// `deadline` on the writer's wall clock.
    pub deadline: i8,
    /// Released by a graceful detach.
    pub released: bool,
    /// Bumped by every successful write.
    pub etag: u8,
}

/// Where an owner is in its attach.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Phase {
    /// Not attached: never started, detached, or restarted.
    Idle,
    /// Lease taken, reconcile and EPOCH commit pending.
    Claiming,
    /// Own EPOCH confirmed in the bucket and local: writes admitted.
    Live,
    /// No renewal by `valid_until`: writes park, renewal keeps trying.
    Fencing,
    /// Terminal for this attach.
    Fenced,
    /// The process is gone; requests it sent may still land.
    Dead,
}

/// One owner (a daemon on a host) with its persistent and volatile state.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Owner {
    /// Attach phase.
    pub phase: Phase,
    /// A paused owner takes no step; its requests may still land.
    pub paused: bool,
    /// Lease epoch of this attach (0 when none).
    pub epoch: u8,
    /// ETag of the lease as of this owner's last successful write.
    pub etag: u8,
    /// End of validity on the owner's monotonic clock (the tick).
    pub vu: i8,
    /// Persisted before each lease CAS: the epoch of the last one (the local
    /// proof of the same-host reclaim).
    pub lease_own: u8,
    /// The epoch of an acquire whose response was lost and that the process
    /// can still read back (0 none; `Params::lost_resp`).
    pub acq_lost: u8,
    /// The tick that acquire was sent at.
    pub acq_t: i8,
    /// Local commit chain by slot; `None` below an adopted window.
    pub lchain: [Option<Commit>; MAXS],
    /// Length of the local chain.
    pub ltip: u8,
    /// Slots below this are confirmed on the bucket (the verified tip).
    pub pubtip: u8,
    /// Slots at or above this are pinned `Unpublished`.
    pub pin: u8,
    /// The rollback floor (a count of slots).
    pub floor: u8,
    /// Highest epoch seen in a verified chain (`pins.max_epoch`).
    pub pin_epoch: u8,
    /// Segments with a local copy.
    pub local: u16,
    /// The one evicted segment the index still knows (id plus 1; 0 none).
    pub ev: u8,
    /// Persisted condemned flags.
    pub condemned: u16,
    /// Found live by a mark of the current tenure.
    pub marked_live: u16,
    /// Next object number of the current epoch.
    pub alloc: u8,
    /// Journal records not yet cut.
    pub jdirty: bool,
    /// Attach reconcile done for this tenure.
    pub reconciled: bool,
    /// Own EPOCH confirmed in the bucket and local.
    pub epoch_conf: bool,
    /// EPOCH created on the bucket at this slot, not yet installed locally.
    pub ep_slot: Option<u8>,
    /// The slot of the publisher's commit PUT in flight.
    pub pinf: Option<u8>,
    /// The collector's DELETE in flight (segment id).
    pub ginf: Option<u8>,
    /// The epoch of the tenure that sent that DELETE.
    pub ginf_ep: u8,
    /// Lease renewals so far in this tenure.
    pub renews: u8,
    /// Local FULLs cut so far in this tenure.
    pub cuts: u8,
    /// The commit PUT of a dead process or a past attach, still in flight:
    /// its slot and bytes (`Params::procs`). It lands unseen.
    pub zp: Option<(u8, Commit)>,
    /// The DELETE of a dead process or a past attach, still in flight.
    pub zginf: Option<u8>,
    /// The epoch of the tenure that sent that DELETE.
    pub zginf_ep: u8,
    /// A commit-object DELETE in flight (the slot; `Params::cdel_flight`).
    pub cinf: Option<u8>,
    /// Per-owner coverage bits (`COVO_*`, only with `Params::track`).
    pub cov: u8,
}

impl Owner {
    /// An owner that never ran.
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            paused: false,
            epoch: 0,
            etag: 0,
            vu: 0,
            lease_own: 0,
            acq_lost: 0,
            acq_t: 0,
            lchain: [None; MAXS],
            ltip: 0,
            pubtip: 0,
            pin: 0,
            floor: 0,
            pin_epoch: 0,
            local: 0,
            ev: 0,
            condemned: 0,
            marked_live: 0,
            alloc: 0,
            jdirty: false,
            reconciled: false,
            epoch_conf: false,
            ep_slot: None,
            pinf: None,
            ginf: None,
            ginf_ep: 0,
            renews: 0,
            cuts: 0,
            zp: None,
            zginf: None,
            zginf_ep: 0,
            cinf: None,
            cov: 0,
        }
    }

    /// The attach ends and its process goes on (a restart, a detach, a
    /// release): the requests it sent become requests of a past process, which
    /// land unseen. A request of an older past process still in flight is
    /// dropped (a request that never applies is one of the behaviours of the
    /// network).
    pub fn retire_requests(&mut self) {
        if let Some(sl) = self.pinf.take() {
            self.zp = slot(&self.lchain, sl).map(|c| (sl, c));
        }
        if let Some(id) = self.ginf.take() {
            self.zginf = Some(id);
            self.zginf_ep = self.ginf_ep;
        }
        self.ginf_ep = 0;
    }

    /// True while the process runs and is not paused.
    pub fn runs(&self) -> bool {
        !self.paused && matches!(self.phase, Phase::Claiming | Phase::Live | Phase::Fencing)
    }

    /// Drops everything volatile (process end or detach); the persisted
    /// state, the clock offset and the requests in flight stay.
    pub fn reset_volatile(&mut self) {
        self.phase = Phase::Idle;
        self.paused = false;
        self.epoch = 0;
        self.etag = 0;
        self.vu = 0;
        self.marked_live = 0;
        self.alloc = 0;
        self.reconciled = false;
        self.epoch_conf = false;
        self.ep_slot = None;
        self.acq_lost = 0;
        self.acq_t = 0;
    }
}

impl Default for Owner {
    fn default() -> Self {
        Self::new()
    }
}

/// The bucket.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Bucket {
    /// The lease object.
    pub lease: Option<Lease>,
    /// Every commit ever created, by slot (history: a deleted commit stays
    /// here and is hidden by `cdel`).
    pub commits: [Option<Commit>; MAXS],
    /// Bit `i`: the commit object at slot `i` was deleted.
    pub cdel: u8,
    /// Objects present.
    pub objs: u16,
}

/// Ghost variables: they record history the invariants need and never feed a
/// guard.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Ghost {
    /// A create-only PUT overwrote an occupied slot.
    pub i1_viol: bool,
    /// A DELETE was sent for a segment an unpublished local commit of the
    /// sender names.
    pub i8_viol: bool,
    /// A DELETE landed (coverage).
    pub del_landed: bool,
    /// A DELETE was sent outside the depth rule (not `Live`, or past
    /// `valid_until` minus the margin).
    pub late_del: bool,
    /// A set-aside dropped local commits while no other owner had written
    /// above the common prefix.
    pub honest_loss: bool,
    /// A reconcile ended with a local chain that is not prefix-related to
    /// the bucket's.
    pub rec_viol: bool,
    /// A backlog commit of an earlier epoch was published under the new
    /// lease (non-vacuity of L3).
    pub backlog_pub: bool,
    /// An action other than `Reconcile` used the chain, index or roots of an
    /// owner that has not reconciled (I12).
    pub i12_viol: bool,
    /// A reconcile completed against a bucket tip below the owner's
    /// rollback floor (I9, the rollback half).
    pub rollback_att: bool,
    /// Crashes so far (bounded by `Params::crash_max`).
    pub crashes: u8,
    /// Times the lease object was deleted (`Params::lease_gone`).
    pub lease_dels: u8,
    /// The lease was deleted while a tenure was valid (I5's premise is void).
    pub lease_gone_live: bool,
    /// Coverage bits (only with `Params::track`).
    pub cases: u8,
    /// More coverage bits (`COV_*`, only with `Params::track`).
    pub cov2: u8,
    /// More coverage bits (`COV3_*`, only with `Params::track`).
    pub cov3: u8,
    /// Owners whose own EPOCH was confirmed (only with `Params::track`).
    pub epoch_owners: u8,
}

/// The whole state.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct State {
    /// The global tick.
    pub t: i8,
    /// The owners (only the first `Params::owners` are used).
    pub owners: [Owner; MAXO],
    /// The bucket.
    pub bucket: Bucket,
    /// Ghosts.
    pub ghost: Ghost,
}

/// A time in the past that no comparison can tell from any other.
pub const EXPIRED: i8 = -64;

/// Coverage bit of `cov2`: a request landed after a higher EPOCH.
pub const COV_LATE_LANDING: u8 = 1;
/// Coverage bit of `cov2`: a request of a crashed process landed after its
/// restart.
pub const COV_CRASH_PINF_LANDED: u8 = 2;

/// Coverage bit of `cov2`: a request of a dead process (a past attach) landed
/// after the restarted owner's own EPOCH is on the bucket (`Params::procs`).
pub const COV_ZOMBIE_PUT_AFTER_EPOCH: u8 = 4;
/// Coverage bit of `cov2`: a DELETE of a dead process landed after the
/// restarted owner's own EPOCH is on the bucket.
pub const COV_ZOMBIE_GC_AFTER_EPOCH: u8 = 8;
/// Coverage bit of `cov2`: two owners had a commit PUT in flight at once.
pub const COV_TWO_PUTS: u8 = 16;
/// Coverage bit of `cov2`: a DELETE sent while another owner's was in flight.
pub const COV_TWO_DELETES: u8 = 32;
/// Coverage bit of `cov2`: an eviction of a segment the bucket no longer has.
pub const COV_EVICT_ABSENT: u8 = 64;
/// Coverage bit of `cov2`: a dedup hit on an evicted segment.
pub const COV_DEDUP_EVICTED: u8 = 128;

/// Coverage bit of `cov3`: an EPOCH response was lost.
pub const COV3_EPOCH_LOST: u8 = 1;
/// Coverage bit of `cov3`: a lost EPOCH response was resolved by a 412 whose
/// occupant is byte-equal.
pub const COV3_EPOCH_EQUAL: u8 = 2;
/// Coverage bit of `cov3`: an acquire response was lost.
pub const COV3_ACQ_LOST: u8 = 4;
/// Coverage bit of `cov3`: a lost acquire was followed by a reclaim.
pub const COV3_ACQ_RECLAIM: u8 = 8;
/// Coverage bit of `cov3`: a renewal response was lost.
pub const COV3_RENEW_LOST: u8 = 16;
/// Coverage bit of `cov3`: a commit delete landed after its sender's validity
/// ended.
pub const COV3_CDEL_LATE: u8 = 32;
/// Coverage bit of `cov3`: a commit delete skipped the newest EPOCH (G13).
pub const COV3_CDEL_KEEPS_EPOCH: u8 = 64;
/// Coverage bit of `cov3`: a reconcile ran against a stale bucket tip and
/// attached.
pub const COV3_STALE_ATTACH: u8 = 128;

/// Per-owner coverage bit: the acquire response was lost.
pub const COVO_ACQ_LOST: u8 = 1;
/// Per-owner coverage bit: the owner detached from `Fenced`.
pub const COVO_FENCED_DETACH: u8 = 2;
/// Per-owner coverage bit: a lease was deleted, then this owner acquired.
pub const COVO_AFTER_LEASE_GONE: u8 = 4;
/// Per-owner coverage bit: a lost acquire was read back (same epoch).
pub const COVO_READBACK: u8 = 8;

/// Coverage bit: reconcile case (a).
pub const CASE_A: u8 = 1;
/// Coverage bit: reconcile case (b).
pub const CASE_B: u8 = 2;
/// Coverage bit: reconcile case (c).
pub const CASE_C: u8 = 4;
/// Coverage bit: reconcile case (d).
pub const CASE_D: u8 = 8;
/// Coverage bit: reconcile case (e).
pub const CASE_E: u8 = 16;
/// Coverage bit: a lease taken after a release.
pub const TOOK_RELEASED: u8 = 32;
/// Coverage bit: a lease taken after its expiry.
pub const TOOK_EXPIRED: u8 = 64;
/// Coverage bit: a lease taken by `Steal`.
pub const TOOK_STOLEN: u8 = 128;

impl State {
    /// Forgets what no future step can read, so that equivalent states are
    /// one state: the volatile fields of an owner that is not attached, the
    /// epoch of a DELETE that is not in flight, the deadline of a released
    /// lease.
    ///
    /// Time is only ever compared with `>=`/`<` against a fixed reference,
    /// so once a validity end or a deadline is far enough in the past that
    /// every comparison of every later tick gives the same answer, its exact
    /// value is replaced by `EXPIRED`.
    pub fn normalise(&mut self, grace: i8, skew: i8) {
        let t = self.t;
        let objs = self.bucket.objs;
        for w in &mut self.owners {
            if w.vu != EXPIRED && t > w.vu + grace && w.phase != Phase::Idle {
                w.vu = EXPIRED;
            }
            if w.phase != Phase::Idle {
                w.acq_lost = 0;
                w.acq_t = 0;
            }
            if !matches!(w.phase, Phase::Claiming | Phase::Live | Phase::Fencing) {
                w.vu = 0;
                w.etag = 0;
                w.epoch = 0;
                w.alloc = 0;
                w.renews = 0;
                w.cuts = 0;
                w.reconciled = false;
                w.epoch_conf = false;
                w.ep_slot = None;
                w.marked_live = 0;
            }
            if w.ginf.is_none() {
                w.ginf_ep = 0;
            }
            if w.zginf.is_none() {
                w.zginf_ep = 0;
            }
            // A flag on a segment that is neither known nor in the bucket can
            // never be read again (a segment id is never allocated twice).
            let known = w.local
                | if w.ev > 0 {
                    1u16 << u32::from(w.ev - 1)
                } else {
                    0
                };
            w.condemned &= known | objs;
            w.marked_live &= known;
        }
        if let Some(l) = self.bucket.lease.as_mut() {
            if l.released || t - skew >= l.deadline + skew {
                l.deadline = EXPIRED;
            }
        }
    }

    /// The initial state: nobody attached, nothing in the bucket.
    pub fn initial() -> Self {
        Self {
            t: 0,
            owners: [Owner::new(); MAXO],
            bucket: Bucket {
                lease: None,
                commits: [None; MAXS],
                cdel: 0,
                objs: 0,
            },
            ghost: Ghost {
                i1_viol: false,
                i8_viol: false,
                del_landed: false,
                late_del: false,
                honest_loss: false,
                rec_viol: false,
                backlog_pub: false,
                i12_viol: false,
                rollback_att: false,
                crashes: 0,
                lease_dels: 0,
                lease_gone_live: false,
                cases: 0,
                cov2: 0,
                cov3: 0,
                epoch_owners: 0,
            },
        }
    }

    /// Owner `o`.
    pub fn ow(&self, o: u8) -> &Owner {
        &self.owners[usize::from(o)]
    }

    /// The bucket commit at slot `i` as a reader sees it (a deleted commit
    /// is absent).
    pub fn bview(&self, i: u8) -> Option<Commit> {
        if self.bucket.cdel & (1u8 << i) != 0 {
            None
        } else {
            self.bucket.commits.get(usize::from(i)).copied().flatten()
        }
    }

    /// One above the highest slot ever written.
    pub fn btip(&self) -> u8 {
        let mut tip = 0;
        for (i, c) in (0u8..).zip(self.bucket.commits.iter()) {
            if c.is_some() {
                tip = i + 1;
            }
        }
        tip
    }

    /// The slot of the newest FULL on the bucket (the `chain_floor` of the
    /// tip with `retain_last = 1`); 0 when there is none.
    pub fn bf(&self) -> u8 {
        newest_full(&self.bucket.commits, MAXS_U8).map_or(0, |(i, _)| i)
    }

    /// The slot of the newest EPOCH commit on the bucket (the model's
    /// stand-in for the newest CONFIG, G13).
    pub fn newest_epoch(&self) -> Option<u8> {
        (0..MAXS_U8).rev().find(|&i| {
            self.bucket
                .commits
                .get(usize::from(i))
                .copied()
                .flatten()
                .is_some_and(|c| c.kind == Kind::Epoch)
        })
    }

    /// Epoch of the highest commit on the bucket (0 when empty).
    pub fn chain_epoch(&self) -> u8 {
        self.bucket
            .commits
            .iter()
            .flatten()
            .map(|c| c.epoch)
            .max()
            .unwrap_or(0)
    }

    /// True when the owner's local slot `i` agrees with the bucket's (a
    /// bucket slot deleted since is taken as verified earlier).
    pub fn agrees(&self, w: &Owner, i: u8) -> bool {
        let local = slot(&w.lchain, i);
        match self.bucket.commits.get(usize::from(i)).copied().flatten() {
            Some(b) => {
                if self.bucket.cdel & (1u8 << i) != 0 {
                    true
                } else {
                    local == Some(b)
                }
            }
            None => false,
        }
    }

    /// Leading slots of the local chain that agree with the bucket.
    pub fn agree_len(&self, w: &Owner) -> u8 {
        let mut n = 0;
        while n < w.ltip && self.agrees(w, n) {
            n += 1;
        }
        n
    }
}

/// `MAXS` as a `u8`.
pub const MAXS_U8: u8 = 6;

/// The commit at slot `i` of a chain.
pub fn slot(chain: &[Option<Commit>; MAXS], i: u8) -> Option<Commit> {
    chain.get(usize::from(i)).copied().flatten()
}

/// The newest FULL at a slot below `upto`, with its slot.
pub fn newest_full(chain: &[Option<Commit>; MAXS], upto: u8) -> Option<(u8, Commit)> {
    (0..upto).rev().find_map(|i| match slot(chain, i) {
        Some(c) if c.kind == Kind::Full => Some((i, c)),
        _ => None,
    })
}

/// The bit of id `i`.
pub fn bit(i: u8) -> u16 {
    1u16 << u32::from(i)
}

/// The union of the names of the FULLs at slots in `from..to`.
pub fn names_in(chain: &[Option<Commit>; MAXS], from: u8, to: u8) -> u16 {
    (from..to).fold(0, |acc, i| match slot(chain, i) {
        Some(c) if c.kind == Kind::Full => acc | c.names,
        _ => acc,
    })
}
