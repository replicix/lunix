//! The three settings of the remote half and nothing else (plan 02, M14;
//! design section 22). Every other bound reuses an existing setting.

use std::num::NonZeroU64;
use std::time::Duration;

/// Default `gc_remote_grace`: `2 x lease TTL + read grace`, 240 s.
pub const DEFAULT_REMOTE_GRACE: Duration = Duration::from_secs(240);

/// Default `gc_remote_scan`: seven days.
pub const DEFAULT_REMOTE_SCAN: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A refused setting.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
pub enum ConfigError {
    /// `gc_remote_grace` must be above zero: it is the reader's protection.
    #[error("gc_remote_grace must be above zero")]
    ZeroGrace,
    /// `gc_remote_scan` must be above zero.
    #[error("gc_remote_scan must be above zero")]
    ZeroScan,
}

/// `gc_remote_get_rate`: the bytes per second compaction may GET from the
/// bucket.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RemoteGetRate {
    /// The volume's `gc_rate` (the default).
    #[default]
    SameAsGc,
    /// An explicit rate.
    BytesPerSecond(NonZeroU64),
}

impl RemoteGetRate {
    /// The rate in bytes per second, given the volume's `gc_rate`.
    pub fn resolve(self, gc_rate: u64) -> u64 {
        match self {
            Self::SameAsGc => gc_rate,
            Self::BytesPerSecond(r) => r.get(),
        }
    }
}

/// Settings of the remote half of GC.
///
/// ```
/// use std::time::Duration;
/// use lunix_gc::remote::config::{ConfigError, RemoteConfig, RemoteGetRate};
///
/// let c = RemoteConfig::default();
/// assert_eq!(c.remote_grace(), Duration::from_secs(240));
/// assert_eq!(c.remote_get_rate().resolve(4096), 4096);
///
/// let c = RemoteConfig::new(
///     Duration::from_secs(600),
///     Duration::from_secs(3600),
///     RemoteGetRate::SameAsGc,
/// )?;
/// assert_eq!(c.remote_scan(), Duration::from_secs(3600));
/// assert_eq!(
///     RemoteConfig::new(Duration::ZERO, Duration::from_secs(1), RemoteGetRate::SameAsGc),
///     Err(ConfigError::ZeroGrace)
/// );
/// # Ok::<(), ConfigError>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RemoteConfig {
    remote_grace: Duration,
    remote_scan: Duration,
    remote_get_rate: RemoteGetRate,
}

impl RemoteConfig {
    /// Builds a config.
    ///
    /// # Errors
    /// [`ConfigError`] for a zero grace or scan interval.
    pub fn new(
        remote_grace: Duration,
        remote_scan: Duration,
        remote_get_rate: RemoteGetRate,
    ) -> Result<Self, ConfigError> {
        if remote_grace.is_zero() {
            return Err(ConfigError::ZeroGrace);
        }
        if remote_scan.is_zero() {
            return Err(ConfigError::ZeroScan);
        }
        Ok(Self {
            remote_grace,
            remote_scan,
            remote_get_rate,
        })
    }

    /// `gc_remote_grace`: with a remote half every object that may be in the
    /// bucket waits `max(gc_grace, remote_grace)`; pressure never shortens it.
    pub fn remote_grace(&self) -> Duration {
        self.remote_grace
    }

    /// `gc_remote_scan`: the longest age of the last full bucket scan before
    /// an attach scans again.
    pub fn remote_scan(&self) -> Duration {
        self.remote_scan
    }

    /// `gc_remote_get_rate`.
    pub fn remote_get_rate(&self) -> RemoteGetRate {
        self.remote_get_rate
    }
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            remote_grace: DEFAULT_REMOTE_GRACE,
            remote_scan: DEFAULT_REMOTE_SCAN,
            remote_get_rate: RemoteGetRate::SameAsGc,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_plan_values() {
        let c = RemoteConfig::default();
        assert_eq!(c.remote_grace(), Duration::from_secs(240));
        assert_eq!(c.remote_scan(), Duration::from_secs(604_800));
        assert_eq!(c.remote_get_rate(), RemoteGetRate::SameAsGc);
    }

    #[test]
    fn zero_values_are_refused() {
        let s = Duration::from_secs(1);
        let r = RemoteGetRate::SameAsGc;
        assert_eq!(
            RemoteConfig::new(Duration::ZERO, s, r),
            Err(ConfigError::ZeroGrace)
        );
        assert_eq!(
            RemoteConfig::new(s, Duration::ZERO, r),
            Err(ConfigError::ZeroScan)
        );
        assert!(RemoteConfig::new(s, s, r).is_ok());
    }

    #[test]
    fn get_rate_resolves_against_gc_rate() {
        let fixed = RemoteGetRate::BytesPerSecond(NonZeroU64::new(7).expect("nonzero"));
        assert_eq!(fixed.resolve(100), 7);
        assert_eq!(RemoteGetRate::SameAsGc.resolve(100), 100);
    }
}
