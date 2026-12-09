//! Whole-file reads and the atomic rewrite the cache's small files share.
//!
//! A rewrite is: a temp file in the same directory, written and `fdatasync`ed,
//! renamed over the name, and the directory `fsync`ed. A crash at any point
//! leaves the old file or the new one (plus, maybe, the temp name, which the
//! owner removes at open: F11), never a mixture. Nothing is read back.

use std::io;
use std::path::Path;

use crate::slab::io::{OpenMode, SlabIo};

/// Replaces `dir/name` with `bytes`. `before_rename` runs after the temp file
/// is durable and before the rename; `after_write` runs after the directory
/// sync (the crash points of the caller).
///
/// # Errors
/// The host error of the first call that failed. The old file is intact; the
/// temp name may be left behind.
pub(crate) fn write_atomic(
    io: &dyn SlabIo,
    dir: &Path,
    tmp: &str,
    name: &str,
    bytes: &[u8],
    before_rename: &dyn Fn(),
    after_write: &dyn Fn(),
) -> io::Result<()> {
    let tmp_path = dir.join(tmp);
    let f = io.open(&tmp_path, OpenMode::Truncate)?;
    f.write_at(0, bytes)?;
    f.sync_data()?;
    before_rename();
    io.rename(&tmp_path, &dir.join(name))?;
    io.sync_dir(dir)?;
    after_write();
    Ok(())
}

/// The whole file at `path`; `None` when it does not exist.
///
/// # Errors
/// The host error, or `InvalidData` for a file longer than `max` (nothing is
/// allocated for it).
pub(crate) fn read_all(io: &dyn SlabIo, path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let f = match io.open(path, OpenMode::Existing) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let size = f.size()?;
    if size > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache file is longer than its limit",
        ));
    }
    let len = usize::try_from(size).map_err(io::Error::other)?;
    let mut buf = vec![0u8; len];
    f.read_at(0, &mut buf)?;
    Ok(Some(buf))
}
