//! `state/backend-add`: the intent record of one add (FZ4: a local-only file).
//!
//! Each record is durable before the PUT it announces (temp file, `fdatasync`,
//! rename, directory `fsync`, like `state/sync`). Unlike the hint, an
//! unreadable intent is **not** "no add in progress": it is
//! [`IntentError::Damaged`], because reading damage as absence would let the
//! volume open as a plain local volume while the bucket may hold an EPOCH of
//! this volume. The operator decides (`BackendAdd::abandon`, later runs).
//!
//! Layout (little endian; unused fields of a phase are zero and the decoder
//! refuses anything else):
//!
//! ```text
//! version u8 = 1 | phase u8 | keep_store u8 | id_len u8 | url_len u16 |
//! volume_hash [32] | lease_epoch u64 | window_lo u64 | tip_n u64 |
//! tip_hash [32] | epoch_slot u64 | config_slot u64 | peak_held u64 |
//! id | url | BLAKE3-256 of everything before it
//! ```
//!
//! `volume_hash` is the BLAKE3 of the descriptor bytes: the intent of another
//! volume's file is refused. No credential is ever stored: the URL carries
//! none (preflight refuses userinfo, query and fragment).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lunix_format::commit::MAX_URL_LEN;
use lunix_format::paths::valid_backend_id;

const VERSION: u8 = 1;
const FIXED: usize = 1 + 1 + 1 + 1 + 2 + 32 + 8 + 8 + 8 + 32 + 8 + 8 + 8;
const TRAILER: usize = 32;

/// What the intent can say went wrong.
#[derive(Debug, thiserror::Error)]
pub enum IntentError {
    /// The file is there and is not a record of this version: never read as
    /// "no add in progress".
    #[error("state/backend-add is damaged ({why}); it is not an absent intent")]
    Damaged {
        /// What failed.
        why: &'static str,
    },
    /// The record is of another volume.
    #[error("state/backend-add belongs to another volume")]
    OtherVolume,
    /// The record and the local chain cannot both be true (fail closed).
    #[error("state/backend-add and the local chain disagree: {why}")]
    Inconsistent {
        /// What disagrees.
        why: &'static str,
    },
    /// The rollback floor is above the local tip: no repair here.
    #[error("the rollback floor {floor} is above the local tip {tip}")]
    FloorAboveTip {
        /// The floor's `max_commit_seq`.
        floor: u64,
        /// The local tip.
        tip: u64,
    },
    /// A value the record cannot hold.
    #[error("not a valid intent: {why}")]
    Invalid {
        /// What is wrong.
        why: &'static str,
    },
    /// The file system failed.
    #[error("state/backend-add: {0}")]
    Io(#[from] std::io::Error),
    /// A read of the local chain failed.
    #[error("reading the local chain for the intent: {0}")]
    Chain(#[source] lunix_iface::Error),
}

/// The state the barrier fixed under the hold: the tip the bucket will hold
/// and the slot of the EPOCH that follows it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mark {
    /// Where the pins of the copy start (raise-only, see [`Intent::window_lo`]).
    pub window_lo: u64,
    /// The local tip `n` under the hold.
    pub tip_n: u64,
    /// BLAKE3 of that commit's stored bytes.
    pub tip_hash: [u8; 32],
    /// `n + 1`.
    pub epoch_slot: u64,
}

impl Mark {
    /// The mark of tip `tip_n`; the slot is the next one.
    ///
    /// # Errors
    /// `Invalid` when `tip_n + 1` does not fit.
    pub fn new(window_lo: u64, tip_n: u64, tip_hash: [u8; 32]) -> Result<Self, IntentError> {
        let epoch_slot = tip_n.checked_add(1).ok_or(IntentError::Invalid {
            why: "the tip has no next slot",
        })?;
        Ok(Self {
            window_lo,
            tip_n,
            tip_hash,
            epoch_slot,
        })
    }
}

/// How far the operation got (the order of the variants is the order of the
/// phases; `Aborted` stands outside it).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Step 0 passed; nothing copied, nothing held.
    Begun,
    /// The copy rounds. `window_lo` is the lowest commit the pins keep
    /// (`u64::MAX` is the inert value: the first lowering is the only one,
    /// later moves only raise it).
    Copying {
        /// The lowest pinned commit.
        window_lo: u64,
    },
    /// The barrier under the hold, before the EPOCH is announced. A restart
    /// runs it as `Copying`: no EPOCH exists yet.
    Barrier(Mark),
    /// Written before the EPOCH PUT: the point of no return.
    EpochPut {
        /// The barrier's mark.
        mark: Mark,
        /// The lease epoch of the tenure that claims.
        lease_epoch: u64,
    },
    /// Written after the own EPOCH is installed, before the CONFIG PUT.
    ConfigPut {
        /// The barrier's mark.
        mark: Mark,
        /// The lease epoch of the tenure that claims.
        lease_epoch: u64,
        /// The slot the CONFIG is sealed for.
        config_slot: u64,
    },
    /// The CONFIG is installed locally; only the mode switch and the end of
    /// the operation are left.
    Finishing {
        /// The barrier's mark.
        mark: Mark,
        /// The lease epoch of the tenure that claimed.
        lease_epoch: u64,
        /// The CONFIG's slot.
        config_slot: u64,
    },
    /// An abort before the EPOCH: its uploads may be reused, content-proved.
    Aborted,
}

