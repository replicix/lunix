//! The S3 client: lanes, AIMD, hedged ranged GET, a blocking facade and, from
//! M4, the doctor (plan 02, M3 and M4).
//!
//! [`AsyncBackend`] is the async API; [`Backend`] is its blocking facade for
//! worker, read-helper and background threads (it refuses to run on a runtime
//! thread). One backend has two upload lanes (ADR-28): the *flush* lane (a
//! small pool for commits, the lease, keyrings and `head`, never queued behind
//! bulk traffic) and the *bulk* lane (segments, packs, runs and deletes, with
//! an AIMD window, an in-flight byte cap and a share limiter); reads have
//! demand, prefetch and GC pools with one AIMD window. Only demand reads are
//! hedged. Every key is built by `lunix_format::paths`; every error is a
//! [`lunix_iface::Error`] whose text never echoes the bucket's reply. Whether a
//! failure is transient is read with [`is_transient`], the one way to read it
//! until the iface gains a flag of its own.
//!
//! The crate has no dependency from queue-thread crates (the M0 check).

#![forbid(unsafe_code)]

mod backend;
mod config;
pub mod doctor;
mod error;
mod exec;
mod hedge;
mod instrument;
mod multipart;
mod ring;
mod skew;
mod spec;
mod stats;
mod types;
mod window;

pub use backend::{AsyncBackend, Backend, UploadBound, MAX_MULTIPART_PARTS, MAX_PUT_BYTES};
pub use config::{BackendConfig, MultipartHook};
pub use error::{failure, is_stopped, is_transient, S3Failure};
pub use exec::{call_span, LaneStores};
pub use skew::{server_time_ms, ServerTimeError};
pub use spec::{BackendSpec, S3Credentials};
pub use stats::{BackendStats, LaneKind, ReqKind};
pub use types::{
    CasOutcome, Created, DeleteOutcome, Expect, Got, Lane, LargeBody, ListEntry, ListPage,
    ObjectInfo, ObjectKey, ReadClass, Version,
};
