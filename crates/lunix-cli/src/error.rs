//! Errors of the client and their exit codes.

use std::io;

use lunix_iface::ctl::{BusyWhy, CtlError, ErrorCode};

/// Exit code: success.
pub const EXIT_OK: u8 = 0;
/// Exit code: any other failure.
pub const EXIT_GENERIC: u8 = 1;
/// Exit code: a usage error.
pub const EXIT_USAGE: u8 = 2;
/// Exit code: `detach --release` ended without releasing the lease.
pub const EXIT_NOT_RELEASED: u8 = 10;
/// Exit code: a `detach` that finished but left the volume not durable (a
/// referenced bucket object may be missing, or the condemned list was lost).
pub const EXIT_NOT_DURABLE: u8 = 12;

/// Why a command failed. Never carries a secret: messages name fields, not
/// values.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// The command line or a request field is wrong (exit 2).
    #[error("{0}")]
    Usage(String),
    /// The control socket cannot be reached (exit 1).
    #[error("cannot connect to lunixd at {path}: {source}")]
    Connect {
        /// The socket path.
        path: String,
        /// The OS error.
        #[source]
        source: io::Error,
    },
    /// The daemon spoke wrongly, or the stream broke (exit 1).
    #[error("{0}")]
    Protocol(String),
    /// The daemon refused the request (exit by code).
    #[error("{}", sanitize(&.0.message))]
    Daemon(CtlError),
    /// `detach --release` finished the detach but the lease was not released
    /// (exit 10).
    #[error("{0}")]
    NotReleased(String),
    /// `detach` finished but the volume is not durable: the local copy may be
    /// the last one of an object the bucket lacks (exit 12).
    #[error("{0}")]
    NotDurable(String),
    /// Anything else (exit 1).
    #[error("{0}")]
    Other(String),
}

impl CliError {
    /// The process exit code.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::NotReleased(_) => EXIT_NOT_RELEASED,
            Self::NotDurable(_) => EXIT_NOT_DURABLE,
            Self::Daemon(e) => e.code.exit_code(),
            Self::Connect { .. } | Self::Protocol(_) | Self::Other(_) => EXIT_GENERIC,
        }
    }

    /// The error class for the first line of the message, `error` when the
    /// error did not come from the daemon.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Daemon(e) => code_name(e.code),
            Self::Usage(_) => "usage",
            Self::NotReleased(_) => "not_released",
            Self::NotDurable(_) => "not_durable",
            _ => "error",
        }
    }
}

impl From<io::Error> for CliError {
    fn from(e: io::Error) -> Self {
        Self::Other(format!("i/o error: {e}"))
    }
}

/// The wire name of an error code.
pub fn code_name(c: ErrorCode) -> &'static str {
    match c {
        ErrorCode::Busy => "busy",
        ErrorCode::NotFound => "not_found",
        ErrorCode::Downgrade => "downgrade",
        ErrorCode::WrongKmk => "wrong_kmk",
        ErrorCode::Rollback => "rollback",
        ErrorCode::Fork => "fork",
        ErrorCode::ForkUnverifiable => "fork_unverifiable",
        ErrorCode::JournalDamage => "journal_damage",
        ErrorCode::NoSpace => "no_space",
        ErrorCode::Invalid => "invalid",
        ErrorCode::Io => "io",
        ErrorCode::IndexLazy => "index_lazy",
        ErrorCode::Unsupported => "unsupported",
        ErrorCode::BucketUnreachable => "bucket_unreachable",
        ErrorCode::LeaseHeld => "lease_held",
        ErrorCode::LeaseUnreleased => "lease_unreleased",
        ErrorCode::LeaseStale => "lease_stale",
        ErrorCode::EpochBelowPin => "epoch_below_pin",
        ErrorCode::BackendNotConfigured => "backend_not_configured",
        ErrorCode::ClockSkew => "clock_skew",
        ErrorCode::Internal => "internal",
        ErrorCode::StillRunning => "still_running",
        ErrorCode::Unknown => "unknown",
    }
}

