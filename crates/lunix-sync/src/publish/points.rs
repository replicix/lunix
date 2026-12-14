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
    "sync.repair.before_put",
    "sync.repair.after_put",
    "sync.repair.after_head",
];
