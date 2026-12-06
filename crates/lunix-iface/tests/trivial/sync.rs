//! A minimal in-memory `ControlCommits` for the contract suite: a commit store
//! that survives a restart, a toy codec (a keyed-hash "MAC" over fixed
//! fields) and the rules of the trait docs.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use lunix_format::{CommitSeq, Epoch};
use lunix_iface::contract::sync::{ControlFixture, Foreign};
use lunix_iface::sync::{ConfigSpec, ControlCommits, ControlHold, ControlKind, SealedControl};
use lunix_iface::{Error, Result};

use super::lock;

const KIND_FULL: u8 = 1;
const KIND_DELTA: u8 = 2;
const KIND_EPOCH: u8 = 3;
const KIND_CONFIG: u8 = 4;
const KIND_TRANSFER: u8 = 5;
const BASE_SEQ: u64 = 4;
const BASE_EPOCH: u64 = 2;
const FIRST_LEASE: u64 = 3;

fn mac(body: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    b"volume keys".hash(&mut h);
    body.hash(&mut h);
    h.finish()
}

fn object_hash(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

struct Parsed {
    kind: u8,
    epoch: u64,
    parent_seq: u64,
    parent_hash: u64,
}

fn build(kind: u8, seq: u64, epoch: u64, parent_seq: u64, parent_hash: u64, nonce: u64) -> Vec<u8> {
    let mut b = vec![kind];
    for v in [seq, epoch, parent_seq, parent_hash, nonce] {
        b.extend_from_slice(&v.to_be_bytes());
    }
    let m = mac(&b);
    b.extend_from_slice(&m.to_be_bytes());
    b
}

/// The codec's `open_commit`: the MAC verifies and the body's seq is `seq`.
fn open(seq: u64, bytes: &[u8]) -> Option<Parsed> {
    if bytes.len() != 49 {
        return None;
    }
    let (body, tag) = bytes.split_at(41);
    if mac(body).to_be_bytes().as_slice() != tag {
        return None;
    }
    let num =
        |i: usize| u64::from_be_bytes(body[1 + 8 * i..9 + 8 * i].try_into().expect("8 bytes"));
    if num(0) != seq {
        return None;
    }
    Some(Parsed {
        kind: body[0],
        epoch: num(1),
        parent_seq: num(2),
        parent_hash: num(3),
    })
}

#[derive(Default)]
struct Store {
    commits: BTreeMap<u64, Vec<u8>>,
    held: bool,
}

impl Store {
    fn tip(&self) -> u64 {
        *self.commits.keys().next_back().expect("a base commit")
    }

    fn tip_hash(&self) -> u64 {
        object_hash(&self.commits[&self.tip()])
    }

    fn tip_epoch(&self) -> u64 {
        open(self.tip(), &self.commits[&self.tip()])
            .expect("the stored tip opens")
            .epoch
    }

    fn has_epoch_of(&self, epoch: u64) -> bool {
        self.commits
            .iter()
            .any(|(s, b)| open(*s, b).is_some_and(|p| p.kind == KIND_EPOCH && p.epoch == epoch))
    }
}

struct HoldGuard(Arc<Mutex<Store>>);

impl Drop for HoldGuard {
    fn drop(&mut self) {
        lock(&self.0).held = false;
    }
}

pub struct TControl {
    store: Arc<Mutex<Store>>,
    lease: u64,
    nonce: Mutex<u64>,
    sealed: Mutex<HashSet<u64>>,
}

impl TControl {
    pub fn new() -> Self {
        let mut store = Store::default();
        store.commits.insert(
            BASE_SEQ,
            build(KIND_FULL, BASE_SEQ, BASE_EPOCH, BASE_SEQ - 1, 0, 0),
        );
        Self::over(Arc::new(Mutex::new(store)), FIRST_LEASE)
    }

    fn over(store: Arc<Mutex<Store>>, lease: u64) -> Self {
        Self {
            store,
            lease,
            nonce: Mutex::new(0),
            sealed: Mutex::new(HashSet::new()),
        }
    }

    /// Steps shared by `install` and `adopt`; `epoch_ok` is step 5.
    fn check(
        store: &Store,
        seq: CommitSeq,
        bytes: &[u8],
        epoch_ok: impl Fn(u64, u64) -> bool,
    ) -> Result<()> {
        if seq.0 != store.tip() + 1 {
            return Err(Error::Invalid {
                why: "slot is not the tip plus 1",
            });
        }
        let refused = |why| Error::Refused { why };
        let p = open(seq.0, bytes).ok_or(refused("bytes do not open under this volume's keys"))?;
        if p.kind != KIND_EPOCH && p.kind != KIND_CONFIG {
            return Err(refused("not an EPOCH or CONFIG commit"));
        }
        if p.parent_seq != store.tip() || p.parent_hash != store.tip_hash() {
            return Err(refused("not a child of the local tip"));
        }
        if !epoch_ok(store.tip_epoch(), p.epoch) {
            return Err(refused("epoch is not acceptable"));
        }
        Ok(())
    }

    fn write(store: &mut Store, seq: CommitSeq, bytes: &[u8]) -> CommitSeq {
        store.commits.insert(seq.0, bytes.to_vec());
        seq
    }
}

impl ControlCommits for TControl {
    fn hold(&self) -> Result<ControlHold> {
        let mut store = lock(&self.store);
        if store.held {
            return Err(Error::Busy {
                what: "control hold",
            });
        }
        store.held = true;
        Ok(ControlHold::new(HoldGuard(Arc::clone(&self.store))))
    }

    fn seal(&self, _hold: &ControlHold, kind: ControlKind) -> Result<SealedControl> {
        let store = lock(&self.store);
        let invalid = |why| Error::Invalid { why };
        if kind.slot().0 != store.tip() + 1 || kind.epoch() != Epoch(self.lease) {
            return Err(invalid("slot or epoch is not this attach's"));
        }
        if matches!(kind, ControlKind::Config { .. }) && !store.has_epoch_of(self.lease) {
            return Err(invalid("no EPOCH of this tenure below the CONFIG"));
        }
        let mut nonce = lock(&self.nonce);
        *nonce += 1;
        let k = match kind {
            ControlKind::Epoch { .. } => KIND_EPOCH,
            ControlKind::Config { .. } => KIND_CONFIG,
        };
        let bytes = build(
            k,
            kind.slot().0,
            self.lease,
            store.tip(),
            store.tip_hash(),
            *nonce,
        );
        lock(&self.sealed).insert(object_hash(&bytes));
        Ok(SealedControl::new(kind.slot(), bytes))
    }

    fn install(&self, _hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq> {
        let mut store = lock(&self.store);
        let lease = self.lease;
        Self::check(&store, sealed.seq(), sealed.bytes(), |parent, e| {
            parent <= e && e == lease
        })?;
        if !lock(&self.sealed).contains(&object_hash(sealed.bytes())) {
            return Err(Error::Refused {
                why: "bytes were not sealed by this instance",
            });
        }
        Ok(Self::write(&mut store, sealed.seq(), sealed.bytes()))
    }

    fn adopt(&self, _hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        let mut store = lock(&self.store);
        let lease = self.lease;
        Self::check(&store, seq, bytes, |parent, e| parent <= e && e < lease)?;
        Ok(Self::write(&mut store, seq, bytes))
    }
}

impl ControlFixture for TControl {
    type Commits = TControl;

    fn commits(&self) -> &TControl {
        self
    }

    fn local_tip(&self) -> CommitSeq {
        CommitSeq(lock(&self.store).tip())
    }

    fn stored(&self, seq: CommitSeq) -> Option<Vec<u8>> {
        lock(&self.store).commits.get(&seq.0).cloned()
    }

    fn lease_epoch(&self) -> Epoch {
        Epoch(self.lease)
    }

    fn kind_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind {
        ControlKind::Epoch {
            slot,
            epoch,
            authority: None,
        }
    }

    fn config_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind {
        ControlKind::Config {
            slot,
            epoch,
            config: ConfigSpec {
                config_version: 1,
                detached: false,
                authority: "main".to_owned(),
                policy_ver: 0,
                backends: Vec::new(),
                policy: Vec::new(),
            },
        }
    }

    fn reopen(&mut self) {
        lock(&self.store).held = false;
        *self = Self::over(Arc::clone(&self.store), self.lease);
    }

    fn reopen_next_tenure(&mut self) {
        lock(&self.store).held = false;
        *self = Self::over(Arc::clone(&self.store), self.lease + 1);
    }

    fn foreign(&self, which: Foreign, slot: CommitSeq) -> Vec<u8> {
        let store = lock(&self.store);
        let (tip, hash, parent_epoch) = (store.tip(), store.tip_hash(), store.tip_epoch());
        let lease = self.lease;
        let mk = |kind, seq, epoch, ph| build(kind, seq, epoch, tip, ph, 99);
        match which {
            Foreign::HigherEpoch => mk(KIND_EPOCH, slot.0, lease + 1, hash),
            Foreign::SameEpochRival => mk(KIND_EPOCH, slot.0, lease, hash),
            Foreign::LowerEpoch => mk(KIND_EPOCH, slot.0, lease - 1, hash),
            Foreign::BelowParentEpoch => mk(KIND_EPOCH, slot.0, parent_epoch - 1, hash),
            Foreign::WrongParent => mk(KIND_EPOCH, slot.0, lease - 1, hash + 1),
            Foreign::WrongSlot => mk(KIND_EPOCH, slot.0 + 1, lease - 1, hash),
            Foreign::Full => mk(KIND_FULL, slot.0, lease - 1, hash),
            Foreign::Transfer => mk(KIND_TRANSFER, slot.0, lease - 1, hash),
            Foreign::Delta => mk(KIND_DELTA, slot.0, lease - 1, hash),
            Foreign::BadMac => {
                let mut b = mk(KIND_EPOCH, slot.0, lease - 1, hash);
                let last = b.len() - 1;
                b[last] ^= 1;
                b
            }
        }
    }

    fn try_cut(&self) -> bool {
        let mut store = lock(&self.store);
        if store.held {
            return false;
        }
        let seq = store.tip() + 1;
        let b = build(KIND_FULL, seq, self.lease, store.tip(), store.tip_hash(), 7);
        store.commits.insert(seq, b);
        true
    }
}
