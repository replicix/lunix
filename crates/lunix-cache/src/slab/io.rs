//! The file seam of the slab: plain `pread`/`pwrite`/`fdatasync`/`ftruncate`
//! on a file, `rename`, `unlink` and `fsync` on a directory, nothing newer
//! (design note 7). The seam lets a test model a disk that loses what was not
//! synced and count what is read; the real one is [`OsIo`].

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

/// How [`SlabIo::open`] opens a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// An existing file, read and write.
    Existing,
    /// A new file; fails when it exists.
    CreateNew,
    /// Creates the file or truncates it to nothing.
    Truncate,
}

/// One open file.
pub trait SlabFile: Send + Sync + fmt::Debug {
    /// The file length.
    ///
    /// # Errors
    /// The host error.
    fn size(&self) -> io::Result<u64>;
    /// Reads exactly `buf.len()` bytes at `off`; `UnexpectedEof` when the file
    /// ends first.
    ///
    /// # Errors
    /// The host error.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Writes all of `data` at `off`.
    ///
    /// # Errors
    /// The host error.
    fn write_at(&self, off: u64, data: &[u8]) -> io::Result<()>;
    /// `fdatasync`.
    ///
    /// # Errors
    /// The host error.
    fn sync_data(&self) -> io::Result<()>;
    /// `ftruncate`.
    ///
    /// # Errors
    /// The host error.
    fn set_len(&self, len: u64) -> io::Result<()>;
}

/// The directory side.
pub trait SlabIo: Send + Sync + fmt::Debug {
    /// Creates `dir` and its parents.
    ///
    /// # Errors
    /// The host error.
    fn create_dir_all(&self, dir: &Path) -> io::Result<()>;
    /// The names (not paths) of the entries of `dir`; names that are not UTF-8
    /// are left out (the slab never makes one).
    ///
    /// # Errors
    /// The host error.
    fn list(&self, dir: &Path) -> io::Result<Vec<String>>;
    /// Opens a file.
    ///
    /// # Errors
    /// The host error.
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Arc<dyn SlabFile>>;
    /// `rename`.
    ///
    /// # Errors
    /// The host error.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// `unlink`.
    ///
    /// # Errors
    /// The host error.
    fn remove(&self, path: &Path) -> io::Result<()>;
    /// `fsync` on a directory, so that creates, renames and unlinks in it are
    /// durable.
    ///
    /// # Errors
    /// The host error.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

/// The real file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsIo;

#[derive(Debug)]
struct OsFile(File);

impl SlabFile for OsFile {
    fn size(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(buf, off)
    }

    fn write_at(&self, off: u64, data: &[u8]) -> io::Result<()> {
        self.0.write_all_at(data, off)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.0.sync_data()
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
}

impl SlabIo for OsIo {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            if let Ok(name) = entry?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Arc<dyn SlabFile>> {
        let mut o = OpenOptions::new();
        o.read(true).write(true);
        match mode {
            OpenMode::Existing => {}
            OpenMode::CreateNew => {
                o.create_new(true);
            }
            OpenMode::Truncate => {
                o.create(true).truncate(true);
            }
        }
        Ok(Arc::new(OsFile(o.open(path)?)))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        File::open(dir)?.sync_all()
    }
}
