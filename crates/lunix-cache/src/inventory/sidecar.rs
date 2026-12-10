//! Footer sidecars: a remote container's trailer and footer envelope kept on
//! the local disk, `cache/foot/<16 hex>`, so GC, index catch-up and fsck do not
//! fetch them again.
//!
//! ```text
//! 0   "LXFS"
//! 4   ver  u8   1
//! 5   rsvd [3]  0
//! 8   trailer[64]            as the container's last 64 bytes
//! 72  env_len u32            the trailer's footer_len
//! 76  envelope               the footer envelope as the bucket holds it
//!     crc u32                crc32c of everything before it
//! ```
//!
//! The name is the container's id and nothing else (N3): segments and map
//! packs share one id counter, and the kind is in the trailer.
//!
//! # A sidecar is untrusted disk
//!
//! It is authenticated again on **every** use (R3): [`Sidecars::open`] runs
//! the whole footer check of [`crate::tier::footer`] under the container's own
//! bucket name. The crc only finds torn writes. A sidecar that does not open,
//! for any reason, is a **missing** sidecar: it is removed and the caller
//! fetches the footer again; it is never an error that stops a mark (S6a). A
//! sidecar proves a footer's content, not that the object still exists (S8b).
//!
//! # Durability
//!
//! `put` is the atomic rewrite of `atomic.rs` (temp, `fdatasync`, rename,
//! directory `fsync`) and returns after it. The caller persists a footer only
//! after it authenticated.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use lunix_format::segment::{ContainerKind, Trailer, TRAILER_LEN};
use lunix_format::ObjId;
use lunix_iface::crashpoint;
use lunix_iface::crypto::MetaCodec;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::{Error, Result};

use super::atomic::write_atomic;
use crate::slab::io::{OpenMode, SlabFile, SlabIo};
use crate::slab::CACHE_DIR;
use crate::tier::footer::{envelope_cap, open_footer, Footer};

/// The directory of the sidecars, under `cache/`.
pub const FOOT_DIR: &str = "foot";
const TMP_SUFFIX: &str = ".tmp";
const MAGIC: [u8; 4] = *b"LXFS";
const VERSION: u8 = 1;
const TRAILER_AT: usize = 8;
const ENV_LEN_AT: usize = TRAILER_AT + TRAILER_LEN;
const ENV_AT: usize = ENV_LEN_AT + 4;
const CRC_LEN: usize = 4;

/// How a put is charged to the gate.
#[derive(Clone, Copy, Debug)]
enum Charge {
    /// `try_charge`: the gate may refuse.
    Try,
    /// `charge`: no limit check (M12's sidecar before an unlink).
    Force,
}

/// Why sidecar bytes are refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SidecarError {
    /// Shorter than its header, or the length does not follow from `env_len`.
    #[error("sidecar has the wrong length")]
    Length,
    /// The crc does not match.
    #[error("sidecar crc mismatch")]
    Crc,
    /// Wrong magic, version or reserved bytes.
    #[error("sidecar header is unknown")]
    Header,
    /// `env_len` is not the trailer's `footer_len`, or the envelope is
    /// longer than a `u32`.
    #[error("sidecar envelope length differs from its trailer")]
    EnvLen,
}

/// The bytes of a sidecar.
///
/// # Errors
/// `EnvLen` when the envelope is not `trailer.footer_len` long.
pub fn encode(trailer: &Trailer, envelope: &[u8]) -> std::result::Result<Vec<u8>, SidecarError> {
    let env_len = u32::try_from(envelope.len()).map_err(|_| SidecarError::EnvLen)?;
    if env_len != trailer.footer_len {
        return Err(SidecarError::EnvLen);
    }
    let mut t = Vec::with_capacity(TRAILER_LEN);
    trailer.encode(&mut t).map_err(|_| SidecarError::EnvLen)?;
    let mut out = Vec::with_capacity(ENV_AT + envelope.len() + CRC_LEN);
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&t);
    out.extend_from_slice(&env_len.to_le_bytes());
    out.extend_from_slice(envelope);
    let crc = crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// The fixed head of a sidecar: its trailer and the envelope length. The
