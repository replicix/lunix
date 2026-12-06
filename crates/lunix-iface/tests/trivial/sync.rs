//! A minimal in-memory `ControlCommits` for the contract suite.

use std::sync::Mutex;

use lunix_format::CommitSeq;
use lunix_iface::contract::sync::ControlFixture;
use lunix_iface::sync::{ControlCommits, ControlKind, SealedControl};
use lunix_iface::{Error, Result};

use super::lock;

pub struct TControl {
    tip: Mutex<CommitSeq>,
}

impl TControl {
    pub fn new() -> Self {
        Self {
            tip: Mutex::new(CommitSeq(4)),
        }
    }

    fn bytes_for(seq: CommitSeq) -> Vec<u8> {
        let mut b = b"sealed-by-engine".to_vec();
        b.extend_from_slice(&seq.0.to_be_bytes());
        b
    }
}

impl ControlCommits for TControl {
    fn seal(&self, kind: ControlKind) -> Result<SealedControl> {
        let tip = *lock(&self.tip);
        if kind.slot() != tip.next()? {
            return Err(Error::Invalid {
                why: "slot is not the tip plus 1",
            });
        }
        Ok(SealedControl::new(
            kind.slot(),
            Self::bytes_for(kind.slot()),
        ))
    }

    fn install(&self, sealed: &SealedControl) -> Result<CommitSeq> {
        let mut tip = lock(&self.tip);
        if sealed.bytes() != Self::bytes_for(sealed.seq()).as_slice() {
            return Err(Error::Refused {
                why: "bytes were not sealed by this engine",
            });
        }
        if sealed.seq() != tip.next()? {
            return Err(Error::Invalid {
                why: "slot is not the tip plus 1",
            });
        }
        *tip = sealed.seq();
        Ok(*tip)
    }
}

impl ControlFixture for TControl {
    type Commits = TControl;

    fn commits(&self) -> &TControl {
        self
    }

    fn local_tip(&self) -> CommitSeq {
        *lock(&self.tip)
    }

    fn next_kind(&self) -> ControlKind {
        ControlKind::Epoch {
            slot: CommitSeq(self.local_tip().0 + 1),
            authority: None,
        }
    }

    fn foreign_bytes(&self) -> Vec<u8> {
        b"someone-elses-commit".to_vec()
    }
}
