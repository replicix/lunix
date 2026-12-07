//! The op log and the request counters.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use object_store::GetRange;

use crate::script::OpKind;

/// How an operation ended, as the caller saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// Success.
    Ok,
    /// An HTTP status the store (an injected fault or a provider preset)
    /// answered; the operation may still have taken effect (`applied`).
    Status(u16),
    /// The caller saw a timeout; the operation may have taken effect.
    Timeout,
    /// The handle was dead or died at a crash point.
    Dead,
    /// The inner store refused it (a lost conditional write, a missing key);
    /// the `object_store` error variant.
    Rejected(&'static str),
    /// The caller's future was dropped before the answer. A mutation that was
    /// already sent still lands (`applied` says whether it did).
    Dropped,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Ok => write!(f, "ok"),
            Outcome::Status(s) => write!(f, "status={s}"),
            Outcome::Timeout => write!(f, "timeout"),
            Outcome::Dead => write!(f, "dead"),
            Outcome::Rejected(v) => write!(f, "rejected={v}"),
            Outcome::Dropped => write!(f, "dropped"),
        }
    }
}

/// One request, in the bucket's total order. `n` counts requests in the order
/// they started (dead handles issue none); `applied_seq` counts the mutations
/// in the order they took effect, so "no commit PUT applied before every object
/// it names" is a comparison of `applied_seq` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpRecord {
    pub n: u64,
    pub handle: Arc<str>,
    pub kind: OpKind,
    /// The key (the destination of a copy; the prefix of a list, empty for none).
    pub key: String,
    pub range: Option<GetRange>,
    pub outcome: Outcome,
    /// The operation took effect on the bucket (even if the caller saw an error).
    pub applied: bool,
    pub applied_seq: Option<u64>,
    /// Bucket clock at the landing (not shifted by the handle's offset).
    pub t_applied: Option<Duration>,
    /// A batch DELETE: the keys it deleted, in order; their sequence numbers
    /// are `applied_seq..applied_seq + len`. Empty for every other kind.
    pub applied_keys: Vec<String>,
    /// Handle clock (bucket clock plus the handle's offset).
    pub t_start: Duration,
    pub t_end: Duration,
    /// Payload bytes sent plus object bytes returned.
    pub bytes: u64,
}

impl fmt::Display for OpRecord {
    /// One canonical line, byte-identical for a replayed run.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {} {:?} {:?} {} applied={} seq={:?} at={:?} keys={} t={}..{}ns bytes={}",
            self.n,
            self.handle,
            self.kind.as_str(),
            self.key,
            self.range,
            self.outcome,
            self.applied,
            self.applied_seq,
            self.t_applied.map(|t| t.as_nanos()),
            self.applied_keys.len(),
            self.t_start.as_nanos(),
            self.t_end.as_nanos(),
            self.bytes
        )
    }
}

/// Request counts per kind and the bytes moved (for the request-count reports).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counters {
    requests: BTreeMap<OpKind, u64>,
    /// Payload bytes of PUTs and parts, counted when the request starts.
    pub bytes_up: u64,
    /// Object bytes of successful GETs.
    pub bytes_down: u64,
}

impl Counters {
    /// Requests of `kind`, failed ones included.
    pub fn count(&self, kind: OpKind) -> u64 {
        self.requests.get(&kind).copied().unwrap_or(0)
    }

    /// All requests.
    pub fn total(&self) -> u64 {
        self.requests.values().sum()
    }

    pub(crate) fn start(&mut self, kind: OpKind, up: u64) {
        let n = self.requests.entry(kind).or_default();
        *n = n.saturating_add(1);
        self.bytes_up = self.bytes_up.saturating_add(up);
    }

    pub(crate) fn down(&mut self, bytes: u64) {
        self.bytes_down = self.bytes_down.saturating_add(bytes);
    }
}

/// A parked op ([`crate::Fault::Hold`], `hold_all`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldOp {
    /// The op's `n`, the id `release` takes.
    pub id: u64,
    pub handle: Arc<str>,
    pub kind: OpKind,
    pub key: String,
}