/// length is bounded by the trailer, which the caller checks before it
/// allocates.
///
/// # Errors
/// Any deviation of the first `ENV_AT` bytes.
pub fn decode_head(head: &[u8]) -> std::result::Result<(Trailer, u32), SidecarError> {
    if head.len() < ENV_AT {
        return Err(SidecarError::Length);
    }
    if head[..4] != MAGIC || head[4] != VERSION || head[5..8] != [0, 0, 0] {
        return Err(SidecarError::Header);
    }
    let trailer =
        Trailer::decode(&head[TRAILER_AT..ENV_LEN_AT]).map_err(|_| SidecarError::Header)?;
    let env_len = u32::from_le_bytes(
        head[ENV_LEN_AT..ENV_AT]
            .try_into()
            .map_err(|_| SidecarError::Length)?,
    );
    if env_len != trailer.footer_len {
        return Err(SidecarError::EnvLen);
    }
    Ok((trailer, env_len))
}

/// Decodes a whole sidecar: its trailer and its envelope.
///
/// # Errors
/// Any deviation from the layout.
pub fn decode(b: &[u8]) -> std::result::Result<(Trailer, &[u8]), SidecarError> {
    let (body, crc) = b
        .len()
        .checked_sub(CRC_LEN)
        .filter(|n| *n >= ENV_AT)
        .map(|n| b.split_at(n))
        .ok_or(SidecarError::Length)?;
    let stored = u32::from_le_bytes(crc.try_into().map_err(|_| SidecarError::Length)?);
    if crc32c::crc32c(body) != stored {
        return Err(SidecarError::Crc);
    }
    let (trailer, env_len) = decode_head(body)?;
    let env = &body[ENV_AT..];
    if u64::try_from(env.len()).ok() != Some(u64::from(env_len)) {
        return Err(SidecarError::Length);
    }
    Ok((trailer, env))
}

