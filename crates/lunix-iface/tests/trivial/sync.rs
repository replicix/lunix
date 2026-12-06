//! A minimal in-memory `ControlCommits` for the contract suite: a commit store
//! that survives a restart, a toy codec (a keyed-hash "MAC" over fixed
//! fields) and the rule of the trait docs, decided from the bytes and the
//! stored chain only.

use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use lunix_format::{CommitSeq, Epoch};
use lunix_iface::contract::sync::{ControlFixture, Foreign};
use lunix_iface::sync::{ControlCommits, ControlKind, SealedControl};
use lunix_iface::{Error, Result};

use super::lock;

const KIND_FULL: u8 = 1;
const KIND_EPOCH: u8 = 3;
const KIND_CONFIG: u8 = 4;
const BASE_SEQ: u64 = 4;
const BASE_EPOCH: u64 = 2;
const LEASE_EPOCH: u64 = 3;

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
}

impl Store {
    fn tip(&self) -> u64 {
        *self.commits.keys().next_back().expect("a base commit")
    }
}

pub struct TControl {
    store: Arc<Mutex<Store>>,
    nonce: Mutex<u64>,
}

impl TControl {
    pub fn new() -> Self {
        let mut store = Store::default();
        store.commits.insert(
            BASE_SEQ,
            build(KIND_FULL, BASE_SEQ, BASE_EPOCH, BASE_SEQ - 1, 0, 0),
        );
        Self::over(Arc::new(Mutex::new(store)))
    }

    fn over(store: Arc<Mutex<Store>>) -> Self {
        Self {
            store,
            nonce: Mutex::new(0),
        }
    }

    fn tip_hash(store: &Store) -> u64 {
        object_hash(store.commits.get(&store.tip()).expect("tip bytes"))
    }

    /// The rule of the trait docs; `adopt` relaxes only step 5.
    fn check(&self, store: &Store, seq: CommitSeq, bytes: &[u8], adopt: bool) -> Result<()> {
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
        if p.parent_seq != store.tip() || p.parent_hash != Self::tip_hash(store) {
            return Err(refused("not a child of the local tip"));
        }
        let parent_epoch = open(store.tip(), &store.commits[&store.tip()])
            .expect("the stored tip opens")
            .epoch;
        let epoch_ok = if adopt {
            parent_epoch <= p.epoch && p.epoch <= LEASE_EPOCH
        } else {
            p.epoch == LEASE_EPOCH
        };
        if !epoch_ok {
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
    fn seal(&self, kind: ControlKind) -> Result<SealedControl> {
        let store = lock(&self.store);
        if kind.slot().0 != store.tip() + 1 || kind.epoch() != Epoch(LEASE_EPOCH) {
            return Err(Error::Invalid {
                why: "slot or epoch is not this attach's",
            });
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
            LEASE_EPOCH,
            store.tip(),
            Self::tip_hash(&store),
            *nonce,
        );
        Ok(SealedControl::new(kind.slot(), bytes))
    }

    fn install(&self, sealed: &SealedControl) -> Result<CommitSeq> {
        let mut store = lock(&self.store);
        self.check(&store, sealed.seq(), sealed.bytes(), false)?;
        Ok(Self::write(&mut store, sealed.seq(), sealed.bytes()))
    }

    fn adopt(&self, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        let mut store = lock(&self.store);
        self.check(&store, seq, bytes, true)?;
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
        Epoch(LEASE_EPOCH)
    }

    fn kind_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind {
        ControlKind::Epoch {
            slot,
            epoch,
            authority: None,
        }
    }

    fn reopen(&mut self) {
        *self = Self::over(Arc::clone(&self.store));
    }

    fn foreign(&self, which: Foreign, slot: CommitSeq) -> Vec<u8> {
        let store = lock(&self.store);
        let (tip, hash) = (store.tip(), Self::tip_hash(&store));
        let mk = |kind, seq, epoch, ph| build(kind, seq, epoch, tip, ph, 99);
        match which {
            Foreign::HigherEpoch => mk(KIND_EPOCH, slot.0, LEASE_EPOCH + 1, hash),
            Foreign::LowerEpoch => mk(KIND_EPOCH, slot.0, LEASE_EPOCH - 1, hash),
            Foreign::WrongParent => mk(KIND_EPOCH, slot.0, LEASE_EPOCH, hash + 1),
            Foreign::WrongSlot => mk(KIND_EPOCH, slot.0 + 1, LEASE_EPOCH, hash),
            Foreign::Full => mk(KIND_FULL, slot.0, LEASE_EPOCH, hash),
            Foreign::BadMac => {
                let mut b = mk(KIND_EPOCH, slot.0, LEASE_EPOCH, hash);
                let last = b.len() - 1;
                b[last] ^= 1;
                b
            }
        }
    }
}
