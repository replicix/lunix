//! `FaultyStore`: a fault-injecting wrapper over any `ObjectStore`, with an op
//! log, a hold gate and bucket snapshots (plan 02, M1).
//!
//! A [`Bucket`] is the shared durable state; each [`FaultyStore`] handle onto
//! it is one daemon, with its own fault script, clock offset and liveness, so
//! one test runs two daemons against one bucket. The real S3 client of M3 runs
//! on top of a handle: injected failures have the shapes `object_store`'s S3
//! client produces ([`s3_error`]).
//!
//! Faults ([`Fault`]) are matched per handle by op kind, key substring and call
//! ordinal ([`Calls`]). Crash points ([`CrashPoint`]) kill a handle while the
//! bucket survives; [`Bucket::image`] and [`Bucket::from_image`] snapshot and
//! restore it. [`Preset`] makes the bucket answer like AWS, OVH, MinIO, a
//! provider with no conditional writes, a non-atomic versioned bucket or B2.
//! The op log ([`OpRecord`]) is one total order across handles.
//!
//! A mutation that was sent lands even if its caller drops the future (a client
//! timeout, a cancelled hedge), as on S3: requests run in tasks the bucket owns
//! and [`Bucket::settle`] waits for them. [`Fault::LandsLater`] and
//! [`FaultyStore::hold_all`] make that late landing a scripted case;
//! [`FaultyStore::hold_all_not_sent`] is the opt-in for "never sent".
//! ETags are the content MD5 as on S3, so they survive an image restore.
//!
//! Time: latency, partitions and timestamps follow the bucket's [`Clock`]
//! (default [`TokioClock`]); run tests under `tokio::time::pause` (or
//! `start_paused`) so latency costs no wall time and logs replay byte for byte.
//! Use a current-thread runtime when the order of concurrent requests matters.
//!
//! [`Clock`]: lunix_iface::clock::Clock

#![forbid(unsafe_code)]

pub mod bucket;
pub mod clock;
pub mod etag;
pub mod multipart;
pub mod oplog;
pub mod s3_error;
pub mod script;
pub mod scripted_http;
pub mod store;

pub use bucket::{
    Bucket, BucketBuilder, BucketImage, OpenUpload, Preset, STALE_GET_DEPTH, STALE_GET_MAX,
    UNDO_DEPTH,
};
pub use clock::TokioClock;
pub use multipart::{CompleteMode, FaultyUpload};
pub use oplog::{Counters, HeldOp, OpRecord, Outcome};
pub use s3_error::s3_error;
pub use script::{Calls, ClockOffset, CrashPoint, Fault, Latency, OpKind, PartitionMode, Select};
pub use store::FaultyStore;