macro_rules! counters {
    ($($(#[$m:meta])* $name:ident),* $(,)?) => {
        #[derive(Debug, Default)]
        struct Counters { $($name: AtomicU64),* }

        /// The sidecars' figures at one moment.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct SidecarStats {
            /// Sidecars on disk.
            pub files: u64,
            /// Bytes of those files (what the space gate is charged).
            pub bytes: u64,
            $($(#[$m])* pub $name: u64),*
        }

        impl Counters {
            fn fill(&self, s: &mut SidecarStats) {
                $(s.$name = self.$name.load(Ordering::Relaxed);)*
            }
        }
    };
}

counters! {
    /// Sidecars not written: the space gate did not take the bytes.
    skipped_space,
    /// Sidecars written.
    puts,
    /// Writes that failed (nothing changed).
    put_failures,
    /// Opens that authenticated.
    hits,
    /// Opens that found no sidecar.
    missing,
    /// Sidecars that did not open and were removed.
    bad,
    /// Opens that failed on a host read error (a miss; the file stays).
    read_errors,
    /// Removals.
    removed,
    /// Temp files removed at open.
    temps_removed,
}

/// The footer sidecars of one volume.
pub struct Sidecars {
    io: Arc<dyn SlabIo>,
    dir: PathBuf,
    /// Sizes of the files on disk, by id.
    sizes: Mutex<BTreeMap<ObjId, u64>>,
    write: Mutex<()>,
    counters: Counters,
    /// The gate the files are charged to (`Cache`); none for a bare set.
    space: Option<Arc<dyn SpaceGate>>,
}

impl std::fmt::Debug for Sidecars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sidecars")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn file_name(id: ObjId) -> String {
    id.to_string()
}

fn tmp_name(id: ObjId) -> String {
    format!("{id}{TMP_SUFFIX}")
}

/// The id a sidecar file name names; `None` for any other name.
fn parse_name(name: &str) -> Option<ObjId> {
    ObjId::from_str(name).ok()
}

/// The id of a temp name `<16 hex>.tmp`.
fn parse_tmp(name: &str) -> Option<ObjId> {
    parse_name(name.strip_suffix(TMP_SUFFIX)?)
}

impl Drop for Sidecars {
    /// Gives the files' bytes back to the gate (review 30 S5, as the slab's
    /// drop does).
    fn drop(&mut self) {
        let sizes = self.sizes.get_mut().unwrap_or_else(PoisonError::into_inner);
        let held = sizes.values().fold(0u64, |sum, n| sum.saturating_add(*n));
        self.release(held);
    }
}

impl Sidecars {
    /// Opens the sidecars of the volume directory `volume_dir`
    /// (`cache/foot/` there): creates the directory, removes the temp names a
    /// crash left (F11) and totals the sizes of what is there. No file is
    /// read.
    ///
    /// # Errors
    /// The host error when the directory cannot be created, synced or listed.
    pub fn open(io: Arc<dyn SlabIo>, volume_dir: &Path) -> Result<Self> {
        let cache = volume_dir.join(CACHE_DIR);
        let dir = cache.join(FOOT_DIR);
        io.create_dir_all(&dir)?;
        // The names `cache` and `foot` themselves must survive a power loss.
        io.sync_dir(volume_dir)?;
        io.sync_dir(&cache)?;
        let counters = Counters::default();
        let mut sizes = BTreeMap::new();
        for name in io.list(&dir)? {
            if parse_tmp(&name).is_some() {
                match io.remove(&dir.join(&name)) {
                    Ok(()) => {
                        counters.temps_removed.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "sidecar: cannot remove a stale temp file");
                    }
                }
            } else if let Some(id) = parse_name(&name) {
                match io
                    .open(&dir.join(&name), OpenMode::Existing)
                    .and_then(|f| f.size())
                {
                    Ok(size) => {
                        sizes.insert(id, size);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(Self {
            io,
            dir,
            sizes: Mutex::new(sizes),
            write: Mutex::new(()),
            counters,
            space: None,
        })
    }

    /// [`open`](Self::open), with the files charged to `Cache`: what exists is
    /// charged now (`charge`, no limit check), each [`put`](Self::put) is
    /// `try_charge`d first and skipped with `NoSpace` when the gate does not
    /// take it, and a removal or a replacement releases the bytes it frees.
    ///
    /// # Errors
    /// As `open`; the gate's error from the charge.
    pub fn open_with_gate(
        io: Arc<dyn SlabIo>,
        volume_dir: &Path,
        space: Arc<dyn SpaceGate>,
    ) -> Result<Self> {
        let mut s = Self::open(io, volume_dir)?;
        space.charge(SpaceKind::Cache, s.stats().bytes)?;
        s.space = Some(space);
        Ok(s)
    }

    fn release(&self, bytes: u64) {
        if let (Some(g), true) = (&self.space, bytes > 0) {
            g.release(SpaceKind::Cache, bytes);
        }
    }

    /// Removes every sidecar and releases their bytes.
    ///
    /// # Errors
    /// The host error of the first removal that failed; the others were tried.
    pub fn reset(&self) -> Result<()> {
        let mut first: Option<Error> = None;
        for id in self.ids() {
            if let Err(e) = self.remove(id) {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Persists the footer of container `id`: its trailer and the envelope as
    /// the bucket holds it. The caller has authenticated them. Returns after
    /// the durable rewrite. The bytes are charged with `try_charge`: a gate
    /// that refuses them makes the put `NoSpace`.
    ///
    /// # Errors
    /// `Invalid` when the trailer does not name `id` or the envelope is not
    /// the trailer's length; `NoSpace` when the gate refuses; the host error
    /// otherwise (nothing changed).
    pub fn put(&self, id: ObjId, trailer: &Trailer, envelope: &[u8]) -> Result<()> {
        self.put_charged(id, trailer, envelope, Charge::Try)
            .map(drop)
    }

    /// [`put`](Self::put) with `charge` instead of `try_charge` (M12, F7):
    /// the sidecar a segment needs before its local file is unlinked must be
    /// written exactly when the gate refuses cache bytes, so the gate cannot
    /// refuse it. The file is the same bytes; only the accounting differs. The
    /// charge may take the cache over its limit, and the cache pass that
    /// follows an eviction gives it back.
    ///
    /// Returns the bytes of the file it wrote (what it charged).
    ///
    /// # Errors
    /// As `put`, except that the gate does not refuse for lack of space; its
    /// own error from `charge` is returned and nothing was written.
    pub fn put_forced(&self, id: ObjId, trailer: &Trailer, envelope: &[u8]) -> Result<u64> {
        self.put_charged(id, trailer, envelope, Charge::Force)
    }

    fn put_charged(
        &self,
        id: ObjId,
        trailer: &Trailer,
        envelope: &[u8],
        how: Charge,
    ) -> Result<u64> {
        if trailer.object_id != id {
            return Err(Error::Invalid {
                why: "sidecar trailer names another object",
            });
        }
        let bytes = encode(trailer, envelope).map_err(|_| Error::Invalid {
            why: "sidecar envelope differs from its trailer",
        })?;
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        // The gate first, with no sidecar lock held (the ladder's thread takes
        // its own locks while it holds the gate's).
        if let Some(g) = &self.space {
            match how {
                Charge::Try => {
                    if !g.try_charge(SpaceKind::Cache, len)? {
                        self.counters.skipped_space.fetch_add(1, Ordering::Relaxed);
                        return Err(Error::NoSpace);
                    }
                }
                Charge::Force => g.charge(SpaceKind::Cache, len)?,
            }
        }
        let w = lock(&self.write);
        let wrote = write_atomic(
            &*self.io,
            &self.dir,
            &tmp_name(id),
            &file_name(id),
            &bytes,
            &|| crashpoint!("sidecar.before_rename"),
            &|| crashpoint!("sidecar.after_write"),
        );
        match wrote {
            Ok(()) => {
                self.counters.puts.fetch_add(1, Ordering::Relaxed);
                let replaced = lock(&self.sizes).insert(id, len);
                drop(w);
                self.release(replaced.unwrap_or(0));
                Ok(len)
            }
            Err(e) => {
                self.counters.put_failures.fetch_add(1, Ordering::Relaxed);
                drop(w);
                self.release(len);
                Err(e.into())
            }
        }
    }

    /// Syncs the sidecar directory: a sidecar that was renamed into place by
    /// an earlier put whose own directory sync failed is durable after it
    /// (M12 calls it before it trusts a sidecar it did not just write).
    ///
    /// # Errors
    /// The host error of the sync.
    pub fn sync_dir(&self) -> Result<()> {
        self.io.sync_dir(&self.dir).map_err(Into::into)
    }

    /// Whether the sidecar file of `id` is byte for byte the one `put` writes
    /// for this trailer and envelope. A file that is missing, torn or longer
    /// or shorter than that is not (M12 compares the sidecar a fetch left
    /// with the local file's own footer before it unlinks the file).
    ///
    /// # Errors
    /// `Invalid` as `put`; the host error of the read.
    pub fn holds(&self, id: ObjId, trailer: &Trailer, envelope: &[u8]) -> Result<bool> {
        let want = encode(trailer, envelope).map_err(|_| Error::Invalid {
            why: "sidecar envelope differs from its trailer",
        })?;
        match self.read(&self.dir.join(file_name(id)))? {
            Some(have) => Ok(have == want),
            None => Ok(false),
        }
    }

    /// The authenticated footer of container `kind`/`id` from its sidecar, or
    /// `None` when there is none or it does not open (then it is removed, so
    /// that the refetch replaces it). `meta` and `ovh` are the volume's.
    ///
    /// Never an error: a missing sidecar costs a footer fetch, nothing else.
    pub fn open_footer(
        &self,
        meta: &dyn MetaCodec,
        ovh: u32,
        kind: ContainerKind,
        id: ObjId,
    ) -> Option<Footer> {
        let path = self.dir.join(file_name(id));
        let bytes = match self.read(&path) {
            Ok(Some(b)) => b,
            Ok(None) => {
                self.counters.missing.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Err(e) => {
                tracing::warn!(error = %e, id = %id, "sidecar: cannot read; treated as missing");
                self.counters.read_errors.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let opened = decode(&bytes)
            .map_err(|e| e.to_string())
            .and_then(|(trailer, env)| {
                open_footer(meta, ovh, kind, id, &trailer, env).map_err(|e| e.to_string())
            });
        match opened {
            Ok(footer) => {
                self.counters.hits.fetch_add(1, Ordering::Relaxed);
                Some(footer)
            }
            Err(why) => {
                tracing::warn!(id = %id, why, "sidecar: does not open; removing it");
                self.counters.bad.fetch_add(1, Ordering::Relaxed);
                if let Err(e) = self.remove(id) {
                    tracing::warn!(error = %e, id = %id, "sidecar: cannot remove a bad sidecar");
                }
                None
            }
        }
    }

    /// Removes the sidecar of `id`; `Ok(false)` when there was none.
    ///
    /// # Errors
    /// The host error.
    pub fn remove(&self, id: ObjId) -> Result<bool> {
        let w = lock(&self.write);
        match self.io.remove(&self.dir.join(file_name(id))) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let recorded = lock(&self.sizes).remove(&id);
                drop(w);
                self.release(recorded.unwrap_or(0));
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
        let recorded = lock(&self.sizes).remove(&id);
        self.counters.removed.fetch_add(1, Ordering::Relaxed);
        let synced = self.io.sync_dir(&self.dir);
        drop(w);
        self.release(recorded.unwrap_or(0));
        synced?;
        Ok(true)
    }

    /// The ids that have a sidecar file, ascending.
    pub fn ids(&self) -> Vec<ObjId> {
        lock(&self.sizes).keys().copied().collect()
    }

    /// The figures.
    pub fn stats(&self) -> SidecarStats {
        let sizes = lock(&self.sizes);
        let mut s = SidecarStats {
            files: u64::try_from(sizes.len()).unwrap_or(u64::MAX),
            bytes: sizes.values().fold(0u64, |a, b| a.saturating_add(*b)),
            ..SidecarStats::default()
        };
        self.counters.fill(&mut s);
        s
    }

    /// The file's bytes, bounded by what its own head and trailer allow: a
    /// file whose size is not what the head says is returned as its head only
    /// (and refused by `decode`), so no hostile length is ever allocated.
    fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        let f: Arc<dyn SlabFile> = match self.io.open(path, OpenMode::Existing) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let size = f.size()?;
        let head_len =
            usize::try_from(size.min(u64::try_from(ENV_AT).map_err(std::io::Error::other)?))
                .map_err(std::io::Error::other)?;
        let mut head = vec![0u8; head_len];
        f.read_at(0, &mut head)?;
        let fixed = u64::try_from(ENV_AT + CRC_LEN).map_err(std::io::Error::other)?;
        let whole = decode_head(&head).ok().and_then(|(t, env_len)| {
            let env = u64::from(env_len);
            (env <= envelope_cap(t.footer_off).ok()?)
                .then(|| env.checked_add(fixed))
                .flatten()
        });
        if whole != Some(size) {
            return Ok(Some(head));
        }
        let mut all = vec![0u8; usize::try_from(size).map_err(std::io::Error::other)?];
        f.read_at(0, &mut all)?;
        Ok(Some(all))
    }
}
