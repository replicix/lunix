//! Public value types of the client API.

use bytes::Bytes;
use lunix_format::ids::{FamilyId, VolumeUuid};
use lunix_format::paths;
use lunix_iface::gc::RemoteKey;
use lunix_iface::{Error, Result};
use object_store::path::Path;
use object_store::UpdateVersion;

/// Which upload lane a request uses (ADR-28).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    /// Commit objects, the lease, keyrings, `head`: a small pool, never
    /// queued behind bulk traffic.
    Flush,
    /// Segments, packs, runs and `gc/` evidence: AIMD window, in-flight byte
    /// cap and the share limiter.
    Bulk,
}

/// What a read is for. Only `Demand` reads are hedged and only they may use
/// the reserved part of the GET window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadClass {
    /// A guest read waits for it.
    Demand,
    /// Readahead.
    Prefetch,
    /// GC and compaction reads.
    Gc,
}

/// The version of an object as the bucket reports it (ETag, and the version
/// id on a versioned bucket). Opaque to callers; handed back to
/// [`Expect::Version`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub(crate) e_tag: Option<String>,
    pub(crate) version_id: Option<String>,
}

impl Version {
    pub(crate) fn from_parts(e_tag: Option<String>, version_id: Option<String>) -> Self {
        Self { e_tag, version_id }
    }

    pub(crate) fn to_update(&self) -> UpdateVersion {
        UpdateVersion {
            e_tag: self.e_tag.clone(),
            version: self.version_id.clone(),
        }
    }

    /// The ETag, if the bucket sent one.
    pub fn e_tag(&self) -> Option<&str> {
        self.e_tag.as_deref()
    }
}

impl From<UpdateVersion> for Version {
    fn from(v: UpdateVersion) -> Self {
        Self::from_parts(v.e_tag, v.version)
    }
}

/// The precondition of a conditional write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
    /// `If-None-Match: *`: the key must not exist.
    Absent,
    /// `If-Match: <etag>`: the key must still hold this version.
    Version(Version),
}

/// Result of a create-only PUT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Created {
    /// The object was created by this call (or by an earlier attempt of it).
    Created,
    /// Something is already there, with this size. For segments, packs and
    /// runs the caller compares the size with its own body; for commits it
    /// reads the body (M5).
    Exists {
        /// Size of the object found, from a HEAD.
        size: u64,
    },
}

/// Result of a conditional PUT (after the read-back of rule 11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CasOutcome {
    /// The object holds our body now, at this version.
    Won(Version),
    /// Somebody else's write is there (412).
    Lost,
    /// `Expect::Version` and the object is gone (404).
    Missing,
}

/// A whole object, as one GET returned it.
#[derive(Clone, Debug)]
pub struct Got {
    /// The bytes (at most the caller's `max_len`).
    pub body: Bytes,
    /// The version they came from.
    pub version: Version,
}

/// What a HEAD reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    /// Size in bytes.
    pub size: u64,
    /// The version.
    pub version: Version,
}

/// One listed object; `key` is relative to the volume root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListEntry {
    /// Key relative to the root the listing was made under.
    pub key: String,
    /// Size in bytes.
    pub size: u64,
}

/// One page of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPage {
    /// At most `limit` entries, in the store's order.
    pub entries: Vec<ListEntry>,
    /// Pass this as `start_after` for the next page; `None` when the listing
    /// is complete.
    pub next: Option<String>,
}

/// What [`crate::AsyncBackend::delete`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// The bucket confirmed the delete.
    Deleted,
    /// The bucket said the object was not there.
    AlreadyGone,
    /// The fence expired before any request was sent.
    Fenced,
    /// A request was sent and its outcome is unknown, and the fence expired
    /// (or the retry cap was reached) before it could be settled. Never
    /// resent after the fence expired.
    Ambiguous,
}

/// The body of [`crate::AsyncBackend::put_large`].
#[derive(Clone, Debug)]
pub enum LargeBody {
    /// Bytes in memory.
    Bytes(Bytes),
    /// A file read part by part; its length must equal `len`.
    File(std::path::PathBuf),
}

/// An object key: the full bucket key and the key relative to its root.
///
/// Built only by [`crate::AsyncBackend::volume_key`] and
/// [`crate::AsyncBackend::keyring_key`], from `lunix_format::paths`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectKey {
    full: String,
    rel: String,
}

impl ObjectKey {
    pub(crate) fn new(full: String, rel: String) -> Result<Self> {
        Path::parse(&full).map_err(|_| Error::Invalid {
            why: "object key is not a valid bucket path",
        })?;
        Ok(Self { full, rel })
    }

    /// The key as the bucket stores it (prefix included).
    pub fn full(&self) -> &str {
        &self.full
    }

    /// The key relative to its root (`commits/<seq>`).
    pub fn rel(&self) -> &str {
        &self.rel
    }

    pub(crate) fn path(&self) -> Path {
        Path::from(self.full.as_str())
    }
}

/// Where keys of one backend live: `<prefix>/lunix/v1/<volume>/`.
#[derive(Clone, Debug)]
pub(crate) struct Scope {
    pub(crate) prefix: String,
    pub(crate) volume: Option<(VolumeUuid, String)>,
}

impl Scope {
    pub(crate) fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.trim_matches('/').to_string(),
            volume: None,
        }
    }

    pub(crate) fn with_volume(&self, uuid: &VolumeUuid) -> Self {
        Self {
            prefix: self.prefix.clone(),
            volume: Some((*uuid, paths::bucket_volume_prefix(&self.prefix, uuid))),
        }
    }

    pub(crate) fn volume_root(&self) -> Result<&str> {
        self.volume
            .as_ref()
            .map(|(_, root)| root.as_str())
            .ok_or(Error::Invalid {
                why: "backend has no volume scope",
            })
    }

    pub(crate) fn volume_key(&self, rel: &str) -> Result<ObjectKey> {
        RemoteKey::new(rel)?;
        let root = self.volume_root()?;
        ObjectKey::new(format!("{root}{rel}"), rel.to_string())
    }

    pub(crate) fn keyring_key(&self, family: &FamilyId) -> Result<ObjectKey> {
        ObjectKey::new(
            paths::bucket_keyring_key(&self.prefix, family),
            paths::keyring(family),
        )
    }
}