impl Phase {
    fn tag(self) -> u8 {
        match self {
            Self::Begun => 0,
            Self::Copying { .. } => 1,
            Self::Barrier(_) => 2,
            Self::EpochPut { .. } => 3,
            Self::ConfigPut { .. } => 4,
            Self::Finishing { .. } => 5,
            Self::Aborted => 6,
        }
    }

    /// The mark, from the barrier on.
    pub fn mark(&self) -> Option<&Mark> {
        match self {
            Self::Barrier(m)
            | Self::EpochPut { mark: m, .. }
            | Self::ConfigPut { mark: m, .. }
            | Self::Finishing { mark: m, .. } => Some(m),
            Self::Begun | Self::Copying { .. } | Self::Aborted => None,
        }
    }

    fn check(&self) -> Result<(), IntentError> {
        let bad = |why| Err(IntentError::Invalid { why });
        if let Some(m) = self.mark() {
            if m.tip_n.checked_add(1) != Some(m.epoch_slot) {
                return bad("the EPOCH slot is not the tip plus 1");
            }
        }
        match self {
            Self::EpochPut { lease_epoch: 0, .. }
            | Self::ConfigPut { lease_epoch: 0, .. }
            | Self::Finishing { lease_epoch: 0, .. } => bad("a lease epoch of 0"),
            Self::ConfigPut { config_slot: 0, .. } | Self::Finishing { config_slot: 0, .. } => {
                bad("a CONFIG slot of 0")
            }
            _ => Ok(()),
        }
    }
}

/// One add in progress. Credentials are never part of it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Intent {
    backend_id: String,
    url: String,
    keep_store: bool,
    volume_hash: [u8; 32],
    phase: Phase,
    peak_held: u64,
}

impl Intent {
    /// The intent of step 0 (`Begun`).
    ///
    /// # Errors
    /// `Invalid` for an id or a URL the CONFIG could not hold.
    pub fn begun(
        backend_id: &str,
        url: &str,
        keep_store: bool,
        volume_hash: [u8; 32],
    ) -> Result<Self, IntentError> {
        if !valid_backend_id(backend_id) {
            return Err(IntentError::Invalid {
                why: "the backend id is not [a-z0-9._-], 1 to 64 bytes",
            });
        }
        if url.is_empty() || url.len() > MAX_URL_LEN || url.contains('\0') {
            return Err(IntentError::Invalid {
                why: "the URL is empty, too long or has a NUL",
            });
        }
        Ok(Self {
            backend_id: backend_id.to_owned(),
            url: url.to_owned(),
            keep_store,
            volume_hash,
            phase: Phase::Begun,
            peak_held: 0,
        })
    }

