//! The service manager's stop timeout against the daemon's quiesce (M17 run B,
//! design 3.1).
//!
//! A SIGTERM quiesces the devices one after the other, each up to
//! `quiesce_timeout_ms` (45 s by default). A unit whose `TimeoutStopSec` is
//! shorter than that, per device, has the service manager kill the daemon in
//! the middle of a quiesce: the volumes are then recovered like after a
//! `kill -9`, and nothing was released. This module tells the operator at
//! start, once, as a warning (the daemon never changes its own unit).

use std::sync::Mutex;
use std::time::Duration;

/// What `TimeoutStopSec` must at least be for `devices` devices that quiesce
/// one after the other, `quiesce_timeout` each.
#[must_use]
pub fn stop_timeout_need(devices: usize, quiesce_timeout: Duration) -> Duration {
    let n = u32::try_from(devices).unwrap_or(u32::MAX);
    quiesce_timeout.saturating_mul(n)
}

/// The warning for a unit whose stop timeout is `timeout_stop` (`None`:
/// unlimited), or `None` when it is above the need (a stop that takes exactly
/// the need has no room for the service manager's own overhead). `devices` is the number of
/// volumes that may be attached.
#[must_use]
pub fn stop_timeout_warning(
    timeout_stop: Option<Duration>,
    devices: usize,
    quiesce_timeout: Duration,
) -> Option<String> {
    let limit = timeout_stop?;
    let need = stop_timeout_need(devices, quiesce_timeout);
    (!need.is_zero() && limit <= need).then(|| {
        format!(
            "the unit's TimeoutStopSec ({} s) is not above {} s: quiesce_timeout_ms ({} ms) for each of {devices} volumes; a stop could be killed in the middle of a quiesce",
            limit.as_secs(),
            need.as_secs(),
            quiesce_timeout.as_millis(),
        )
    })
}

/// Parses the span `systemctl show` prints (`1min 30s`, `45s`, `500ms`,
/// `1h 2min`, `infinity`). The outer `None` is a text that is not a span; the
/// inner `None` is "infinity" (no limit).
#[must_use]
pub fn parse_span(text: &str) -> Option<Option<Duration>> {
    let text = text.trim();
    if text == "infinity" {
        return Some(None);
    }
    if text.is_empty() {
        return None;
    }
    let mut total = Duration::ZERO;
    for word in text.split_whitespace() {
        let at = word.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        let (num, unit) = word.split_at(at);
        let n: f64 = num.parse().ok()?;
        let secs = match unit {
            "us" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "min" => 60.0,
            "h" => 3600.0,
            "d" => 86_400.0,
            "w" => 604_800.0,
            "month" => 2_629_800.0,
            "y" => 31_557_600.0,
            _ => return None,
        };
        total = total.checked_add(Duration::try_from_secs_f64(n * secs).ok()?)?;
    }
    Some(Some(total))
}

/// The service unit named by the contents of `/proc/self/cgroup`: the
/// innermost `.service` component of the path, so a process in a delegated
/// sub-cgroup of the unit still finds it. Control groups v2 (`0::/path`) and
/// the named systemd hierarchy of v1 are read; a path that ends in a scope
/// (a login session, a terminal) is not a service of ours, whatever its
/// ancestors are.
fn unit_of_cgroup(text: &str) -> Option<String> {
    let path = text.lines().find_map(|l| {
        let mut parts = l.splitn(3, ':');
        let (_, subsys, path) = (parts.next()?, parts.next()?, parts.next()?);
        (subsys.is_empty() || subsys == "name=systemd").then_some(path)
    })?;
    for part in path.rsplit('/') {
        if part.ends_with(".scope") {
            return None;
        }
        if part.ends_with(".service") {
            return Some(part.to_owned());
        }
    }
    None
}

