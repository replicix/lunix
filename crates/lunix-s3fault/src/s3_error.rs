// SPDX-License-Identifier: MPL-2.0
//! The errors an injected status produces, shaped like `object_store` 0.14's
//! S3 client (copied from replicix-core `objcas::faulty`, extended with the S3
//! error codes of the statuses and the method of the failing request).
//!
//! | status | `PutMode::Create` | `PutMode::Update` | other ops |
//! |---|---|---|---|
//! | 412 | `AlreadyExists` wrapping `Precondition` | `Precondition` | `Precondition` |
//! | 409 | `AlreadyExists` wrapping the HTTP error | `AlreadyExists` wrapping the HTTP error | `AlreadyExists` |
//! | 404 | `NotFound` | `Precondition` wrapping the HTTP 404 | `NotFound` |
//! | 304 | `AlreadyExists` wrapping `NotModified` | `NotModified` | `NotModified` |
//! | 401, 403 (reads) | | | `Unauthenticated`, `PermissionDenied` |
//! | other | `Generic` wrapping the HTTP error | same | same |
//!
//! The raw HTTP error is worded like `object_store`'s private `RetryError`
//! ("... Server returned non-2xx status code: 409 Conflict: <body>") with the
//! S3 `<Code>` a real provider sends, so `replicix-objcas` classifies it as it
//! classifies the wire. No error text holds a credential, a signature or a
//! header value.

use object_store::PutMode;

/// The HTTP error `object_store` wraps, with the method of the request.
#[derive(Debug)]
pub(crate) struct HttpStatus {
    status: u16,
    method: &'static str,
    /// The S3 `<Code>`; `None` is an answer with no body (a refused `HEAD`).
    code: Option<&'static str>,
}

fn reason(status: u16) -> &'static str {
    match status {
        304 => "Not Modified",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        412 => "Precondition Failed",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// The S3 error code a provider sends with `status`.
fn default_code(status: u16) -> &'static str {
    match status {
        401 | 403 => "AccessDenied",
        404 => "NoSuchKey",
        409 => "ConditionalRequestConflict",
        412 => "PreconditionFailed",
        501 => "NotImplemented",
        503 => "SlowDown",
        500..=599 => "InternalError",
        _ => "InjectedError",
    }
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Error performing {} (injected) - Server returned non-2xx status code: {} {}: ",
            self.method,
            self.status,
            reason(self.status)
        )?;
        match self.code {
            Some(code) => write!(f, "<Error><Code>{code}</Code></Error>"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for HttpStatus {}

#[derive(Debug)]
struct Timeout;

impl std::fmt::Display for Timeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "error sending request (injected): operation timed out")
    }
}

impl std::error::Error for Timeout {}

/// What an injected failure looks like: the status, the method, and whether
/// the answer has a body and which S3 code it carries.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shape {
    pub status: u16,
    pub method: &'static str,
    pub bodiless: bool,
    /// Overrides the default S3 code of the status (OVH words a 409 differently).
    pub code: Option<&'static str>,
}

impl Shape {
    pub(crate) fn new(method: &'static str, status: u16) -> Self {
        Self {
            status,
            method,
            bodiless: false,
            code: None,
        }
    }

    fn http(self) -> HttpStatus {
        HttpStatus {
            status: self.status,
            method: self.method,
            code: if self.bodiless {
                None
            } else {
                Some(self.code.unwrap_or_else(|| default_code(self.status)))
            },
        }
    }

    fn boxed(self) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(self.http())
    }
}

/// The error `object_store`'s S3 client returns for `shape` on a request in
/// `mode` (the module doc's table).
pub(crate) fn status_error(path: &str, shape: Shape, mode: &PutMode) -> object_store::Error {
    let path = path.to_string();
    match (shape.status, mode) {
        (412, PutMode::Create) => object_store::Error::AlreadyExists {
            path: path.clone(),
            source: Box::new(object_store::Error::Precondition {
                path,
                source: shape.boxed(),
            }),
        },
        (304, PutMode::Create) => object_store::Error::AlreadyExists {
            path: path.clone(),
            source: Box::new(object_store::Error::NotModified {
                path,
                source: shape.boxed(),
            }),
        },
        (412, _) => object_store::Error::Precondition {
            path,
            source: shape.boxed(),
        },
        (304, _) => object_store::Error::NotModified {
            path,
            source: shape.boxed(),
        },
        (409, _) => object_store::Error::AlreadyExists {
            path,
            source: shape.boxed(),
        },
        (404, PutMode::Update(_)) => object_store::Error::Precondition {
            path,
            source: shape.boxed(),
        },
        (404, _) => object_store::Error::NotFound {
            path,
            source: shape.boxed(),
        },
        (401, _) => object_store::Error::Unauthenticated {
            path,
            source: shape.boxed(),
        },
        (403, _) => object_store::Error::PermissionDenied {
            path,
            source: shape.boxed(),
        },
        _ => object_store::Error::Generic {
            store: "S3",
            source: shape.boxed(),
        },
    }
}

/// The error of a PUT answered with `status` (kept from `objcas::faulty`).
pub fn s3_error(path: &str, status: u16, mode: &PutMode) -> object_store::Error {
    status_error(path, Shape::new("PUT", status), mode)
}

/// A request that timed out.
pub(crate) fn timeout_error() -> object_store::Error {
    object_store::Error::Generic {
        store: "S3",
        source: Box::new(Timeout),
    }
}

/// What every call of a crashed handle returns: an I/O error.
pub(crate) fn dead_error() -> object_store::Error {
    object_store::Error::Generic {
        store: "S3",
        source: Box::new(std::io::Error::other("injected crash: the handle is dead")),
    }
}

/// The error of a multipart that cannot complete (a part never arrived).
pub(crate) fn invalid_part() -> object_store::Error {
    object_store::Error::Generic {
        store: "S3",
        source: Box::new(HttpStatus {
            status: 400,
            method: "POST",
            code: Some("InvalidPart"),
        }),
    }
}