    /// The same operation in `phase`.
    ///
    /// # Errors
    /// `Invalid` when the phase's own fields do not fit together.
    pub fn with_phase(&self, phase: Phase) -> Result<Self, IntentError> {
        phase.check()?;
        Ok(Self {
            phase,
            ..self.clone()
        })
    }

    /// The same operation with a new peak of held bytes (never lowered).
    #[must_use]
    pub fn with_peak_held(&self, peak: u64) -> Self {
        Self {
            peak_held: self.peak_held.max(peak),
            ..self.clone()
        }
    }

    /// The backend id the CONFIG will name.
    pub fn backend_id(&self) -> &str {
        &self.backend_id
    }

    /// The normalised URL the CONFIG will name.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Whether the local store stays as a tier after the add (M12 owns the
    /// durable setting; until then it lives only here).
    pub fn keep_store(&self) -> bool {
        self.keep_store
    }

    /// BLAKE3 of the descriptor bytes of the volume this belongs to.
    pub fn volume_hash(&self) -> &[u8; 32] {
        &self.volume_hash
    }

    /// How far it got.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The largest figure of copy-held bytes seen.
    pub fn peak_held(&self) -> u64 {
        self.peak_held
    }

    /// True when `id` and the normalised `url` are this operation's.
    pub fn is_same_operation(&self, id: &str, url: &str) -> bool {
        self.backend_id == id && self.url == url
    }

    /// The record's bytes.
    ///
    /// # Errors
    /// `Invalid` for a phase that does not check.
    pub fn encode(&self) -> Result<Vec<u8>, IntentError> {
        self.phase.check()?;
        let (id_len, url_len) = (
            u8::try_from(self.backend_id.len()).map_err(|_| IntentError::Invalid {
                why: "the backend id is too long",
            })?,
            u16::try_from(self.url.len()).map_err(|_| IntentError::Invalid {
                why: "the URL is too long",
            })?,
        );
        let (mut lease, mut window, mut cfg) = (0u64, 0u64, 0u64);
        let mut mark = None;
        match self.phase {
            Phase::Begun | Phase::Aborted => {}
            Phase::Copying { window_lo } => window = window_lo,
            Phase::Barrier(m) => mark = Some(m),
            Phase::EpochPut {
                mark: m,
                lease_epoch,
            } => {
                mark = Some(m);
                lease = lease_epoch;
            }
            Phase::ConfigPut {
                mark: m,
                lease_epoch,
                config_slot,
            }
            | Phase::Finishing {
                mark: m,
                lease_epoch,
                config_slot,
            } => {
                mark = Some(m);
                lease = lease_epoch;
                cfg = config_slot;
            }
        }
        let (tip_n, tip_hash, slot) = match mark {
            Some(m) => {
                window = m.window_lo;
                (m.tip_n, m.tip_hash, m.epoch_slot)
            }
            None => (0, [0u8; 32], 0),
        };
        let mut out = Vec::with_capacity(FIXED + self.backend_id.len() + self.url.len() + TRAILER);
        out.push(VERSION);
        out.push(self.phase.tag());
        out.push(u8::from(self.keep_store));
        out.push(id_len);
        out.extend_from_slice(&url_len.to_le_bytes());
        out.extend_from_slice(&self.volume_hash);
        out.extend_from_slice(&lease.to_le_bytes());
        out.extend_from_slice(&window.to_le_bytes());
        out.extend_from_slice(&tip_n.to_le_bytes());
        out.extend_from_slice(&tip_hash);
        out.extend_from_slice(&slot.to_le_bytes());
        out.extend_from_slice(&cfg.to_le_bytes());
        out.extend_from_slice(&self.peak_held.to_le_bytes());
        out.extend_from_slice(self.backend_id.as_bytes());
        out.extend_from_slice(self.url.as_bytes());
        let sum = blake3::hash(&out);
        out.extend_from_slice(sum.as_bytes());
        Ok(out)
    }