/// Replaces control characters (a daemon message must not drive the terminal).
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The advice a typed `Busy` reason carries, matched on the variant (never on
/// the message text).
pub fn busy_hint(e: &CtlError) -> Option<String> {
    match (&e.code, &e.busy) {
        (ErrorCode::Busy, Some(BusyWhy::StuckEngine { .. })) => Some(
            "an engine of an earlier attach attempt is still in use, so the volume stays locked: \
             attach again shortly; if it stays locked, restart the daemon"
                .to_owned(),
        ),
        _ => None,
    }
}

/// A second line of advice for an attach failure, when there is one.
pub fn attach_hint(code: ErrorCode, name: &str) -> Option<String> {
    match code {
        ErrorCode::ForkUnverifiable => Some(
            "the chain back to this host's rollback floor cannot be walked; if you accept that risk, \
             attach again with --allow-unverifiable-fork (audited)"
                .to_owned(),
        ),
        ErrorCode::Rollback => Some(format!(
            "this host recorded a newer state of the volume than the copy now on disk: restore the newer state. \
             If you have verified that this copy is the one you trust, accept it offline with \
             `lunix fsck {name} --repair --reset-floor`"
        )),
        ErrorCode::Fork => Some(format!(
            "the volume's history diverged from the one this host recorded (two different commits at the same height); \
             run `lunix fsck {name}` and read its report before deciding which copy to keep"
        )),
        ErrorCode::JournalDamage => Some(format!(
            "run `lunix fsck {name}` to inspect the journal, or attach with --on-journal-damage wipe to discard the damaged tail"
        )),
        ErrorCode::LeaseHeld => Some(
            "another host holds a live lease: attach again with --wait to wait for it to expire, \
             or take it with --steal (read `lunix attach --help` for what that voids)"
                .to_owned(),
        ),
        ErrorCode::BucketUnreachable => Some(
            "the bucket did not answer: attach again with --wait to keep trying for a while"
                .to_owned(),
        ),
        ErrorCode::Downgrade | ErrorCode::WrongKmk => Some(
            "check the key file or passphrase, and --credential-mode (a passphrase for an integrity volume needs --credential-mode integrity)"
                .to_owned(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIRE_CODES: [(ErrorCode, &str, u8); 10] = [
        (ErrorCode::Unsupported, "unsupported", 2),
        (ErrorCode::BucketUnreachable, "bucket_unreachable", 8),
        (ErrorCode::LeaseHeld, "lease_held", 9),
        (ErrorCode::LeaseUnreleased, "lease_unreleased", 13),
        (ErrorCode::LeaseStale, "lease_stale", 6),
        (ErrorCode::EpochBelowPin, "epoch_below_pin", 6),
        (ErrorCode::BackendNotConfigured, "backend_not_configured", 2),
        (ErrorCode::ClockSkew, "clock_skew", 2),
        (ErrorCode::StillRunning, "still_running", 11),
        (ErrorCode::IndexLazy, "index_lazy", 3),
    ];

    #[test]
    fn not_released_is_exit_10() {
        let e = CliError::NotReleased("x".into());
        assert_eq!(e.exit_code(), 10);
        assert_eq!(e.class(), "not_released");
    }

    #[test]
    fn not_durable_is_exit_12_and_not_the_not_released_code() {
        let e = CliError::NotDurable("x".into());
        assert_eq!(e.exit_code(), 12);
        assert_ne!(e.exit_code(), CliError::NotReleased("x".into()).exit_code());
        assert_eq!(e.class(), "not_durable");
    }

    #[test]
    fn a_stuck_engine_answer_gets_its_hint_from_the_typed_reason() {
        let typed = CtlError::stuck_engine("whatever the daemon words it as");
        let hint = busy_hint(&typed).expect("a hint for the typed reason");
        assert!(hint.contains("attach again"), "{hint}");
        // The same text without the typed reason says nothing: the CLI does
        // not read the message.
        let text_only = CtlError::new(ErrorCode::Busy, typed.message.clone());
        assert_eq!(busy_hint(&text_only), None);
        assert_eq!(busy_hint(&CtlError::new(ErrorCode::Io, "x")), None);
    }

    #[test]
    fn lease_held_and_unreachable_get_a_hint() {
        let h = attach_hint(ErrorCode::LeaseHeld, "v").expect("lease_held hint");
        assert!(h.contains("--wait") && h.contains("--steal"), "{h}");
        let h = attach_hint(ErrorCode::BucketUnreachable, "v").expect("unreachable hint");
        assert!(h.contains("--wait"), "{h}");
        assert_eq!(attach_hint(ErrorCode::Busy, "v"), None);
    }

    #[test]
    fn bucket_codes_have_names_and_exit_codes() {
        for (code, name, exit) in WIRE_CODES {
            assert_eq!(code_name(code), name);
            // The class name is the serde name, so a daemon's JSON maps back.
            assert_eq!(
                serde_json::to_value(code).expect("serialise"),
                serde_json::json!(name)
            );
            let e = CliError::Daemon(CtlError::new(code, "m"));
            assert_eq!(e.exit_code(), exit, "{name}");
            assert_eq!(e.class(), name);
        }
    }
}
