// SPDX-License-Identifier: MPL-2.0
//! The fault vocabulary: which operations a rule selects, which calls it fires
//! on and what it does (the design and the `Calls` and `Fault` names are from
//! replicix-core `objcas::faulty`, extended).

use std::collections::VecDeque;
use std::time::Duration;

use lunix_iface::clock::Rng;

/// The kind of one request to the bucket. `Get` is a whole-object GET,
/// `GetRange` a ranged one; a `HEAD` is counted apart from both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum OpKind {
    Put,
    Get,
    GetRange,
    Head,
    List,
    Delete,
    /// One `DeleteObjects` request: up to 1000 keys, one request, per-key results.
    DeleteBatch,
    Copy,
    MultipartCreate,
    MultipartPart,
    MultipartComplete,
    MultipartAbort,
}

impl OpKind {
    /// Whether a successful op of this kind changes the bucket.
    pub fn is_mutation(self) -> bool {
        match self {
            OpKind::Put
            | OpKind::Delete
            | OpKind::DeleteBatch
            | OpKind::Copy
            | OpKind::MultipartComplete => true,
            OpKind::Get
            | OpKind::GetRange
            | OpKind::Head
            | OpKind::List
            | OpKind::MultipartCreate
            | OpKind::MultipartPart
            | OpKind::MultipartAbort => false,
        }
    }

    /// A stable lower-case name (op log lines, error messages).
    pub fn as_str(self) -> &'static str {
        match self {
            OpKind::Put => "put",
            OpKind::Get => "get",
            OpKind::GetRange => "get_range",
            OpKind::Head => "head",
            OpKind::List => "list",
            OpKind::Delete => "delete",
            OpKind::DeleteBatch => "delete_batch",
            OpKind::Copy => "copy",
            OpKind::MultipartCreate => "mp_create",
            OpKind::MultipartPart => "mp_part",
            OpKind::MultipartComplete => "mp_complete",
            OpKind::MultipartAbort => "mp_abort",
        }
    }
}

/// Which operations a rule applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Select {
    /// Exactly this kind.
    Kind(OpKind),
    /// `Get` and `GetRange`.
    AnyGet,
    /// `Put`, `MultipartPart` and `MultipartComplete`.
    AnyPut,
    /// Every kind.
    Any,
}

impl From<OpKind> for Select {
    fn from(kind: OpKind) -> Self {
        Select::Kind(kind)
    }
}

impl Select {
    pub(crate) fn matches(self, kind: OpKind) -> bool {
        match self {
            Select::Kind(k) => k == kind,
            Select::AnyGet => matches!(kind, OpKind::Get | OpKind::GetRange),
            Select::AnyPut => matches!(
                kind,
                OpKind::Put | OpKind::MultipartPart | OpKind::MultipartComplete
            ),
            Select::Any => true,
        }
    }
}

/// Which calls (counted per rule, 1-based, over calls whose key contains the
/// rule's pattern) a rule fires on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Calls {
    /// Only the n-th matching call.
    Nth(usize),
    /// The first n matching calls.
    First(usize),
    /// Every matching call.
    Every,
}

impl Calls {
    fn fires(&self, n: usize) -> bool {
        match *self {
            Calls::Nth(k) => n == k,
            Calls::First(k) => n <= k,
            Calls::Every => true,
        }
    }
}

/// A latency distribution, sampled from the handle's seeded generator and
/// slept on tokio's clock (virtual under `tokio::time::pause`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Latency {
    Fixed(Duration),
    /// Uniform over `min..=max`.
    Uniform {
        min: Duration,
        max: Duration,
    },
    /// `slow` with probability `slow_per_mille / 1000`, otherwise `fast`
    /// (the hedging case: 99% 20 ms, 1% 2 s is `slow_per_mille: 10`).
    Mixture {
        fast: Duration,
        slow: Duration,
        slow_per_mille: u16,
    },
}

impl Latency {
    pub(crate) fn sample(&self, rng: &dyn Rng) -> Duration {
        match *self {
            Latency::Fixed(d) => d,
            Latency::Uniform { min, max } => {
                let lo = u64::try_from(min.as_nanos()).unwrap_or(u64::MAX);
                let hi = u64::try_from(max.as_nanos()).unwrap_or(u64::MAX).max(lo);
                let span = hi.saturating_sub(lo).saturating_add(1);
                Duration::from_nanos(lo.saturating_add(rng.next_u64() % span))
            }
            Latency::Mixture {
                fast,
                slow,
                slow_per_mille,
            } => {
                if rng.next_u64() % 1000 < u64::from(slow_per_mille) {
                    slow
                } else {
                    fast
                }
            }
        }
    }
}