    /// Parses a record. Anything that is not exactly a record of this version
    /// is `Damaged`.
    ///
    /// # Errors
    /// [`IntentError::Damaged`].
    pub fn decode(b: &[u8]) -> Result<Self, IntentError> {
        let dmg = |why| IntentError::Damaged { why };
        let body_len = b.len().checked_sub(TRAILER).ok_or(dmg("too short"))?;
        let (body, sum) = b.split_at(body_len);
        if blake3::hash(body).as_bytes() != sum {
            return Err(dmg("the trailer does not match"));
        }
        let mut r = Rd { b: body, at: 0 };
        if r.u8()? != VERSION {
            return Err(dmg("unknown version"));
        }
        let tag = r.u8()?;
        let keep_store = match r.u8()? {
            0 => false,
            1 => true,
            _ => return Err(dmg("keep_store is not 0 or 1")),
        };
        let id_len = usize::from(r.u8()?);
        let url_len = usize::from(r.u16()?);
        let volume_hash = r.arr32()?;
        let lease = r.u64()?;
        let window = r.u64()?;
        let tip_n = r.u64()?;
        let tip_hash = r.arr32()?;
        let slot = r.u64()?;
        let cfg = r.u64()?;
        let peak_held = r.u64()?;
        let id = r.str(id_len)?;
        let url = r.str(url_len)?;
        if r.at != body.len() {
            return Err(dmg("trailing bytes"));
        }
        let mut intent = Self::begun(id, url, keep_store, volume_hash)
            .map_err(|_| dmg("the id or the URL is not valid"))?;
        let mark = Mark {
            window_lo: window,
            tip_n,
            tip_hash,
            epoch_slot: slot,
        };
        let no_mark = tip_n == 0 && tip_hash == [0; 32] && slot == 0;
        let zero = |v: u64| v == 0;
        let ok_shape = match tag {
            0 | 6 => no_mark && zero(window) && zero(lease) && zero(cfg),
            1 => no_mark && zero(lease) && zero(cfg),
            2 => zero(lease) && zero(cfg),
            3 => zero(cfg),
            4 | 5 => true,
            _ => return Err(dmg("unknown phase")),
        };
        if !ok_shape {
            return Err(dmg("a field the phase does not use is not zero"));
        }
        let phase = match tag {
            0 => Phase::Begun,
            1 => Phase::Copying { window_lo: window },
            2 => Phase::Barrier(mark),
            3 => Phase::EpochPut {
                mark,
                lease_epoch: lease,
            },
            4 => Phase::ConfigPut {
                mark,
                lease_epoch: lease,
                config_slot: cfg,
            },
            5 => Phase::Finishing {
                mark,
                lease_epoch: lease,
                config_slot: cfg,
            },
            _ => Phase::Aborted,
        };
        phase
            .check()
            .map_err(|_| dmg("the phase's fields do not fit together"))?;
        intent.phase = phase;
        intent.peak_held = peak_held;
        Ok(intent)
    }
}

struct Rd<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], IntentError> {
        let end = self.at.checked_add(n);
        let s = end
            .and_then(|e| self.b.get(self.at..e))
            .ok_or(IntentError::Damaged { why: "truncated" })?;
        self.at += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, IntentError> {
        self.take(1)?
            .first()
            .copied()
            .ok_or(IntentError::Damaged { why: "truncated" })
    }

