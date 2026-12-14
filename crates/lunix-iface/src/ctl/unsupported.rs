//! The fixed texts of the `unsupported` error code (M16 design 2.2). A caller
//! answers with exactly one of these, so the CLI and the tests agree on the
//! words. Each starts with the mode or flag it names.

/// `attach --floor-override`: answered before any I/O and audited as an
/// intent; there is no lease waiver in phase 2.
pub const FLOOR_OVERRIDE: &str = "attach --floor-override: not supported yet; to attach a restored bucket, delete the stale lease object by hand (docs: reference/attach-matrix.md, restored bucket), then attach again";

/// `mode sync`.
pub const MODE_SYNC: &str = "mode sync: not supported yet; it arrives in phase 3";

/// `mode write-through`.
pub const MODE_WRITE_THROUGH: &str = "mode write-through: not supported yet; it arrives in phase 3";

/// `local none`.
pub const LOCAL_NONE: &str = "local none: not supported yet; it arrives in phase 3";

/// `mode local` on a volume that has a backend.
pub const MODE_LOCAL_WITH_BACKEND: &str =
    "mode local on a volume with a backend means removing its last backend; it arrives in phase 5";

/// `backend add --role mirror`.
pub const BACKEND_ROLE_MIRROR: &str =
    "backend role mirror: not supported yet; it arrives in phase 5";

/// Attach of a keep-store volume that is behind the bucket (reconcile case
/// (e), `KeepStoreStale`).
pub const KEEP_STORE_STALE: &str = "attach of a keep-store volume that is behind the bucket needs hydration; it arrives in phase 5; re-import it as a cache volume";

/// `gc --dry-run` on a volume with a backend (M14 N1).
pub const GC_DRY_RUN_WITH_BACKEND: &str = "gc --dry-run on a volume with a backend judges commits by the local rule only; use fsck --bucket";

/// `gc --bucket-compare` until the lost-list marker exists (M17 A2).
pub const GC_BUCKET_COMPARE: &str = "gc --bucket-compare: comes with the lost-list marker (M17 A2)";

/// `import --at-commit`.
pub const IMPORT_AT_COMMIT: &str = "import --at-commit: arrives in phase 4";

/// Every text with the words it must start with.
pub const ALL: [(&str, &str); 10] = [
    ("attach --floor-override", FLOOR_OVERRIDE),
    ("mode sync", MODE_SYNC),
    ("mode write-through", MODE_WRITE_THROUGH),
    ("local none", LOCAL_NONE),
    ("mode local", MODE_LOCAL_WITH_BACKEND),
    ("backend role mirror", BACKEND_ROLE_MIRROR),
    ("attach of a keep-store volume", KEEP_STORE_STALE),
    ("gc --dry-run", GC_DRY_RUN_WITH_BACKEND),
    ("gc --bucket-compare", GC_BUCKET_COMPARE),
    ("import --at-commit", IMPORT_AT_COMMIT),
];