/// What a firing rule does. `Latency` and `Hold` add to the first other fault
/// that fires on the same call; every other fault is exclusive (the first
/// firing rule wins, later rules still count the call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fault {
    /// Answer with this HTTP status (409, 412, 500, 503, 403, 404, ...); the
    /// operation does not take effect.
    Status(u16),
    /// [`Fault::Status`] with no error body, so no S3 `<Code>`: what a `HEAD`
    /// refused by S3 returns (a `HEAD` answer has no body).
    Bodiless(u16),
    /// The operation times out without taking effect.
    Timeout,
    /// The operation takes effect, then the caller sees this status.
    AppliedThen(u16),
    /// The operation takes effect, then the caller sees a timeout.
    AppliedThenTimeout,
    /// A mutation whose caller gave up: the caller sees a timeout at once, the
    /// request is still in flight at the server (parked in the hold gate) and
    /// lands on `release`. The timeout, read-back absent, late landing sequence.
    /// On a read it is a timeout.
    LandsLater,
    /// A batch DELETE: the first `k` keys are deleted, then the caller sees a
    /// timeout. On any other request it is `AppliedThenTimeout`.
    AppliedPartial(usize),
    /// GET only: the first `n` bytes as a complete response, the torn read an
    /// emulator serving a file mid-overwrite produces (real S3 GETs are atomic).
    Truncated(usize),
    /// GET and ranged GET: the returned bytes with the byte at `offset`
    /// (counted in the returned bytes, not in the object) xored with `mask`.
    Corrupt { offset: usize, mask: u8 },
    /// Delay the call by a sample of the distribution, then proceed.
    Latency(Latency),
    /// Park the call until the test releases it (the zombie gate), then proceed.
    Hold,
    /// LIST only: the listing as of `ops` mutations ago (at most
    /// [`crate::bucket::UNDO_DEPTH`]).
    StaleList { ops: usize },
    /// Whole-object GET only: the bytes and ETag the key held `back` mutations
    /// of **that key** ago (`back = 1`: the version the newest write replaced;
    /// an object that did not exist then is a 404). A key that is deleted now
    /// is a 404 whatever the history says (the store answers before the fault
    /// is applied).
    /// History is kept for objects of at most
    /// [`crate::STALE_GET_MAX`] bytes and for the last
    /// [`crate::STALE_GET_DEPTH`] mutations of a key (a batch delete is
    /// not recorded); a request beyond it, a ranged GET and a HEAD see the
    /// current object.
    StaleGet { back: usize },
    /// A create whose first response was lost: the PUT lands, the caller sees
    /// the 412 its retry would have got (`AppliedThen(412)`).
    Reject412OnRetry,
    /// 503 `SlowDown` for calls above `rps` per second of the handle's clock.
    Throttle { rps: u32 },
}

/// The named crash points on the bucket side. `CrashAt` marks the handle dead:
/// the daemon died, the bucket keeps its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum CrashPoint {
    /// `s3.put.before_apply`: a PUT, multipart complete or copy that never landed.
    PutBeforeApply,
    /// `s3.put.after_apply`: it landed, its caller never learned.
    PutAfterApply,
    /// `s3.delete.before_apply`.
    DeleteBeforeApply,
    /// `s3.delete.after_apply`.
    DeleteAfterApply,
    /// `s3.list.mid_page`: a LIST that yielded half of its items and died.
    ListMidPage,
}

impl CrashPoint {
    /// The point's name in plans and logs.
    pub fn name(self) -> &'static str {
        match self {
            CrashPoint::PutBeforeApply => "s3.put.before_apply",
            CrashPoint::PutAfterApply => "s3.put.after_apply",
            CrashPoint::DeleteBeforeApply => "s3.delete.before_apply",
            CrashPoint::DeleteAfterApply => "s3.delete.after_apply",
            CrashPoint::ListMidPage => "s3.list.mid_page",
        }
    }
}

/// What a partition does to a request that starts inside its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionMode {
    /// The request never arrives: no effect, the caller times out.
    Before,
    /// An in-flight request that lands: a mutation takes effect, the caller
    /// times out (reads simply time out).
    After,
}

/// A handle's clock is the bucket clock shifted by this much.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockOffset {
    Ahead(Duration),
    Behind(Duration),
}

pub(crate) struct Rule {
    pub(crate) sel: Select,
    pub(crate) pattern: String,
    pub(crate) calls: Calls,
    pub(crate) fault: Fault,
    seen: usize,
    /// Start times (handle clock) of calls a `Throttle` rule let through in
    /// the last second.
    window: VecDeque<Duration>,
}

impl Rule {
    pub(crate) fn new(sel: Select, pattern: &str, calls: Calls, fault: Fault) -> Self {
        Self {
            sel,
            pattern: pattern.to_string(),
            calls,
            fault,
            seen: 0,
            window: VecDeque::new(),
        }
    }
}

/// What the rules decided for one call.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// The exclusive fault, if any.
    pub(crate) fault: Option<Fault>,
    pub(crate) delay: Duration,
    pub(crate) hold: bool,
}

/// Runs `rules` for a call of `kind` on `key` at handle time `local`.
pub(crate) fn plan_rules(
    rules: &mut [Rule],
    kind: OpKind,
    key: &str,
    local: Duration,
    rng: &dyn Rng,
) -> Plan {
    let mut plan = Plan::default();
    for rule in rules.iter_mut() {
        if !rule.sel.matches(kind) || !key.contains(&rule.pattern) {
            continue;
        }
        rule.seen = rule.seen.saturating_add(1);
        if !rule.calls.fires(rule.seen) {
            continue;
        }
        match rule.fault {
            Fault::Latency(dist) => plan.delay = plan.delay.saturating_add(dist.sample(rng)),
            Fault::Hold => plan.hold = true,
            Fault::Throttle { rps } => {
                while rule
                    .window
                    .front()
                    .is_some_and(|t| local.saturating_sub(*t) >= Duration::from_secs(1))
                {
                    rule.window.pop_front();
                }
                let limit = usize::try_from(rps).unwrap_or(usize::MAX);
                if rule.window.len() >= limit {
                    if plan.fault.is_none() {
                        plan.fault = Some(Fault::Status(503));
                    }
                } else {
                    rule.window.push_back(local);
                }
            }
            other => {
                if plan.fault.is_none() {
                    plan.fault = Some(other);
                }
            }
        }
    }
    plan
}