    fn u16(&mut self) -> Result<u16, IntentError> {
        let s: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| IntentError::Damaged { why: "truncated" })?;
        Ok(u16::from_le_bytes(s))
    }

    fn u64(&mut self) -> Result<u64, IntentError> {
        let s: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| IntentError::Damaged { why: "truncated" })?;
        Ok(u64::from_le_bytes(s))
    }

    fn arr32(&mut self) -> Result<[u8; 32], IntentError> {
        self.take(32)?
            .try_into()
            .map_err(|_| IntentError::Damaged { why: "truncated" })
    }

    fn str(&mut self, n: usize) -> Result<&'a str, IntentError> {
        std::str::from_utf8(self.take(n)?).map_err(|_| IntentError::Damaged { why: "not UTF-8" })
    }
}

/// Where the intent lives.
pub trait IntentStore: Send + Sync {
    /// The intent; `None` only when there is none.
    ///
    /// # Errors
    /// `Damaged` for a file that is not a record (never read as absent), `Io`.
    fn load(&self) -> Result<Option<Intent>, IntentError>;

    /// Replaces the intent durably.
    ///
    /// # Errors
    /// `Io`, `Invalid`.
    fn store(&self, intent: &Intent) -> Result<(), IntentError>;

    /// Removes the intent durably (the operation is over or abandoned).
    ///
    /// # Errors
    /// `Io`.
    fn clear(&self) -> Result<(), IntentError>;
}

/// The intent in memory (tests). It keeps encoded bytes, so a record goes
/// through the codec exactly as on disk.
#[derive(Debug, Default)]
pub struct MemIntentStore(Mutex<Option<Vec<u8>>>);

impl MemIntentStore {
    /// No intent.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the raw bytes (a damaged record).
    pub fn set_raw(&self, bytes: Option<Vec<u8>>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = bytes;
    }
}

impl IntentStore for MemIntentStore {
    fn load(&self) -> Result<Option<Intent>, IntentError> {
        let g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        g.as_deref().map(Intent::decode).transpose()
    }

    fn store(&self, intent: &Intent) -> Result<(), IntentError> {
        let bytes = intent.encode()?;
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(bytes);
        Ok(())
    }

    fn clear(&self) -> Result<(), IntentError> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
        Ok(())
    }
}

/// `<volume dir>/state/backend-add` (temp file, `fdatasync`, rename,
/// directory `fsync`).
#[derive(Debug)]
pub struct FsIntentStore {
    path: PathBuf,
}

impl FsIntentStore {
    /// The intent of the volume whose directory is `volume_dir`.
    pub fn new(volume_dir: &Path) -> Self {
        Self {
            path: volume_dir.join("state").join("backend-add"),
        }
    }

    fn dir(&self) -> Result<&Path, IntentError> {
        self.path.parent().ok_or(IntentError::Invalid {
            why: "state/backend-add has no parent",
        })
    }
}

impl IntentStore for FsIntentStore {
    fn load(&self) -> Result<Option<Intent>, IntentError> {
        match std::fs::read(&self.path) {
            Ok(b) => Intent::decode(&b).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(IntentError::Io(e)),
        }
    }

