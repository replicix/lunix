//! The slab: the local cache of remote bytes (M10).
//!
//! Append-only files of checksummed entries (`cache/slab-<n>`), keyed by the
//! hint of the extent. Everything in it is a hint: it can be deleted and
//! rebuilt, and no entry is trusted without its crc, its key and the engine's
//! own tag and R1 checks.

pub mod entry;
pub mod file;
pub mod io;
