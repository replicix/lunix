//! Errors of the client: every failure leaves this crate as a
//! [`lunix_iface::Error`] whose text is built from a fixed vocabulary.
//!
//! The text never echoes what `object_store`, `reqwest` or the server said
//! (those texts can carry a signed URL, a header or a request echo); it
//! carries the operation, the object key, the HTTP status and the S3 error
//! code when the code is a plain word. A transient failure is an
//! [`Error::Io`] whose inner error is an [`S3Failure`] with `transient` set;
//! [`is_transient`] reads that flag (the iface error type has no flag of its
//! own, and the iface is frozen for this milestone).

use std::fmt;
use std::io;

use lunix_iface::Error;
use object_store::Error as StoreError;

/// What a failed request leaves in the `io::Error` of an [`Error::Io`].
#[derive(Debug)]
pub struct S3Failure {
    op: &'static str,
    key: String,
    status: Option<u16>,
    code: Option<String>,
    why: &'static str,
    transient: bool,
}

impl S3Failure {
    /// Whether the same request, sent again later, may succeed.
    pub fn transient(&self) -> bool {
        self.transient
    }

    /// The HTTP status, when the failure had one.
    pub fn status(&self) -> Option<u16> {
        self.status
    }
}

impl fmt::Display for S3Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "s3 {} {}: {}", self.op, self.key, self.why)?;
        if let Some(status) = self.status {
            write!(f, " (status {status}")?;
            if let Some(code) = &self.code {
                write!(f, " {code}")?;
            }
            write!(f, ")")?;
        }
        if self.transient {
            write!(f, " [transient]")?;
        }
        Ok(())
    }
}

impl std::error::Error for S3Failure {}

/// Whether `err` is a failure of this crate that may succeed when retried
/// later (5xx, throttling, timeouts, connection errors).
pub fn is_transient(err: &Error) -> bool {
    failure(err).is_some_and(S3Failure::transient)
}

/// Why of the refusal an upload answers when its caller's stop check fired.
const STOPPED: &str = "the upload was stopped by its caller";

pub(crate) fn stopped() -> Error {
    Error::Refused { why: STOPPED }
}

/// Whether `err` is the answer of an upload whose stop check fired. Not a
/// failure of the store; the object may or may not have landed.
pub fn is_stopped(err: &Error) -> bool {
    matches!(err, Error::Refused { why } if *why == STOPPED)
}

/// The [`S3Failure`] inside `err`, if it is one.
pub fn failure(err: &Error) -> Option<&S3Failure> {
    match err {
        Error::Io(e) => e.get_ref().and_then(|i| i.downcast_ref::<S3Failure>()),
        _ => None,
    }
}

pub(crate) fn io_failure(
    op: &'static str,
    key: &str,
    status: Option<u16>,
    code: Option<String>,
    why: &'static str,
    transient: bool,
) -> Error {
    let kind = if transient {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::Other
    };
    Error::Io(io::Error::new(
        kind,
        S3Failure {
            op,
            key: key.to_string(),
            status,
            code,
            why,
            transient,
        },
    ))
}

/// A transient failure with a fixed reason (a timeout, an exhausted conflict).
pub(crate) fn transient(op: &'static str, key: &str, why: &'static str) -> Error {
    io_failure(op, key, None, None, why, true)
}

/// The S3 `<Code>` of an error, when it is a plain word (the connector
/// already cut error bodies down to the code).
fn s3_code(err: &StoreError) -> Option<String> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        let text = e.to_string();
        if let Some(start) = text.find("<Code>") {
            let rest = &text[start + "<Code>".len()..];
            if let Some(end) = rest.find("</Code>") {
                let code = &rest[..end];
                if !code.is_empty()
                    && code.len() <= 48
                    && code.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    return Some(code.to_string());
                }
            }
        }
        cur = e.source();
    }
    None
}

/// The HTTP status an error carries, read from the chain.
pub(crate) fn status_of(err: &StoreError) -> Option<u16> {
    replicix_objcas::cas::http_status(err)
}

/// Whether the same request may succeed when sent again (see the module doc
/// of `replicix_objcas::cas` for why a 409 or a 412 is not in this class).
pub(crate) fn retryable(err: &StoreError) -> bool {
    if is_range_error(err) {
        return false;
    }
    match err {
        StoreError::NotFound { .. }
        | StoreError::AlreadyExists { .. }
        | StoreError::Precondition { .. }
        | StoreError::NotModified { .. }
        | StoreError::PermissionDenied { .. }
        | StoreError::Unauthenticated { .. }
        | StoreError::NotSupported { .. }
        | StoreError::NotImplemented { .. }
        | StoreError::InvalidPath { .. }
        | StoreError::JoinError { .. }
        | StoreError::UnknownConfigurationKey { .. } => false,
        StoreError::Generic { .. } => match status_of(err) {
            Some(408 | 429) => true,
            Some(s) if (400..500).contains(&s) => false,
            Some(_) => true,
            None => replicix_objcas::classify(err).is_transient(),
        },
        // An unknown variant is not retried: unknown means refuse.
        _ => false,
    }
}

/// A range outside the object (HTTP 416, or the in-memory store's wording).
pub(crate) fn is_range_error(err: &StoreError) -> bool {
    if status_of(err) == Some(416) {
        return true;
    }
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        let text = e.to_string();
        if text.contains("InvalidRange") || text.contains("Wanted range starting at") {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Maps a store error onto the iface error, dropping the upstream text.
pub(crate) fn map_store_error(op: &'static str, key: &str, err: &StoreError) -> Error {
    if is_range_error(err) {
        return Error::Corrupt {
            what: "object",
            detail: "range outside the object",
        };
    }
    match err {
        StoreError::NotFound { .. } => Error::NotFound { what: "object" },
        StoreError::AlreadyExists { .. } => Error::AlreadyExists { what: "object" },
        StoreError::PermissionDenied { .. } | StoreError::Unauthenticated { .. } => {
            Error::Refused {
                why: "the bucket refused the credentials or the request",
            }
        }
        StoreError::NotSupported { .. } | StoreError::NotImplemented { .. } => Error::Unsupported {
            what: "operation not supported by the store",
        },
        _ => {
            let status = status_of(err);
            if status == Some(404) {
                return Error::NotFound { what: "object" };
            }
            let transient = retryable(err);
            let why = if transient {
                "request failed"
            } else {
                "request refused"
            };
            io_failure(op, key, status, s3_code(err), why, transient)
        }
    }
}

/// An attempt that did not answer within its time limit.
pub(crate) fn timed_out(op: &'static str, key: &str) -> Error {
    transient(op, key, "timed out")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_flag_roundtrips() {
        let e = transient("get", "k", "timed out");
        assert!(is_transient(&e));
        assert!(!is_transient(&Error::NotFound { what: "object" }));
        let p = io_failure("get", "k", Some(400), None, "request refused", false);
        assert!(!is_transient(&p));
        assert_eq!(failure(&p).and_then(S3Failure::status), Some(400));
    }

    #[test]
    fn text_has_no_upstream_words() {
        let up = StoreError::Generic {
            store: "S3",
            source: Box::new(io::Error::other("Authorization: AWS4 SECRETSECRET")),
        };
        let mapped = map_store_error("get", "a/b", &up);
        let text = format!("{mapped} {mapped:?}");
        assert!(!text.contains("SECRETSECRET"), "{text}");
    }
}