    fn store(&self, intent: &Intent) -> Result<(), IntentError> {
        let bytes = intent.encode()?;
        let dir = self.dir()?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("backend-add.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn clear(&self) -> Result<(), IntentError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            // Gone already: an earlier call may have unlinked it and failed
            // the directory `fsync`, so this one still syncs (review 27 N-4).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(IntentError::Io(e)),
        }
        match std::fs::File::open(self.dir()?) {
            Ok(dir) => dir.sync_all()?,
            // No state directory: nothing was ever stored.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(IntentError::Io(e)),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VH: [u8; 32] = [7; 32];

    fn begun() -> Intent {
        Intent::begun("s3-main", "s3://bucket/pre", false, VH).expect("intent")
    }

    fn mark() -> Mark {
        Mark::new(3, 9, [5; 32]).expect("mark")
    }

    fn every_phase() -> Vec<Phase> {
        vec![
            Phase::Begun,
            Phase::Copying {
                window_lo: u64::MAX,
            },
            Phase::Copying { window_lo: 4 },
            Phase::Barrier(mark()),
            Phase::EpochPut {
                mark: mark(),
                lease_epoch: 2,
            },
            Phase::ConfigPut {
                mark: mark(),
                lease_epoch: 2,
                config_slot: 12,
            },
            Phase::Finishing {
                mark: mark(),
                lease_epoch: 2,
                config_slot: 12,
            },
            Phase::Aborted,
        ]
    }

    #[test]
    fn every_phase_round_trips_through_the_codec_and_the_store() {
        let dir = tempfile::tempdir().expect("dir");
        let fs = FsIntentStore::new(dir.path());
        let mem = MemIntentStore::new();
        assert_eq!(fs.load().expect("absent"), None);
        for p in every_phase() {
            let i = begun().with_phase(p).expect("phase").with_peak_held(77);
            assert_eq!(
                Intent::decode(&i.encode().expect("encode")).expect("decode"),
                i
            );
            for s in [&fs as &dyn IntentStore, &mem] {
                s.store(&i).expect("store");
                assert_eq!(s.load().expect("load"), Some(i.clone()), "{p:?}");
            }
        }
        fs.clear().expect("clear");
        fs.clear().expect("clear twice");
        assert_eq!(fs.load().expect("cleared"), None);
    }

    #[test]
    fn peak_held_is_never_lowered() {
        let i = begun().with_peak_held(9).with_peak_held(3);
        assert_eq!(i.peak_held(), 9);
    }

    #[test]
    fn damage_is_never_an_absent_intent() {
        let dir = tempfile::tempdir().expect("dir");
        let fs = FsIntentStore::new(dir.path());
        fs.store(&begun()).expect("store");
        let path = dir.path().join("state").join("backend-add");
        let good = std::fs::read(&path).expect("read");
        let resum = |mut b: Vec<u8>| {
            let n = b.len() - TRAILER;
            let sum = blake3::hash(&b[..n]);
            b[n..].copy_from_slice(sum.as_bytes());
            b
        };
        let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
        let mut flip = good.clone();
        flip[40] ^= 1;
        cases.push(("bit flip", flip));
        cases.push(("truncated", good[..good.len() - 1].to_vec()));
        cases.push(("empty", Vec::new()));
        let mut v2 = good.clone();
        v2[0] = 2;
        cases.push(("unknown version, good trailer", resum(v2)));
        let mut tag = good.clone();
        tag[1] = 9;
        cases.push(("unknown phase, good trailer", resum(tag)));
        let mut junk = good.clone();
        // A byte of `lease_epoch`, which a Begun record does not use.
        junk[1 + 1 + 1 + 1 + 2 + 32 + 3] = 1;
        cases.push(("field the phase does not use, good trailer", resum(junk)));
        let mut kept = good.clone();
        kept[2] = 2;
        cases.push(("keep_store 2, good trailer", resum(kept)));
        for (what, bytes) in cases {
            std::fs::write(&path, &bytes).expect("write");
            assert!(
                matches!(fs.load(), Err(IntentError::Damaged { .. })),
                "{what} must be Damaged, not absent"
            );
        }
    }

    #[test]
    fn a_phase_whose_fields_do_not_fit_is_refused_on_both_sides() {
        let base = begun();
        let bad_slot = Mark {
            epoch_slot: 99,
            ..mark()
        };
        for p in [
            Phase::Barrier(bad_slot),
            Phase::EpochPut {
                mark: mark(),
                lease_epoch: 0,
            },
            Phase::ConfigPut {
                mark: mark(),
                lease_epoch: 1,
                config_slot: 0,
            },
        ] {
            assert!(base.with_phase(p).is_err(), "{p:?}");
        }
        assert!(Mark::new(0, u64::MAX, [0; 32]).is_err());
        assert!(Intent::begun("UPPER", "s3://b/p", false, VH).is_err());
        assert!(Intent::begun("ok", "", false, VH).is_err());
    }
}