/// The unit this process runs in, from its control group, when the service
/// manager started it (`INVOCATION_ID` is set; the control group has the last
/// word, because the variable is inherited by whatever a unit starts). Why
/// there is none is logged at debug: the check is advice.
fn own_unit() -> Option<String> {
    if std::env::var_os("INVOCATION_ID").is_none() {
        tracing::debug!("not started by the service manager: the TimeoutStopSec check is skipped");
        return None;
    }
    let groups = match std::fs::read_to_string("/proc/self/cgroup") {
        Ok(g) => g,
        Err(e) => {
            tracing::debug!(error = %e, "the control group cannot be read: the TimeoutStopSec check is skipped");
            return None;
        }
    };
    let unit = unit_of_cgroup(&groups);
    if unit.is_none() {
        tracing::debug!("no service unit in the control group (a scope, or a hierarchy this check does not read): the TimeoutStopSec check is skipped");
    }
    unit
}

/// The unit's stop timeout as the service manager has it (`systemctl show`),
/// waiting at most `wait` for the answer. `None` when the daemon does not run
/// in a unit or the answer cannot be had: the check is advice, never a gate.
#[must_use]
pub fn unit_timeout_stop(wait: Duration) -> Option<Option<Duration>> {
    let unit = own_unit()?;
    let mut child = match std::process::Command::new("systemctl")
        .args(["show", "--property=TimeoutStopUSec", "--value", &unit])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(error = %e, unit, "systemctl did not start: the TimeoutStopSec check is skipped");
            return None;
        }
    };
    let began = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => {
                tracing::debug!(
                    unit,
                    "systemctl failed: the TimeoutStopSec check is skipped"
                );
                return None;
            }
            Ok(None) => {}
        }
        if began.elapsed() >= wait {
            tracing::debug!(
                unit,
                "systemctl did not answer in time: the TimeoutStopSec check is skipped"
            );
            if let Err(e) = child.kill() {
                tracing::debug!(error = %e, "systemctl did not answer and could not be killed");
            }
            if let Err(e) = child.wait() {
                tracing::debug!(error = %e, "systemctl was not reaped");
            }
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().ok()?;
    let span = parse_span(&String::from_utf8_lossy(&out.stdout));
    if span.is_none() {
        tracing::debug!(
            unit,
            "TimeoutStopUSec is not a span: the TimeoutStopSec check is skipped"
        );
    }
    span
}

/// The unit's stop timeout (read once at start) against the volumes the
/// daemon serves, asked again as the count grows: a daemon that starts with
/// no volume still warns when the volumes it gets need more than the unit
/// allows.
#[derive(Debug)]
pub struct StopWatch {
    limit: Option<Option<Duration>>,
    quiesce_timeout: Duration,
    /// The most volumes a question was asked for.
    highest: Mutex<usize>,
}

impl StopWatch {
    /// A watch over `limit` (as [`unit_timeout_stop`] answered: `None` when
    /// the limit is unknown).
    #[must_use]
    pub fn new(limit: Option<Option<Duration>>, quiesce_timeout: Duration) -> Self {
        Self {
            limit,
            quiesce_timeout,
            highest: Mutex::new(0),
        }
    }

