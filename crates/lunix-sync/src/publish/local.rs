//! `FsLocalObjects`: the sealed local files of a volume directory, read as the
//! bytes that upload verbatim.

use std::path::PathBuf;

use bytes::Bytes;
use lunix_format::paths::local as lpath;
use lunix_iface::{Error, Result};

use super::deps::{file_backed, Local, LocalObjects, ObjRef};

/// Reads `segments/`, `map/`, `index/` and `gc/` of a volume directory.
#[derive(Debug)]
pub struct FsLocalObjects {
    dir: PathBuf,
}

impl FsLocalObjects {
    /// The objects of the volume whose directory is `volume_dir`.
    pub fn new(volume_dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: volume_dir.into(),
        }
    }

    fn path(&self, obj: ObjRef) -> Result<PathBuf> {
        let rel = match obj {
            ObjRef::Segment(id) => lpath::segment_sealed(id),
            ObjRef::MapPack(id) => lpath::map_pack_sealed(id),
            ObjRef::IndexRun(id) => lpath::index_run(id),
            ObjRef::Evidence(p) => {
                lpath::gc_pass(p).map_err(|_| Error::invalid("gc pass numbers start at 1"))?
            }
        };
        Ok(self.dir.join(rel))
    }
}

fn map_io(e: std::io::Error, what: &'static str) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        Error::NotFound { what }
    } else {
        Error::Io(e)
    }
}

impl LocalObjects for FsLocalObjects {
    fn len(&self, obj: ObjRef) -> Result<u64> {
        let p = self.path(obj)?;
        std::fs::metadata(&p)
            .map(|m| m.len())
            .map_err(|e| map_io(e, "local object"))
    }

    fn open(&self, obj: ObjRef) -> Result<Local> {
        let p = self.path(obj)?;
        let len = self.len(obj)?;
        // Anything the client sends in one request is read whole; larger
        // objects stay a file for the multipart path.
        if file_backed(len) {
            return Ok(Local::File { path: p, len });
        }
        let b = std::fs::read(&p).map_err(|e| map_io(e, "local object"))?;
        Ok(Local::Bytes(Bytes::from(b)))
    }
}
