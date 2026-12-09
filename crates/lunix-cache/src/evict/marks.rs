//! The watermarks of eviction (M12, design section 6 and D7). Pure: no clock,
//! no gate.
//!
//! The gate refuses cache inserts below `soft` bytes of headroom and the write
//! pace starts there, so the plan's 90 % and 95 % are fractions of a
//! **ceiling**, `limit - soft`, not of the limit. With the band off `soft` is
//! zero and the ceiling is the limit.
//!
//! - `high` is 95 % of the ceiling: the idle trickle starts above it. It is not
//!   the ladder's trigger (the gate kicks the ladder at the limit).
//! - `low` is 90 % of the ceiling: a trickle pass stops at or below it, the
//!   hysteresis that keeps it from running again at once.

use lunix_iface::space::SpaceSnapshot;

/// Percent of the ceiling above which the trickle starts (plan: 95 %).
const HIGH_PERCENT: u128 = 95;
/// Percent of the ceiling a trickle pass goes down to (plan: 90 %).
const LOW_PERCENT: u128 = 90;

/// The marks for one reading of the ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Marks {
    ceiling: u64,
    high: u64,
    low: u64,
}

/// `ceiling * percent / 100`, at most `ceiling` (the percent is below 100).
fn share(ceiling: u64, percent: u128) -> u64 {
    let v = u128::from(ceiling) * percent / 100;
    // v <= ceiling because percent <= 100, so the conversion cannot fail; the
    // fallback is the larger mark, the side that evicts less.
    u64::try_from(v).map_or(ceiling, |v| v.min(ceiling))
}

impl Marks {
    /// The marks of a ledger with `limit` and the throttle's `soft` mark.
    pub fn new(limit: u64, soft: u64) -> Self {
        let ceiling = limit.saturating_sub(soft);
        Self {
            ceiling,
            high: share(ceiling, HIGH_PERCENT),
            low: share(ceiling, LOW_PERCENT),
        }
    }

    /// The marks of a snapshot.
    pub fn of(snap: &SpaceSnapshot) -> Self {
        Self::new(snap.limit, snap.throttle.soft)
    }

    /// `limit - soft`.
    pub fn ceiling(&self) -> u64 {
        self.ceiling
    }

    /// The trickle starts above this many used bytes.
    pub fn high(&self) -> u64 {
        self.high
    }

    /// A trickle pass stops at or below this many used bytes.
    pub fn low(&self) -> u64 {
        self.low
    }

    /// True when `used` is above the trickle mark.
    pub fn trickle_due(&self, used: u64) -> bool {
        used > self.high
    }

    /// Bytes to free to bring `used` down to the low mark; zero at or below.
    pub fn to_low(&self, used: u64) -> u64 {
        used.saturating_sub(self.low)
    }
}