    /// The warning for `devices` volumes, when the count is above every count
    /// asked before (each growth is looked at once) and the unit's limit does
    /// not cover it. An unknown limit says so at debug.
    pub fn on_count(&self, devices: usize) -> Option<String> {
        let Some(limit) = self.limit else {
            tracing::debug!(
                devices,
                "the unit's TimeoutStopSec is unknown: the check is skipped"
            );
            return None;
        };
        {
            let mut highest = crate::lock(&self.highest);
            if devices <= *highest {
                return None;
            }
            *highest = devices;
        }
        stop_timeout_warning(limit, devices, self.quiesce_timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S45: Duration = Duration::from_secs(45);

    #[test]
    fn the_need_is_one_quiesce_timeout_per_device() {
        assert_eq!(stop_timeout_need(0, S45), Duration::ZERO);
        assert_eq!(stop_timeout_need(3, S45), Duration::from_secs(135));
    }

    #[test]
    fn a_short_unit_timeout_warns_and_a_long_one_does_not() {
        let ninety = Some(Duration::from_secs(90));
        assert!(stop_timeout_warning(ninety, 1, S45).is_none());
        // Two volumes need 90 s: a limit equal to it leaves no margin.
        assert!(stop_timeout_warning(ninety, 2, S45).is_some());
        assert!(stop_timeout_warning(Some(Duration::from_secs(91)), 2, S45).is_none());
        let w = stop_timeout_warning(ninety, 3, S45).expect("135 s needed, 90 s given");
        assert!(w.contains("TimeoutStopSec"), "{w}");
        assert!(stop_timeout_warning(Some(Duration::from_secs(44)), 1, S45).is_some());
        assert!(
            stop_timeout_warning(Some(S45), 1, S45).is_some(),
            "a limit equal to the need leaves no margin"
        );
        assert!(stop_timeout_warning(Some(Duration::from_secs(46)), 1, S45).is_none());
        // No limit, or no volume: nothing to say.
        assert!(stop_timeout_warning(None, 9, S45).is_none());
        assert!(stop_timeout_warning(Some(Duration::ZERO), 0, S45).is_none());
    }

    #[test]
    fn the_unit_is_read_from_the_control_group() {
        let unit = |t| unit_of_cgroup(t);
        assert_eq!(
            unit("0::/system.slice/lunixd.service\n").as_deref(),
            Some("lunixd.service")
        );
        // A delegated sub-cgroup of the unit.
        assert_eq!(
            unit("0::/system.slice/lunixd.service/workers\n").as_deref(),
            Some("lunixd.service")
        );
        // The named systemd hierarchy of control groups v1.
        assert_eq!(
            unit("12:cpu:/\n1:name=systemd:/system.slice/lunixd.service\n").as_deref(),
            Some("lunixd.service")
        );
        // A terminal started inside the user manager is not a service of ours,
        // whatever its ancestors are, though it inherits `INVOCATION_ID`.
        assert_eq!(
            unit("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-x.scope\n"),
            None
        );
        assert_eq!(
            unit("0::/user.slice/user-1000.slice/session-3.scope\n"),
            None
        );
        assert_eq!(unit("12:cpu:/\n"), None);
        assert_eq!(unit(""), None);
    }

    /// A daemon that starts with no volume still warns when it gets more than
    /// the unit allows, once per growth of the count.
    #[test]
    fn the_watch_asks_again_as_the_volumes_grow() {
        let w = StopWatch::new(Some(Some(Duration::from_secs(60))), S45);
        assert!(w.on_count(0).is_none(), "no volume, nothing to cover");
        assert!(w.on_count(1).is_none(), "45 s needed, 60 s given");
        let warning = w.on_count(2).expect("90 s needed, 60 s given");
        assert!(warning.contains("TimeoutStopSec"), "{warning}");
        assert!(w.on_count(2).is_none(), "asked once for this count");
        assert!(w.on_count(1).is_none(), "a smaller count is not a growth");
        assert!(w.on_count(3).is_some(), "the next growth is looked at");
        // An unknown limit, and an unlimited one, never warn.
        assert!(StopWatch::new(None, S45).on_count(9).is_none());
        assert!(StopWatch::new(Some(None), S45).on_count(9).is_none());
    }

    #[test]
    fn spans_parse_as_systemd_prints_them() {
        let d = |s| parse_span(s).expect("a span").expect("finite");
        assert_eq!(d("45s"), Duration::from_secs(45));
        assert_eq!(d("1min 30s"), Duration::from_secs(90));
        assert_eq!(d("1h 2min 3s"), Duration::from_secs(3723));
        assert_eq!(d("500ms"), Duration::from_millis(500));
        assert_eq!(d("1.5s"), Duration::from_millis(1500));
        assert_eq!(parse_span("infinity"), Some(None));
        assert_eq!(parse_span(""), None);
        assert_eq!(parse_span("soon"), None);
        assert_eq!(parse_span("5 parsecs"), None);
    }
}
