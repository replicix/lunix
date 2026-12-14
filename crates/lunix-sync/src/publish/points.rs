//! The crash points of the publisher: one list, checked against the sources by
//! `tests/publish_crash.rs` (it walks `src/publish/` for `point!` sites), so the
//! list the crash tests loop over is generated from the code.

/// Every crash point, in protocol order.
pub const POINTS: &[&str] = &[
    "sync.enqueue.after_pin",
    "sync.upload.after_segment",
    "sync.upload.after_pack",
    "sync.upload.after_run",
    "sync.commit.before_put",
    "sync.commit.after_put",
    "sync.head.after_put",
    "sync.account.after_floor",
    "sync.account.after_hint",
    "sync.evidence.after_put",
];

/// The crash points of the repair of an object the collector found
/// referenced after its DELETE may have landed (M17 A1). A separate list from
/// [`POINTS`]: the crash matrix over that list runs a plain workload, which
/// never repairs. Hit through `repair_hit!` (not the macro of [`POINTS`]) for the same
/// reason: `publish_crash.rs` lists the sites of that macro in this directory.
pub const REPAIR_POINTS: &[&str] = &[
    "sync.repair.before_put",
    "sync.repair.after_put",
    "sync.repair.after_head",
];
