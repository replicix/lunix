//! The service manager's stop timeout against the daemon's quiesce (M17 run B,
//! design 3.1).
//!
//! A SIGTERM quiesces the devices one after the other, each up to
//! `quiesce_timeout_ms` (45 s by default). A unit whose `TimeoutStopSec` is
//! shorter than that, per device, has the service manager kill the daemon in
//! the middle of a quiesce: the volumes are then recovered like after a
//! `kill -9`, and nothing was released. This module tells the operator at
//! start, once, as a warning (the daemon never changes its own unit).

use std::time::Duration;

/// What `TimeoutStopSec` must at least be for `devices` devices that quiesce
/// one after the other, `quiesce_timeout` each.
#[must_use]
pub fn stop_timeout_need(devices: usize, quiesce_timeout: Duration) -> Duration {
    let n = u32::try_from(devices).unwrap_or(u32::MAX);
    quiesce_timeout.saturating_mul(n)
}

/// The warning for a unit whose stop timeout is `timeout_stop` (`None`:
/// unlimited), or `None` when it is long enough. `devices` is the number of
/// volumes that may be attached.
#[must_use]
pub fn stop_timeout_warning(
    timeout_stop: Option<Duration>,
    devices: usize,
    quiesce_timeout: Duration,
) -> Option<String> {
    let limit = timeout_stop?;
    let need = stop_timeout_need(devices, quiesce_timeout);
    (limit < need).then(|| {
        format!(
            "the unit's TimeoutStopSec ({} s) is below {} s: quiesce_timeout_ms ({} ms) for each of {devices} volumes; a stop could be killed in the middle of a quiesce",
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

/// The unit this process runs in, from its control group (`.../<unit>.service`),
/// when the service manager started it (`INVOCATION_ID` is set).
fn own_unit() -> Option<String> {
    std::env::var_os("INVOCATION_ID")?;
    let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = groups.lines().find_map(|l| l.rsplit(':').next())?;
    let last = path.trim_end_matches('/').rsplit('/').next()?;
    last.ends_with(".service").then(|| last.to_owned())
}

/// The unit's stop timeout as the service manager has it (`systemctl show`),
/// waiting at most `wait` for the answer. `None` when the daemon does not run
/// in a unit or the answer cannot be had: the check is advice, never a gate.
#[must_use]
pub fn unit_timeout_stop(wait: Duration) -> Option<Option<Duration>> {
    let unit = own_unit()?;
    let mut child = std::process::Command::new("systemctl")
        .args(["show", "--property=TimeoutStopUSec", "--value", &unit])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let began = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => {}
        }
        if began.elapsed() >= wait {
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
    parse_span(&String::from_utf8_lossy(&out.stdout))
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
        assert!(stop_timeout_warning(ninety, 2, S45).is_none());
        let w = stop_timeout_warning(ninety, 3, S45).expect("135 s needed, 90 s given");
        assert!(w.contains("TimeoutStopSec"), "{w}");
        assert!(stop_timeout_warning(Some(Duration::from_secs(44)), 1, S45).is_some());
        assert!(stop_timeout_warning(Some(S45), 1, S45).is_none());
        // No limit, or no volume: nothing to say.
        assert!(stop_timeout_warning(None, 9, S45).is_none());
        assert!(stop_timeout_warning(Some(Duration::ZERO), 0, S45).is_none());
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
